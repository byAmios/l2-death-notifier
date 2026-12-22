//! Фоновый монитор окна Lineage II.
//!
//! Раз в ~0.5 с находит видимое окно клиента, снимает в оперативную память
//! только верхнюю левую область (где расположен HUD), ищет полосы CP/HP/MP и
//! считает процент HP. Если HP ниже 15% два скана подряд — ставит тревогу в
//! очередь Telegram. Повторно не отправляет, пока HP не восстановится (два
//! скана >= 15%) или HUD не пропадёт с экрана. При ошибке отправки — повторяет
//! с нарастающей паузой, пока HP остаётся низким. На диск ничего не пишется.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{HudRegion, ScanRegion};
use crate::detector::{
    analyze_disconnect, detect_disconnect, detect_hud, simulate_death_hp_zero,
    simulate_disconnect_dialog, BarRect, HudDetection,
};
use crate::telegram::{self, RawFrame, TelegramRequest, TelegramResult, TgKind};
use crate::win::{self, L2Window};

/// Порог тревоги: уведомление при HP строго ниже 15%.
pub const HP_ALERT_PERCENT: f32 = 15.0;

const SCAN_INTERVAL: Duration = Duration::from_millis(500);
/// Сколько сканов подряд нужно для подтверждения низкого HP / восстановления.
const CONFIRM_SCANS: u32 = 2;
const RESURRECTION_FAIL_OPEN: u32 = 5;

/// Таймаут проверки окна «Воскрешение»: если OCR-воркер не ответил за это
/// время, проверка считается зависшей и тревога отправляется без подтверждения
/// (fail-open). Это страховочный слой поверх общего дедлайна OCR в 13 секунд.
/// Суммарно ingress-mailbox и staging queue хранят до 8 ожидающих запросов;
/// 45 секунд покрывают до двух волн очереди и собственное выполнение OCR.
const RESURRECTION_TIMEOUT: Duration = Duration::from_secs(45);

/// Таймаут одного OCR-запроса в воркере. Внутренний общий дедлайн recognize_text
/// равен 13 секундам; 20 секунд оставляют запас на диспетчеризацию и системные
/// задержки. Если обработчик всё же не вернулся, результат переводится в ошибку.
const OCR_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Предел одновременно живых потоков OCR-запросов (обрабатывается + зависло).
/// Каждый запрос ограничен общим дедлайном recognize_text() и дедлайном
/// дочернего PowerShell-процесса; Job Object дополнительно закрывает дерево
/// процессов при завершении. Пул ограничивает патологическое накопление,
/// bounded ingress-mailbox и staging queue ограничивают суммарное число
/// ожидающих запросов восемью. Один активный слот остаётся резервом
/// для критической проверки Resurrection.
const OCR_POOL_LIMIT: usize = 4;
/// Ограничение ожидания в очереди. При переполнении сохраняются самые
/// приоритетные запросы (Resurrection раньше Killer и Test).
const OCR_PENDING_LIMIT: usize = 4;
/// Ограниченный входной mailbox между монитором и OCR-dispatcher.
const OCR_CHANNEL_CAPACITY: usize = 4;
/// Безопасный порог HP для снятия защёлки тревоги смерти: защёлка снимается,
/// только пока HP стабильно держится выше этого порога несколько сканов подряд.
const HP_SAFE_PERCENT: f32 = 30.0;
/// Сколько сканов подряд с HP > HP_SAFE_PERCENT нужно, чтобы снять защёлку
/// тревоги смерти (защита от спама при мигании HUD и окне переподключения).
const LATCH_RECOVERY_SCANS: u32 = 3;
/// Сколько сканов окно должно отсутствовать (закрыто), чтобы снова взвести тревогу.
const CLOSED_REARM_SCANS: u32 = 4;
/// Сколько сканов HUD может быть не виден при существующем окне (загрузка, перекрытие),
/// прежде чем тревога снова взведётся. Короткий alt-tab не приводит к повторной отправке.
const HIDDEN_REARM_SCANS: u32 = 40;
/// Сколько сканов без окна хранить состояние, прежде чем забыть его.
const PRUNE_SCANS: u32 = 12;
/// Максимальное ожидание ACK LiveAlert при полной очереди Telegram:
/// один активный запрос + до четырёх последовательно ожидающих, каждый
/// ограничен 35-секундным HTTP timeout. 360 сканов по 500 мс дают 180 с
/// запаса, чтобы не удалить HWND-state до получения позднего ACK.
const ACK_RETAIN_SCANS: u32 = 360;
/// Сохраняем назначенные повторы после временного исчезновения окна до часа:
/// это покрывает длительный Telegram Retry-After, но не оставляет закрытые
/// клиенты в HashMap навсегда.
const RETRY_RETAIN_SCANS: u32 = 7_200;

/// Сентинельный «HWND» тестовой смерти: настоящий handle окна никогда не равен 0.
const TEST_SENTINEL: usize = 0;

/// Кулдаун тестовой «смерти» после успешной доставки: не даёт спамить канал
/// повторными тестами. В окне TEST_COOLDOWN новое нажатие отклоняется (если
/// не включена галочка «игнорировать кулдаун»).
const TEST_COOLDOWN: Duration = Duration::from_secs(60);
const TEST_RETRY_TTL: Duration = Duration::from_secs(120);

/// Если Telegram вернул `Retry-After`, сохраняем указанную задержку. Верхний
/// предел в 365 дней нужен только для защиты от повреждённого/аномального
/// ответа API, который иначе мог бы переполнить `Instant` при планировании.
const MAX_RETRY_AFTER_SEC: u64 = 365 * 24 * 60 * 60;

fn retry_delay(retry_after: Option<u64>, attempts: u32) -> Duration {
    match retry_after {
        // Обычные значения Retry-After соблюдаются точно; ограничиваем только
        // аномальные значения, которые нельзя безопасно представить как deadline.
        Some(seconds) => Duration::from_secs(seconds.clamp(1, MAX_RETRY_AFTER_SEC)),
        None => Duration::from_secs(u64::from(attempts).saturating_mul(3).min(15)),
    }
}

/// Кулдаун тестового дисконнекта после успешной доставки (как TEST_COOLDOWN).
const TEST_DISCONNECT_COOLDOWN: Duration = Duration::from_secs(60);

fn test_retry_expired(created: Instant, now: Instant) -> bool {
    now.duration_since(created) >= TEST_RETRY_TTL
}

/// Останавливает повторы теста смерти по TTL от момента нажатия кнопки,
/// даже если Retry-After от Telegram назначил следующую попытку на более поздний срок.
fn expire_test_death_retry(st: &mut ClientState, created: Instant, now: Instant) -> bool {
    if !st.retry_pending || st.awaiting_ack || !test_retry_expired(created, now) {
        return false;
    }
    st.retry_pending = false;
    st.awaiting_ack = false;
    st.alert_request_id = None;
    st.next_retry = None;
    st.attempts = 0;
    st.last_ack_ok = Some(false);
    st.last_error = Some("Тест не доставлен: истёк лимит повторов (2 мин)".into());
    true
}

/// Останавливает повторы теста дисконнекта по TTL от момента нажатия кнопки,
/// независимо от будущего Retry-After. Реальные тревоги дисконнекта не затрагиваются.
fn expire_test_disconnect_retry(st: &mut ClientState, created: Instant, now: Instant) -> bool {
    if !st.disconnect_retry_pending || st.disconnect_awaiting || !test_retry_expired(created, now) {
        return false;
    }
    st.disconnect_retry_pending = false;
    st.disconnect_next_retry = None;
    st.disconnect_attempts = 0;
    st.disconnect_request_id = None;
    st.disconnect_awaiting = false;
    st.disconnect_last_error =
        Some("Тест дисконнекта не доставлен: истёк лимит повторов (2 мин)".into());
    true
}

fn state_should_retain(
    window_present: bool,
    missing_streak: u32,
    awaiting_ack: bool,
    retry_pending: bool,
    disconnect_awaiting: bool,
    disconnect_retry_pending: bool,
    killer_followup_pending: bool,
) -> bool {
    window_present
        || missing_streak < PRUNE_SCANS
        || disconnect_awaiting
        || killer_followup_pending
        || (awaiting_ack && missing_streak < ACK_RETAIN_SCANS)
        || ((retry_pending || disconnect_retry_pending) && missing_streak < RETRY_RETAIN_SCANS)
}

fn region_title_matches(region_title: &str, window_title: &str) -> bool {
    region_title.is_empty() || window_title.eq_ignore_ascii_case(region_title)
}

/// Сколько сканов окно переподключения должно исчезнуть, чтобы состояние
/// сбросилось и следующее появление снова вызвало уведомление.
const DISCONNECT_REARM_SCANS: u32 = 2;
/// Детектор окна «Переподключение» запускается на каждом втором 500-мс тике.
const DISCONNECT_SCAN_INTERVAL: Duration = Duration::from_millis(1000);

fn should_scan_disconnect_now(last_scan: Option<Instant>, now: Instant) -> bool {
    last_scan.is_none_or(|last| now.saturating_duration_since(last) >= DISCONNECT_SCAN_INTERVAL)
}

/// Интервал перепроверки окна «Воскрешение», пока тревога о смерти ждёт
/// подтверждения: OCR дорогой (~0.4 c), поэтому при отсутствии окна его не
/// дёргаем на каждом скане, а ждём этот интервал. Первая проверка — сразу.
const RESURRECTION_RECHECK: Duration = Duration::from_millis(1000);

/// Таймаут дополнительного OCR убийцы. Учитывает максимум двух волн очереди
/// (до 8 ожидающих запросов, 4 параллельных слота) плюс общий OCR-дедлайн.
const KILLER_OCR_TIMEOUT: Duration = Duration::from_secs(45);
const KILLER_OCR_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const KILLER_OCR_MAX_ATTEMPTS: u8 = 3;
const KILLER_FOLLOWUP_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const KILLER_FOLLOWUP_MAX_ATTEMPTS: u8 = 3;
const KILLER_FOLLOWUP_TTL: Duration = Duration::from_secs(2 * 60);
static KILLER_OCR_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
static RESURRECTION_OCR_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_resurrection_ocr_request_id() -> u64 {
    RESURRECTION_OCR_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

fn alert_requires_resurrection(hp: f32) -> bool {
    hp < 1.0
}

fn next_killer_ocr_request_id() -> u64 {
    KILLER_OCR_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

fn killer_follow_up_text(name: &str, pid: u32) -> String {
    format!("Убийца: {name} (клиент L2 PID {pid})")
}

fn killer_response_matches(
    expected_request_id: Option<u64>,
    response_request_id: u64,
    expected_pid: u32,
    current_pid: Option<u32>,
) -> bool {
    expected_request_id == Some(response_request_id) && current_pid == Some(expected_pid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResurrectionAction {
    /// OCR распознал окно воскрешения — смерть подтверждена.
    Confirmed,
    /// OCR успешно завершился, но окна воскрешения нет. Это НЕ ошибка:
    /// продолжаем удержание и перепроверяем, не увеличивая fail-streak.
    NotConfirmed,
    /// Само распознавание завершилось ошибкой; после пяти таких ошибок
    /// срабатывает fail-open, чтобы не потерять реальную смерть.
    Hold(u32),
    FailOpen,
}

fn resurrection_response_action(result: Result<bool, ()>, fail_streak: u32) -> ResurrectionAction {
    match result {
        Ok(true) => ResurrectionAction::Confirmed,
        Ok(false) => ResurrectionAction::NotConfirmed,
        Err(()) => {
            let next_streak = fail_streak.saturating_add(1);
            if next_streak >= RESURRECTION_FAIL_OPEN {
                ResurrectionAction::FailOpen
            } else {
                ResurrectionAction::Hold(next_streak)
            }
        }
    }
}

/// Захватываемая часть клиента: 60% ширины и 50% высоты (верхний левый угол).
const CAPTURE_W_PERCENT: i32 = 60;
const CAPTURE_H_PERCENT: i32 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Info,
    Warn,
    Danger,
}

/// Краткое состояние монитора для значка в трее и его подсказки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorState {
    /// Первый скан ещё не завершён.
    Starting,
    /// Ни одного окна Lineage II не найдено.
    NoGameWindow,
    /// Окно игры есть, но полосы HUD не видны (перекрытие/загрузка).
    HudNotFound,
    /// HP ниже порога: ждём подтверждающий скан.
    LowHpConfirming,
    /// Тревога отправляется в Telegram и ждёт ответа.
    SendingAlert,
    /// Отправка тревоги не удалась — ожидается повтор.
    AlertSendFailed,
    /// HP ниже порога, тревога взведена и ждёт своей отправки.
    AlertArmed,
    /// Тревога доставлена; повторно не отправляется до восстановления HP.
    AlertSent,
    /// HUD найден, HP в норме, мониторинг работает.
    Monitoring,
}

/// Кадр полностью чёрный/почти однотонный (exclusive fullscreen: GDI-захват
/// даёт чёрный буфер)? Средняя яркость < 3 и разброс яркости ≤ 8 — детектору
/// такой кадр ничего не скажет, не крутим вхолостую и предупреждаем UI.
fn is_black_frame(img: &win::CapturedImage) -> bool {
    let mut sum = 0u64;
    let mut n = 0u64;
    let mut min = 255i32;
    let mut max = 0i32;
    let mut y = 0usize;
    while y < img.height {
        let mut x = 0usize;
        while x < img.width {
            let i = (y * img.width + x) * 4;
            let l = (img.bgra[i + 2] as i32 + img.bgra[i + 1] as i32 + img.bgra[i] as i32) / 3;
            sum += l as u64;
            n += 1;
            if l < min {
                min = l;
            }
            if l > max {
                max = l;
            }
            x += 4;
        }
        y += 4;
    }
    if n == 0 {
        return false;
    }
    (sum as f32 / n as f32) < 3.0 && (max - min) <= 8
}

/// Состояние дисконнекта можно обновлять только по достоверному кадру.
/// Если окно перекрыто, захват не удался или GDI вернул чёрный кадр,
/// отсутствие диалога неизвестно — нельзя сбрасывать streak и перевзводить
/// уже отправленную тревогу.
fn disconnect_capture_is_observable(img: Option<&win::CapturedImage>) -> bool {
    img.is_some_and(|frame| !is_black_frame(frame))
}

/// Снимок состояния одного отслеживаемого клиента L2 для компактного списка в UI.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientStatus {
    pub hwnd: usize,
    pub title: String,
    pub pid: u32,
    /// Текущий HP в процентах, если HUD этого окна виден в последнем скане.
    pub hp_percent: Option<f32>,
    pub state: MonitorState,
    /// Краткое пояснение состояния для строки списка.
    pub headline: String,
}

/// Состояние мониторинга для отображения в интерфейсе.
#[derive(Clone, Debug)]
pub struct MonitorStatus {
    pub severity: Severity,
    /// Машинное состояние (для значка трея и подсказки).
    pub state: MonitorState,
    pub headline: String,
    pub detail: String,
    /// Текущий HP в процентах, если HUD найден на экране.
    pub hp_percent: Option<f32>,
    pub pid: Option<u32>,
    pub updated: String,
    /// Снимки всех найденных окон L2 (по одному на клиент).
    pub clients: Vec<ClientStatus>,
}

impl Default for MonitorStatus {
    fn default() -> Self {
        Self {
            severity: Severity::Info,
            state: MonitorState::Starting,
            headline: "Запуск мониторинга…".into(),
            detail: "Программа ищет окно Lineage II.".into(),
            hp_percent: None,
            pid: None,
            updated: String::new(),
            clients: Vec::new(),
        }
    }
}

/// События фоновых потоков для интерфейса.
#[derive(Clone, Debug)]
pub enum UiEvent {
    Telegram(TelegramResult),
    Monitor(MonitorStatus),
    /// Тестовая «смерть» отклонена кулдауном монитора или отсутствием данных
    /// (текст для UI).
    TestDeathRejected(String),
    /// Тестовая «смерть» запущена: снят реальный скриншот, прогнан детектор,
    /// запрос поставлен в очередь Telegram.
    TestDeathFired(TestDeathNotice),
    /// Тестовый дисконнект отклонён (кулдаун, нет окна, нет настроек).
    TestDisconnectRejected(String),
    /// Тестовый дисконнект запущен: имитация нарисована на копии кадра,
    /// детектор распознал её сам, запрос поставлен в очередь Telegram.
    TestDisconnectFired(TestDeathNotice),
    /// Результат кнопки «Тест OCR»: распознанный текст (или причина) +
    /// итоговая строка убийцы/причины + опциональный кроп области чата
    /// (BGRA-байты, ширина, высота) для мини-превью + время распознавания
    /// в миллисекундах + выбранные теги языков OCR + размер кадра
    /// до/после предобработки («WxH → WxH», пусто если нет) + фактический
    /// бэкенд OCR («powershell» — дочерний процесс).
    TestOcrResult(
        String,
        Option<(Vec<u8>, usize, usize)>,
        u128,
        String,
        String,
        String,
        String,
    ),
}

/// Детали запущенной тестовой «смерти» — для статуса «последний тест» в UI.
#[derive(Clone, Debug)]
pub struct TestDeathNotice {
    /// Что показал детектор на реальном скриншоте области сканирования.
    pub detector: String,
    /// Какая область сканировалась (ручная или автоматическая).
    pub region: String,
    /// Окно игры (размер клиента, PID).
    pub window: String,
    /// Приложен ли скриншот к сообщению в Telegram.
    pub photo_attached: bool,
    /// Состояние кулдауна: «соблюдён», «обойдён» или «не применялся».
    pub cooldown: String,
}

/// Тестовое событие «смерти» от интерфейса: монитор прогоняет полный боевой
/// конвейер — реальный скриншот области сканирования, детектор, кулдаун и
/// отправку в Telegram через ту же функцию, что и реальная тревога.
#[derive(Clone, Debug)]
pub struct TestDeathEvent {
    /// Название окна для лога (например, «TEST WINDOW (симуляция)»).
    pub window_title: String,
    /// Время нажатия кнопки в интерфейсе.
    pub requested_at: SystemTime,
    pub created: Instant,
    /// Обойти кулдаун (галочка «игнорировать кулдаун»): тест отправляется и
    /// внутри окна кулдауна, с пометкой в сообщении и логе.
    pub bypass_cooldown: bool,
}

/// Тестовое событие «дисконнекта» от интерфейса: монитор рисует имитацию окна
/// «Переподключение» на копии кадра области сканирования, прогоняет настоящий
/// детектор (без force) и отправляет через общий конвейер Telegram.
#[derive(Clone, Debug)]
pub struct TestDisconnectEvent {
    /// Название окна для лога.
    pub window_title: String,
    /// Время нажатия кнопки в интерфейсе.
    pub requested_at: SystemTime,
    /// Монотонная отметка для ограничения времени автоматических повторов.
    pub created: Instant,
    /// Обойти кулдаун (галочка «игнорировать кулдаун»).
    pub bypass_cooldown: bool,
}

/// Актуальные данные подключения (общие для GUI и фонового монитора).
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    pub token: String,
    pub chat_id: String,
    /// Увеличивается только после успешного сохранения Telegram-реквизитов.
    /// Позволяет повторить тревогу, остановленную из-за постоянного 4xx API.
    pub telegram_config_revision: u64,
    /// Ручная область сканирования, привязанная к окну: доли от текущего
    /// размера клиента (None = авто-поиск в левом верхнем углу).
    pub scan_region: Option<ScanRegion>,
    /// Устаревшая область в пикселях (ключ `"HpRegion"` старых config.json).
    pub hp_region: Option<HudRegion>,
    /// Детектор окна «Переподключение» (включён по умолчанию).
    pub enable_disconnect_detection: bool,
    /// Минимальный интервал между тревогами в секундах (защита от спама):
    /// перед отправкой любой тревоги (смерть/дисконнект) проверяется, сколько
    /// времени прошло с последней отправки.
    pub min_alert_interval_sec: u32,
    /// Определение убийцы по области чата (OCR): при false путь OCR не
    /// выполняется вовсе (ни захвата, ни процесса PowerShell), текст тревоги
    /// о смерти не меняется.
    pub enable_killer_ocr: bool,
    /// Область чата для OCR убийцы: доли клиентской области окна L2
    /// (None — область не выбрана, OCR не вызывается).
    pub chat_region: Option<ScanRegion>,
    /// Предпочтительный язык OCR убийцы («Авто»/«Русский»/«English»;
    /// старые теги «ru»/«en» тоже нормализуются в ocr.rs).
    pub ocr_language: String,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            chat_id: String::new(),
            telegram_config_revision: 0,
            scan_region: None,
            hp_region: None,
            enable_disconnect_detection: true,
            min_alert_interval_sec: 300,
            enable_killer_ocr: false,
            chat_region: None,
            ocr_language: "Авто".to_string(),
        }
    }
}

/// Результат одного сканирования окна L2.
#[derive(Clone, Debug)]
pub struct WindowScan {
    pub capture_ok: bool,
    pub capture_w: usize,
    pub capture_h: usize,
    /// HUD найден на снимке (независимо от перекрытия).
    pub detected: Option<HudDetection>,
    /// В точках HUD верхним окном является именно это окно L2.
    pub on_top: bool,
}

/// Разрешает область сканирования в пиксели клиентской области окна L2:
/// доли, привязанные к окну (`region`) → пиксели старого формата (`legacy`)
/// → авто (левый верхний угол 60%×50%). Область применяется, только если
/// заголовок окна совпадает с заголовком области (пустой заголовок = любое
/// окно); при несовпадении — откат на legacy/авто. Используется и боевым
/// сканом (scan_window), и тестом смерти — захват всегда одной и той же
/// области.
fn resolve_scan_rect(
    w: &L2Window,
    region: Option<&ScanRegion>,
    legacy: Option<HudRegion>,
) -> (i32, i32, i32, i32) {
    let region = region.filter(|r| region_title_matches(&r.window_title, &w.title));
    match (region, legacy) {
        (Some(r), _) => {
            // Доли → пиксели текущего размера клиента: область не «съезжает»
            // при ресайзе окна и смене масштаба Windows.
            let (x, y, pw, ph) = r.to_px(w.client_w, w.client_h);
            // Не допускаем кроп, выходящий за клиентскую область: прежний
            // clamp(..., max(20)) мог сохранить минимум 20 px даже тогда,
            // когда до правой/нижней границы оставалось меньше 20 px.
            let client_w = w.client_w.max(1);
            let client_h = w.client_h.max(1);
            let min_w = 20.min(client_w);
            let min_h = 20.min(client_h);
            let x = x.clamp(0, client_w.saturating_sub(min_w));
            let y = y.clamp(0, client_h.saturating_sub(min_h));
            let cw = pw.clamp(min_w, (client_w - x).max(min_w));
            let ch = ph.clamp(min_h, (client_h - y).max(min_h));
            (x, y, cw, ch)
        }
        (None, Some(r)) => {
            let client_w = w.client_w.max(1);
            let client_h = w.client_h.max(1);
            let x0 = r.x.clamp(0, client_w);
            let y0 = r.y.clamp(0, client_h);
            let x1 = r.x.saturating_add(r.w).clamp(0, client_w);
            let y1 = r.y.saturating_add(r.h).clamp(0, client_h);
            if x1 > x0 && y1 > y0 {
                // Устаревший HpRegion задавался абсолютными пикселями.
                // Сохраняем только его пересечение с реальной областью клиента.
                (x0, y0, x1 - x0, y1 - y0)
            } else {
                // Полностью внешняя/повреждённая область не должна создать
                // кроп вне окна: возвращаем стандартную область автопоиска.
                let cw = (client_w * CAPTURE_W_PERCENT / 100).max(120).min(client_w);
                let ch = (client_h * CAPTURE_H_PERCENT / 100).max(60).min(client_h);
                (0, 0, cw, ch)
            }
        }
        (None, None) => {
            let cw = (w.client_w * CAPTURE_W_PERCENT / 100)
                .max(120)
                .min(w.client_w);
            let ch = (w.client_h * CAPTURE_H_PERCENT / 100)
                .max(60)
                .min(w.client_h);
            (0, 0, cw, ch)
        }
    }
}

/// Точки проверки перекрытия в координатах клиентской области.
fn hud_check_points(hp: &BarRect, mp: &BarRect, client_w: i32, client_h: i32) -> Vec<(i32, i32)> {
    let max_x = client_w.saturating_sub(1).max(0);
    let max_y = client_h.saturating_sub(1).max(0);
    let clamp_point = |x: i32, y: i32| (x.clamp(0, max_x), y.clamp(0, max_y));

    let mut points = Vec::with_capacity(6);
    for rect in [hp, mp] {
        let (x, y) = rect.center();
        points.push(clamp_point(x, y));
    }
    for rect in [hp, mp] {
        let y = (rect.y0 + rect.y1) / 2;
        points.push(clamp_point(rect.x0.saturating_add(2), y));
        points.push(clamp_point(rect.x1.saturating_sub(2), y));
    }
    points
}

/// Контрольные точки прямоугольника дисконнекта в координатах клиента:
/// центр и четыре угла с внутренним отступом 2 px. Проверка только центра
/// недостаточна: кусок постороннего окна у края кропа может попасть в кадр
/// и создать ложный диалог переподключения.
fn disconnect_rect_visibility_points(x: i32, y: i32, width: i32, height: i32) -> Vec<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return Vec::new();
    }
    let right = x.saturating_add(width.saturating_sub(1));
    let bottom = y.saturating_add(height.saturating_sub(1));
    let inset_x = 2.min(width.saturating_sub(1) / 2);
    let inset_y = 2.min(height.saturating_sub(1) / 2);
    let left_inner = x.saturating_add(inset_x);
    let right_inner = right.saturating_sub(inset_x);
    let top_inner = y.saturating_add(inset_y);
    let bottom_inner = bottom.saturating_sub(inset_y);
    vec![
        (x.saturating_add(width / 2), y.saturating_add(height / 2)),
        (left_inner, top_inner),
        (right_inner, top_inner),
        (left_inner, bottom_inner),
        (right_inner, bottom_inner),
    ]
}

/// Не отдаём детектору дисконнекта кроп, частично перекрытый чужим окном.
/// Пять точек должны принадлежать тому же корневому HWND Lineage II.
fn disconnect_rect_is_on_top(w: &L2Window, rect: (i32, i32, i32, i32)) -> bool {
    let points = disconnect_rect_visibility_points(rect.0, rect.1, rect.2, rect.3);
    !points.is_empty()
        && points.into_iter().all(|(x, y)| {
            win::is_l2_on_top_at(
                w.hwnd,
                w.origin_x.saturating_add(x),
                w.origin_y.saturating_add(y),
            )
        })
}

/// Центральный кроп клиентской области для детектора дисконнекта: 60% ширины
/// и 55% высоты по центру (x: 20%..80%, y: 20%..75%). Окно «Переподключение»
/// появляется в центре клиента, поэтому детектор НЕ зависит от ручной области
/// HUD (она может быть в углу). Захват отдельный от `scan_window`/области HUD.
/// Ошибка — если окно слишком маленькое (кроп меньше минимума 200×120 px).
fn resolve_disconnect_rect(client_w: i32, client_h: i32) -> Result<(i32, i32, i32, i32), String> {
    let x0 = client_w * 20 / 100;
    let x1 = client_w * 80 / 100;
    let y0 = client_h * 20 / 100;
    let y1 = client_h * 75 / 100;
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw < 200 || ch < 120 {
        return Err(format!(
            "окно {}×{} px слишком маленькое для детектора дисконнекта: центральный кроп {}×{} px меньше минимума 200×120 px",
            client_w, client_h, cw, ch
        ));
    }
    Ok((x0, y0, cw, ch))
}

/// Разрешает область чата для OCR в пиксели клиентской области окна L2:
/// Доли `region` → пиксели текущего размера клиента, срезка по границам окна.
/// `None`, если заголовок не совпадает или область меньше 8×8 px.
fn resolve_chat_rect(w: &L2Window, region: &ScanRegion) -> Option<(i32, i32, i32, i32)> {
    if !region_title_matches(&region.window_title, &w.title) {
        return None;
    }
    let (x, y, pw, ph) = region.to_px(w.client_w, w.client_h);
    let x = x.clamp(0, w.client_w.saturating_sub(1));
    let y = y.clamp(0, w.client_h.saturating_sub(1));
    let cw = pw.clamp(1, (w.client_w - x).max(1));
    let ch = ph.clamp(1, (w.client_h - y).max(1));
    if cw < 8 || ch < 8 {
        return None;
    }
    Some((x, y, cw, ch))
}

/// Выбирает клиент, к которому привязана сохранённая область чата.
/// Пустой заголовок означает любой клиент; иначе нужно точное совпадение
/// без учёта регистра. Это важно при нескольких одновременно запущенных L2.
fn select_chat_window<'a>(windows: &'a [L2Window], region: &ScanRegion) -> Option<&'a L2Window> {
    windows
        .iter()
        .find(|window| region_title_matches(&region.window_title, &window.title))
}

/// Снимает область HUD окна L2 и ищет в ней полоски. Только чтение экрана.
///
/// Приоритет: `region` (доли клиентской области, привязанные к заголовку окна)
/// → `legacy` (пиксели из старого config.json) → авто (левый верхний угол
/// 60%×50%). Область применяется, только если заголовок окна совпадает с
/// заголовком области (пустой заголовок = любое окно). Пороги `detect_hud`
/// привязаны к `client_w`, поэтому вырезанная подобласть анализируется так же,
/// как полный снимок.
pub fn scan_window(
    w: &L2Window,
    region: Option<&ScanRegion>,
    legacy: Option<HudRegion>,
) -> WindowScan {
    // Начало захвата (смещение от левого верхнего угла клиента) и размеры
    // кадра — то же разрешение области, что и у теста смерти.
    let (ox, oy, cw, ch) = resolve_scan_rect(w, region, legacy);
    let Some(img) = win::capture_screen_region(w.origin_x + ox, w.origin_y + oy, cw, ch) else {
        return WindowScan {
            capture_ok: false,
            capture_w: 0,
            capture_h: 0,
            detected: None,
            on_top: false,
        };
    };
    let detected = detect_hud(&img.bgra, img.width, img.height, w.client_w as usize);
    let on_top = match &detected {
        Some(d) => {
            let hp = BarRect {
                x0: d.hp_rect.x0.saturating_add(ox),
                y0: d.hp_rect.y0.saturating_add(oy),
                x1: d.hp_rect.x1.saturating_add(ox),
                y1: d.hp_rect.y1.saturating_add(oy),
            };
            let mp = BarRect {
                x0: d.mp_rect.x0.saturating_add(ox),
                y0: d.mp_rect.y0.saturating_add(oy),
                x1: d.mp_rect.x1.saturating_add(ox),
                y1: d.mp_rect.y1.saturating_add(oy),
            };
            hud_check_points(&hp, &mp, w.client_w, w.client_h)
                .into_iter()
                .all(|(x, y)| win::is_l2_on_top_at(w.hwnd, w.origin_x + x, w.origin_y + y))
        }
        None => false,
    };
    WindowScan {
        capture_ok: true,
        capture_w: img.width,
        capture_h: img.height,
        detected,
        on_top,
    }
}

/// Симулирует смерть на копии реального кадра области сканирования (в памяти):
/// закрашивает заливку HP так, как это выглядит при 0%, и прогоняет
/// изменённый кадр через настоящий детектор. Реальный экран, окно игры и
/// состояние монитора не затрагиваются — копия живёт только в рамках теста.
fn make_simulated_death_frame(
    real_crop: &RawFrame,
    client_w: usize,
) -> Result<(RawFrame, HudDetection), String> {
    let mut data = real_crop.bgra.clone();
    let det = simulate_death_hp_zero(&mut data, real_crop.width, real_crop.height, client_w)?;
    Ok((
        RawFrame {
            width: real_crop.width,
            height: real_crop.height,
            bgra: data,
        },
        det,
    ))
}

/// Симулирует окно «Переподключение» на копии реального кадра области
/// сканирования (в памяти): рисует имитацию тёмного диалога с зелёной и
/// тёмно-красной кнопками. Реальный экран, окно игры и состояние монитора не
/// затрагиваются — копия живёт только в рамках теста. Распознавание имитации
/// настоящим детектором (`detect_disconnect`) выполняет вызывающий код.
fn make_simulated_disconnect_frame(real_crop: &RawFrame) -> Result<RawFrame, String> {
    let mut data = real_crop.bgra.clone();
    simulate_disconnect_dialog(&mut data, real_crop.width, real_crop.height)?;
    Ok(RawFrame {
        width: real_crop.width,
        height: real_crop.height,
        bgra: data,
    })
}

/// Состояние тревоги для одного клиента L2 (по HWND).
///
/// SAFETY: доступ только из потока мониторинга. `MonitorEngine.states`
/// (`HashMap<usize, ClientState>`) создаётся внутри потока "l2-monitor" и
/// мутабельный доступ имеют только его методы одного цикла: `scan_once`,
/// `poll_ocr_responses`, `handle_acks` и опрос тестовых событий. OCR-воркер
/// (`resurrection_ocr_worker`) `ClientState` не видит — он работает только
/// через каналы `OcrRequest`/`OcrResponse`, а ответы сливаются этим же
/// потоком мониторинга. Полей `Cell`/`RefCell` нет, `unsafe`-код к этим
/// полям не обращается.
struct ClientState {
    low_streak: u32,
    high_streak: u32,
    missing_streak: u32,
    /// Тревога взведена: при HP < 15% можно отправлять уведомление.
    armed: bool,
    /// Уведомление отправлено в очередь Telegram и ждёт ответа.
    awaiting_ack: bool,
    /// ID текущего LiveAlert/TestDeath; ACK от предыдущего PID игнорируется.
    alert_request_id: Option<u64>,
    /// Последняя отправка не удалась — нужен повтор, когда HP всё ещё низкий.
    retry_pending: bool,
    attempts: u32,
    next_retry: Option<Instant>,
    last_ack_ok: Option<bool>,
    last_error: Option<String>,
    last_alert_hms: Option<String>,
    // --- Дисконнект (окно «Переподключение») — отдельное состояние, не
    // --- смешивается с тревогой смерти.
    /// Сколько сканов подряд окно переподключения не видно (для сброса взвода).
    disconnect_missing: u32,
    /// Сколько сканов подряд окно переподключения видно.
    disconnect_seen_streak: u32,
    /// Уведомление о дисконнекте взведено: при появлении окна можно отправлять.
    disconnect_armed: bool,
    /// Уведомление о дисконнекте отправлено в очередь и ждёт ответа.
    disconnect_awaiting: bool,
    /// ID текущего Disconnect/TestDisconnect; старые ACK не меняют новое состояние.
    disconnect_request_id: Option<u64>,
    /// Повторная отправка дисконнекта не удалась — нужен повтор, пока окно висит.
    disconnect_retry_pending: bool,
    /// Дисконнект уже включён в ожидающее уведомление о смерти/низком HP.
    /// Сохраняем пометку до успешного ACK, чтобы retry не потерял её.
    disconnect_merge_pending: bool,
    disconnect_attempts: u32,
    disconnect_next_retry: Option<Instant>,
    disconnect_last_error: Option<String>,
    last_alert_at: Option<Instant>,
    /// Последняя доставленная тревога была LiveAlert. Следующий отдельный
    /// Disconnect относится к тому же игровому инциденту и не блокируется
    /// общим cooldown между тревогами.
    last_alert_was_live: bool,
    /// Последний известный PID окна: смена PID = персонаж/окно сменились.
    last_pid: u32,
    /// Защёлка тревоги смерти: пока true, повторные уведомления о смерти не
    /// отправляются, даже если HP снова 0% (HUD мигает при смерти/дисконнекте,
    /// состояние перевзводится — без защёлки канал заспамливается).
    death_latched: bool,
    /// Сколько сканов подряд HP держится выше HP_SAFE_PERCENT (снятие защёлки).
    latch_recovery_streak: u32,
    /// Когда в последний раз проверялось окно «Воскрешение» для подтверждения
    /// смерти (троттлинг дорогого OCR). `None` — проверки ещё не было.
    resurrection_check_at: Option<Instant>,
    /// Смерть «зависла» в ожидании подтверждения окном «Воскрешение»: HP 0%,
    /// но окна нет (баг/телепорт/ресинк — персонаж жив). Тревога не стреляет,
    /// и дисконнект не объединяется с «зависшей» тревогой смерти.
    death_hold: bool,
    resurrection_fail_streak: u32,
    resurrection_fail_open: bool,
    resurrection_in_flight: bool,
    /// Когда поставлен запрос проверки окна «Воскрешение» (для таймаута
    /// зависшего воркера). `None` — идущего запроса нет.
    resurrection_started_at: Option<Instant>,
    /// Идентификатор именно текущего запроса — ответы других поколений игнорируются.
    resurrection_request_id: Option<u64>,
    resurrection_disc_seen: bool,
    last_hp_percent: Option<f32>,
    killer_ocr_started: bool,
    killer_ocr_pending: Option<KillerOcrPending>,
    /// Когда поставлен OCR-запрос убийцы (для таймаута зависшего WinRT).
    /// `None` — идущего запроса нет.
    killer_ocr_started_at: Option<Instant>,
    /// Повторная попытка постановки Killer OCR после переполнения очереди/таймаута.
    killer_ocr_retry_at: Option<Instant>,
    killer_ocr_attempts: u8,
    /// Уже распознанное имя убийцы, ожидающее отправки/подтверждения Telegram.
    /// Храним текст, чтобы сетевой retry не зависел от повторного OCR чата.
    killer_followup_pending: Option<KillerFollowUpPending>,
}

#[derive(Clone, Copy)]
struct KillerOcrPending {
    request_id: u64,
    pid: u32,
}

struct KillerFollowUpPending {
    text: String,
    created: Instant,
    request_id: Option<u64>,
    /// Число попыток, реально принятых очередью Telegram.
    attempts: u8,
    next_retry: Option<Instant>,
}

fn killer_followup_expired(pending: &KillerFollowUpPending, now: Instant) -> bool {
    now.saturating_duration_since(pending.created) >= KILLER_FOLLOWUP_TTL
}

impl ClientState {
    fn new() -> Self {
        Self {
            low_streak: 0,
            high_streak: 0,
            missing_streak: 0,
            armed: true,
            awaiting_ack: false,
            alert_request_id: None,
            retry_pending: false,
            attempts: 0,
            next_retry: None,
            last_ack_ok: None,
            last_error: None,
            last_alert_hms: None,
            disconnect_missing: 0,
            disconnect_seen_streak: 0,
            disconnect_armed: true,
            disconnect_awaiting: false,
            disconnect_request_id: None,
            disconnect_retry_pending: false,
            disconnect_merge_pending: false,
            disconnect_attempts: 0,
            disconnect_next_retry: None,
            disconnect_last_error: None,
            last_alert_at: None,
            last_alert_was_live: false,
            last_pid: 0,
            death_latched: false,
            latch_recovery_streak: 0,
            resurrection_check_at: None,
            death_hold: false,
            resurrection_fail_streak: 0,
            resurrection_fail_open: false,
            resurrection_in_flight: false,
            resurrection_started_at: None,
            resurrection_request_id: None,
            resurrection_disc_seen: false,
            last_hp_percent: None,
            killer_ocr_started: false,
            killer_ocr_pending: None,
            killer_ocr_started_at: None,
            killer_ocr_retry_at: None,
            killer_ocr_attempts: 0,
            killer_followup_pending: None,
        }
    }

    /// Считает серии HP и снимает защёлку тревоги смерти, когда HP стабильно
    /// выше безопасного порога LATCH_RECOVERY_SCANS сканов подряд. Пропавший
    /// HUD и окно переподключения защёлку НЕ снимают: метод вызывается только
    /// при видимом HUD.
    fn track_hp(&mut self, hp: f32) {
        self.last_hp_percent = Some(hp);
        if hp < HP_ALERT_PERCENT {
            self.low_streak = self.low_streak.saturating_add(1);
            self.high_streak = 0;
            self.latch_recovery_streak = 0;
        } else {
            self.high_streak = self.high_streak.saturating_add(1);
            self.low_streak = 0;
            // Персонаж снова жив (HP восстановился после бага/ресинка):
            // сняаем удержание ложной смерти и таймер перепроверки окна.
            self.death_hold = false;
            self.resurrection_fail_streak = 0;
            self.resurrection_fail_open = false;
            self.resurrection_check_at = None;
            self.reset_resurrection_in_flight();
            self.killer_ocr_started = false;
            self.killer_ocr_pending = None;
            self.killer_ocr_started_at = None;
            self.killer_ocr_retry_at = None;
            self.killer_ocr_attempts = 0;
            if hp > HP_SAFE_PERCENT {
                self.latch_recovery_streak = self.latch_recovery_streak.saturating_add(1);
                if self.latch_recovery_streak >= LATCH_RECOVERY_SCANS && self.death_latched {
                    self.death_latched = false;
                    self.latch_recovery_streak = 0;
                }
            } else {
                self.latch_recovery_streak = 0;
            }
        }
    }

    /// Фиксирует PID окна. При смене процесса HWND может быть переиспользован:
    /// состояние нового клиента должно быть независимым от старых тревог,
    /// cooldown и неподтверждённых запросов. Первый вызов только запоминает PID.
    fn note_pid(&mut self, pid: u32) {
        if self.last_pid != 0 && self.last_pid != pid {
            self.low_streak = 0;
            self.high_streak = 0;
            self.missing_streak = 0;

            self.armed = true;
            self.awaiting_ack = false;
            self.alert_request_id = None;
            self.retry_pending = false;
            self.attempts = 0;
            self.next_retry = None;
            self.last_ack_ok = None;
            self.last_error = None;
            self.last_alert_hms = None;
            self.last_alert_at = None;

            self.disconnect_missing = 0;
            self.disconnect_seen_streak = 0;
            self.disconnect_armed = true;
            self.disconnect_awaiting = false;
            self.disconnect_request_id = None;
            self.disconnect_retry_pending = false;
            self.disconnect_merge_pending = false;
            self.disconnect_attempts = 0;
            self.disconnect_next_retry = None;
            self.disconnect_last_error = None;
            self.last_alert_was_live = false;

            self.death_latched = false;
            self.latch_recovery_streak = 0;
            self.death_hold = false;
            self.resurrection_fail_streak = 0;
            self.resurrection_fail_open = false;
            self.resurrection_check_at = None;
            self.reset_resurrection_in_flight();
            self.resurrection_disc_seen = false;

            self.killer_ocr_started = false;
            self.killer_ocr_pending = None;
            self.killer_ocr_started_at = None;
            self.killer_ocr_retry_at = None;
            self.killer_ocr_attempts = 0;
            // Не переносим follow-up старого процесса на новый PID/HWND.
            self.killer_followup_pending = None;
            self.last_hp_percent = None;
        }
        self.last_pid = pid;
    }

    fn rearm(&mut self) {
        self.armed = true;
        self.retry_pending = false;
        self.attempts = 0;
        self.next_retry = None;
        self.last_error = None;
        self.last_ack_ok = None;
        self.last_alert_hms = None;
        self.disconnect_merge_pending = false;
        self.death_hold = false;
        self.resurrection_fail_streak = 0;
        self.resurrection_fail_open = false;
        self.resurrection_check_at = None;
        self.reset_resurrection_in_flight();
        self.killer_ocr_started = false;
        self.killer_ocr_pending = None;
        self.killer_ocr_started_at = None;
        self.killer_ocr_retry_at = None;
        self.killer_ocr_attempts = 0;
    }

    /// Пора ли проверять окно «Воскрешение» в этом скане: удержания нет —
    /// проверка идёт сразу; при удержании OCR дорого (~0.4 c), поэтому
    /// ждём `resurrection_check_at` (троттлинг раз в RESURRECTION_RECHECK).
    fn resurrection_check_due(&self, now: Instant) -> bool {
        !self.death_hold || self.resurrection_check_at.is_none_or(|t| now >= t)
    }

    fn reset_resurrection_in_flight(&mut self) {
        self.resurrection_in_flight = false;
        self.resurrection_started_at = None;
        self.resurrection_request_id = None;
    }

    /// Сбрасывает зависший OCR-запрос убийцы: если WinRT не ответил за
    /// `KILLER_OCR_TIMEOUT` с момента постановки запроса, follow-up уже не
    /// доживёт — состояние очищается, чтобы `killer_ocr_started` не
    /// блокировал следующий запуск OCR. Возвращает true, если состояние
    /// было очищено.
    fn expire_killer_ocr_timeout(&mut self, now: Instant) -> bool {
        if self.killer_ocr_pending.is_none() {
            return false;
        }
        let Some(started_at) = self.killer_ocr_started_at else {
            return false;
        };
        if now.saturating_duration_since(started_at) <= KILLER_OCR_TIMEOUT {
            return false;
        }
        self.killer_ocr_pending = None;
        self.killer_ocr_started = false;
        self.killer_ocr_started_at = None;
        self.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        true
    }

    /// Отменяет только незавершённый запрос OCR убийцы, если окно клиента
    /// временно исчезло. Завершённый запрос (pending=None, started=true)
    /// не перезапускаем: это могло бы породить повторный follow-up.
    fn cancel_killer_ocr_if_pending(&mut self, now: Instant) -> bool {
        if self.killer_ocr_pending.take().is_none() {
            return false;
        }
        self.killer_ocr_started = false;
        self.killer_ocr_started_at = None;
        self.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        true
    }

    /// Поздний ответ OCR может прийти уже после исчезновения HWND. Обработчик
    /// к этому моменту снимает pending, поэтому обычный missing-window cleanup
    /// больше не видит запрос. Освобождаем только этот отменённый результат.
    fn release_killer_ocr_after_missing_window(
        &mut self,
        pending_pid: u32,
        current_pid: Option<u32>,
        now: Instant,
    ) -> bool {
        if current_pid.is_some() || self.last_pid != pending_pid {
            return false;
        }
        self.killer_ocr_started = false;
        self.killer_ocr_started_at = None;
        self.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        true
    }

    /// Принимает подтверждение доставки сообщения с именем убийцы.
    /// Устаревший ACK не меняет текущее состояние; ошибка планирует retry
    /// того же текста, а не новый OCR.
    fn apply_killer_followup_ack(
        &mut self,
        request_id: u64,
        ok: bool,
        retryable: bool,
        retry_after: Option<u64>,
        now: Instant,
    ) -> bool {
        let Some(pending) = self.killer_followup_pending.as_mut() else {
            return false;
        };
        if pending.request_id != Some(request_id) {
            return false;
        }
        let attempts = pending.attempts;
        let expired = killer_followup_expired(pending, now);
        pending.request_id = None;
        if ok || expired || !retryable || attempts >= KILLER_FOLLOWUP_MAX_ATTEMPTS {
            self.killer_followup_pending = None;
        } else {
            pending.next_retry = Some(now + retry_delay(retry_after, u32::from(attempts)));
        }
        true
    }

    /// Проверка окна «Воскрешение» зависла: запрос поставлен, но ответа нет
    /// дольше `RESURRECTION_TIMEOUT` — OCR-воркер висит на блокирующем
    /// ожидании WinRT и никогда не ответит.
    fn resurrection_check_stuck(&self, now: Instant) -> bool {
        self.resurrection_in_flight
            && self
                .resurrection_started_at
                .is_some_and(|t| now.saturating_duration_since(t) > RESURRECTION_TIMEOUT)
    }

    /// Сбрасывает взвод уведомления о дисконнекте (окно исчезло — следующее
    /// появление снова вызовёт уведомление).
    fn consume_disconnect_into_death(&mut self) {
        // Уведомление о дисконнекте заменяется общей тревогой. Отключаем
        // самостоятельную отправку, иначе следующий скан отправит дубль.
        self.disconnect_armed = false;
        self.disconnect_retry_pending = false;
        self.disconnect_request_id = None;
        self.disconnect_attempts = 0;
        self.disconnect_next_retry = None;
        self.disconnect_last_error = None;
        self.disconnect_merge_pending = true;
    }

    fn mark_live_alert_delivered(&mut self, now: Instant) {
        self.last_alert_at = Some(now);
        self.last_alert_was_live = true;
        self.disconnect_merge_pending = false;
    }

    fn mark_disconnect_delivered(&mut self, now: Instant) {
        self.last_alert_at = Some(now);
        self.last_alert_was_live = false;
    }

    fn rearm_disconnect(&mut self) {
        self.disconnect_seen_streak = 0;
        self.disconnect_armed = true;
        self.disconnect_retry_pending = false;
        self.disconnect_attempts = 0;
        self.disconnect_next_retry = None;
        self.disconnect_last_error = None;
    }

    fn track_disconnect_seen(&mut self, seen: bool) -> bool {
        if seen {
            self.disconnect_seen_streak = self.disconnect_seen_streak.saturating_add(1);
        } else {
            self.disconnect_seen_streak = 0;
        }
        self.disconnect_seen_streak >= CONFIRM_SCANS
    }
}

/// Боевой пайплайн «выстрела» — используется и реальной тревогой (scan_once),
/// и тестовой «смертью» (run_test_death): ставит запрос в очередь Telegram,
/// снимает взвод и ждёт ответа; при недоступности очереди — повтор с бэкоффом.
#[allow(clippy::too_many_arguments)] // Аргументы отражают отдельные поля запроса и переходы состояния доставки.
fn fire_alert(
    tg_tx: &mpsc::SyncSender<TelegramRequest>,
    st: &mut ClientState,
    kind: TgKind,
    client_key: usize,
    token: String,
    chat_id: String,
    text: String,
    photo: Option<Arc<RawFrame>>,
    now: Instant,
    expires_at: Option<Instant>,
) -> bool {
    let request_id = telegram::next_request_id();
    let req = TelegramRequest {
        id: request_id,
        kind,
        token,
        chat_id,
        text,
        notify_monitor: true,
        client_key: Some(client_key),
        photo,
        expires_at,
    };
    let queue_error = telegram::try_enqueue(tg_tx, req).err();
    let sent = queue_error.is_none();
    st.armed = false;
    st.attempts = st.attempts.saturating_add(1);
    st.last_ack_ok = None;
    if sent {
        st.alert_request_id = Some(request_id);
        st.awaiting_ack = true;
        st.retry_pending = false;
        st.next_retry = None;
        st.last_error = None;
        st.last_alert_hms = Some(win::local_time_hms());
        if kind == TgKind::LiveAlert {
            // Защёлка смерти: пока персонаж не восстановится (HP стабильно
            // выше порога), повторные уведомления о смерти не отправляются.
            st.death_latched = true;
        }
    } else {
        st.alert_request_id = None;
        st.awaiting_ack = false;
        st.retry_pending = true;
        st.next_retry = Some(now + Duration::from_secs(5));
        st.last_error = Some(
            queue_error
                .map(|error| error.user_message().to_string())
                .unwrap_or_else(|| "Неизвестная ошибка очереди Telegram".into()),
        );
    }
    sent
}

/// Переносит автономное уведомление о дисконнекте в реально отправляемую
/// тревогу смерти. Вызывается только в момент формирования LiveAlert, когда
/// смерть уже прошла проверку «Воскрешение» (или включён fail-open).
fn prepare_disconnect_for_live_alert(st: &mut ClientState, disc_seen_any: bool) -> bool {
    if disc_seen_any {
        st.consume_disconnect_into_death();
    }
    disc_seen_any || st.disconnect_merge_pending
}

/// Видимый диалог можно включать в LiveAlert только пока его собственное
/// уведомление ещё не доставлено и не ожидает ACK. Иначе повторно показанный
/// диалог добавил бы в более позднюю смерть ложную пометку о новом дисконнекте.
fn disconnect_unreported(st: &ClientState) -> bool {
    !st.disconnect_awaiting && (st.disconnect_armed || st.disconnect_retry_pending)
}

/// Не переносит старую отметку дисконнекта через обычный HP-тик, если окно
/// исчезло или собственное уведомление о дисконнекте уже ожидает ACK.
fn retain_unreported_disconnects(
    seen: &mut HashSet<usize>,
    current_hwnds: &HashSet<usize>,
    states: &HashMap<usize, ClientState>,
) {
    seen.retain(|hwnd| {
        current_hwnds.contains(hwnd) && states.get(hwnd).is_some_and(disconnect_unreported)
    });
}

/// OCR снимок смерти может быть поставлен в очередь до того, как детектор
/// подтвердит появившийся позже диалог переподключения. Накапливаем событие
/// до ответа OCR, чтобы подтверждённая смерть получила правильную объединённую
/// подпись; отдельный взвод дисконнекта при этом не снимается.
fn record_disconnect_while_resurrection_pending(st: &mut ClientState, disconnect_seen: bool) {
    if st.resurrection_in_flight && disconnect_seen {
        st.resurrection_disc_seen = true;
    }
}

#[allow(clippy::too_many_arguments)] // Функция связывает каналы, состояние клиента, OCR-настройки и событие смерти.
fn fire_death_alert(
    tg_tx: &mpsc::SyncSender<TelegramRequest>,
    ocr_request_tx: &mpsc::SyncSender<OcrRequest>,
    st: &mut ClientState,
    w: &L2Window,
    enable_killer_ocr: bool,
    chat_region: Option<&ScanRegion>,
    ocr_language: &str,
    hp: f32,
    disc_seen_any: bool,
    token: String,
    chat_id: String,
    now: Instant,
) -> bool {
    let include_disconnect = prepare_disconnect_for_live_alert(st, disc_seen_any);
    let text = merged_death_text(hp, w.pid, include_disconnect, None);
    let photo =
        win::capture_screen_region(w.origin_x, w.origin_y, w.client_w, w.client_h).map(|img| {
            Arc::new(RawFrame {
                width: img.width,
                height: img.height,
                bgra: img.bgra,
            })
        });
    let sent = fire_alert(
        tg_tx,
        st,
        TgKind::LiveAlert,
        w.hwnd,
        token,
        chat_id,
        text,
        photo,
        now,
        None,
    );
    if sent && hp < 1.0 && enable_killer_ocr {
        try_queue_killer_ocr(ocr_request_tx, st, w, chat_region, ocr_language, now);
    }
    sent
}

/// Ставит дополнительный OCR-запрос убийцы. Отказ очереди/таймаут не
/// помечает распознавание завершённым: монитор повторит постановку с паузой,
/// но не более KILLER_OCR_MAX_ATTEMPTS фактических отправок.
fn killer_ocr_attempt_due(st: &ClientState, now: Instant) -> bool {
    !st.killer_ocr_started
        && st.killer_ocr_pending.is_none()
        && st.killer_ocr_attempts < KILLER_OCR_MAX_ATTEMPTS
        && st
            .killer_ocr_retry_at
            .is_none_or(|retry_at| now >= retry_at)
}

fn schedule_killer_ocr_retry(st: &mut ClientState, now: Instant) {
    st.killer_ocr_attempts = st.killer_ocr_attempts.saturating_add(1);
    st.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
}

/// OCR завершился, но имя убийцы не найдено (например, строка чата ещё
/// не успела обновиться). Разрешаем ограниченное число повторных снимков,
/// не задерживая основное уведомление о смерти и не повторяя follow-up.
fn schedule_killer_ocr_result_retry(st: &mut ClientState, now: Instant) -> bool {
    if st.killer_ocr_attempts >= KILLER_OCR_MAX_ATTEMPTS {
        // Все попытки исчерпаны: сохраняем started=true, чтобы больше
        // не сканировать тот же эпизод смерти.
        st.killer_ocr_started = true;
        st.killer_ocr_retry_at = None;
        return false;
    }
    st.killer_ocr_started = false;
    st.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
    true
}

fn try_queue_killer_ocr(
    ocr_request_tx: &mpsc::SyncSender<OcrRequest>,
    st: &mut ClientState,
    w: &L2Window,
    chat_region: Option<&ScanRegion>,
    ocr_language: &str,
    now: Instant,
) {
    if !killer_ocr_attempt_due(st, now) {
        return;
    }
    let Some(region) = chat_region else {
        // Настройка может быть добавлена пользователем во время текущей сессии:
        // проверяем её периодически, не на каждом 100-мс скане.
        st.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        return;
    };
    let Some((cx, cy, cw, ch)) = resolve_chat_rect(w, region) else {
        schedule_killer_ocr_retry(st, now);
        eprintln!("[OCR] область чата не подходит текущему окну или меньше 8×8 px");
        return;
    };
    let Some(img) = win::capture_screen_region(w.origin_x + cx, w.origin_y + cy, cw, ch) else {
        schedule_killer_ocr_retry(st, now);
        eprintln!("[OCR] захват области чата не удался; повтор будет выполнен позже");
        return;
    };

    let request_id = next_killer_ocr_request_id();
    let request = OcrRequest::Killer {
        hwnd: w.hwnd,
        request_id,
        bgra: img.bgra,
        w: img.width,
        h: img.height,
        lang: ocr_language.to_string(),
    };
    match ocr_request_tx.try_send(request) {
        Ok(()) => {
            st.killer_ocr_started = true;
            st.killer_ocr_attempts = st.killer_ocr_attempts.saturating_add(1);
            st.killer_ocr_pending = Some(KillerOcrPending {
                request_id,
                pid: w.pid,
            });
            st.killer_ocr_started_at = Some(now);
            st.killer_ocr_retry_at = None;
        }
        Err(mpsc::TrySendError::Full(_)) => {
            schedule_killer_ocr_retry(st, now);
            eprintln!("[OCR] входная очередь занята — распознавание убийцы будет повторено позже");
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            st.killer_ocr_attempts = KILLER_OCR_MAX_ATTEMPTS;
            st.killer_ocr_retry_at = None;
            eprintln!("[OCR] OCR-воркер недоступен — повторные попытки остановлены");
        }
    }
}

/// Минимальный интервал между тревогами: true, если новая тревога подавлена
/// (прошло меньше `min_sec` секунд с последней отправки).
fn should_suppress_for_min_interval(interval_suppressed: bool, retry_due: bool) -> bool {
    interval_suppressed && !retry_due
}

/// Отдельный Disconnect после доставленного LiveAlert — часть того же
/// игрового инцидента. Не теряем его из-за общего интервала между тревогами.
fn should_suppress_disconnect_for_min_interval(
    interval_suppressed: bool,
    retry_due: bool,
    last_alert_was_live: bool,
) -> bool {
    interval_suppressed && !retry_due && !last_alert_was_live
}

fn alert_interval_suppressed(last: Option<Instant>, now: Instant, min_sec: u32) -> bool {
    match last {
        None => false,
        Some(t) => now.duration_since(t).as_secs() < u64::from(min_sec),
    }
}

/// Фиксирует подавление тревоги по интервалу: лог + заметка для интерфейса.
fn suppress_alert(
    note: &mut Option<String>,
    last: Option<Instant>,
    now: Instant,
    min_sec: u32,
    what: &str,
) {
    let ago = last.map(|t| now.duration_since(t).as_secs()).unwrap_or(0);
    eprintln!(
        "[ALERT] тревога «{what}» подавлена по интервалу: предыдущее уведомление {ago} сек назад, минимум {min_sec} сек"
    );
    *note = Some(format!(
        "Тревога «{what}» подавлена по интервалу: предыдущее уведомление {ago} сек назад (минимум {min_sec} сек)."
    ));
}

/// Предикат «смерть к отправке»: новая тревога не защёлкнута либо
/// уже назначен повтор неудачной доставки; удержание по окну «Воскрешение»
/// и ожидающий ACK всегда блокируют слияние с дисконнектом.
fn death_state_due(st: &ClientState) -> bool {
    (!st.death_latched || st.retry_pending)
        // Зависшая смерть (окно «Воскрешение» не подтверждено) не считается
        // «смертью к отправке»: дисконнект в этом случае уходит отдельно.
        && !st.death_hold
        && !st.awaiting_ack
        && (st.armed || st.retry_pending)
}

/// Ошибка доставки не снимает защёлку, но разрешает запланированный повтор.
fn death_latch_allows_attempt(death_latched: bool, retry_due: bool) -> bool {
    !death_latched || retry_due
}

fn resurrection_response_matches(st: &ClientState, request_id: u64) -> bool {
    st.resurrection_in_flight && st.resurrection_request_id == Some(request_id)
}

fn ack_matches_request(pending_request_id: Option<u64>, response_request_id: u64) -> bool {
    pending_request_id == Some(response_request_id)
}

fn death_due_now(states: &HashMap<usize, ClientState>, hwnd: usize) -> bool {
    states
        .get(&hwnd)
        .is_some_and(|st| death_state_due(st) && st.low_streak.saturating_add(1) >= CONFIRM_SCANS)
}

fn apply_resurrection_result(
    st: &mut ClientState,
    result: Result<bool, ()>,
    error: Option<&str>,
    hp: f32,
    now: Instant,
) -> bool {
    if let Some(error) = error {
        eprintln!("[RESURRECTION] проверка окна «Воскрешение» не удалась: {error}");
    }
    match resurrection_response_action(result, st.resurrection_fail_streak) {
        ResurrectionAction::Confirmed => {
            st.resurrection_fail_streak = 0;
            st.resurrection_fail_open = false;
            st.death_hold = false;
            true
        }
        ResurrectionAction::NotConfirmed => {
            // Отсутствие окна — корректный отрицательный результат OCR, а не
            // сбой распознавания. Не увеличиваем fail-streak: иначе нормальная
            // серия «окна нет» через пять секунд превратилась бы в ложную смерть.
            st.resurrection_fail_streak = 0;
            st.resurrection_fail_open = false;
            st.death_hold = true;
            st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
            eprintln!(
                "[RESURRECTION] HP {:.1}%, OCR выполнен, окно «Воскрешение» не найдено — тревога удерживается, повтор через 1 с",
                hp
            );
            false
        }
        ResurrectionAction::Hold(fail_streak) => {
            st.resurrection_fail_streak = fail_streak;
            st.resurrection_fail_open = false;
            st.death_hold = true;
            st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
            eprintln!(
                "[RESURRECTION] ошибка OCR ({fail_streak}/{RESURRECTION_FAIL_OPEN}); тревога удерживается, повтор через 1 с"
            );
            false
        }
        ResurrectionAction::FailOpen => {
            st.death_hold = false;
            st.resurrection_fail_streak = 0;
            st.resurrection_fail_open = true;
            eprintln!("[RESURRECTION] OCR не удалось выполнить {RESURRECTION_FAIL_OPEN} раз подряд; отправляю тревогу без подтверждения");
            true
        }
    }
}

enum OcrRequest {
    Resurrection {
        hwnd: usize,
        request_id: u64,
        bgra: Vec<u8>,
        w: usize,
        h: usize,
        lang: String,
    },
    Killer {
        hwnd: usize,
        request_id: u64,
        bgra: Vec<u8>,
        w: usize,
        h: usize,
        lang: String,
    },
    /// «Тест OCR»: захваченный кадр области чата распознаётся в OCR-воркере
    /// (блокирующие WinRT-ожидания не выполняются на потоке монитора).
    Test {
        bgra: Vec<u8>,
        w: usize,
        h: usize,
        lang: String,
    },
}

enum OcrResponse {
    Resurrection {
        hwnd: usize,
        request_id: u64,
        confirmed: bool,
        error: Option<String>,
    },
    Killer {
        hwnd: usize,
        request_id: u64,
        name: Option<String>,
        reason: Option<String>,
    },
    Test {
        result: Result<crate::ocr::OcrOutcome, String>,
        millis: u128,
    },
}

/// Идентификация запроса (вид + ключи): нужна, чтобы собрать ответ с ошибкой,
/// когда поток запроса завис или не запустился — сам запрос к тому моменту
/// уже перемещён в поток.
enum OcrReqMeta {
    Resurrection { hwnd: usize, request_id: u64 },
    Killer { hwnd: usize, request_id: u64 },
    Test,
}

fn ocr_request_meta(req: &OcrRequest) -> OcrReqMeta {
    match req {
        OcrRequest::Resurrection {
            hwnd, request_id, ..
        } => OcrReqMeta::Resurrection {
            hwnd: *hwnd,
            request_id: *request_id,
        },
        OcrRequest::Killer {
            hwnd, request_id, ..
        } => OcrReqMeta::Killer {
            hwnd: *hwnd,
            request_id: *request_id,
        },
        OcrRequest::Test { .. } => OcrReqMeta::Test,
    }
}

/// Ответ с ошибкой в форме обычной ошибки OCR: монитор обрабатывает его так
/// же, как любую другую ошибку OCR (fail_streak, причина follow-up,
/// диагностика «Тест OCR»).
fn ocr_error_response(meta: &OcrReqMeta, text: &str, millis: u128) -> OcrResponse {
    match meta {
        OcrReqMeta::Resurrection { hwnd, request_id } => OcrResponse::Resurrection {
            hwnd: *hwnd,
            request_id: *request_id,
            confirmed: false,
            error: Some(text.to_string()),
        },
        OcrReqMeta::Killer { hwnd, request_id } => OcrResponse::Killer {
            hwnd: *hwnd,
            request_id: *request_id,
            name: None,
            reason: Some(text.to_string()),
        },
        OcrReqMeta::Test => OcrResponse::Test {
            result: Err(text.to_string()),
            millis,
        },
    }
}

/// Обрабатывает один OCR-запрос. Выполняется в выделенном потоке запроса:
/// `recognize_text` / `detect_killer` выполняют WinRT OCR в дочернем процессе
/// PowerShell с жёстким дедлайном (`run_process_with_stdin`), поэтому поток
/// гарантированно возвращается — зависание WinRT-операции не блокирует монитор.
fn process_ocr_request(request: OcrRequest) -> OcrResponse {
    match request {
        OcrRequest::Resurrection {
            hwnd,
            request_id,
            bgra,
            w,
            h,
            lang,
        } => match crate::ocr::recognize_text(&bgra, w, h, &lang) {
            Ok(out) => OcrResponse::Resurrection {
                hwnd,
                request_id,
                confirmed: crate::ocr::resurrection_text_found(&out.text),
                error: None,
            },
            Err(error) => OcrResponse::Resurrection {
                hwnd,
                request_id,
                confirmed: false,
                error: Some(error),
            },
        },
        OcrRequest::Killer {
            hwnd,
            request_id,
            bgra,
            w,
            h,
            lang,
        } => {
            let (name, reason) = crate::ocr::detect_killer(true, &bgra, w, h, &lang);
            OcrResponse::Killer {
                hwnd,
                request_id,
                name,
                reason,
            }
        }
        OcrRequest::Test { bgra, w, h, lang } => {
            let started = Instant::now();
            let result = crate::ocr::recognize_text(&bgra, w, h, &lang);
            let millis = started.elapsed().as_millis();
            OcrResponse::Test { result, millis }
        }
    }
}

/// Приоритет запросов: подтверждение смерти должно запускаться раньше
/// дополнительного распознавания убийцы и пользовательского теста.
fn ocr_request_priority(request: &OcrRequest) -> u8 {
    match request {
        OcrRequest::Resurrection { .. } => 0,
        OcrRequest::Killer { .. } => 1,
        OcrRequest::Test { .. } => 2,
    }
}

/// Форматирует длительность таймаута без потери значений меньше секунды.
fn format_ocr_timeout(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("{} с", timeout.as_secs())
    } else {
        format!("{} мс", timeout.as_millis())
    }
}

/// Одновременно обрабатываем несколько OCR-запросов с жёстким лимитом
/// количества живых потоков. В отличие от прежнего цикла, воркер не ждёт
/// результат одного запроса перед приёмом следующего: Resurrection не
/// простаивает за Killer/Test, а завершения и таймауты отслеживаются независимо.
fn ocr_worker_loop(
    request_rx: mpsc::Receiver<OcrRequest>,
    response_tx: mpsc::Sender<OcrResponse>,
    timeout: Duration,
    process: impl Fn(OcrRequest) -> OcrResponse + Clone + Send + 'static,
) {
    struct PendingJob {
        meta: OcrReqMeta,
        result_rx: mpsc::Receiver<OcrResponse>,
        join: std::thread::JoinHandle<()>,
        deadline: Instant,
        response_sent: bool,
        is_resurrection: bool,
    }

    let mut jobs: Vec<PendingJob> = Vec::new();
    let mut pending_requests: Vec<OcrRequest> = Vec::new();
    let mut request_closed = false;
    let mut response_closed = false;

    loop {
        // Забираем завершившиеся запросы. После таймаута поздний ответ
        // отбрасывается, но поток удерживается в пуле до фактического выхода.
        let mut index = 0;
        while index < jobs.len() {
            let ready = match jobs[index].result_rx.try_recv() {
                Ok(response) => Some(Ok(response)),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = ready {
                let job = jobs.swap_remove(index);
                let _ = job.join.join();
                if !job.response_sent && !response_closed {
                    let response = match result {
                        Ok(response) => response,
                        Err(()) => ocr_error_response(
                            &job.meta,
                            "OCR-поток завершился без ответа (возможна паника)",
                            0,
                        ),
                    };
                    if response_tx.send(response).is_err() {
                        response_closed = true;
                    }
                }
            } else {
                if !jobs[index].response_sent && Instant::now() >= jobs[index].deadline {
                    let job = &mut jobs[index];
                    let error = ocr_error_response(
                        &job.meta,
                        &format!(
                            "OCR: запрос завис и превысил общий лимит {}",
                            format_ocr_timeout(timeout)
                        ),
                        timeout.as_millis(),
                    );
                    job.response_sent = true;
                    if !response_closed && response_tx.send(error).is_err() {
                        response_closed = true;
                    }
                }
                index += 1;
            }
        }

        // Забираем всю текущую пачку, чтобы приоритет применялся до запуска.
        if !request_closed && !response_closed {
            loop {
                match request_rx.try_recv() {
                    Ok(request) => pending_requests.push(request),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        request_closed = true;
                        break;
                    }
                }
            }
        }

        pending_requests.sort_by_key(ocr_request_priority);

        // Ограничиваем ожидающую очередь. После сортировки в конец попадают
        // наименее приоритетные задачи, поэтому сначала отбрасываются Test.
        while pending_requests.len() > OCR_PENDING_LIMIT && !response_closed {
            let Some(request) = pending_requests.pop() else {
                break;
            };
            let meta = ocr_request_meta(&request);
            let response =
                ocr_error_response(&meta, "очередь OCR переполнена — запрос отклонён", 0);
            if response_tx.send(response).is_err() {
                response_closed = true;
            }
        }

        // Приоритетная задача может занять четвёртый слот; Killer/Test вместе
        // могут занимать не более трёх. Дедлайн запускается только при старте.
        while !response_closed && !pending_requests.is_empty() && jobs.len() < OCR_POOL_LIMIT {
            let request = pending_requests.remove(0);
            let meta = ocr_request_meta(&request);
            let is_resurrection = matches!(&request, OcrRequest::Resurrection { .. });
            let noncritical_live = jobs.iter().filter(|job| !job.is_resurrection).count();

            if !is_resurrection && noncritical_live >= OCR_POOL_LIMIT.saturating_sub(1) {
                pending_requests.insert(0, request);
                break;
            }

            let process = process.clone();
            let (done_tx, done_rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("ocr-request".into())
                .spawn(move || {
                    let _ = done_tx.send(process(request));
                });

            match spawned {
                Ok(join) => jobs.push(PendingJob {
                    meta,
                    result_rx: done_rx,
                    join,
                    deadline: Instant::now() + timeout,
                    response_sent: false,
                    is_resurrection,
                }),
                Err(error) => {
                    let response = ocr_error_response(
                        &meta,
                        &format!("не удалось запустить поток OCR-запроса: {error}"),
                        0,
                    );
                    if response_tx.send(response).is_err() {
                        response_closed = true;
                    }
                }
            }
        }

        // Если потребитель ответов ушёл, ожидающие задачи уже некому доставлять.
        // Если закрыт только sender запросов, ранее принятые задачи дорабатываем.
        if response_closed {
            pending_requests.clear();
        }

        if (request_closed || response_closed) && jobs.is_empty() && pending_requests.is_empty() {
            break;
        }

        if !request_closed && !response_closed {
            match request_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(request) => pending_requests.push(request),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => request_closed = true,
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
fn resurrection_ocr_worker(
    request_rx: mpsc::Receiver<OcrRequest>,
    response_tx: mpsc::Sender<OcrResponse>,
) {
    // WinRT OCR выполняется в дочернем PowerShell с жёстким дедлайном.
    // Воркера не блокирует один запрос: результаты и дедлайны отслеживаются
    // независимо. Активный пул и ожидающая очередь ограничены; Resurrection
    // имеет приоритет и резервный слот, а старые ответы после таймаута отбрасываются.
    ocr_worker_loop(
        request_rx,
        response_tx,
        OCR_REQUEST_TIMEOUT,
        process_ocr_request,
    );
}

/// Захватывает центральную область окна для последующего распознавания в OCR-воркере.
fn capture_resurrection_frame(w: &L2Window) -> Result<Option<(Vec<u8>, usize, usize)>, String> {
    let rect = resolve_disconnect_rect(w.client_w, w.client_h)?;
    if !disconnect_rect_is_on_top(w, rect) {
        // Это не ошибка OCR: чужое окно закрывает игру, поэтому результат
        // проверки неизвестен и fail-open не должен срабатывать.
        return Ok(None);
    }
    let img = win::capture_screen_region(w.origin_x + rect.0, w.origin_y + rect.1, rect.2, rect.3)
        .ok_or_else(|| "захват центральной области клиента не удался".to_string())?;
    if is_black_frame(&img) {
        // Exclusive fullscreen / чёрный GDI-кадр также означает, что OCR
        // не сможет надёжно проверить окно воскрешения.
        return Ok(None);
    }
    Ok(Some((img.bgra, img.width, img.height)))
}

/// Нет достоверного кадра для проверки воскрешения: удерживаем тревогу и
/// сбрасываем серию ошибок OCR. Перекрытие/чёрный кадр не расходуют fail-open.
fn hold_resurrection_for_unobservable_capture(st: &mut ClientState, now: Instant) {
    st.resurrection_fail_streak = 0;
    st.resurrection_fail_open = false;
    st.death_hold = true;
    st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
}

/// Подпись тревоги смерти: когда в том же скане видно окно «Переподключение»,
/// смерть и дисконнект объединяются в ОДНО сообщение (а не два подряд).
/// `killer` — имя убийцы из OCR чата (None — строка «Убийца» не добавляется,
/// сообщение остаётся прежним).
fn merged_death_text(hp: f32, pid: u32, disc_seen: bool, killer: Option<&str>) -> String {
    let mut text = telegram::msg_live_alert(hp, pid, killer);
    if disc_seen {
        text.push_str("\nТакже обнаружено окно «Переподключение» — связь с сервером потеряна.");
    }
    text
}

/// Сообщает интерфейсу об отклонении теста (кулдаун, нет окна, нет настроек).
fn reject_test(ui_tx: &mpsc::Sender<UiEvent>, text: &str) {
    let _ = ui_tx.send(UiEvent::TestDeathRejected(text.to_string()));
}

/// Боевой пайплайн «выстрела» дисконнекта — зеркало `fire_alert`, но пишет
/// только disconnect-поля состояния (тревога смерти не затрагивается).
/// `kind` — `Disconnect` (реальная тревога) или `TestDisconnect` (тест).
#[allow(clippy::too_many_arguments)] // Аргументы соответствуют payload и отдельному состоянию тревоги дисконнекта.
fn fire_disconnect(
    tg_tx: &mpsc::SyncSender<TelegramRequest>,
    st: &mut ClientState,
    kind: TgKind,
    client_key: usize,
    token: String,
    chat_id: String,
    text: String,
    photo: Option<Arc<RawFrame>>,
    now: Instant,
    expires_at: Option<Instant>,
) -> bool {
    let request_id = telegram::next_request_id();
    let req = TelegramRequest {
        id: request_id,
        kind,
        token,
        chat_id,
        text,
        notify_monitor: true,
        client_key: Some(client_key),
        photo,
        expires_at,
    };
    let queue_error = telegram::try_enqueue(tg_tx, req).err();
    let sent = queue_error.is_none();
    st.disconnect_attempts = st.disconnect_attempts.saturating_add(1);
    st.disconnect_last_error = None;
    if sent {
        st.disconnect_request_id = Some(request_id);
        st.disconnect_armed = false;
        st.disconnect_awaiting = true;
        st.disconnect_retry_pending = false;
        st.disconnect_next_retry = None;
    } else {
        st.disconnect_request_id = None;
        st.disconnect_awaiting = false;
        // Снимаем взвод до планового повтора, иначе при всё ещё видимом
        // окне переподключения очередь будет опрашиваться на каждом скане.
        st.disconnect_armed = false;
        st.disconnect_retry_pending = true;
        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
        st.disconnect_last_error = Some(
            queue_error
                .map(|error| error.user_message().to_string())
                .unwrap_or_else(|| "Неизвестная ошибка очереди Telegram".into()),
        );
    }
    sent
}

/// Сообщает интерфейсу об отклонении теста дисконнекта.
fn reject_test_discord(ui_tx: &mpsc::Sender<UiEvent>, text: &str) {
    let _ = ui_tx.send(UiEvent::TestDisconnectRejected(text.to_string()));
}

/// Собирает снимки всех найденных окон L2 для компактного списка клиентов в UI.
/// Чистая функция: состояния берутся из `states` по HWND, HP — из результатов
/// последнего скана (`detected`); окно без видимого HUD получает `HudNotFound`.
fn client_statuses(
    windows: &[L2Window],
    detected: &[(L2Window, HudDetection)],
    states: &HashMap<usize, ClientState>,
) -> Vec<ClientStatus> {
    windows
        .iter()
        .map(|w| {
            let hp = detected
                .iter()
                .find(|(dw, _)| dw.hwnd == w.hwnd)
                .map(|(_, d)| d.hp_percent);
            let st = states.get(&w.hwnd);
            let (state, headline) = match hp {
                None => (MonitorState::HudNotFound, "HUD не найден".to_string()),
                Some(hp) if hp < HP_ALERT_PERCENT => match st {
                    Some(s) if s.awaiting_ack => {
                        (MonitorState::SendingAlert, "Отправка в Telegram…".into())
                    }
                    Some(s) if s.death_hold => (
                        MonitorState::LowHpConfirming,
                        "Ожидание окна «Воскрешение»".into(),
                    ),
                    Some(s) if s.retry_pending => (
                        MonitorState::AlertSendFailed,
                        "Ошибка отправки — повтор".into(),
                    ),
                    Some(s) if s.last_ack_ok == Some(false) => (
                        MonitorState::AlertSendFailed,
                        "Telegram отклонил отправку — проверьте настройки".into(),
                    ),
                    Some(s) if !s.armed => {
                        if s.last_ack_ok == Some(true) {
                            (MonitorState::AlertSent, "Уведомление отправлено".into())
                        } else {
                            (MonitorState::AlertArmed, "Тревога активна".into())
                        }
                    }
                    _ => (
                        MonitorState::LowHpConfirming,
                        "Подтверждение низкого HP".into(),
                    ),
                },
                Some(_) => {
                    let recovering = st.is_some_and(|s| !s.armed && s.high_streak < CONFIRM_SCANS);
                    let headline = if recovering {
                        "Восстановление HP"
                    } else if st.is_some_and(|s| !s.armed) {
                        "Ожидание восстановления HP"
                    } else {
                        "Мониторинг активен"
                    };
                    (MonitorState::Monitoring, headline.to_string())
                }
            };
            ClientStatus {
                hwnd: w.hwnd,
                title: w.title.clone(),
                pid: w.pid,
                hp_percent: hp,
                state,
                headline,
            }
        })
        .collect()
}

/// После успешного сохранения новых Telegram-реквизитов повторяет
/// терминально отклонённые LiveAlert/Disconnect. Временные ошибки уже имеют
/// собственный backoff и здесь не затрагиваются.
fn requeue_terminal_telegram_failures(states: &mut HashMap<usize, ClientState>, now: Instant) {
    for st in states.values_mut() {
        if st.last_ack_ok == Some(false) && !st.retry_pending && !st.awaiting_ack {
            st.retry_pending = true;
            st.attempts = 0;
            st.next_retry = Some(now);
            st.last_ack_ok = None;
            st.last_error = None;
        }
        if st.disconnect_last_error.is_some()
            && !st.disconnect_retry_pending
            && !st.disconnect_awaiting
        {
            st.disconnect_retry_pending = true;
            st.disconnect_attempts = 0;
            st.disconnect_next_retry = Some(now);
            st.disconnect_last_error = None;
        }
    }
}

struct MonitorEngine {
    states: HashMap<usize, ClientState>,
    last_telegram_config_revision: u64,
    /// Кулдаун тестовой «смерти»: отдельное состояние, не смешивается с окнами.
    test_state: Option<ClientState>,
    /// Момент, после которого тест можно запускать снова (ставится после
    /// успешной доставки — вместо прежнего мгновенного «перевзвода»).
    test_cooldown_until: Option<Instant>,
    /// Последнее тестовое событие — для автоповтора неудачной доставки.
    last_test_event: Option<TestDeathEvent>,
    /// Отдельное состояние теста дисконнекта (не смешивается со смертью).
    test_disc_state: Option<ClientState>,
    /// Кулдаун теста дисконнекта после успешной доставки.
    test_disc_cooldown_until: Option<Instant>,
    /// Последнее тестовое событие дисконнекта — для автоповтора доставки.
    last_test_disc_event: Option<TestDisconnectEvent>,
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::SyncSender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
    /// Канал тестовых событий из интерфейса (кнопка «Тест смерти»).
    test_rx: mpsc::Receiver<TestDeathEvent>,
    /// Канал тестовых событий дисконнекта из интерфейса (кнопка «Тест дисконнекта»).
    test_disc_rx: mpsc::Receiver<TestDisconnectEvent>,
    /// Канал кнопки «Тест OCR» из интерфейса: сигнал без данных — кулдауна
    /// у этого теста нет, монитор просто снимает область чата и распознаёт её.
    test_ocr_rx: mpsc::Receiver<()>,
    ocr_request_tx: mpsc::SyncSender<OcrRequest>,
    ocr_response_rx: mpsc::Receiver<OcrResponse>,
    /// Чёрный кадр (exclusive fullscreen): предупреждение отправлено при
    /// ПОЯВЛении состояния и снято при возврате к обычному кадру — не спамим.
    black_frame_warned: bool,
    /// Последний запуск более редкого детектора дисконнекта.
    last_disconnect_scan: Option<Instant>,
    /// Последний подтверждающий результат сохраняется между HP-тиками,
    /// чтобы не терять объединение дисконнекта со смертью.
    last_disconnect_seen: HashSet<usize>,
    last_disconnect_confirming: bool,
    /// Заметка «подавлено по интервалу» для статуса интерфейса (строится
    /// заново каждым сканом).
    alert_suppressed_note: Option<String>,
}

/// Запускает диспетчер OCR отдельным управляемым потоком. В отличие от
/// `thread::spawn`, Builder возвращает ошибку, а не паникует при отказе ОС
/// создать поток. Вызывающий код может продолжить мониторинг без OCR.
fn spawn_ocr_worker(
    request_rx: mpsc::Receiver<OcrRequest>,
    response_tx: mpsc::Sender<OcrResponse>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("ocr-dispatcher".into())
        .spawn(move || resurrection_ocr_worker(request_rx, response_tx))
}

/// Запускает фоновый поток мониторинга. Поток живёт до установки `stop` в true.
/// Каналы и сигналы имеют независимые жизненные циклы и передаются отдельно.
#[allow(clippy::too_many_arguments)]
pub fn spawn_monitor(
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::SyncSender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
    stop: Arc<AtomicBool>,
    test_rx: mpsc::Receiver<TestDeathEvent>,
    test_disc_rx: mpsc::Receiver<TestDisconnectEvent>,
    test_ocr_rx: mpsc::Receiver<()>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("l2-monitor".into())
        .spawn(move || {
            let (ocr_request_tx, ocr_request_rx) = mpsc::sync_channel(OCR_CHANNEL_CAPACITY);
            let (ocr_response_tx, ocr_response_rx) = mpsc::channel();
            let _ocr_worker = match spawn_ocr_worker(ocr_request_rx, ocr_response_tx) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    // Не роняем весь monitor-loop: основные HP/disconnect
                    // проверки и Telegram должны продолжить работать. Канал
                    // OCR останется disconnected, и state machine обработает
                    // невозможность подтверждения по штатному fail-open пути.
                    eprintln!(
                        "[OCR] не удалось запустить диспетчер OCR: {error}; мониторинг продолжится без OCR"
                    );
                    None
                }
            };
            let mut engine = MonitorEngine {
                states: HashMap::new(),
                last_telegram_config_revision: 0,
                test_state: None,
                test_cooldown_until: None,
                last_test_event: None,
                test_disc_state: None,
                test_disc_cooldown_until: None,
                last_test_disc_event: None,
                shared,
                tg_tx,
                ack_rx,
                ui_tx,
                ctx,
                test_rx,
                test_disc_rx,
                test_ocr_rx,
                ocr_request_tx,
                ocr_response_rx,
                black_frame_warned: false,
                last_disconnect_scan: None,
                last_disconnect_seen: HashSet::new(),
                last_disconnect_confirming: false,
                alert_suppressed_note: None,
            };
            let mut next_tick = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                engine.handle_acks(now);
                engine.poll_ocr_responses(now);
                engine.poll_test_event(now);
                engine.poll_test_disc_event(now);
                engine.poll_test_ocr();
                if now >= next_tick {
                    engine.scan_once(now);
                    next_tick = Instant::now() + SCAN_INTERVAL;
                }
                // Короткий сон, чтобы быстро забирать ответы Telegram и реагировать на выход.
                std::thread::sleep(Duration::from_millis(40));
            }
        })
}

impl MonitorEngine {
    fn poll_ocr_responses(&mut self, now: Instant) {
        while let Ok(response) = self.ocr_response_rx.try_recv() {
            let (hwnd, request_id, confirmed, error) = match response {
                OcrResponse::Test { result, millis } => {
                    self.finish_test_ocr(result, millis);
                    continue;
                }
                OcrResponse::Resurrection {
                    hwnd,
                    request_id,
                    confirmed,
                    error,
                } => (hwnd, request_id, confirmed, error),
                OcrResponse::Killer {
                    hwnd,
                    request_id,
                    name,
                    reason,
                } => {
                    self.handle_killer_response(hwnd, request_id, name, reason, now);
                    continue;
                }
            };
            let Some(st) = self.states.get_mut(&hwnd) else {
                continue;
            };
            if !resurrection_response_matches(st, request_id) {
                continue;
            }
            st.resurrection_in_flight = false;
            st.resurrection_started_at = None;
            st.resurrection_request_id = None;

            let Some(hp) = st.last_hp_percent else {
                continue;
            };
            if !st.armed
                || st.death_latched
                || st.awaiting_ack
                || st.low_streak < CONFIRM_SCANS
                || hp >= HP_ALERT_PERCENT
            {
                continue;
            }
            let disc_seen = st.resurrection_disc_seen;
            let last_alert_at = st.last_alert_at;
            let windows = win::find_l2_windows();
            let Some(w) = windows.into_iter().find(|w| w.hwnd == hwnd) else {
                continue;
            };
            if st.last_pid != 0 && st.last_pid != w.pid {
                st.note_pid(w.pid);
                continue;
            }

            let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
            if alert_interval_suppressed(last_alert_at, now, cfg.min_alert_interval_sec) {
                suppress_alert(
                    &mut self.alert_suppressed_note,
                    last_alert_at,
                    now,
                    cfg.min_alert_interval_sec,
                    "смерть",
                );
                continue;
            }

            let result = if error.is_some() {
                Err(())
            } else {
                Ok(confirmed)
            };
            let should_send = if alert_requires_resurrection(hp) {
                apply_resurrection_result(st, result, error.as_deref(), hp, now)
            } else {
                st.death_hold = false;
                st.resurrection_fail_streak = 0;
                st.resurrection_fail_open = false;
                true
            };
            if !should_send {
                continue;
            }

            let token = cfg.token.trim().to_string();
            let chat_id = cfg.chat_id.trim().to_string();
            if token.is_empty() || chat_id.is_empty() {
                st.armed = false;
                st.retry_pending = true;
                st.next_retry = Some(now + Duration::from_secs(5));
                st.last_ack_ok = None;
                st.last_error =
                    Some("Не заданы токен бота или Chat ID — уведомление не отправлено".into());
                continue;
            }

            fire_death_alert(
                &self.tg_tx,
                &self.ocr_request_tx,
                st,
                &w,
                cfg.enable_killer_ocr,
                cfg.chat_region.as_ref(),
                &cfg.ocr_language,
                hp,
                disc_seen,
                token,
                chat_id,
                now,
            );
        }
    }

    fn handle_killer_response(
        &mut self,
        hwnd: usize,
        request_id: u64,
        name: Option<String>,
        reason: Option<String>,
        now: Instant,
    ) {
        let Some(st) = self.states.get_mut(&hwnd) else {
            return;
        };
        let Some(pending) = st.killer_ocr_pending else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        st.killer_ocr_pending = None;
        st.killer_ocr_started_at = None;

        let current_pid = win::find_l2_windows()
            .into_iter()
            .find(|window| window.hwnd == hwnd)
            .map(|window| window.pid);
        if current_pid.is_none() {
            st.release_killer_ocr_after_missing_window(pending.pid, current_pid, now);
            return;
        }
        if !killer_response_matches(
            Some(pending.request_id),
            request_id,
            pending.pid,
            current_pid,
        ) || st.last_pid != pending.pid
        {
            return;
        }

        let Some(name) = name else {
            let reason = reason.unwrap_or_else(|| "причина неизвестна".into());
            if schedule_killer_ocr_result_retry(st, now) {
                eprintln!(
                    "[OCR] убийца не определён ({reason}); повтор снимка через {} с (попытка {}/{})",
                    KILLER_OCR_RETRY_INTERVAL.as_secs(),
                    st.killer_ocr_attempts,
                    KILLER_OCR_MAX_ATTEMPTS
                );
            } else {
                eprintln!(
                    "[OCR] убийца не определён ({reason}); исчерпаны {} попытки",
                    KILLER_OCR_MAX_ATTEMPTS
                );
            }
            return;
        };

        st.killer_followup_pending = Some(KillerFollowUpPending {
            text: killer_follow_up_text(&name, pending.pid),
            created: now,
            request_id: None,
            attempts: 0,
            next_retry: Some(now),
        });
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        self.try_send_killer_followup(hwnd, now, &cfg.token, &cfg.chat_id);
    }

    /// Отправляет уже распознанный текст убийцы. В отличие от OCR-повтора,
    /// сетевой retry повторно использует тот же текст и не зависит от того,
    /// осталась ли строка в чате игры.
    fn try_send_killer_followup(&mut self, hwnd: usize, now: Instant, token: &str, chat_id: &str) {
        let expired = self
            .states
            .get(&hwnd)
            .and_then(|st| st.killer_followup_pending.as_ref())
            .is_some_and(|pending| killer_followup_expired(pending, now));
        if expired {
            if let Some(st) = self.states.get_mut(&hwnd) {
                st.killer_followup_pending = None;
            }
            eprintln!(
                "[OCR] killer follow-up expired before delivery (hwnd 0x{:X})",
                hwnd
            );
            return;
        }

        let Some(pending) = self
            .states
            .get(&hwnd)
            .and_then(|st| st.killer_followup_pending.as_ref())
        else {
            return;
        };
        if pending.request_id.is_some()
            || pending.attempts >= KILLER_FOLLOWUP_MAX_ATTEMPTS
            || pending.next_retry.is_some_and(|deadline| now < deadline)
        {
            return;
        }

        if token.trim().is_empty() || chat_id.trim().is_empty() {
            if let Some(st) = self.states.get_mut(&hwnd) {
                if let Some(pending) = st.killer_followup_pending.as_mut() {
                    pending.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            return;
        }

        let request_id = telegram::next_request_id();
        let request = TelegramRequest {
            id: request_id,
            kind: TgKind::KillerFollowUp,
            token: token.trim().to_string(),
            chat_id: chat_id.trim().to_string(),
            text: pending.text.clone(),
            notify_monitor: true,
            client_key: Some(hwnd),
            photo: None,
            expires_at: Some(pending.created + KILLER_FOLLOWUP_TTL),
        };
        let enqueue_result = telegram::try_enqueue(&self.tg_tx, request);

        let mut give_up = false;
        if let Some(st) = self.states.get_mut(&hwnd) {
            if let Some(pending) = st.killer_followup_pending.as_mut() {
                match enqueue_result {
                    Ok(()) => {
                        pending.request_id = Some(request_id);
                        pending.attempts = pending.attempts.saturating_add(1);
                        pending.next_retry = None;
                    }
                    Err(telegram::TelegramQueueError::Full) => {
                        // Очередь ещё не приняла запрос: это не сетевая попытка.
                        // Повторяем до общего TTL, не расходуя лимит отправок.
                        pending.next_retry = Some(now + KILLER_FOLLOWUP_RETRY_INTERVAL);
                    }
                    Err(telegram::TelegramQueueError::Disconnected) => {
                        give_up = true;
                    }
                }
            }
            if give_up {
                st.killer_followup_pending = None;
            }
        }

        if let Err(error) = enqueue_result {
            eprintln!(
                "[OCR] не удалось поставить распознанного убийцу в очередь Telegram: {}",
                error.user_message()
            );
            let _ = self.ui_tx.send(UiEvent::Telegram(TelegramResult {
                id: request_id,
                kind: TgKind::KillerFollowUp,
                ok: false,
                error: Some(error.user_message().to_string()),
                retry_after: None,
                retryable: false,
                notify_monitor: false,
                client_key: None,
            }));
        }
    }

    fn handle_acks(&mut self, now: Instant) {
        while let Ok(res) = self.ack_rx.try_recv() {
            match (res.kind, res.client_key) {
                (TgKind::LiveAlert, Some(hwnd)) => {
                    let Some(st) = self.states.get_mut(&hwnd) else {
                        continue;
                    };
                    if !ack_matches_request(st.alert_request_id, res.id) {
                        continue;
                    }
                    st.alert_request_id = None;
                    st.awaiting_ack = false;
                    if res.ok {
                        st.retry_pending = false;
                        st.attempts = 0;
                        st.next_retry = None;
                        st.last_error = None;
                        st.last_ack_ok = Some(true);
                        st.mark_live_alert_delivered(now);
                    } else {
                        st.last_ack_ok = Some(false);
                        let error = res
                            .error
                            .clone()
                            .unwrap_or_else(|| "неизвестная ошибка Telegram".into());
                        st.last_error = Some(error);
                        if res.retryable {
                            st.retry_pending = true;
                            let attempts = st.attempts.max(1);
                            st.next_retry = Some(now + retry_delay(res.retry_after, attempts));
                        } else {
                            // 4xx (например, неверный токен/Chat ID) не исправятся
                            // повтором. Защёлка остаётся до сохранения новых данных
                            // или восстановления персонажа.
                            st.retry_pending = false;
                            st.attempts = 0;
                            st.next_retry = None;
                        }
                    }
                }
                (TgKind::KillerFollowUp, Some(hwnd)) => {
                    let Some(st) = self.states.get_mut(&hwnd) else {
                        continue;
                    };
                    let attempts = st
                        .killer_followup_pending
                        .as_ref()
                        .map(|pending| pending.attempts)
                        .unwrap_or(0);
                    if !st.apply_killer_followup_ack(
                        res.id,
                        res.ok,
                        res.retryable,
                        res.retry_after,
                        now,
                    ) {
                        continue;
                    }
                    if res.ok {
                        eprintln!("[OCR] killer follow-up delivered (hwnd 0x{:X})", hwnd);
                    } else if !res.retryable {
                        eprintln!(
                            "[OCR] killer follow-up rejected by Telegram; not retrying without new data (hwnd 0x{:X})",
                            hwnd
                        );
                    } else if attempts >= KILLER_FOLLOWUP_MAX_ATTEMPTS {
                        eprintln!(
                            "[OCR] killer follow-up stopped after {} attempts (hwnd 0x{:X})",
                            attempts, hwnd
                        );
                    } else {
                        eprintln!(
                            "[OCR] killer follow-up delivery failed; retry scheduled for attempt {}",
                            attempts.saturating_add(1)
                        );
                    }
                }
                (TgKind::TestDeath, Some(TEST_SENTINEL)) => {
                    // Результат доставки теста: логика ретраев как у реальной
                    // тревоги. После успеха — кулдаун на TEST_COOLDOWN (прежняя
                    // версия мгновенно «переводила взвод», из-за чего второе
                    // нажатие проходило через секунду).
                    let ok = res.ok;
                    {
                        let Some(st) = self.test_state.as_mut() else {
                            continue;
                        };
                        if !ack_matches_request(st.alert_request_id, res.id) {
                            continue;
                        }
                        st.alert_request_id = None;
                        st.awaiting_ack = false;
                        if ok {
                            st.retry_pending = false;
                            st.attempts = 0;
                            st.next_retry = None;
                            st.last_error = None;
                            st.last_ack_ok = Some(true);
                        } else {
                            st.last_ack_ok = Some(false);
                            st.last_error = Some(
                                res.error
                                    .clone()
                                    .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                            );
                            if res.retryable {
                                st.retry_pending = true;
                                let attempts = st.attempts.max(1);
                                st.next_retry = Some(now + retry_delay(res.retry_after, attempts));
                            } else {
                                st.retry_pending = false;
                                st.attempts = 0;
                                st.next_retry = None;
                            }
                        }
                    }
                    if ok {
                        self.test_cooldown_until = Some(now + TEST_COOLDOWN);
                    }
                }
                (TgKind::Disconnect, Some(hwnd)) => {
                    // Результат доставки реального дисконнекта: ретраи только
                    // по disconnect-полям (тревога смерти не затрагивается).
                    let Some(st) = self.states.get_mut(&hwnd) else {
                        continue;
                    };
                    if !ack_matches_request(st.disconnect_request_id, res.id) {
                        continue;
                    }
                    st.disconnect_request_id = None;
                    st.disconnect_awaiting = false;
                    if res.ok {
                        st.disconnect_retry_pending = false;
                        st.disconnect_attempts = 0;
                        st.disconnect_next_retry = None;
                        st.disconnect_last_error = None;
                        st.mark_disconnect_delivered(now);
                        eprintln!("[DISCONNECT] delivered (hwnd 0x{:X})", hwnd);
                    } else {
                        let err = res
                            .error
                            .clone()
                            .unwrap_or_else(|| "неизвестная ошибка Telegram".into());
                        st.disconnect_last_error = Some(err.clone());
                        if res.retryable {
                            st.disconnect_retry_pending = true;
                            let attempts = st.disconnect_attempts.max(1);
                            let delay = retry_delay(res.retry_after, attempts);
                            st.disconnect_next_retry = Some(now + delay);
                            eprintln!(
                                "[DISCONNECT] delivery failed (hwnd 0x{:X}): {err} — retry in {}s",
                                hwnd,
                                delay.as_secs()
                            );
                        } else {
                            st.disconnect_retry_pending = false;
                            st.disconnect_attempts = 0;
                            st.disconnect_next_retry = None;
                            eprintln!(
                                "[DISCONNECT] Telegram rejected request (hwnd 0x{:X}): {err} — not retrying until credentials are saved or dialog reappears",
                                hwnd
                            );
                        }
                    }
                }
                (TgKind::TestDisconnect, Some(TEST_SENTINEL)) => {
                    // Результат доставки теста дисконнекта: логика ретраев как у
                    // реальной тревоги. После успеха — кулдаун на
                    // TEST_DISCONNECT_COOLDOWN.
                    let ok = res.ok;
                    {
                        let Some(st) = self.test_disc_state.as_mut() else {
                            continue;
                        };
                        if !ack_matches_request(st.disconnect_request_id, res.id) {
                            continue;
                        }
                        st.disconnect_request_id = None;
                        st.disconnect_awaiting = false;
                        if ok {
                            st.disconnect_retry_pending = false;
                            st.disconnect_attempts = 0;
                            st.disconnect_next_retry = None;
                            st.disconnect_last_error = None;
                        } else {
                            st.disconnect_last_error = Some(
                                res.error
                                    .clone()
                                    .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                            );
                            if res.retryable {
                                st.disconnect_retry_pending = true;
                                let attempts = st.disconnect_attempts.max(1);
                                st.disconnect_next_retry =
                                    Some(now + retry_delay(res.retry_after, attempts));
                            } else {
                                st.disconnect_retry_pending = false;
                                st.disconnect_attempts = 0;
                                st.disconnect_next_retry = None;
                            }
                        }
                    }
                    if ok {
                        self.test_disc_cooldown_until = Some(now + TEST_DISCONNECT_COOLDOWN);
                    }
                }
                _ => {}
            }
        }
    }

    /// Забирает тестовые события из интерфейса и повторяет неудачную доставку
    /// (тот же бэкофф 3×attempts, максимум 15 с, что у реальных тревог):
    /// повтор прогоняет весь конвейер заново, со свежим скриншотом.
    fn poll_test_event(&mut self, now: Instant) {
        let expired = self.last_test_event.as_ref().is_some_and(|event| {
            self.test_state
                .as_mut()
                .is_some_and(|st| expire_test_death_retry(st, event.created, now))
        });
        if expired {
            let message = "Тест не доставлен: истёк лимит повторов (2 мин)";
            eprintln!("[TEST] {message}");
            reject_test(&self.ui_tx, message);
        } else {
            let retry_due = self.test_state.as_ref().is_some_and(|st| {
                st.retry_pending && !st.awaiting_ack && st.next_retry.is_none_or(|t| now >= t)
            });
            if retry_due {
                if let Some(event) = self.last_test_event.clone() {
                    self.run_test_death(event, now, true);
                }
            }
        }

        while let Ok(event) = self.test_rx.try_recv() {
            self.run_test_death(event, now, false);
        }
    }

    /// Забирает тестовые события дисконнекта из интерфейса и повторяет
    /// неудачную доставку (тот же бэкофф, что у смерти): повтор прогоняет
    /// конвейер заново со свежим скриншотом.
    fn poll_test_disc_event(&mut self, now: Instant) {
        let expired = self.last_test_disc_event.as_ref().is_some_and(|event| {
            self.test_disc_state
                .as_mut()
                .is_some_and(|st| expire_test_disconnect_retry(st, event.created, now))
        });
        if expired {
            let message = "Тест дисконнекта не доставлен: истёк лимит повторов (2 мин)";
            eprintln!("[TEST] {message}");
            reject_test_discord(&self.ui_tx, message);
        } else {
            let retry_due = self.test_disc_state.as_ref().is_some_and(|st| {
                st.disconnect_retry_pending
                    && !st.disconnect_awaiting
                    && st.disconnect_next_retry.is_none_or(|t| now >= t)
            });
            if retry_due {
                if let Some(event) = self.last_test_disc_event.clone() {
                    self.run_test_disconnect(event, now, true);
                }
            }
        }

        while let Ok(event) = self.test_disc_rx.try_recv() {
            self.run_test_disconnect(event, now, false);
        }
    }

    /// Забирает сигналы кнопки «Тест OCR» из интерфейса. Кулдауна у теста
    /// нет: каждый сигнал — один захват области чата и один прогон OCR.
    fn poll_test_ocr(&mut self) {
        while self.test_ocr_rx.try_recv().is_ok() {
            self.run_test_ocr();
        }
    }

    /// «Тест OCR»: снимает выбранную область чата первого окна L2 и
    /// распознаёт её текстом (без отправки в Telegram). Gate «OCR
    /// отключён переключателем» УБРАН: тест — диагностика, он работает и
    /// при enable_killer_ocr=false. Порядок проверок — как у остальных
    /// тестов: сначала «область не выбрана», затем поиск окна и захват.
    fn run_test_ocr(&mut self) {
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let Some(region) = cfg.chat_region.clone() else {
            self.send_test_ocr(
                "Область чата не выбрана".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let windows = win::find_l2_windows();
        let Some(w) = select_chat_window(&windows, &region) else {
            let message = if windows.is_empty() {
                "Окно Lineage II не найдено — запустите игру и попробуйте снова."
            } else {
                "Не найдено окно Lineage II, к которому привязана сохранённая область чата."
            };
            self.send_test_ocr(
                message.to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let Some((cx, cy, cw, ch)) = resolve_chat_rect(w, &region) else {
            self.send_test_ocr(
                "Область чата не подходит выбранному окну или слишком мала (<8×8 px).".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let Some(img) = win::capture_screen_region(w.origin_x + cx, w.origin_y + cy, cw, ch) else {
            self.send_test_ocr(
                "Не удалось снять область чата (окно вне экрана или GDI недоступен).".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        // Распознавание уходит в OCR-воркер: блокирующие WinRT-ожидания
        // (join/бывший get) выполняются только на его потоке, не на потоке
        // монитора и не на UI-потоке. Ответ придёт в poll_ocr_responses.
        let request = OcrRequest::Test {
            bgra: img.bgra,
            w: img.width,
            h: img.height,
            lang: cfg.ocr_language,
        };
        if let Err(error) = self.ocr_request_tx.try_send(request) {
            let message = match error {
                mpsc::TrySendError::Full(_) => {
                    eprintln!("[OCR] Тест: входная очередь занята");
                    "Очередь OCR занята. Повторите тест позже.".to_string()
                }
                mpsc::TrySendError::Disconnected(_) => {
                    eprintln!("[OCR] Тест: OCR-воркер недоступен");
                    "OCR-воркер недоступен. Перезапустите программу.".to_string()
                }
            };
            self.send_test_ocr(
                message,
                None,
                0,
                "OCR-запрос не был запущен".to_string(),
                String::new(),
                String::new(),
                "ошибка".to_string(),
            );
            self.ctx.request_repaint();
        }
    }

    /// Завершение «Теста OCR»: форматирует ответ OCR-воркера, пишет
    /// диагностику (бэкенд + время) в лог и отправляет результат в UI.
    fn finish_test_ocr(&mut self, result: Result<crate::ocr::OcrOutcome, String>, millis: u128) {
        match result {
            Ok(crate::ocr::OcrOutcome {
                text,
                engines,
                langs,
                frame_src,
                frame_proc,
                preview,
                stats,
                backend,
                millis: ocr_millis,
            }) => {
                let millis = if millis == 0 { ocr_millis } else { millis };
                eprintln!(
                    "[OCR] Тест: бэкенд={}, распознано {} символов за {} мс, язык [{}], кадр {}→{} px, движков {}",
                    backend,
                    text.chars().count(),
                    millis,
                    langs,
                    frame_src,
                    frame_proc,
                    engines.len()
                );
                // Сырой распознанный текст показываем ВСЕГДА (даже частичный
                // или пустой) — ПО ДВИЖКАМ ОТДЕЛЬНО: ru и en-US НЕ склеиваются
                // в один текст, у каждого свой блок [тег].
                let raw = if engines.is_empty() {
                    if text.trim().is_empty() {
                        "(пусто — OCR не прочёл ни символа)".to_string()
                    } else {
                        text.clone()
                    }
                } else {
                    engines
                        .iter()
                        .map(|(lg, t)| {
                            let body = if t.trim().is_empty() {
                                "(пусто — OCR не прочёл ни символа)".to_string()
                            } else {
                                t.trim().to_string()
                            };
                            format!("[{lg}]\n{body}")
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                // Итоговая строка убийцы: каждый движок разбирается отдельно
                // (pick_killer), выбирается лучший кандидат — с меньшим
                // количеством мусора, при равенстве — первый движок.
                let picked = if engines.is_empty() {
                    crate::ocr::parse_killer(&text).map(|n| (String::new(), n))
                } else {
                    crate::ocr::pick_killer(&engines)
                };
                let total_chars: usize = if engines.is_empty() {
                    text.chars().count()
                } else {
                    engines.iter().map(|(_, t)| t.chars().count()).sum()
                };
                let killer_line = match picked {
                    Some((lg, name)) => {
                        if lg.is_empty() {
                            format!("Убийца: {name}")
                        } else {
                            format!("Убийца: {name} (движок {lg})")
                        }
                    }
                    None => {
                        if total_chars == 0 {
                            "Убийца: не определён (OCR вернул пустой результат)".to_string()
                        } else {
                            format!("Убийца: не определён (шаблон не найден в {total_chars} симв.)")
                        }
                    }
                };
                // Размер кадра до/после предобработки для UI.
                let frame = if frame_src.is_empty() {
                    String::new()
                } else if frame_proc.is_empty() {
                    frame_src
                } else {
                    format!("{frame_src} → {frame_proc}")
                };
                let payload = format!("{raw}\n{killer_line}");
                // Превью — именно тот кадр, что ушёл в OCR (после grayscale/
                // инверсии/контраста/апскейла/padding), а не исходный кроп.
                self.send_test_ocr(
                    payload,
                    Some(preview),
                    millis,
                    langs,
                    frame,
                    stats,
                    backend.to_string(),
                );
            }
            Err(e) => {
                eprintln!(
                    "[OCR] Тест: ошибка распознавания за {} мс (бэкенд не определён): {e}",
                    millis
                );
                // Доступные языки OCR из диагностики — в строку «Язык: …»,
                // чтобы в UI было видно и список, и что движок не создан.
                let avail = crate::ocr::available_langs_from_error(&e);
                let langs = if avail.is_empty() {
                    "движок не создан".to_string()
                } else {
                    format!("движок не создан; доступны: {avail}")
                };
                self.send_test_ocr(
                    format!("Ошибка OCR: {e}"),
                    None,
                    millis,
                    langs,
                    String::new(),
                    String::new(),
                    "ошибка".to_string(),
                );
            }
        }
        self.ctx.request_repaint();
    }

    /// Сообщает интерфейсу результат кнопки «Тест OCR»: распознанный текст
    /// или причину, превью, время (мс), язык, кадр, статистику и бэкенд.
    // Вызов один: UI-событие TestOcrResult принимает ровно эти поля.
    #[allow(clippy::too_many_arguments)]
    fn send_test_ocr(
        &self,
        text: String,
        preview: Option<(Vec<u8>, usize, usize)>,
        millis: u128,
        langs: String,
        frame: String,
        stats: String,
        backend: String,
    ) {
        let _ = self.ui_tx.send(UiEvent::TestOcrResult(
            text, preview, millis, langs, frame, stats, backend,
        ));
    }

    /// Тестовая «смерть» через боевой конвейер: реальный скриншот области
    /// сканирования (тот же путь, что у монитора), прогон детектора, честная
    /// проверка кулдауна и отправка через ту же `fire_alert`, что и реальную
    /// тревогу.
    ///
    /// `retry` — автоповтор неудачной доставки: кулдаун не перепроверяется
    /// (отправка уже согласована нажатием), но скриншот и детектор
    /// выполняются заново.
    fn run_test_death(&mut self, event: TestDeathEvent, now: Instant, retry: bool) {
        // 1. Кулдаун — честная проверка (кроме автоповтора уже согласованной
        //    отправки).
        let mut cooldown_line = "Кулдаун: не применялся (первый запуск)".to_string();
        let mut cooldown_bypassed = false;
        if !retry {
            if let Some(st) = self.test_state.as_ref() {
                if st.awaiting_ack {
                    reject_test(
                        &self.ui_tx,
                        "Предыдущий тест ещё доставляется — дождитесь ответа Telegram.",
                    );
                    return;
                }
                if st.retry_pending {
                    reject_test(
                        &self.ui_tx,
                        "Предыдущий тест не доставлен — монитор повторит отправку автоматически. Подождите.",
                    );
                    return;
                }
            }
            if let Some(until) = self.test_cooldown_until {
                if now < until {
                    if !event.bypass_cooldown {
                        let left = until.saturating_duration_since(now).as_secs().max(1);
                        reject_test(
                            &self.ui_tx,
                            &format!(
                                "Кулдаун: тест заблокирован ещё на {left} с (окно {} с после доставки). Чтобы обойти — включите галочку «Игнорировать кулдаун».",
                                TEST_COOLDOWN.as_secs()
                            ),
                        );
                        return;
                    }
                    cooldown_bypassed = true;
                    cooldown_line = "Кулдаун: обойдён ([TEST] cooldown bypassed)".to_string();
                } else {
                    cooldown_line = "Кулдаун: соблюдён (окно после доставки истекло)".to_string();
                }
            }
        }

        // 2. Настройки Telegram.
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let token = cfg.token.trim().to_string();
        let chat_id = cfg.chat_id.trim().to_string();
        if !retry && (token.is_empty() || chat_id.is_empty()) {
            reject_test(
                &self.ui_tx,
                "Не заданы токен бота или Chat ID — заполните поля и нажмите тест ещё раз.",
            );
            return;
        }

        // 3. Реальный захват той же области, что сканирует монитор
        //    (resolve_scan_rect: доли, привязанные к окну → пиксели клиента).
        //    Экран только читаем: симуляция ниже живёт на копии кадра.
        let windows = win::find_l2_windows();
        let Some(w) = windows.first() else {
            if retry {
                // Повтор не крутим вхолостую: ждём 5 секунд.
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                "Окно Lineage II не найдено — тесту нужен реальный скриншот окна игры. Запустите игру и попробуйте снова.",
            );
            return;
        };
        let region_used = cfg
            .scan_region
            .as_ref()
            .filter(|r| region_title_matches(&r.window_title, &w.title));
        let (ox, oy, cw, ch) = resolve_scan_rect(w, region_used, cfg.hp_region);
        let Some(crop) = win::capture_screen_region(w.origin_x + ox, w.origin_y + oy, cw, ch)
        else {
            if retry {
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                "Не удалось снять область сканирования (окно вне экрана или GDI недоступен) — тест не отправлен.",
            );
            return;
        };

        // 4. Симуляция смерти на копии кадра области в памяти + НАСТОЯЩИЙ
        //    детектор на изменённом кадре. Никаких force-флагов: если
        //    детектор не распознал смерть — честная ошибка, а не подмена.
        let crop_frame = RawFrame {
            width: crop.width,
            height: crop.height,
            bgra: crop.bgra,
        };
        let (sim_frame, sim_det) =
            match make_simulated_death_frame(&crop_frame, w.client_w as usize) {
                Ok(v) => v,
                Err(e) => {
                    if retry {
                        if let Some(st) = self.test_state.as_mut() {
                            st.next_retry = Some(now + Duration::from_secs(5));
                        }
                    }
                    reject_test(&self.ui_tx, &format!("Симуляция не сработала: {e}"));
                    return;
                }
            };
        if sim_det.hp_percent >= HP_ALERT_PERCENT {
            if retry {
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                &format!(
                    "Симуляция не сработала: детектор вернул HP {}% — полоса не распознана как смерть.",
                    telegram::format_hp(sim_det.hp_percent)
                ),
            );
            return;
        }

        // 5. Фото — изменённый кадр области (например, 354×160), а не весь экран.
        let photo = Arc::new(sim_frame);

        // 6. Честные данные для подписи, лога и статуса в интерфейсе.
        let hp_det = telegram::format_hp(sim_det.hp_percent);
        let hp_line = format!("HP: {} — детектор по изменённому кадру", hp_det);
        let detector_line = format!(
            "[TEST] Кадр области искусственно изменён под смерть; Детектор: смерть распознана (HP {} < {}%)",
            hp_det, HP_ALERT_PERCENT
        );
        let source = if region_used.is_some() {
            "ручная область"
        } else if cfg.hp_region.is_some() {
            "устаревший HpRegion"
        } else {
            "авто 60%×50%"
        };
        let region_line = format!(
            "Область: {}×{} @ ({}, {}) — {}, отправлено фото этой области",
            cw, ch, ox, oy, source
        );
        let window_line = format!("Окно: {}×{} px, PID {}", w.client_w, w.client_h, w.pid);
        let photo_line = format!(
            "Фото: изменённый кадр области {}×{} (не весь экран)",
            cw, ch
        );

        // 7. Лог: тест явно отличим от реальной смерти.
        eprintln!(
            "[TEST] Death event simulated for window \"{}\" — detector: {}, cooldown: {}, photo: изменённый кадр области {}×{}",
            event.window_title, detector_line, cooldown_line, cw, ch
        );
        if cooldown_bypassed {
            eprintln!("[TEST] cooldown bypassed");
        }

        // 8. Отправка через ту же функцию пайплайна, что и реальную тревогу.
        let st = self.test_state.get_or_insert_with(ClientState::new);
        let caption = telegram::msg_test_death_caption(&telegram::TestDeathInfo {
            hp_line,
            detector: detector_line.clone(),
            region: region_line.clone(),
            window: window_line.clone(),
            photo: photo_line,
            cooldown: cooldown_line.clone(),
        });
        fire_alert(
            &self.tg_tx,
            st,
            TgKind::TestDeath,
            TEST_SENTINEL,
            token,
            chat_id,
            caption,
            Some(photo),
            now,
            Some(event.created + TEST_RETRY_TTL),
        );
        self.last_test_event = Some(event);
        let _ = self.ui_tx.send(UiEvent::TestDeathFired(TestDeathNotice {
            detector: detector_line,
            region: region_line,
            window: window_line,
            photo_attached: true,
            cooldown: cooldown_line,
        }));
        self.ctx.request_repaint();
    }

    /// Тестовый дисконнект через боевой конвейер: реальный скриншот центра
    /// клиентской области (тот же кадр, что видит боевой детектор), имитация
    /// окна «Переподключение» на копии кадра, настоящий детектор (без force),
    /// честная проверка кулдауна и отправка через общий пайплайн. Состояние
    /// теста отдельное от тестовой «смерти».
    ///
    /// `retry` — автоповтор неудачной доставки: кулдаун не перепроверяется, но
    /// скриншот и детектор выполняются заново.
    fn run_test_disconnect(&mut self, event: TestDisconnectEvent, now: Instant, retry: bool) {
        // 1. Кулдаун — честная проверка (кроме автоповтора уже согласованной
        //    отправки).
        let mut cooldown_line = "Кулдаун: не применялся (первый запуск)".to_string();
        let mut cooldown_bypassed = false;
        if !retry {
            if let Some(st) = self.test_disc_state.as_ref() {
                if st.disconnect_awaiting {
                    reject_test_discord(
                        &self.ui_tx,
                        "Предыдущий тест ещё доставляется — дождитесь ответа Telegram.",
                    );
                    return;
                }
                if st.disconnect_retry_pending {
                    reject_test_discord(
                        &self.ui_tx,
                        "Предыдущий тест не доставлен — монитор повторит отправку автоматически. Подождите.",
                    );
                    return;
                }
            }
            if let Some(until) = self.test_disc_cooldown_until {
                if now < until {
                    if !event.bypass_cooldown {
                        let left = until.saturating_duration_since(now).as_secs().max(1);
                        reject_test_discord(
                            &self.ui_tx,
                            &format!(
                                "Кулдаун: тест заблокирован ещё на {left} с (окно {} с после доставки). Чтобы обойти — включите галочку «Игнорировать кулдаун».",
                                TEST_DISCONNECT_COOLDOWN.as_secs()
                            ),
                        );
                        return;
                    }
                    cooldown_bypassed = true;
                    cooldown_line = "Кулдаун: обойдён ([TEST] cooldown bypassed)".to_string();
                } else {
                    cooldown_line = "Кулдаун: соблюдён (окно после доставки истекло)".to_string();
                }
            }
        }

        // 2. Настройки Telegram.
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let token = cfg.token.trim().to_string();
        let chat_id = cfg.chat_id.trim().to_string();
        if !retry && (token.is_empty() || chat_id.is_empty()) {
            reject_test_discord(
                &self.ui_tx,
                "Не заданы токен бота или Chat ID — заполните поля и нажмите тест ещё раз.",
            );
            return;
        }

        // 3. Реальный захват ЦЕНТРА клиентской области — того же кадра, что
        //    видит боевой детектор дисконнекта (независимо от области HUD).
        //    Экран только читаем: имитация ниже живёт на копии кадра.
        let windows = win::find_l2_windows();
        let Some(w) = windows.first() else {
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                "Окно Lineage II не найдено — тесту нужен реальный скриншот окна игры. Запустите игру и попробуйте снова.",
            );
            return;
        };
        let (cox, coy, ccw, cch) = match resolve_disconnect_rect(w.client_w, w.client_h) {
            Ok(v) => v,
            Err(e) => {
                if retry {
                    if let Some(st) = self.test_disc_state.as_mut() {
                        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                    }
                }
                reject_test_discord(&self.ui_tx, &format!("Тест невозможен: {e}"));
                return;
            }
        };
        let Some(crop) = win::capture_screen_region(w.origin_x + cox, w.origin_y + coy, ccw, cch)
        else {
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                "Не удалось снять центр окна (окно вне экрана или GDI недоступен) — тест не отправлен.",
            );
            return;
        };

        // 4. Имитация окна «Переподключение» на копии кадра + НАСТОЯЩИЙ
        //    детектор на изменённом кадре. Никаких force-флагов: если
        //    детектор не распознал имитацию — честная ошибка, а не подмена.
        let crop_frame = RawFrame {
            width: crop.width,
            height: crop.height,
            bgra: crop.bgra,
        };
        let sim_frame = match make_simulated_disconnect_frame(&crop_frame) {
            Ok(f) => f,
            Err(e) => {
                if retry {
                    if let Some(st) = self.test_disc_state.as_mut() {
                        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                    }
                }
                reject_test_discord(&self.ui_tx, &format!("Симуляция не сработала: {e}"));
                return;
            }
        };
        if !detect_disconnect(&sim_frame.bgra, sim_frame.width, sim_frame.height) {
            // Диагностика: что именно не принял детектор — в UI и лог.
            let report = analyze_disconnect(&sim_frame.bgra, sim_frame.width, sim_frame.height);
            let diag = report.summary();
            eprintln!("[TEST] disconnect diagnose: {}", diag.replace('\n', " | "));
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                &format!(
                    "Симуляция не сработала: детектор не распознал окно переподключения на изменённом кадре.\nДиагностика:\n{diag}"
                ),
            );
            return;
        }

        // 5. Фото — изменённый кадр центра клиента (с имитацией окна), а не весь экран.
        let photo = Arc::new(sim_frame);

        // 6. Честные данные для подписи, лога и статуса в интерфейсе.
        let detector_line =
            "Детектор: окно переподключения распознано на изменённом кадре (без force)".to_string();
        let region_line = format!(
            "Область: {}×{} @ ({}, {}) — центр клиента (60%×55%), отправлено фото этой области",
            ccw, cch, cox, coy
        );
        let window_line = format!("Окно: {}×{} px, PID {}", w.client_w, w.client_h, w.pid);
        let photo_line = format!(
            "Фото: изменённый кадр центра клиента {}×{} (имитация окна)",
            ccw, cch
        );

        // 7. Лог: тест явно отличим от реальной смерти и от боевого дисконнекта.
        eprintln!(
            "[TEST] Disconnect simulated for window \"{}\" — detector: {}, cooldown: {}, photo: изменённый кадр центра клиента {}×{}",
            event.window_title, detector_line, cooldown_line, ccw, cch
        );
        if cooldown_bypassed {
            eprintln!("[TEST] cooldown bypassed");
        }

        // 8. Отправка через общий пайплайн (disconnect-поля состояния теста).
        let st = self.test_disc_state.get_or_insert_with(ClientState::new);
        let caption = telegram::msg_test_disconnect_caption(&telegram::TestDisconnectInfo {
            detector: detector_line.clone(),
            region: region_line.clone(),
            window: window_line.clone(),
            photo: photo_line,
            cooldown: cooldown_line.clone(),
        });
        let sent = fire_disconnect(
            &self.tg_tx,
            st,
            TgKind::TestDisconnect,
            TEST_SENTINEL,
            token,
            chat_id,
            caption,
            Some(photo),
            now,
            Some(event.created + TEST_RETRY_TTL),
        );
        if !sent {
            eprintln!("[TEST] disconnect queue unavailable — retry in 5s");
        }
        self.last_test_disc_event = Some(event);
        let _ = self
            .ui_tx
            .send(UiEvent::TestDisconnectFired(TestDeathNotice {
                detector: detector_line,
                region: region_line,
                window: window_line,
                photo_attached: true,
                cooldown: cooldown_line,
            }));
        self.ctx.request_repaint();
    }

    fn scan_once(&mut self, now: Instant) {
        // Таймаут зависшего OCR убийцы: WinRT `RecognizeAsync` может не
        // ответить никогда — без таймаута follow-up висел бы вечно, а
        // `killer_ocr_started` блокировал следующий запуск OCR. Проверка
        // идёт в основном цикле сканирования, без внешних таймеров.
        for (hwnd, st) in self.states.iter_mut() {
            if st.expire_killer_ocr_timeout(now) {
                eprintln!(
                    "[OCR] таймаут распознавания убийцы (> {} c, окно 0x{hwnd:X}) — запрос сброшен, follow-up не будет отправлен",
                    KILLER_OCR_TIMEOUT.as_secs()
                );
            }
        }
        let windows = win::find_l2_windows();
        // Синхронизируем PID до детектора дисконнекта: HWND может быть
        // переиспользован новым процессом, и старое состояние не должно
        // влиять на решения этого же скана (включая cooldown и disconnect).
        for window in &windows {
            if let Some(st) = self.states.get_mut(&window.hwnd) {
                st.note_pid(window.pid);
            }
        }
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        if cfg.telegram_config_revision != self.last_telegram_config_revision {
            self.last_telegram_config_revision = cfg.telegram_config_revision;
            requeue_terminal_telegram_failures(&mut self.states, now);
        }
        // Сетевые повторы KillerFollowUp используют сохранённый текст и не
        // зависят от повторного захвата/распознавания чата. Состояние остаётся
        // живым даже если окно клиента временно исчезло.
        let killer_followup_due: Vec<usize> = self
            .states
            .iter()
            .filter_map(|(&hwnd, st)| {
                st.killer_followup_pending.as_ref().and_then(|pending| {
                    (pending.request_id.is_none()
                        && (killer_followup_expired(pending, now)
                            || (pending.attempts < KILLER_FOLLOWUP_MAX_ATTEMPTS
                                && pending.next_retry.is_none_or(|deadline| now >= deadline))))
                    .then_some(hwnd)
                })
            })
            .collect();
        for hwnd in killer_followup_due {
            self.try_send_killer_followup(hwnd, now, &cfg.token, &cfg.chat_id);
        }
        let (scan_region, legacy_region) = (cfg.scan_region, cfg.hp_region);

        let mut detected: Vec<(L2Window, HudDetection)> = Vec::new();
        let enable_disc = cfg.enable_disconnect_detection;
        let disconnect_scan_due =
            enable_disc && should_scan_disconnect_now(self.last_disconnect_scan, now);
        if disconnect_scan_due {
            self.last_disconnect_scan = Some(now);
        }
        if !enable_disc {
            // При повторном включении первая проверка должна пройти сразу.
            self.last_disconnect_scan = None;
            self.last_disconnect_seen.clear();
            self.last_disconnect_confirming = false;
        }
        // Между редкими проверками сохраняем предыдущий результат: HP-скан
        // продолжает выполняться каждые 500 мс и использует его для merge.
        let mut disc_seen = if enable_disc {
            self.last_disconnect_seen.clone()
        } else {
            HashSet::new()
        };
        let mut disconnect_confirming = enable_disc && self.last_disconnect_confirming;
        if disconnect_scan_due {
            disc_seen.clear();
            disconnect_confirming = false;
        }
        // Заметка «подавлено по интервалу» перестраивается каждым сканом.
        self.alert_suppressed_note = None;
        for w in &windows {
            let scan = scan_window(w, scan_region.as_ref(), legacy_region);
            if let Some(d) = scan.detected {
                if scan.on_top {
                    detected.push((w.clone(), d));
                }
            }
            // Детектор дисконнекта (окно «Переподключение») — ОТДЕЛЬНЫЙ захват
            // центра клиентской области (60%×55%), НЕ зависящий от ручной
            // области HUD: диалог появляется по центру окна, а маленькая
            // область в углу его не видит. Состояние отдельно от тревоги
            // смерти (disconnect_* поля ClientState), свой кулдаун и сброс взвода.
            if disconnect_scan_due {
                let (cox, coy, ccw, cch) = match resolve_disconnect_rect(w.client_w, w.client_h) {
                    Ok(v) => v,
                    // Окно слишком маленькое для центрального кропа — скан
                    // пропускаем, состояние окна не трогаем.
                    Err(_) => continue,
                };
                // Проверяем центр и углы центрального кропа: если чужое
                // окно перекрывает хотя бы контрольную точку, не передаём
                // смешанный кадр пиксельному детектору дисконнекта.
                let img = if disconnect_rect_is_on_top(w, (cox, coy, ccw, cch)) {
                    win::capture_screen_region(w.origin_x + cox, w.origin_y + coy, ccw, cch)
                } else {
                    None
                };
                // Чёрный кадр (exclusive fullscreen): предупреждаем один раз
                // при появлении состояния. Перекрытие/ошибка захвата и чёрный
                // кадр НЕ означают, что диалог исчез — пропускаем обновление
                // disconnect state, чтобы не перевзводить уже отправленную тревогу.
                if let Some(i) = &img {
                    if is_black_frame(i) {
                        if !self.black_frame_warned {
                            self.black_frame_warned = true;
                            let status = MonitorStatus {
                                severity: Severity::Warn,
                                headline: "Чёрный кадр захвата".to_string(),
                                detail: "Захват окна L2 возвращает чёрный кадр. Переключите игру в оконный или безрамочный режим, иначе детектор дисконнекта/смерти не работает.".to_string(),
                                ..MonitorStatus::default()
                            };
                            let _ = self.ui_tx.send(UiEvent::Monitor(status));
                        }
                    } else {
                        self.black_frame_warned = false;
                    }
                }
                if !disconnect_capture_is_observable(img.as_ref()) {
                    // Не трогаем disconnect_missing / streak: фактическое
                    // наличие диалога в этот скан неизвестно.
                    continue;
                }
                let img = img.expect("observable capture was checked above");
                let seen = detect_disconnect(&img.bgra, img.width, img.height);
                // Решения о подавлении принимаются ДО взятия мутабельного
                // доступа к состоянию (иначе конфликтовать borrow'ы).
                let death_due = death_due_now(&self.states, w.hwnd);
                let interval_ok = !alert_interval_suppressed(
                    self.states.get(&w.hwnd).and_then(|st| st.last_alert_at),
                    now,
                    cfg.min_alert_interval_sec,
                );
                let last_alert_was_live = self
                    .states
                    .get(&w.hwnd)
                    .is_some_and(|st| st.last_alert_was_live);
                let st = self.states.entry(w.hwnd).or_insert_with(ClientState::new);
                if seen {
                    st.disconnect_missing = 0;
                    let disconnect_confirmed = st.track_disconnect_seen(true);
                    if !disconnect_confirmed && st.disconnect_armed && !st.disconnect_awaiting {
                        disconnect_confirming = true;
                    }
                    let retry_due = st.disconnect_retry_pending
                        && st.disconnect_next_retry.is_none_or(|t| now >= t);
                    // Включаем в возможное объединение только НОВЫЙ/
                    // не доставленный дисконнект. Уже отправленный и всё ещё
                    // видимый диалог не должен повторно маркировать будущую смерть.
                    if disconnect_confirmed && disconnect_unreported(st) {
                        disc_seen.insert(w.hwnd);
                    }
                    if disconnect_confirmed
                        && !st.disconnect_awaiting
                        && (st.disconnect_armed || retry_due)
                    {
                        let token = cfg.token.trim().to_string();
                        let chat_id = cfg.chat_id.trim().to_string();
                        if token.is_empty() || chat_id.is_empty() {
                            // Настройки ещё не введены: не «сжигаем» взвод.
                            st.disconnect_armed = false;
                            st.disconnect_retry_pending = true;
                            st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                            st.disconnect_last_error = Some(
                                "Не заданы токен бота или Chat ID — уведомление не отправлено"
                                    .into(),
                            );
                        } else if death_due {
                            // Не отправляем отдельный дисконнект, пока смерть
                            // проверяется. Самостоятельный взвод пока сохраняем:
                            // если OCR отклонит ложную смерть, дисконнект ещё
                            // сможет отправиться отдельно. Объединение и
                            // потребление взвода происходят только когда
                            // LiveAlert действительно сформирован.
                            suppress_alert(
                                &mut self.alert_suppressed_note,
                                st.last_alert_at,
                                now,
                                cfg.min_alert_interval_sec,
                                "дисконнект (объединён с тревогой смерти)",
                            );
                        } else if should_suppress_disconnect_for_min_interval(
                            !interval_ok,
                            retry_due,
                            last_alert_was_live,
                        ) {
                            suppress_alert(
                                &mut self.alert_suppressed_note,
                                st.last_alert_at,
                                now,
                                cfg.min_alert_interval_sec,
                                "дисконнект",
                            );
                        } else {
                            let text = telegram::msg_disconnect(&telegram::DisconnectInfo {
                                window: format!(
                                    "Окно: {}×{} px, PID {}",
                                    w.client_w, w.client_h, w.pid
                                ),
                                region: format!(
                                    "Область: {}×{} px (центр клиента 60%×55%)",
                                    ccw, cch
                                ),
                                photo: "Фото: кадр центра клиента с окном переподключения приложен"
                                    .to_string(),
                            });
                            let photo = Arc::new(RawFrame {
                                width: img.width,
                                height: img.height,
                                bgra: img.bgra,
                            });
                            fire_disconnect(
                                &self.tg_tx,
                                st,
                                TgKind::Disconnect,
                                w.hwnd,
                                token,
                                chat_id,
                                text,
                                Some(photo),
                                now,
                                None,
                            );
                        }
                    }
                } else {
                    st.track_disconnect_seen(false);
                    // Окно перекрыто/свёрнуто, захват не удался или диалог
                    // исчез: через DISCONNECT_REARM_SCANS сканов взводим
                    // триггер, чтобы следующее появление снова вызвало
                    // уведомление.
                    st.disconnect_missing = st.disconnect_missing.saturating_add(1);
                    if st.disconnect_missing >= DISCONNECT_REARM_SCANS && !st.disconnect_awaiting {
                        st.rearm_disconnect();
                    }
                }
            }
        }
        if disconnect_scan_due {
            self.last_disconnect_seen = disc_seen.clone();
            self.last_disconnect_confirming = disconnect_confirming;
        } else if enable_disc {
            // На промежуточном HP-тике используем только ещё не доставленный
            // дисконнект и окна, существующие в текущем перечислении HWND.
            let current_hwnds: HashSet<usize> = windows.iter().map(|window| window.hwnd).collect();
            retain_unreported_disconnects(&mut disc_seen, &current_hwnds, &self.states);
        }

        let detected_hwnds: HashSet<usize> = detected.iter().map(|(w, _)| w.hwnd).collect();
        let all_hwnds: HashSet<usize> = windows.iter().map(|w| w.hwnd).collect();

        // Окна без видимого HUD: сбрасываем серии и перевзводим тревогу, только если окно
        // закрылось или HUD не виден долго. Кратковременное перекрытие/alt-tab не взводит
        // тревогу заново, поэтому по уже погибшему персонажу не будет повторных отправок.
        for (&hwnd, st) in self.states.iter_mut() {
            if !detected_hwnds.contains(&hwnd) {
                st.low_streak = 0;
                st.high_streak = 0;
                st.last_hp_percent = None;
                st.missing_streak = st.missing_streak.saturating_add(1);
                let window_gone = !all_hwnds.contains(&hwnd);
                if window_gone {
                    st.reset_resurrection_in_flight();
                    st.cancel_killer_ocr_if_pending(now);
                }
                let rearm_after = if window_gone {
                    CLOSED_REARM_SCANS
                } else {
                    HIDDEN_REARM_SCANS
                };
                if st.missing_streak >= rearm_after
                    && !st.awaiting_ack
                    && (!st.armed || st.retry_pending)
                {
                    st.rearm();
                }
            }
        }

        // Окна с видимым HUD: считаем серии и при необходимости ставим тревогу.
        for (w, d) in &detected {
            let hp = d.hp_percent;
            // Решение о подавлении по интервалу — до мутабельного доступа
            // к состоянию (иначе конфликтовать borrow'ы).
            let interval_ok = !alert_interval_suppressed(
                self.states.get(&w.hwnd).and_then(|st| st.last_alert_at),
                now,
                cfg.min_alert_interval_sec,
            );
            let st = self.states.entry(w.hwnd).or_insert_with(ClientState::new);
            st.missing_streak = 0;
            // Смена PID окна (персонаж/окно сменились) снимает защёлку смерти.
            st.note_pid(w.pid);
            st.track_hp(hp);
            record_disconnect_while_resurrection_pending(st, disc_seen.contains(&w.hwnd));
            // Если смерть уже отправлена, но постановка дополнительного OCR
            // не удалась (очередь/захват/таймаут), пробуем отдельно от защёлки
            // смерти: это не создаёт повторную тревогу о смерти в Telegram.
            if st.death_latched && hp < 1.0 && cfg.enable_killer_ocr {
                try_queue_killer_ocr(
                    &self.ocr_request_tx,
                    st,
                    w,
                    cfg.chat_region.as_ref(),
                    &cfg.ocr_language,
                    now,
                );
            }
            if hp >= HP_ALERT_PERCENT
                && st.high_streak >= CONFIRM_SCANS
                && (!st.armed || st.retry_pending)
            {
                st.rearm();
            }

            let retry_due = st.retry_pending && st.next_retry.is_none_or(|t| now >= t);
            if st.low_streak >= CONFIRM_SCANS
                && !st.awaiting_ack
                && (st.armed || retry_due)
                // Защёлка блокирует дубли после принятой доставки, но не
                // отменяет повтор, назначенный после ошибки Telegram.
                && death_latch_allows_attempt(st.death_latched, retry_due)
            {
                let token = cfg.token.trim().to_string();
                let chat_id = cfg.chat_id.trim().to_string();
                if token.is_empty() || chat_id.is_empty() {
                    // Настройки ещё не введены: не «сжигаем» тревогу, попробуем позже.
                    st.armed = false;
                    st.retry_pending = true;
                    st.next_retry = Some(now + Duration::from_secs(5));
                    st.last_ack_ok = None;
                    st.last_error =
                        Some("Не заданы токен бота или Chat ID — уведомление не отправлено".into());
                } else if should_suppress_for_min_interval(!interval_ok, retry_due) {
                    // Минимальный интервал действует только для новой тревоги.
                    // взвод остаётся — выстрелит, когда интервал истечёт.
                    suppress_alert(
                        &mut self.alert_suppressed_note,
                        st.last_alert_at,
                        now,
                        cfg.min_alert_interval_sec,
                        "смерть",
                    );
                } else {
                    let mut send_alert = true;
                    if alert_requires_resurrection(hp) && !retry_due {
                        send_alert = false;
                        if !st.resurrection_in_flight && st.resurrection_check_due(now) {
                            st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
                            st.resurrection_disc_seen = disc_seen.contains(&w.hwnd);
                            match capture_resurrection_frame(w) {
                                Ok(Some((bgra, width, height))) => {
                                    let request_id = next_resurrection_ocr_request_id();
                                    let request = OcrRequest::Resurrection {
                                        hwnd: w.hwnd,
                                        request_id,
                                        bgra,
                                        w: width,
                                        h: height,
                                        lang: cfg.ocr_language.clone(),
                                    };
                                    if let Err(error) = self.ocr_request_tx.try_send(request) {
                                        let message = match error {
                                            mpsc::TrySendError::Full(_) => {
                                                "входная очередь OCR занята — проверка будет повторена".to_string()
                                            }
                                            mpsc::TrySendError::Disconnected(_) => {
                                                "OCR-воркер недоступен".to_string()
                                            }
                                        };
                                        send_alert = apply_resurrection_result(
                                            st,
                                            Err(()),
                                            Some(&message),
                                            hp,
                                            now,
                                        );
                                    } else {
                                        st.resurrection_in_flight = true;
                                        st.resurrection_started_at = Some(now);
                                        st.resurrection_request_id = Some(request_id);
                                    }
                                }
                                Ok(None) => {
                                    hold_resurrection_for_unobservable_capture(st, now);
                                    eprintln!(
                                        "[RESURRECTION] центральная область перекрыта или кадр недоступен для OCR — удерживаю тревогу, повтор через 1 с"
                                    );
                                }
                                Err(e) => {
                                    send_alert =
                                        apply_resurrection_result(st, Err(()), Some(&e), hp, now);
                                }
                            }
                        } else if st.resurrection_check_stuck(now) {
                            // Воркер OCR завис: ответ может не прийти никогда
                            // (блокирующее ожидание WinRT). Fail-open —
                            // отправляем без подтверждения, чтобы настоящая
                            // смерть не пропала молча.
                            eprintln!(
                                "[RESURRECTION] таймаут зависшего OCR (> {} c, ответа нет) — отправляю без подтверждения",
                                RESURRECTION_TIMEOUT.as_secs()
                            );
                            st.reset_resurrection_in_flight();
                            st.death_hold = false;
                            st.resurrection_fail_streak = 0;
                            st.resurrection_fail_open = true;
                            send_alert = true;
                        }
                    } else {
                        st.death_hold = false;
                        st.resurrection_fail_streak = 0;
                    }
                    if send_alert {
                        fire_death_alert(
                            &self.tg_tx,
                            &self.ocr_request_tx,
                            st,
                            w,
                            cfg.enable_killer_ocr,
                            cfg.chat_region.as_ref(),
                            &cfg.ocr_language,
                            hp,
                            disc_seen.contains(&w.hwnd),
                            token,
                            chat_id,
                            now,
                        );
                    }
                }
            }
        }

        // Забываем старые состояния; не удаляем окно с ожидающим дисконнектом.
        let states = &mut self.states;
        states.retain(|hwnd, st| {
            state_should_retain(
                all_hwnds.contains(hwnd),
                st.missing_streak,
                st.awaiting_ack,
                st.retry_pending,
                st.disconnect_awaiting,
                st.disconnect_retry_pending,
                st.killer_followup_pending.is_some(),
            )
        });

        let mut status = self.build_status(&windows, &detected);
        if disconnect_confirming {
            status.state = MonitorState::LowHpConfirming;
            status.severity = Severity::Warn;
            status.headline = "Окно Переподключение обнаружено, подтверждение…".into();
        }
        if let Some(note) = &self.alert_suppressed_note {
            status.detail.push('\n');
            status.detail.push_str(note);
        }
        let _ = self.ui_tx.send(UiEvent::Monitor(status));
        self.ctx.request_repaint();
    }

    fn build_status(
        &self,
        windows: &[L2Window],
        detected: &[(L2Window, HudDetection)],
    ) -> MonitorStatus {
        let updated = win::local_time_hms();
        let clients = client_statuses(windows, detected, &self.states);

        if windows.is_empty() {
            return MonitorStatus {
                severity: Severity::Warn,
                state: MonitorState::NoGameWindow,
                headline: "Окно Lineage II не найдено".into(),
                detail: "Запустите игру — мониторинг начнётся автоматически.".into(),
                hp_percent: None,
                pid: None,
                updated,
                clients,
            };
        }

        if detected.is_empty() {
            let w = &windows[0];
            let detail = if windows.len() > 1 {
                format!(
                    "Найдено окон L2: {}. Полосы HP/MP не видны — уберите перекрытие с области HUD.",
                    windows.len()
                )
            } else {
                "Окно L2 найдено, но полосы HP/MP не видны. Уберите перекрытие с области HUD."
                    .into()
            };
            return MonitorStatus {
                severity: Severity::Warn,
                state: MonitorState::HudNotFound,
                headline: "HUD персонажа не найден".into(),
                detail,
                hp_percent: None,
                pid: Some(w.pid),
                updated,
                clients,
            };
        }

        // Показываем проблемный клиент, если он есть, иначе первый найденный.
        let (primary_w, primary_d) = detected
            .iter()
            .find(|(_, d)| d.hp_percent < HP_ALERT_PERCENT)
            .unwrap_or(&detected[0]);
        let hp = primary_d.hp_percent;
        let st = self.states.get(&primary_w.hwnd);

        let mut base = format!(
            "Клиент PID {} • HUD {}×{} px",
            primary_w.pid, primary_d.bar_width, primary_d.bar_height
        );
        if detected.len() > 1 {
            base.push_str(&format!(" • активных клиентов: {}", detected.len()));
        }

        let extra: String;
        let (severity, headline) = if hp < HP_ALERT_PERCENT {
            match st {
                Some(s) if s.awaiting_ack => {
                    extra = "Уведомление отправляется в Telegram…".into();
                    (
                        Severity::Danger,
                        "HP ниже 15% — отправка уведомления".to_string(),
                    )
                }
                Some(s) if s.death_hold => {
                    extra = "HP низкий, но окна «Воскрешение» не видно — похоже на ложную смерть (баг/телепорт/ресинк); уведомление отложено до подтверждения окном.".into();
                    (
                        Severity::Warn,
                        "HP ниже 15% — ожидание окна «Воскрешение»".to_string(),
                    )
                }
                Some(s) if s.last_ack_ok == Some(false) && !s.retry_pending => {
                    extra = "Telegram отклонил запрос. Проверьте токен и Chat ID; после сохранения настроек монитор повторит отправку.".into();
                    (
                        Severity::Danger,
                        "HP ниже 15% — ошибка Telegram".to_string(),
                    )
                }
                Some(s) if s.retry_pending => {
                    let wait = s
                        .next_retry
                        .map(|t| {
                            t.saturating_duration_since(Instant::now())
                                .as_secs_f32()
                                .ceil() as u64
                        })
                        .unwrap_or(0)
                        .max(1);
                    let err = s
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "ошибка отправки".into());
                    extra = format!("{err} • повтор через {wait} с");
                    (
                        Severity::Danger,
                        "HP ниже 15% — уведомление не отправлено".to_string(),
                    )
                }
                Some(s) if !s.armed => {
                    if s.last_ack_ok == Some(true) {
                        let at = s.last_alert_hms.clone().unwrap_or_default();
                        extra = format!(
                            "Отправлено в {at}. Повторно не отправится, пока HP не восстановится."
                        );
                        (
                            Severity::Danger,
                            "Персонаж погиб — уведомление отправлено".to_string(),
                        )
                    } else {
                        extra = "Тревога активна, ожидание подтверждения.".into();
                        (Severity::Danger, "HP ниже 15% — тревога".to_string())
                    }
                }
                _ => {
                    extra = "Тревога сработает после двух сканов подряд.".into();
                    (Severity::Warn, "HP ниже 15% — подтверждение".to_string())
                }
            }
        } else {
            let recovering = st.is_some_and(|s| !s.armed && s.high_streak < CONFIRM_SCANS);
            if recovering {
                extra =
                    "HP восстанавливается — тревога перевзведётся после двух сканов ≥ 15%.".into();
            } else if st.is_some_and(|s| !s.armed) {
                extra = "Ожидание подтверждения восстановления HP.".into();
            } else {
                extra = "Тревога взведена: при HP ниже 15% придёт уведомление в Telegram.".into();
            }
            (Severity::Ok, "Мониторинг активен".to_string())
        };

        let mut detail = if extra.is_empty() {
            base
        } else {
            format!("{base} • {extra}")
        };
        if st.is_some_and(|s| s.resurrection_fail_open) {
            detail.push_str(
                " • окно Воскрешение не подтверждено (OCR недоступен), отправляю без подтверждения",
            );
        }

        let state = if hp < HP_ALERT_PERCENT {
            match st {
                Some(s) if s.awaiting_ack => MonitorState::SendingAlert,
                Some(s) if s.retry_pending || s.last_ack_ok == Some(false) => {
                    MonitorState::AlertSendFailed
                }
                Some(s) if !s.armed => {
                    if s.last_ack_ok == Some(true) {
                        MonitorState::AlertSent
                    } else {
                        MonitorState::AlertArmed
                    }
                }
                _ => MonitorState::LowHpConfirming,
            }
        } else {
            MonitorState::Monitoring
        };

        MonitorStatus {
            severity,
            state,
            headline,
            detail,
            hp_percent: Some(hp),
            pid: Some(primary_w.pid),
            updated,
            clients,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued_telegram_request() -> TelegramRequest {
        TelegramRequest {
            id: 1,
            kind: TgKind::TestTelegram,
            token: "token".into(),
            chat_id: "chat".into(),
            text: "test".into(),
            notify_monitor: false,
            client_key: None,
            photo: None,
            expires_at: None,
        }
    }

    #[test]
    fn saved_telegram_credentials_requeue_terminal_delivery_failures() {
        let now = Instant::now();
        let mut state = ClientState::new();
        state.armed = false;
        state.death_latched = true;
        state.last_ack_ok = Some(false);
        state.last_error = Some("invalid token".into());
        state.disconnect_armed = false;
        state.disconnect_last_error = Some("invalid chat id".into());
        let mut states = HashMap::from([(0x1234, state)]);

        requeue_terminal_telegram_failures(&mut states, now);

        let state = states.get(&0x1234).unwrap();
        assert!(state.retry_pending);
        assert_eq!(state.next_retry, Some(now));
        assert!(
            state.death_latched,
            "the retry is allowed through the explicit retry_due path"
        );
        assert_eq!(state.last_ack_ok, None);
        assert_eq!(state.last_error, None);
        assert!(state.disconnect_retry_pending);
        assert_eq!(state.disconnect_next_retry, Some(now));
        assert_eq!(state.disconnect_last_error, None);
    }

    #[test]
    fn killer_followup_permanent_rejection_is_not_retried() {
        let now = Instant::now();
        let mut state = ClientState::new();
        state.killer_followup_pending = Some(KillerFollowUpPending {
            text: "Убийца: Player".into(),
            created: now,
            request_id: Some(42),
            attempts: 1,
            next_retry: None,
        });

        assert!(state.apply_killer_followup_ack(42, false, false, None, now));
        assert!(state.killer_followup_pending.is_none());
    }

    #[test]
    fn full_telegram_queue_schedules_live_alert_retry_without_latching_death() {
        let (tx, _rx) = mpsc::sync_channel(1);
        tx.try_send(queued_telegram_request()).unwrap();
        let now = Instant::now();
        let mut st = ClientState::new();
        st.armed = true;

        let sent = fire_alert(
            &tx,
            &mut st,
            TgKind::LiveAlert,
            100,
            "token".into(),
            "chat".into(),
            "death".into(),
            None,
            now,
            None,
        );

        assert!(!sent);
        assert!(!st.armed);
        assert!(st.retry_pending);
        assert_eq!(st.next_retry, Some(now + Duration::from_secs(5)));
        assert!(!st.death_latched);
        assert_eq!(
            st.last_error.as_deref(),
            Some("Очередь Telegram заполнена. Повторите попытку позже.")
        );
    }

    #[test]
    fn full_telegram_queue_disarms_disconnect_until_scheduled_retry() {
        let (tx, _rx) = mpsc::sync_channel(1);
        tx.try_send(queued_telegram_request()).unwrap();
        let now = Instant::now();
        let mut st = ClientState::new();
        st.disconnect_armed = true;

        let sent = fire_disconnect(
            &tx,
            &mut st,
            TgKind::Disconnect,
            100,
            "token".into(),
            "chat".into(),
            "disconnect".into(),
            None,
            now,
            None,
        );

        assert!(!sent);
        assert!(!st.disconnect_armed);
        assert!(st.disconnect_retry_pending);
        assert_eq!(st.disconnect_next_retry, Some(now + Duration::from_secs(5)));
        assert_eq!(
            st.disconnect_last_error.as_deref(),
            Some("Очередь Telegram заполнена. Повторите попытку позже.")
        );
    }

    #[test]
    fn client_statuses_snapshot_lists_all_windows() {
        let win = |hwnd: usize, pid: u32, title: &str| L2Window {
            hwnd,
            pid,
            title: title.to_string(),
            origin_x: 0,
            origin_y: 0,
            client_w: 1920,
            client_h: 1080,
        };
        let det = |hp: f32| HudDetection {
            hp_percent: hp,
            bar_width: 100,
            bar_height: 10,
            hp_rect: BarRect {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            },
            cp_rect: BarRect {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            },
            mp_rect: BarRect {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            },
            score: 1.0,
        };
        let w1 = win(0x10, 1001, "L2 One");
        let w2 = win(0x20, 1002, "L2 Two");
        let w3 = win(0x30, 1003, "L2 Three");
        let windows = vec![w1.clone(), w2.clone(), w3.clone()];
        let detected = vec![(w1.clone(), det(5.0)), (w2.clone(), det(80.0))];
        let mut low = ClientState::new();
        low.awaiting_ack = true;
        let ok = ClientState::new();
        let states = HashMap::from([(w1.hwnd, low), (w2.hwnd, ok)]);

        let snap = client_statuses(&windows, &detected, &states);

        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].hwnd, 0x10);
        assert_eq!(snap[0].title, "L2 One");
        assert_eq!(snap[0].pid, 1001);
        assert_eq!(snap[0].hp_percent, Some(5.0));
        assert_eq!(snap[0].state, MonitorState::SendingAlert);
        assert!(snap[0].headline.contains("Telegram"));
        assert_eq!(snap[1].hwnd, 0x20);
        assert_eq!(snap[1].hp_percent, Some(80.0));
        assert_eq!(snap[1].state, MonitorState::Monitoring);
        assert_eq!(snap[2].hwnd, 0x30);
        assert_eq!(snap[2].hp_percent, None);
        assert_eq!(snap[2].state, MonitorState::HudNotFound);
        assert_eq!(snap[2].headline, "HUD не найден");
    }

    #[test]
    fn state_should_retain_obeys_window_ack_and_retry_limits() {
        assert!(state_should_retain(
            true,
            PRUNE_SCANS * 20,
            false,
            false,
            false,
            false,
            false
        ));
        assert!(state_should_retain(
            false,
            PRUNE_SCANS - 1,
            false,
            false,
            false,
            false,
            false
        ));
        assert!(state_should_retain(
            false,
            PRUNE_SCANS * 20,
            false,
            false,
            true,
            false,
            false
        ));
        assert!(
            state_should_retain(false, PRUNE_SCANS * 20, false, false, false, false, true),
            "pending KillerFollowUp must keep its ACK/retry state alive"
        );
        assert!(state_should_retain(
            false,
            ACK_RETAIN_SCANS - 1,
            true,
            false,
            false,
            false,
            false
        ));
        assert!(!state_should_retain(
            false,
            ACK_RETAIN_SCANS,
            true,
            false,
            false,
            false,
            false
        ));
        assert!(
            state_should_retain(
                false,
                RETRY_RETAIN_SCANS - 1,
                false,
                true,
                false,
                false,
                false
            ),
            "pending LiveAlert retry must survive a temporary window loss"
        );
        assert!(
            state_should_retain(
                false,
                RETRY_RETAIN_SCANS - 1,
                false,
                false,
                false,
                true,
                false
            ),
            "pending Disconnect retry must survive a temporary window loss"
        );
        assert!(!state_should_retain(
            false,
            RETRY_RETAIN_SCANS,
            false,
            true,
            false,
            false,
            false
        ));
        assert!(!state_should_retain(
            false,
            RETRY_RETAIN_SCANS,
            false,
            false,
            false,
            true,
            false
        ));
    }

    #[test]
    fn legacy_scan_rect_clips_negative_origin_to_actual_intersection() {
        let w = L2Window {
            hwnd: 1,
            pid: 1,
            title: "Lineage II".to_string(),
            origin_x: 0,
            origin_y: 0,
            client_w: 640,
            client_h: 480,
        };
        let legacy = HudRegion {
            x: -10,
            y: -5,
            w: 100,
            h: 50,
        };
        assert_eq!(resolve_scan_rect(&w, None, Some(legacy)), (0, 0, 90, 45));
    }

    #[test]
    fn legacy_scan_rect_fully_outside_client_falls_back_to_auto_region() {
        let w = L2Window {
            hwnd: 1,
            pid: 1,
            title: "Lineage II".to_string(),
            origin_x: 0,
            origin_y: 0,
            client_w: 640,
            client_h: 480,
        };
        let legacy = HudRegion {
            x: 900,
            y: 700,
            w: 100,
            h: 100,
        };
        let fallback = (
            0,
            0,
            (640 * CAPTURE_W_PERCENT / 100).clamp(120, 640),
            (480 * CAPTURE_H_PERCENT / 100).clamp(60, 480),
        );
        assert_eq!(resolve_scan_rect(&w, None, Some(legacy)), fallback);
    }

    #[test]
    fn manual_scan_rect_never_extends_past_client_edges() {
        let w = L2Window {
            hwnd: 1,
            pid: 1,
            title: "Lineage II".to_string(),
            origin_x: 0,
            origin_y: 0,
            client_w: 640,
            client_h: 480,
        };
        let r = ScanRegion {
            window_title: "Lineage II".to_string(),
            rel_x: 0.99,
            rel_y: 0.99,
            rel_w: 0.01,
            rel_h: 0.01,
        };
        let (x, y, cw, ch) = resolve_scan_rect(&w, Some(&r), None);
        assert!(x >= 0 && y >= 0);
        assert!(cw >= 20 && ch >= 20);
        assert!(x + cw <= w.client_w);
        assert!(y + ch <= w.client_h);
        assert_eq!((x, y, cw, ch), (620, 460, 20, 20));
    }

    #[test]
    fn region_title_matches_any_matching_or_empty_title() {
        assert!(region_title_matches("", "Lineage II"));
        assert!(region_title_matches("Lineage II", "Lineage II"));
        assert!(region_title_matches("lineage ii", "Lineage II"));
        assert!(!region_title_matches("Другой клиент", "Lineage II"));
    }

    #[test]
    fn chat_window_selection_respects_saved_window_title() {
        let make_window = |hwnd, title: &str| L2Window {
            hwnd,
            pid: hwnd as u32,
            title: title.to_string(),
            origin_x: 0,
            origin_y: 0,
            client_w: 1920,
            client_h: 1080,
        };
        let windows = vec![
            make_window(1, "Lineage II - Client A"),
            make_window(2, "Lineage II - Client B"),
        ];
        let region = ScanRegion {
            window_title: "Lineage II - Client B".into(),
            rel_x: 0.1,
            rel_y: 0.5,
            rel_w: 0.3,
            rel_h: 0.2,
        };

        assert_eq!(
            select_chat_window(&windows, &region).map(|w| w.hwnd),
            Some(2)
        );

        let any_window = ScanRegion {
            window_title: String::new(),
            ..region.clone()
        };
        assert_eq!(
            select_chat_window(&windows, &any_window).map(|w| w.hwnd),
            Some(1)
        );

        let missing = ScanRegion {
            window_title: "Other game".into(),
            ..region
        };
        assert!(select_chat_window(&windows, &missing).is_none());
    }

    #[test]
    fn retry_delay_honors_rate_limit_and_keeps_regular_backoff() {
        assert_eq!(retry_delay(Some(30), 1), Duration::from_secs(30));
        assert_eq!(retry_delay(Some(0), 1), Duration::from_secs(1));
        assert_eq!(retry_delay(None, 2), Duration::from_secs(6));
        assert_eq!(retry_delay(None, 10), Duration::from_secs(15));
        assert_eq!(retry_delay(None, u32::MAX), Duration::from_secs(15));
        // Даже большой Retry-After соблюдается без прежнего усечения до пяти минут.
        assert_eq!(retry_delay(Some(3600), 1), Duration::from_secs(3600));
        assert_eq!(retry_delay(Some(300), 1), Duration::from_secs(300));
        assert_eq!(
            retry_delay(Some(u64::MAX), 1),
            Duration::from_secs(MAX_RETRY_AFTER_SEC)
        );
    }

    #[test]
    fn hud_check_points_include_centers_and_inner_edges() {
        let hp = BarRect {
            x0: 10,
            y0: 20,
            x1: 50,
            y1: 24,
        };
        let mp = BarRect {
            x0: 12,
            y0: 40,
            x1: 52,
            y1: 44,
        };
        assert_eq!(
            hud_check_points(&hp, &mp, 100, 80),
            vec![(30, 22), (32, 42), (12, 22), (48, 22), (14, 42), (50, 42)]
        );
    }

    #[test]
    fn unobservable_disconnect_capture_does_not_count_as_dialog_absence() {
        assert!(!disconnect_capture_is_observable(None));

        let black = win::CapturedImage {
            width: 8,
            height: 8,
            bgra: vec![0; 8 * 8 * 4],
        };
        assert!(!disconnect_capture_is_observable(Some(&black)));

        let visible = win::CapturedImage {
            width: 8,
            height: 8,
            bgra: vec![255; 8 * 8 * 4],
        };
        assert!(disconnect_capture_is_observable(Some(&visible)));
    }

    #[test]
    fn disconnect_visibility_points_stay_inside_the_capture_rect() {
        for (x, y, width, height) in [(0, 0, 200, 120), (384, 216, 1152, 594), (10, 20, 1, 1)] {
            let points = disconnect_rect_visibility_points(x, y, width, height);
            assert_eq!(points.len(), 5);
            assert!(points
                .iter()
                .all(|(px, py)| { *px >= x && *px < x + width && *py >= y && *py < y + height }));
        }
        assert!(disconnect_rect_visibility_points(0, 0, 0, 120).is_empty());
        assert!(disconnect_rect_visibility_points(0, 0, 200, -1).is_empty());
    }

    #[test]
    fn disconnect_visibility_inset_does_not_collapse_small_valid_rectangles() {
        let points = disconnect_rect_visibility_points(10, 20, 2, 2);
        assert_eq!(points.len(), 5);
        assert!(points
            .iter()
            .all(|(x, y)| (10..12).contains(x) && (20..22).contains(y)));
    }

    #[test]
    fn hud_check_points_clamp_to_client_bounds() {
        let hp = BarRect {
            x0: -5,
            y0: -8,
            x1: 102,
            y1: 84,
        };
        let mp = BarRect {
            x0: 98,
            y0: 75,
            x1: 120,
            y1: 90,
        };
        let points = hud_check_points(&hp, &mp, 100, 80);

        assert!(points
            .iter()
            .all(|(x, y)| (0..100).contains(x) && (0..80).contains(y)));
        assert_eq!(points[2], (0, 38));
        assert_eq!(points[3], (99, 38));
        assert_eq!(points[4], (99, 79));
        assert_eq!(points[5], (99, 79));
    }

    #[test]
    fn test_retry_expired_checks_ttl_boundary() {
        let created = Instant::now();
        assert!(!test_retry_expired(
            created,
            created + TEST_RETRY_TTL - Duration::from_secs(1)
        ));
        assert!(test_retry_expired(created, created + TEST_RETRY_TTL));
        assert!(test_retry_expired(
            created,
            created + TEST_RETRY_TTL + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn expired_test_death_retry_clears_pending_even_when_retry_is_in_future() {
        let created = Instant::now();
        let mut st = ClientState::new();
        st.retry_pending = true;
        st.awaiting_ack = false;
        st.alert_request_id = Some(76);
        st.next_retry = Some(created + Duration::from_secs(24 * 60 * 60));
        st.attempts = 3;

        assert!(!expire_test_death_retry(
            &mut st,
            created,
            created + TEST_RETRY_TTL - Duration::from_nanos(1)
        ));
        assert!(st.retry_pending);

        assert!(expire_test_death_retry(
            &mut st,
            created,
            created + TEST_RETRY_TTL
        ));
        assert!(!st.retry_pending);
        assert!(!st.awaiting_ack);
        assert!(st.alert_request_id.is_none());
        assert!(st.next_retry.is_none());
        assert_eq!(st.attempts, 0);
        assert_eq!(st.last_ack_ok, Some(false));
        assert_eq!(
            st.last_error.as_deref(),
            Some("Тест не доставлен: истёк лимит повторов (2 мин)")
        );
    }

    #[test]
    fn expired_test_disconnect_retry_clears_pending_even_when_retry_is_in_future() {
        let created = Instant::now();
        let mut st = ClientState::new();
        st.disconnect_retry_pending = true;
        st.disconnect_next_retry = Some(created + Duration::from_secs(24 * 60 * 60));
        st.disconnect_attempts = 3;
        st.disconnect_request_id = Some(77);
        st.disconnect_awaiting = false;

        assert!(!expire_test_disconnect_retry(
            &mut st,
            created,
            created + TEST_RETRY_TTL - Duration::from_nanos(1)
        ));
        assert!(st.disconnect_retry_pending);

        assert!(expire_test_disconnect_retry(
            &mut st,
            created,
            created + TEST_RETRY_TTL
        ));
        assert!(!st.disconnect_retry_pending);
        assert!(st.disconnect_next_retry.is_none());
        assert_eq!(st.disconnect_attempts, 0);
        assert!(st.disconnect_request_id.is_none());
        assert!(!st.disconnect_awaiting);
        assert_eq!(
            st.disconnect_last_error.as_deref(),
            Some("Тест дисконнекта не доставлен: истёк лимит повторов (2 мин)")
        );
    }

    #[test]
    fn alert_requires_resurrection_only_below_one_percent() {
        assert!(alert_requires_resurrection(0.0));
        assert!(alert_requires_resurrection(0.4));
        assert!(!alert_requires_resurrection(1.0));
        assert!(!alert_requires_resurrection(10.0));
    }

    #[test]
    fn death_latch_blocks_repeats_until_hp_recovers() {
        let mut st = ClientState::new();
        st.death_latched = true;
        // HP остаётся 0% много сканов подряд — защёлка держит.
        for _ in 0..10 {
            st.track_hp(0.0);
            assert!(st.death_latched, "защёлка должна держать при HP 0%");
        }
        // Два скана выше порога — мало; падение HP сбрасывает серию.
        st.track_hp(35.0);
        st.track_hp(35.0);
        assert!(st.death_latched, "двух сканов недостаточно для снятия");
        st.track_hp(0.0);
        assert!(
            st.death_latched,
            "падение HP сбрасывает серию восстановления"
        );
        // Три скана подряд выше безопасного порога — защёлка снята.
        st.track_hp(35.0);
        st.track_hp(35.0);
        st.track_hp(35.0);
        assert!(!st.death_latched, "3 скана HP > 30% снимают защёлку");
    }

    #[test]
    fn hud_missing_and_rearm_do_not_unlatch_death() {
        let mut st = ClientState::new();
        st.death_latched = true;
        st.rearm();
        st.rearm_disconnect();
        st.missing_streak = 100;
        assert!(
            st.death_latched,
            "пропадание HUD, взвод и дисконнект не снимают защёлку смерти"
        );
    }

    #[test]
    fn fire_alert_records_id_used_to_correlate_ack() {
        let (tx, rx) = mpsc::sync_channel(2);
        let now = Instant::now();
        let mut st = ClientState::new();
        assert!(fire_alert(
            &tx,
            &mut st,
            TgKind::LiveAlert,
            123,
            "token".into(),
            "chat".into(),
            "alert".into(),
            None,
            now,
            None,
        ));
        let request = rx.try_recv().expect("alert entered queue");
        assert_eq!(st.alert_request_id, Some(request.id));
        assert!(ack_matches_request(st.alert_request_id, request.id));
    }

    #[test]
    fn fire_disconnect_records_id_used_to_correlate_ack() {
        let (tx, rx) = mpsc::sync_channel(2);
        let now = Instant::now();
        let mut st = ClientState::new();
        assert!(fire_disconnect(
            &tx,
            &mut st,
            TgKind::Disconnect,
            123,
            "token".into(),
            "chat".into(),
            "disconnect".into(),
            None,
            now,
            None,
        ));
        let request = rx.try_recv().expect("disconnect entered queue");
        assert_eq!(st.disconnect_request_id, Some(request.id));
        assert!(ack_matches_request(st.disconnect_request_id, request.id));
    }

    #[test]
    fn stale_telegram_ack_is_ignored_when_request_id_changes() {
        assert!(ack_matches_request(Some(42), 42));
        assert!(!ack_matches_request(None, 42));
        assert!(!ack_matches_request(Some(43), 42));
    }

    #[test]
    fn pid_change_unlatches_death() {
        let mut st = ClientState::new();
        st.note_pid(111);
        st.death_latched = true;
        st.armed = false;
        st.awaiting_ack = true;
        st.alert_request_id = Some(50);
        st.retry_pending = true;
        st.attempts = 3;
        st.next_retry = Some(Instant::now() + Duration::from_secs(20));
        st.last_alert_at = Some(Instant::now());
        st.disconnect_seen_streak = 1;
        st.disconnect_armed = false;
        st.disconnect_awaiting = true;
        st.disconnect_request_id = Some(51);
        st.disconnect_retry_pending = true;
        st.note_pid(222);
        assert!(
            !st.death_latched,
            "смена PID (персонаж/окно) снимает защёлку"
        );
        assert_eq!(
            st.disconnect_seen_streak, 0,
            "смена PID сбрасывает серию обнаружения дисконнекта"
        );
        assert!(st.armed, "новый PID должен получить взвод смерти");
        assert!(!st.awaiting_ack && st.alert_request_id.is_none());
        assert!(!st.retry_pending && st.attempts == 0 && st.next_retry.is_none());
        assert!(
            st.last_alert_at.is_none(),
            "cooldown старого PID не переносится"
        );
        assert!(st.disconnect_armed);
        assert!(!st.disconnect_awaiting && st.disconnect_request_id.is_none());
        assert!(!st.disconnect_retry_pending && st.disconnect_next_retry.is_none());
        st.death_latched = true;
        st.note_pid(222);
        assert!(st.death_latched, "тот же PID защёлку держит");
    }

    #[test]
    fn pid_change_resets_killer_ocr_retry_state_for_new_client() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.last_pid = 100;
        st.killer_ocr_started = true;
        st.killer_ocr_pending = Some(KillerOcrPending {
            request_id: 7,
            pid: 100,
        });
        st.killer_ocr_started_at = Some(now);
        st.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        st.killer_ocr_attempts = KILLER_OCR_MAX_ATTEMPTS;

        st.note_pid(200);

        assert!(!st.killer_ocr_started);
        assert!(st.killer_ocr_pending.is_none());
        assert!(st.killer_ocr_started_at.is_none());
        assert!(st.killer_ocr_retry_at.is_none());
        assert_eq!(st.killer_ocr_attempts, 0);
        assert!(killer_ocr_attempt_due(&st, now));
    }

    #[test]
    fn interval_suppresses_second_alert() {
        let now = Instant::now();
        assert!(!alert_interval_suppressed(None, now, 300));
        assert!(alert_interval_suppressed(Some(now), now, 300));
        assert!(alert_interval_suppressed(
            Some(now - Duration::from_secs(299)),
            now,
            300
        ));
        assert!(!alert_interval_suppressed(
            Some(now - Duration::from_secs(300)),
            now,
            300
        ));
    }

    #[test]
    fn delivery_retry_bypasses_new_alert_minimum_interval() {
        assert!(should_suppress_for_min_interval(true, false));
        assert!(!should_suppress_for_min_interval(true, true));
        assert!(!should_suppress_for_min_interval(false, false));
    }

    #[test]
    fn client_alert_intervals_are_independent() {
        let now = Instant::now();
        let mut client_a = ClientState::new();
        let client_b = ClientState::new();
        client_a.last_alert_at = Some(now);

        assert!(alert_interval_suppressed(client_a.last_alert_at, now, 300));
        assert!(!alert_interval_suppressed(client_b.last_alert_at, now, 300));
    }

    #[test]
    fn death_due_now_only_checks_the_requested_window() {
        let hwnd_a = 1;
        let hwnd_b = 2;
        let mut client_a = ClientState::new();
        client_a.low_streak = CONFIRM_SCANS - 1;
        let client_b = ClientState::new();
        let states = HashMap::from([(hwnd_a, client_a), (hwnd_b, client_b)]);

        assert!(death_due_now(&states, hwnd_a), "взведённое окно A готово");
        assert!(
            !death_due_now(&states, hwnd_b),
            "окно B не должно объединяться"
        );
    }

    #[test]
    fn only_unreported_disconnects_can_be_merged_into_live_alerts() {
        let mut st = ClientState::new();
        assert!(disconnect_unreported(&st), "fresh trigger is unreported");

        st.disconnect_armed = false;
        st.disconnect_awaiting = true;
        assert!(
            !disconnect_unreported(&st),
            "an independently queued disconnect must not be merged again"
        );

        st.disconnect_awaiting = false;
        assert!(
            !disconnect_unreported(&st),
            "a delivered/disarmed disconnect must not be labelled as new"
        );

        st.disconnect_retry_pending = true;
        assert!(
            disconnect_unreported(&st),
            "a failed, not-yet-due disconnect retry may be subsumed by LiveAlert"
        );
    }

    #[test]
    fn disconnect_seen_after_resurrection_ocr_was_queued_is_preserved() {
        let mut st = ClientState::new();
        st.resurrection_in_flight = true;
        st.resurrection_disc_seen = false;

        record_disconnect_while_resurrection_pending(&mut st, true);
        assert!(st.resurrection_disc_seen);
        assert!(st.resurrection_in_flight);
        assert!(
            st.disconnect_armed,
            "standalone trigger remains armed until LiveAlert"
        );

        // Отсутствие диалога в последующих сканах не стирает факт события,
        // уже замеченного во время ожидания OCR.
        record_disconnect_while_resurrection_pending(&mut st, false);
        assert!(st.resurrection_disc_seen);
    }

    #[test]
    fn disconnect_seen_without_resurrection_request_is_not_latched_for_death() {
        let mut st = ClientState::new();
        record_disconnect_while_resurrection_pending(&mut st, true);
        assert!(!st.resurrection_disc_seen);
        assert!(!st.disconnect_merge_pending);
    }

    #[test]
    fn disconnect_is_consumed_only_when_live_alert_is_prepared() {
        let mut st = ClientState::new();
        st.disconnect_armed = true;
        st.disconnect_seen_streak = CONFIRM_SCANS;

        // Пока смерть только проверяется OCR, отдельное состояние не теряется.
        assert!(!st.disconnect_merge_pending);
        assert!(st.disconnect_armed);

        // Как только подтверждённая смерть формирует LiveAlert, событие
        // объединяется, а самостоятельная отправка отключается.
        assert!(prepare_disconnect_for_live_alert(&mut st, true));
        assert!(st.disconnect_merge_pending);
        assert!(!st.disconnect_armed);

        // Если очередь не приняла запрос, повтор LiveAlert всё ещё несёт
        // маркер даже когда окно дисконнекта уже исчезло.
        assert!(prepare_disconnect_for_live_alert(&mut st, false));
    }

    #[test]
    fn false_death_without_disconnect_merge_keeps_standalone_trigger_armed() {
        let mut st = ClientState::new();
        st.disconnect_armed = true;

        // Обычная проверка OCR/ожидание смерти не формирует LiveAlert.
        assert!(!prepare_disconnect_for_live_alert(&mut st, false));
        assert!(st.disconnect_armed);
        assert!(!st.disconnect_merge_pending);
    }

    #[test]
    fn merged_disconnect_is_consumed_and_cannot_fire_again() {
        let mut st = ClientState::new();
        st.disconnect_armed = true;
        st.disconnect_seen_streak = CONFIRM_SCANS;
        st.disconnect_retry_pending = true;
        st.disconnect_attempts = 2;
        st.disconnect_next_retry = Some(Instant::now());
        st.disconnect_last_error = Some("previous failure".into());

        st.consume_disconnect_into_death();

        assert!(!st.disconnect_armed);
        assert!(!st.disconnect_retry_pending);
        assert!(st.disconnect_request_id.is_none());
        assert_eq!(st.disconnect_attempts, 0);
        assert!(st.disconnect_next_retry.is_none());
        assert!(st.disconnect_last_error.is_none());
        assert!(st.disconnect_merge_pending);

        // Пока окно продолжает быть видимым, подтверждённый повторный
        // запуск автономного дисконнект-уведомления невозможен.
        assert!(st.track_disconnect_seen(true));
        assert!(!st.disconnect_armed && !st.disconnect_retry_pending);
    }

    #[test]
    fn disconnect_delivery_retry_bypasses_minimum_alert_interval() {
        assert!(should_suppress_for_min_interval(true, false));
        assert!(!should_suppress_for_min_interval(true, true));
    }

    #[test]
    fn first_disconnect_after_live_alert_bypasses_global_cooldown() {
        let after_live = should_suppress_disconnect_for_min_interval(
            true,
            false,
            true,
        );
        let after_disconnect = should_suppress_disconnect_for_min_interval(
            true,
            false,
            false,
        );
        let retry = should_suppress_disconnect_for_min_interval(
            true,
            true,
            false,
        );
        let outside_cooldown = should_suppress_disconnect_for_min_interval(
            false,
            false,
            false,
        );
        assert!(!after_live);
        assert!(after_disconnect);
        assert!(!retry);
        assert!(!outside_cooldown);

        let now = Instant::now();
        let mut st = ClientState::new();
        st.mark_live_alert_delivered(now);
        assert!(st.last_alert_was_live);
        let later = now + Duration::from_secs(1);
        st.mark_disconnect_delivered(later);
        assert!(!st.last_alert_was_live);
    }

    #[test]
    fn merged_disconnect_marker_survives_retry_and_clears_after_success() {
        let mut st = ClientState::new();
        st.consume_disconnect_into_death();

        // Ошибка доставки оставляет отметку для повторного LiveAlert.
        st.retry_pending = true;
        assert!(st.disconnect_merge_pending);

        // Только успешная доставка основного уведомления очищает отметку.
        st.mark_live_alert_delivered(Instant::now());
        assert!(!st.disconnect_merge_pending);
        assert!(st.last_alert_at.is_some());
    }

    #[test]
    fn disconnect_detector_runs_immediately_then_once_per_second() {
        let start = Instant::now();
        assert!(should_scan_disconnect_now(None, start));
        assert!(!should_scan_disconnect_now(
            Some(start),
            start + Duration::from_millis(999)
        ));
        assert!(should_scan_disconnect_now(
            Some(start),
            start + Duration::from_secs(1)
        ));
        assert!(should_scan_disconnect_now(
            Some(start),
            start + Duration::from_millis(1500)
        ));
    }

    #[test]
    fn cached_disconnect_is_kept_only_while_window_and_alert_are_pending() {
        let mut state = ClientState::new();
        state.disconnect_armed = true;
        let mut states = HashMap::from([(7, state)]);
        let current_hwnds = HashSet::from([7]);
        let mut seen = HashSet::from([7, 8]);

        retain_unreported_disconnects(&mut seen, &current_hwnds, &states);
        assert_eq!(seen, HashSet::from([7]));

        states.get_mut(&7).unwrap().disconnect_awaiting = true;
        retain_unreported_disconnects(&mut seen, &current_hwnds, &states);
        assert!(seen.is_empty());
    }

    #[test]
    fn disconnect_requires_two_consecutive_scans() {
        let mut st = ClientState::new();
        assert!(
            !st.track_disconnect_seen(true),
            "после одного скана тревогу не отправляем"
        );
        assert_eq!(st.disconnect_seen_streak, 1);
        assert!(
            st.track_disconnect_seen(true),
            "после двух подряд сканов окно подтверждено"
        );
        assert_eq!(st.disconnect_seen_streak, 2);
        assert!(
            !st.track_disconnect_seen(false),
            "пропуск сбрасывает серию и подтверждение"
        );
        assert_eq!(st.disconnect_seen_streak, 0);

        st.track_disconnect_seen(true);
        st.rearm_disconnect();
        assert_eq!(
            st.disconnect_seen_streak, 0,
            "перевзвод сбрасывает серию обнаружения"
        );
    }

    #[test]
    fn death_and_disconnect_same_scan_produce_one_message() {
        let merged = merged_death_text(0.0, 6088, true, None);
        assert!(merged.contains("погиб"), "смерть должна быть в подписи");
        assert!(
            merged.contains("Переподключение"),
            "окно дисконнекта объединяется в ту же подпись"
        );
        let plain = merged_death_text(0.0, 6088, false, None);
        assert!(
            !plain.contains("Переподключение"),
            "без окна дисконнекта подпись остаётся обычной"
        );
    }

    #[test]
    fn killer_line_inserted_between_hp_and_pid() {
        let with_killer = merged_death_text(0.0, 6088, false, Some("Барон Сир"));
        assert!(
            with_killer.contains("HP: 0%\nУбийца: Барон Сир\nКлиент L2 PID 6088"),
            "строка «Убийца» стоит сразу после HP и до строки PID"
        );
        let without = merged_death_text(0.0, 6088, false, None);
        assert!(
            !without.contains("Убийца"),
            "без имени убийцы сообщение остаётся прежним"
        );
        // Ветка «HP ниже 15%» (не смерть): тот же порядок строк.
        let low_hp = merged_death_text(10.0, 6088, false, Some("Ghost Archer"));
        assert!(low_hp.contains("HP: 10.0% (порог 15%)\nУбийца: Ghost Archer\nКлиент L2"));
    }

    #[test]
    fn killer_followup_ack_retries_exact_pending_text_and_ignores_stale_ids() {
        let now = Instant::now();
        let mut st = ClientState::new();
        let text = "Убийца: Барон Сир (клиент L2 PID 6088)".to_string();
        st.killer_followup_pending = Some(KillerFollowUpPending {
            text: text.clone(),
            created: now,
            request_id: Some(41),
            attempts: 1,
            next_retry: None,
        });

        assert!(!st.apply_killer_followup_ack(40, false, true, None, now));
        assert_eq!(
            st.killer_followup_pending.as_ref().unwrap().request_id,
            Some(41),
            "stale ACK must not change the active request"
        );

        assert!(st.apply_killer_followup_ack(41, false, true, Some(30), now));
        let pending = st.killer_followup_pending.as_ref().unwrap();
        assert_eq!(pending.text, text, "retry keeps the exact recognized text");
        assert!(pending.request_id.is_none());
        assert_eq!(pending.attempts, 1);
        assert_eq!(pending.next_retry, Some(now + Duration::from_secs(30)));

        // Успешная доставка очищает pending; поздние повторы уже не проходят.
        st.killer_followup_pending.as_mut().unwrap().request_id = Some(42);
        st.killer_followup_pending.as_mut().unwrap().attempts = 2;
        assert!(st.apply_killer_followup_ack(42, true, false, None, now + Duration::from_secs(30)));
        assert!(st.killer_followup_pending.is_none());
        assert!(!st.apply_killer_followup_ack(42, true, false, None, now));
    }

    #[test]
    fn killer_followup_queue_wait_does_not_spend_send_attempts_and_expires() {
        let created = Instant::now();
        let pending = KillerFollowUpPending {
            text: "Убийца: Test".into(),
            created,
            request_id: None,
            attempts: 0,
            next_retry: Some(created + KILLER_FOLLOWUP_RETRY_INTERVAL),
        };
        assert_eq!(pending.attempts, 0, "queue full is not a network send");
        assert!(!killer_followup_expired(
            &pending,
            created + KILLER_FOLLOWUP_TTL - Duration::from_nanos(1)
        ));
        assert!(killer_followup_expired(
            &pending,
            created + KILLER_FOLLOWUP_TTL
        ));
        assert!(killer_followup_expired(
            &pending,
            created + KILLER_FOLLOWUP_TTL + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn killer_followup_retry_stops_after_maximum_attempts() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.killer_followup_pending = Some(KillerFollowUpPending {
            text: "Убийца: Test".into(),
            created: now,
            request_id: Some(99),
            attempts: KILLER_FOLLOWUP_MAX_ATTEMPTS,
            next_retry: None,
        });

        assert!(st.apply_killer_followup_ack(99, false, true, None, now));
        assert!(st.killer_followup_pending.is_none());
    }

    #[test]
    fn killer_follow_up_message_has_expected_format() {
        assert_eq!(
            killer_follow_up_text("Барон Сир", 6088),
            "Убийца: Барон Сир (клиент L2 PID 6088)"
        );
    }

    #[test]
    fn killer_response_is_ignored_when_pid_changes() {
        assert!(killer_response_matches(Some(7), 7, 6088, Some(6088)));
        assert!(!killer_response_matches(Some(7), 7, 6088, Some(9001)));
        assert!(!killer_response_matches(Some(7), 7, 6088, None));
    }

    #[test]
    fn stale_killer_response_after_window_close_releases_retry_state() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.last_pid = 6088;
        st.killer_ocr_started = true;
        st.killer_ocr_pending = None;
        st.killer_ocr_started_at = None;

        assert!(st.release_killer_ocr_after_missing_window(6088, None, now));
        assert!(!st.killer_ocr_started);
        assert!(st.killer_ocr_pending.is_none());
        assert_eq!(
            st.killer_ocr_retry_at,
            Some(now + KILLER_OCR_RETRY_INTERVAL)
        );
        assert!(killer_ocr_attempt_due(&st, now + KILLER_OCR_RETRY_INTERVAL));

        // Живое окно с тем же PID не отменяет результат; другой PID будет
        // очищен обычным note_pid() в следующем scan_once().
        let mut visible = ClientState::new();
        visible.last_pid = 6088;
        visible.killer_ocr_started = true;
        assert!(!visible.release_killer_ocr_after_missing_window(6088, Some(6088), now));
        assert!(visible.killer_ocr_started);

        let mut replaced = ClientState::new();
        replaced.last_pid = 9001;
        replaced.killer_ocr_started = true;
        assert!(!replaced.release_killer_ocr_after_missing_window(6088, None, now));
        assert!(replaced.killer_ocr_started);
    }

    #[test]
    fn temporary_window_loss_releases_only_in_flight_killer_ocr() {
        let now = Instant::now();
        let mut pending = ClientState::new();
        pending.killer_ocr_started = true;
        pending.killer_ocr_pending = Some(KillerOcrPending {
            request_id: 17,
            pid: 6088,
        });
        pending.killer_ocr_started_at = Some(now);
        pending.killer_ocr_attempts = 1;

        assert!(pending.cancel_killer_ocr_if_pending(now));
        assert!(!pending.killer_ocr_started);
        assert!(pending.killer_ocr_pending.is_none());
        assert!(pending.killer_ocr_started_at.is_none());
        assert_eq!(
            pending.killer_ocr_retry_at,
            Some(now + KILLER_OCR_RETRY_INTERVAL)
        );
        assert_eq!(pending.killer_ocr_attempts, 1);

        // Если OCR уже завершился, pending отсутствует, но started остаётся
        // true — это состояние нельзя сбрасывать, иначе возможен дубль follow-up.
        let mut completed = ClientState::new();
        completed.killer_ocr_started = true;
        completed.killer_ocr_attempts = 1;
        assert!(!completed.cancel_killer_ocr_if_pending(now));
        assert!(completed.killer_ocr_started);
        assert_eq!(completed.killer_ocr_attempts, 1);
    }

    #[test]
    fn killer_ocr_timeout_clears_stuck_pending() {
        let started = Instant::now();
        let mut st = ClientState::new();

        // «Зависший» OCR: превышен фактический таймаут Killer.
        st.killer_ocr_started = true;
        st.killer_ocr_pending = Some(KillerOcrPending {
            request_id: 7,
            pid: 6088,
        });
        st.killer_ocr_started_at = Some(started);
        assert!(
            st.expire_killer_ocr_timeout(started + KILLER_OCR_TIMEOUT + Duration::from_secs(1)),
            "запрос, зависший дольше таймаута, должен сбрасываться"
        );
        assert!(st.killer_ocr_pending.is_none(), "отложенный запрос очищен");
        assert!(!st.killer_ocr_started, "флаг запуска OCR снят");
        assert!(st.killer_ocr_started_at.is_none(), "время старта очищено");
        assert_eq!(
            st.killer_ocr_retry_at,
            Some(started + KILLER_OCR_TIMEOUT + Duration::from_secs(1) + KILLER_OCR_RETRY_INTERVAL)
        );

        // Свежий запрос (меньше таймаута) не трогается; ровно KILLER_OCR_TIMEOUT —
        // это ещё не «больше таймаута».
        st.killer_ocr_started = true;
        st.killer_ocr_pending = Some(KillerOcrPending {
            request_id: 8,
            pid: 6088,
        });
        st.killer_ocr_started_at = Some(started);
        assert!(!st.expire_killer_ocr_timeout(started + Duration::from_secs(4)));
        assert!(!st.expire_killer_ocr_timeout(started + KILLER_OCR_TIMEOUT));
        assert!(st.killer_ocr_pending.is_some(), "свежий запрос не сброшен");
        assert!(st.expire_killer_ocr_timeout(started + KILLER_OCR_TIMEOUT + Duration::from_secs(1)));
        assert!(st.killer_ocr_pending.is_none());

        // Без времени старта сравнивать не с чем — таймаут не срабатывает.
        let mut st2 = ClientState::new();
        st2.killer_ocr_pending = Some(KillerOcrPending {
            request_id: 9,
            pid: 6089,
        });
        assert!(!st2.expire_killer_ocr_timeout(started + Duration::from_secs(100)));

        // Без отложенного запроса таймаут не срабатывает.
        let mut st3 = ClientState::new();
        st3.killer_ocr_started_at = Some(started);
        assert!(!st3.expire_killer_ocr_timeout(started + Duration::from_secs(100)));
    }

    #[test]
    fn killer_ocr_capture_failures_stop_after_bounded_attempts() {
        let start = Instant::now();
        let mut st = ClientState::new();
        for attempt in 0..KILLER_OCR_MAX_ATTEMPTS {
            let now = start + Duration::from_secs(u64::from(attempt) * 3);
            assert!(killer_ocr_attempt_due(&st, now));
            schedule_killer_ocr_retry(&mut st, now);
            assert!(!killer_ocr_attempt_due(&st, now + Duration::from_secs(1)));
            if attempt + 1 < KILLER_OCR_MAX_ATTEMPTS {
                assert!(killer_ocr_attempt_due(&st, now + KILLER_OCR_RETRY_INTERVAL));
            } else {
                assert!(!killer_ocr_attempt_due(
                    &st,
                    now + KILLER_OCR_RETRY_INTERVAL
                ));
            }
        }
        assert_eq!(st.killer_ocr_attempts, KILLER_OCR_MAX_ATTEMPTS);
    }

    #[test]
    fn successful_ocr_without_killer_schedules_bounded_retries() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.killer_ocr_started = true;
        st.killer_ocr_attempts = 1;

        assert!(schedule_killer_ocr_result_retry(&mut st, now));
        assert!(!st.killer_ocr_started);
        assert!(st.killer_ocr_pending.is_none());
        assert_eq!(
            st.killer_ocr_retry_at,
            Some(now + KILLER_OCR_RETRY_INTERVAL)
        );
        assert!(!killer_ocr_attempt_due(
            &st,
            now + KILLER_OCR_RETRY_INTERVAL - Duration::from_millis(1)
        ));
        assert!(killer_ocr_attempt_due(&st, now + KILLER_OCR_RETRY_INTERVAL));

        // После последней разрешённой попытки повтор уже не планируется.
        st.killer_ocr_started = true;
        st.killer_ocr_attempts = KILLER_OCR_MAX_ATTEMPTS;
        assert!(!schedule_killer_ocr_result_retry(
            &mut st,
            now + Duration::from_secs(10)
        ));
        assert!(st.killer_ocr_started);
        assert!(st.killer_ocr_retry_at.is_none());
        assert!(!killer_ocr_attempt_due(&st, now + Duration::from_secs(10)));
    }

    #[test]
    fn killer_ocr_queue_retry_is_bounded_and_respects_backoff() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.killer_ocr_retry_at = Some(now + KILLER_OCR_RETRY_INTERVAL);
        assert!(!killer_ocr_attempt_due(&st, now));
        assert!(killer_ocr_attempt_due(&st, now + KILLER_OCR_RETRY_INTERVAL));
        st.killer_ocr_attempts = KILLER_OCR_MAX_ATTEMPTS;
        assert!(!killer_ocr_attempt_due(&st, now + Duration::from_secs(30)));
        st.killer_ocr_attempts = 0;
        st.killer_ocr_started = true;
        assert!(!killer_ocr_attempt_due(&st, now + Duration::from_secs(30)));
    }

    #[test]
    fn ocr_dispatcher_starts_and_exits_when_request_channel_closes() {
        let (request_tx, request_rx) = mpsc::sync_channel(OCR_CHANNEL_CAPACITY);
        let (response_tx, response_rx) = mpsc::channel();

        let worker = spawn_ocr_worker(request_rx, response_tx)
            .expect("OCR dispatcher should start on the test runner");
        drop(request_tx);

        worker
            .join()
            .expect("OCR dispatcher should exit without panicking");
        assert!(
            matches!(
                response_rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ),
            "response channel should close after the worker exits"
        );
    }

    #[test]
    fn ocr_worker_loop_times_out_hung_request_and_keeps_serving() {
        let (req_tx, req_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            // Resurrection-запросы «висят» (спят дольше таймаута),
            // остальные обрабатываются сразу.
            ocr_worker_loop(
                req_rx,
                resp_tx,
                Duration::from_millis(100),
                |request| match request {
                    OcrRequest::Resurrection {
                        hwnd, request_id, ..
                    } => {
                        std::thread::sleep(Duration::from_millis(500));
                        OcrResponse::Resurrection {
                            hwnd,
                            request_id,
                            confirmed: true,
                            error: None,
                        }
                    }
                    other => process_ocr_request(other),
                },
            );
        });

        // Зависший запрос: воркер не ждёт дольше 100 мс и отдаёт ответ с ошибкой.
        req_tx
            .send(OcrRequest::Resurrection {
                hwnd: 7,
                request_id: 700,
                bgra: vec![0u8; 16],
                w: 2,
                h: 2,
                lang: "auto".into(),
            })
            .unwrap();
        match resp_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ответ с ошибкой должен прийти за 2 с")
        {
            OcrResponse::Resurrection {
                hwnd,
                request_id,
                confirmed,
                error,
            } => {
                assert_eq!(hwnd, 7);
                assert_eq!(request_id, 700);
                assert!(!confirmed, "зависший запрос не подтверждён");
                let err = error.expect("ошибка должна быть");
                assert!(err.contains("завис"), "сообщение таймаута: {err}");
            }
            _ => panic!("ожидался ответ с ошибкой Resurrection"),
        }

        // Следующий запрос обрабатывается сразу — воркер не заблокирован.
        req_tx
            .send(OcrRequest::Killer {
                hwnd: 8,
                request_id: 42,
                bgra: vec![0u8; 16],
                w: 2,
                h: 2,
                lang: "auto".into(),
            })
            .unwrap();
        match resp_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("воркер должен продолжить обработку")
        {
            OcrResponse::Killer {
                hwnd,
                request_id,
                name,
                reason,
            } => {
                assert_eq!(hwnd, 8);
                assert_eq!(request_id, 42);
                assert!(name.is_none());
                assert!(
                    reason.is_some(),
                    "крошечный кадр — причина, почему убийца не найден"
                );
            }
            _ => panic!("ожидался ответ Killer"),
        }

        drop(req_tx);
        worker
            .join()
            .expect("поток воркера должен завершиться штатно");
    }

    #[test]
    fn ocr_pool_reserves_a_slot_for_resurrection() {
        let (req_tx, req_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            // Три non-critical задачи занимают доступные им слоты, а четвёртый
            // остаётся зарезервированным под проверку смерти.
            ocr_worker_loop(req_rx, resp_tx, Duration::from_secs(3), move |request| {
                let kind = match &request {
                    OcrRequest::Resurrection { .. } => "resurrection",
                    OcrRequest::Killer { .. } => "killer",
                    OcrRequest::Test { .. } => "test",
                };
                let _ = started_tx.send(kind);
                std::thread::sleep(Duration::from_millis(700));
                ocr_error_response(&ocr_request_meta(&request), "synthetic completion", 0)
            });
        });

        for i in 0..3 {
            req_tx
                .send(OcrRequest::Test {
                    bgra: vec![0; 16],
                    w: 2,
                    h: 2,
                    lang: format!("test-{i}"),
                })
                .unwrap();
        }
        // Дожидаемся фактического старта всех трёх фоновых задач.
        for _ in 0..3 {
            assert_eq!(
                started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                "test"
            );
        }

        // Test оказывается в очереди первым, но Resurrection должен стартовать
        // следующим в зарезервированном четвёртом слоте.
        req_tx
            .send(OcrRequest::Test {
                bgra: vec![0; 16],
                w: 2,
                h: 2,
                lang: "queued-test".into(),
            })
            .unwrap();
        req_tx
            .send(OcrRequest::Resurrection {
                hwnd: 77,
                request_id: 770,
                bgra: vec![0; 16],
                w: 2,
                h: 2,
                lang: "auto".into(),
            })
            .unwrap();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "resurrection"
        );

        drop(req_tx);
        while resp_rx.recv_timeout(Duration::from_secs(3)).is_ok() {}
        worker
            .join()
            .expect("поток воркера должен завершиться штатно");
    }

    #[test]
    fn ocr_request_priority_orders_resurrection_before_background_work() {
        let mut requests = [
            OcrRequest::Test {
                bgra: vec![],
                w: 0,
                h: 0,
                lang: "auto".into(),
            },
            OcrRequest::Killer {
                hwnd: 1,
                request_id: 1,
                bgra: vec![],
                w: 0,
                h: 0,
                lang: "auto".into(),
            },
            OcrRequest::Resurrection {
                hwnd: 2,
                request_id: 22,
                bgra: vec![],
                w: 0,
                h: 0,
                lang: "auto".into(),
            },
        ];
        requests.sort_by_key(ocr_request_priority);
        assert!(matches!(&requests[0], OcrRequest::Resurrection { .. }));
        assert!(matches!(&requests[1], OcrRequest::Killer { .. }));
        assert!(matches!(&requests[2], OcrRequest::Test { .. }));
    }

    #[test]
    fn ocr_error_response_builds_variants_for_all_kinds() {
        let res = OcrRequest::Resurrection {
            hwnd: 1,
            request_id: 11,
            bgra: vec![],
            w: 0,
            h: 0,
            lang: "auto".into(),
        };
        let meta = ocr_request_meta(&res);
        match ocr_error_response(&meta, "boom", 5) {
            OcrResponse::Resurrection {
                hwnd,
                request_id,
                confirmed,
                error,
            } => {
                assert_eq!(hwnd, 1);
                assert_eq!(request_id, 11);
                assert!(!confirmed);
                assert_eq!(error.as_deref(), Some("boom"));
            }
            _ => panic!("ожидался Resurrection"),
        }

        let kil = OcrRequest::Killer {
            hwnd: 2,
            request_id: 9,
            bgra: vec![],
            w: 0,
            h: 0,
            lang: "auto".into(),
        };
        let meta = ocr_request_meta(&kil);
        match ocr_error_response(&meta, "bang", 0) {
            OcrResponse::Killer {
                hwnd,
                request_id,
                name,
                reason,
            } => {
                assert_eq!(hwnd, 2);
                assert_eq!(request_id, 9);
                assert!(name.is_none());
                assert_eq!(reason.as_deref(), Some("bang"));
            }
            _ => panic!("ожидался Killer"),
        }

        let t_req = OcrRequest::Test {
            bgra: vec![],
            w: 0,
            h: 0,
            lang: "auto".into(),
        };
        let meta = ocr_request_meta(&t_req);
        match ocr_error_response(&meta, "tick", 7) {
            OcrResponse::Test { result, millis } => {
                assert!(result.is_err());
                assert_eq!(millis, 7);
            }
            _ => panic!("ожидался Test"),
        }
    }

    #[test]
    fn resurrection_timeout_fails_open_when_worker_stuck() {
        let started = Instant::now();
        let mut st = ClientState::new();
        st.resurrection_in_flight = true;
        st.resurrection_started_at = Some(started);

        // В пределах таймаута и ровно на границе — не зависла.
        assert!(!st.resurrection_check_stuck(started + Duration::from_secs(14)));
        assert!(!st.resurrection_check_stuck(started + RESURRECTION_TIMEOUT));
        // Ответа нет дольше таймаута — зависла: тревога должна отпустить.
        assert!(
            st.resurrection_check_stuck(started + RESURRECTION_TIMEOUT + Duration::from_secs(1)),
            "зависший воркер должен отпускать тревогу (fail-open)"
        );

        // Сброс (восстановление HP / смена PID / закрытие окна) снимает
        // зависание и считает поздний ответ устаревшим.
        st.resurrection_request_id = Some(41);
        st.reset_resurrection_in_flight();
        assert!(!st.resurrection_check_stuck(started + Duration::from_secs(100)));
        assert!(st.resurrection_request_id.is_none());
        assert!(!resurrection_response_matches(&st, 41));

        // Без времени старта зависание определить нельзя.
        let mut st2 = ClientState::new();
        st2.resurrection_in_flight = true;
        assert!(!st2.resurrection_check_stuck(started + Duration::from_secs(100)));
    }

    #[test]
    fn retry_after_delivery_failure_can_bypass_death_latch_once_due() {
        let st = ClientState {
            death_latched: true,
            retry_pending: true,
            ..ClientState::new()
        };
        assert!(!death_latch_allows_attempt(st.death_latched, false));
        assert!(death_latch_allows_attempt(st.death_latched, true));
    }

    #[test]
    fn resurrection_response_id_rejects_out_of_order_stale_results() {
        let mut st = ClientState::new();
        st.resurrection_in_flight = true;
        st.resurrection_request_id = Some(2);
        assert!(!resurrection_response_matches(&st, 1));
        assert!(resurrection_response_matches(&st, 2));
        st.reset_resurrection_in_flight();
        assert!(!resurrection_response_matches(&st, 2));
    }

    #[test]
    fn death_state_due_blocked_by_hold_latch_and_awaiting() {
        let mut st = ClientState::new();
        st.armed = true;
        assert!(
            death_state_due(&st),
            "взвод без защёлки — смерть к отправке"
        );
        st.death_latched = true;
        assert!(!death_state_due(&st), "защёлка блокирует новую тревогу");
        st.retry_pending = true;
        assert!(
            death_state_due(&st),
            "назначенный повтор должен объединяться с новым дисконнектом, а не создавать дубликат"
        );
        st.retry_pending = false;
        st.death_latched = false;
        st.death_hold = true;
        assert!(
            !death_state_due(&st),
            "удержание без окна «Воскрешение» блокирует отправку и слияние"
        );
        st.death_hold = false;
        st.awaiting_ack = true;
        assert!(!death_state_due(&st), "ожидание ответа Telegram блокирует");
    }

    #[test]
    fn death_hold_resets_on_recovery_rearm_and_pid_change() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        // Восстановление HP снимает удержание и таймер.
        st.track_hp(40.0);
        assert!(!st.death_hold, "восстановление HP снимает удержание");
        assert!(
            !st.resurrection_in_flight,
            "восстановление HP сбрасывает OCR-запрос"
        );
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "восстановление HP сбрасывает счётчик ошибок OCR"
        );
        assert!(
            st.resurrection_check_at.is_none(),
            "таймер снят вместе с удержанием"
        );
        // Перевзвод тоже снимает.
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        st.rearm();
        assert!(
            !st.death_hold && st.resurrection_check_at.is_none(),
            "rearm снимает удержание"
        );
        assert!(!st.resurrection_in_flight, "rearm сбрасывает OCR-запрос");
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "rearm сбрасывает счётчик ошибок OCR"
        );
        // Смена PID снимает.
        st.note_pid(111);
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        st.note_pid(222);
        assert!(
            !st.death_hold,
            "смена PID (персонаж/окно) снимает удержание"
        );
        assert!(
            !st.resurrection_in_flight,
            "смена PID сбрасывает OCR-запрос"
        );
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "смена PID сбрасывает счётчик ошибок OCR"
        );
    }

    #[test]
    fn unobservable_resurrection_capture_holds_alert_without_spending_error_budget() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.resurrection_fail_streak = RESURRECTION_FAIL_OPEN - 1;
        st.resurrection_fail_open = false;

        hold_resurrection_for_unobservable_capture(&mut st, now);

        assert!(st.death_hold);
        assert_eq!(st.resurrection_fail_streak, 0);
        assert!(!st.resurrection_fail_open);
        assert_eq!(st.resurrection_check_at, Some(now + RESURRECTION_RECHECK));

        // Следующая настоящая ошибка начинает новую серию и сама по себе
        // не вызывает fail-open.
        assert!(!apply_resurrection_result(
            &mut st,
            Err(()),
            Some("synthetic OCR error"),
            0.0,
            now + RESURRECTION_RECHECK,
        ));
        assert_eq!(st.resurrection_fail_streak, 1);
        assert!(st.death_hold);
    }

    #[test]
    fn resurrection_response_action_handles_confirmed_and_fail_open() {
        assert_eq!(
            resurrection_response_action(Ok(true), 4),
            ResurrectionAction::Confirmed
        );
        assert_eq!(
            resurrection_response_action(Ok(false), 4),
            ResurrectionAction::NotConfirmed,
            "успешный OCR без окна не должен расходовать лимит ошибок"
        );
        assert_eq!(
            resurrection_response_action(Err(()), 0),
            ResurrectionAction::Hold(1)
        );
        assert_eq!(
            resurrection_response_action(Err(()), RESURRECTION_FAIL_OPEN - 1),
            ResurrectionAction::FailOpen
        );
    }

    #[test]
    fn repeated_successful_ocr_without_resurrection_window_never_fails_open() {
        let start = Instant::now();
        let mut st = ClientState::new();

        for attempt in 0..(RESURRECTION_FAIL_OPEN * 3) {
            let now = start + Duration::from_secs(u64::from(attempt));
            assert!(
                !apply_resurrection_result(&mut st, Ok(false), None, 0.0, now),
                "absence of the dialog must keep the alert on hold"
            );
            assert!(st.death_hold);
            assert_eq!(st.resurrection_fail_streak, 0);
            assert!(!st.resurrection_fail_open);
            assert_eq!(st.resurrection_check_at, Some(now + RESURRECTION_RECHECK));
        }
    }

    #[test]
    fn only_consecutive_ocr_errors_trigger_resurrection_fail_open() {
        let now = Instant::now();
        let mut st = ClientState::new();

        for error_count in 1..RESURRECTION_FAIL_OPEN {
            assert!(!apply_resurrection_result(
                &mut st,
                Err(()),
                Some("synthetic OCR error"),
                0.0,
                now + Duration::from_secs(u64::from(error_count)),
            ));
            assert_eq!(st.resurrection_fail_streak, error_count);
        }

        // Один успешный отрицательный ответ сбрасывает серию ошибок.
        assert!(!apply_resurrection_result(
            &mut st,
            Ok(false),
            None,
            0.0,
            now + Duration::from_secs(10),
        ));
        assert_eq!(st.resurrection_fail_streak, 0);

        // Только новая серия из ПЯТИ реальных ошибок может активировать fail-open.
        for error_count in 1..=RESURRECTION_FAIL_OPEN {
            let should_send = apply_resurrection_result(
                &mut st,
                Err(()),
                Some("synthetic OCR error"),
                0.0,
                now + Duration::from_secs(10 + u64::from(error_count)),
            );
            assert_eq!(should_send, error_count == RESURRECTION_FAIL_OPEN);
        }
        assert!(st.resurrection_fail_open);
        assert!(!st.death_hold);
    }

    #[test]
    fn resurrection_check_throttled_during_hold() {
        let now = Instant::now();
        let mut st = ClientState::new();
        // Проверка ещё не шла — она должна пройти сразу.
        assert!(st.resurrection_check_due(now));
        // Удержание поставлено, следующая проверка через 1 с: на каждом
        // скане OCR не дёргаем, ждём истечения таймера.
        st.death_hold = true;
        st.resurrection_check_at = Some(now + Duration::from_millis(1000));
        assert!(
            !st.resurrection_check_due(now),
            "внутри интервала OCR пропускаем"
        );
        assert!(!st.resurrection_check_due(now + Duration::from_millis(500)));
        assert!(
            st.resurrection_check_due(now + Duration::from_millis(1000)),
            "по истечении интервала — время следующей проверки"
        );
        // Без удержания проверка идёт независимо от таймера.
        st.death_hold = false;
        assert!(st.resurrection_check_due(now));
    }
}
