//! Отправка сообщений в Telegram Bot API целиком из оперативной памяти.
//! Скриншот кодируется в JPEG в памяти и отправляется как multipart/form-data;
//! никакие временные файлы не создаются.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use serde_json::{json, Value};

use crate::monitor::UiEvent;
use crate::win;

static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Maximum number of Telegram requests waiting behind the single worker.
/// One additional request may be processed by the worker at any moment.
pub const TELEGRAM_QUEUE_CAPACITY: usize = 4;

/// Уникальный номер запроса для сопоставления ответа Telegram.
pub fn next_request_id() -> u64 {
    REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TgKind {
    /// Реальная тревога от монитора (с фото, если удалось снять экран).
    LiveAlert,
    /// Реальный дисконнект: окно «Переподключение» Lineage II.
    Disconnect,
    /// Дополнительное сообщение с результатом OCR убийцы.
    KillerFollowUp,
    /// Кнопка «Тест привязки к боту».
    TestTelegram,
    /// Кнопка «Тест смерти».
    TestDeath,
    /// Кнопка «Тест дисконнекта».
    TestDisconnect,
}

/// Полный кадр клиента L2 в BGRA (top-down), находящийся только в памяти.
#[derive(Clone)]
pub struct RawFrame {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

#[derive(Clone)]
pub struct TelegramRequest {
    pub id: u64,
    pub kind: TgKind,
    pub token: String,
    pub chat_id: String,
    pub text: String,
    pub notify_monitor: bool,
    pub client_key: Option<usize>,
    pub photo: Option<Arc<RawFrame>>,
    /// Абсолютный срок отправки. Просроченные ручные тесты отбрасываются
    /// в очереди; для обычных тревог срок не задаётся.
    pub expires_at: Option<Instant>,
}

fn request_is_expired(expires_at: Option<Instant>, now: Instant) -> bool {
    expires_at.is_some_and(|deadline| now >= deadline)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelegramQueueError {
    Full,
    Disconnected,
}

impl TelegramQueueError {
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Full => "Очередь Telegram заполнена. Повторите попытку позже.",
            Self::Disconnected => "Фоновый поток Telegram недоступен. Перезапустите программу.",
        }
    }
}

/// Неблокирующая постановка запроса в ограниченную очередь Telegram.
pub fn try_enqueue(
    tx: &mpsc::SyncSender<TelegramRequest>,
    request: TelegramRequest,
) -> Result<(), TelegramQueueError> {
    tx.try_send(request).map_err(|error| match error {
        mpsc::TrySendError::Full(_) => TelegramQueueError::Full,
        mpsc::TrySendError::Disconnected(_) => TelegramQueueError::Disconnected,
    })
}

#[derive(Clone, Debug)]
pub struct TelegramResult {
    pub id: u64,
    pub kind: TgKind,
    pub ok: bool,
    pub error: Option<String>,
    pub retry_after: Option<u64>,
    /// False for permanent API rejections and expired requests; true only
    /// when retrying can plausibly succeed without changing request data.
    pub retryable: bool,
    pub notify_monitor: bool,
    pub client_key: Option<usize>,
}

/// Запускает фоновый поток отправки. Сообщения обрабатываются по очереди.
pub fn spawn_telegram_worker(
    rx: mpsc::Receiver<TelegramRequest>,
    ui_tx: mpsc::Sender<UiEvent>,
    ack_tx: mpsc::Sender<TelegramResult>,
    ctx: eframe::egui::Context,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("telegram-worker".into())
        .spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(35))
                // Bot token находится в URL-пути. Не следуем редиректам,
                // иначе сторонний адрес мог бы получить токен в новом запросе.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!(
                    "L2DeathNotifier/",
                    env!("CARGO_PKG_VERSION"),
                    " (Rust)"
                ))
                .build();
            let client = match client {
                Ok(c) => c,
                Err(e) => {
                    // Клиент не собрался — отвечаем ошибкой на каждый запрос.
                    while let Ok(req) = rx.recv() {
                        let result = TelegramResult {
                            id: req.id,
                            kind: req.kind,
                            ok: false,
                            error: Some(format!("Не удалось инициализировать сеть: {e}")),
                            retry_after: None,
                            retryable: false,
                            notify_monitor: req.notify_monitor,
                            client_key: req.client_key,
                        };
                        deliver(&result, &ui_tx, &ack_tx, &ctx);
                    }
                    return;
                }
            };

            while let Ok(req) = rx.recv() {
                // Проверяем срок непосредственно перед отправкой: запрос мог
                // ждать за несколькими медленными Telegram-отправками.
                let expired_message = match req.kind {
                    TgKind::TestDeath | TgKind::TestDisconnect => {
                        "Срок тестового уведомления истёк до отправки (2 мин)"
                    }
                    TgKind::KillerFollowUp => {
                        "Срок дополнительного уведомления об убийце истёк до отправки (2 мин)"
                    }
                    _ => "Срок уведомления истёк до отправки",
                };
                let outcome = if request_is_expired(req.expires_at, Instant::now()) {
                    Err(TgError::Rejected(expired_message.into()))
                } else {
                    send_request(&client, &req)
                };
                let (ok, error, retry_after, retryable) = match outcome {
                    Ok(()) => (true, None, None, false),
                    Err(error) => {
                        let retry_after = error.retry_after();
                        let retryable = error.is_retryable();
                        (false, Some(error.into_message()), retry_after, retryable)
                    }
                };
                let result = TelegramResult {
                    id: req.id,
                    kind: req.kind,
                    ok,
                    error,
                    retry_after,
                    retryable,
                    notify_monitor: req.notify_monitor,
                    client_key: req.client_key,
                };
                deliver(&result, &ui_tx, &ack_tx, &ctx);
            }
        })
}

fn deliver(
    result: &TelegramResult,
    ui_tx: &mpsc::Sender<UiEvent>,
    ack_tx: &mpsc::Sender<TelegramResult>,
    ctx: &eframe::egui::Context,
) {
    let _ = ui_tx.send(UiEvent::Telegram(result.clone()));
    if result.notify_monitor {
        let _ = ack_tx.send(result.clone());
    }
    ctx.request_repaint();
}

fn send_request(client: &reqwest::blocking::Client, req: &TelegramRequest) -> Result<(), TgError> {
    let token = req.token.trim();
    let chat_id = req.chat_id.trim();
    if token.is_empty() {
        return Err(TgError::Rejected("Не указан токен бота.".into()));
    }
    if !token.contains(':') {
        return Err(TgError::Rejected(
            "Токен выглядит некорректно: ожидается формат 123456:ABC…".into(),
        ));
    }
    if chat_id.is_empty() {
        return Err(TgError::Rejected("Не указан Chat ID.".into()));
    }

    // 1. Если есть кадр — пробуем отправить фото с подписью (sendPhoto).
    if let Some(frame) = &req.photo {
        if let Ok(jpeg) = encode_frame_jpeg(frame) {
            let caption = format!(
                "{}\n📸 Скриншот снят из памяти, без сохранения на диск.",
                req.text
            );
            match send_photo(client, token, chat_id, &caption, jpeg) {
                Ok(()) => return Ok(()),
                // Сеть недоступна — текстовое сообщение тоже не дойдёт, не ждём второй таймаут.
                Err(error @ TgError::Network(_)) => return Err(error),
                // Лимит действует и на текстовый запрос, поэтому сохраняем паузу сервера.
                Err(error @ TgError::RateLimited(_)) => return Err(error),
                // Telegram отклонил фото (размер/формат) — отправляем хотя бы текст.
                Err(TgError::Rejected(_)) => {}
            }
        }
    }

    // 2. Обычное текстовое сообщение (sendMessage).
    send_text(client, token, chat_id, &req.text)
}

/// Причина неудачи запроса к Telegram.
enum TgError {
    /// Сеть/таймаут: повторять другой запрос к Telegram бессмысленно.
    Network(String),
    /// Telegram ответил и отклонил запрос.
    Rejected(String),
    /// Telegram ограничил частоту запросов и указал задержку до повтора.
    RateLimited(u64),
}

impl TgError {
    fn into_message(self) -> String {
        match self {
            TgError::Network(m) | TgError::Rejected(m) => m,
            TgError::RateLimited(seconds) => {
                format!("Telegram ограничил частоту запросов. Повтор через {seconds} с.")
            }
        }
    }

    fn retry_after(&self) -> Option<u64> {
        match self {
            TgError::RateLimited(seconds) => Some(*seconds),
            TgError::Network(_) | TgError::Rejected(_) => None,
        }
    }

    fn is_retryable(&self) -> bool {
        matches!(self, TgError::Network(_) | TgError::RateLimited(_))
    }
}

/// Лимит размера фото для Telegram Bot API (10 МБ). При превышении запрос
/// отклоняется, и вызывающий код откатывается на текстовое уведомление.
const MAX_JPEG_SIZE: usize = 10 * 1024 * 1024;

fn encode_frame_jpeg(frame: &RawFrame) -> Result<Vec<u8>, String> {
    let (w, h) = (frame.width, frame.height);
    let pixels = w
        .checked_mul(h)
        .ok_or_else(|| "размер кадра переполнен".to_string())?;
    let required = pixels
        .checked_mul(4)
        .ok_or_else(|| "размер BGRA-кадра переполнен".to_string())?;
    // Не дублируем в RGB потенциально гигантские скриншоты: при превышении
    // лимита отправитель автоматически откатится на текстовое уведомление.
    const MAX_JPEG_INPUT_BYTES: usize = 128 * 1024 * 1024;
    if w == 0 || h == 0 || frame.bgra.len() < required || required > MAX_JPEG_INPUT_BYTES {
        return Err(
            "кадр пустой, повреждён или слишком велик для безопасного JPEG-кодирования".into(),
        );
    }
    let rgb_capacity = pixels
        .checked_mul(3)
        .ok_or_else(|| "размер RGB-кадра переполнен".to_string())?;
    let mut rgb = Vec::with_capacity(rgb_capacity);
    for px in frame.bgra.as_chunks::<4>().0.iter().take(pixels) {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, 82);
    encoder
        .encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("ошибка кодирования JPEG: {e}"))?;
    if out.len() > MAX_JPEG_SIZE {
        return Err(format!(
            "JPEG слишком большой ({} байт). Уменьшите разрешение окна или область захвата.",
            out.len()
        ));
    }
    Ok(out)
}

fn send_text(
    client: &reqwest::blocking::Client,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<(), TgError> {
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let body = json!({
        "chat_id": chat_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| TgError::Network(describe_send_error(&e, token)))?;
    check_response(resp, token)
}

fn send_photo(
    client: &reqwest::blocking::Client,
    token: &str,
    chat_id: &str,
    caption: &str,
    jpeg: Vec<u8>,
) -> Result<(), TgError> {
    use reqwest::blocking::multipart::{Form, Part};

    let url = format!("https://api.telegram.org/bot{token}/sendPhoto");
    let part = Part::bytes(jpeg)
        .file_name("l2-death.jpg")
        .mime_str("image/jpeg")
        .map_err(|e| TgError::Rejected(format!("ошибка подготовки фото: {e}")))?;
    let form = Form::new()
        .text("chat_id", chat_id.to_string())
        .text("caption", caption.to_string())
        .part("photo", part);
    let resp = client
        .post(&url)
        .multipart(form)
        .send()
        .map_err(|e| TgError::Network(describe_send_error(&e, token)))?;
    check_response(resp, token)
}

fn check_response(resp: reqwest::blocking::Response, token: &str) -> Result<(), TgError> {
    let status = resp.status();
    // Ошибка чтения тела после успешной отправки неоднозначна: Telegram
    // мог уже принять фото/сообщение. Не маскируем её как обычный отказ,
    // иначе sendPhoto fallback может немедленно отправить дубликат текстом.
    let body = resp
        .text()
        .map_err(|e| TgError::Network(describe_send_error(&e, token)))?;
    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(());
        }
        let api_error_code = value.get("error_code").and_then(Value::as_u64);
        if status.as_u16() == 429 || api_error_code == Some(429) {
            // Отсутствующий/битый retry_after не превращает rate limit
            // в обычный отказ фото: fallback вторым сообщением был бы спамом.
            let retry_after =
                parse_retry_after(&body).unwrap_or(DEFAULT_RATE_LIMIT_RETRY_AFTER_SEC);
            return Err(TgError::RateLimited(retry_after));
        }
        let desc = value
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("Telegram отклонил запрос");
        return Err(classify_response_failure(
            response_error_status(status, api_error_code),
            desc,
            token,
        ));
    }

    // 2xx без JSON означает неизвестный результат доставки; 5xx — временный
    // сбой сервера. В обоих случаях не отправляем второй вариант сообщения.
    let message = format!(
        "Telegram вернул HTTP {} без корректного JSON-ответа",
        status.as_u16()
    );
    Err(classify_response_failure(status, &message, token))
}

/// Bot API возвращает собственный `error_code`; используем его даже если
/// промежуточный прокси/шлюз неожиданно завернул ошибку в HTTP 2xx.
fn response_error_status(
    http_status: reqwest::StatusCode,
    api_error_code: Option<u64>,
) -> reqwest::StatusCode {
    api_error_code
        .and_then(|code| u16::try_from(code).ok())
        .and_then(|code| reqwest::StatusCode::from_u16(code).ok())
        .unwrap_or(http_status)
}

/// Обычный 4xx — явный отказ API: для фото допустим текстовый fallback.
/// Успешный HTTP без JSON и 5xx имеют неоднозначный/временный результат,
/// поэтому должны идти через retry, а не через немедленный второй запрос.
const DEFAULT_RATE_LIMIT_RETRY_AFTER_SEC: u64 = 5;

fn classify_response_failure(
    status: reqwest::StatusCode,
    description: &str,
    token: &str,
) -> TgError {
    let description = sanitize(description, token);
    if status.as_u16() == 429 {
        return TgError::RateLimited(DEFAULT_RATE_LIMIT_RETRY_AFTER_SEC);
    }
    // 408/425 могут означать, что запрос был обработан, но ответ потерян
    // или слишком поздно сформирован. Не запускаем фото→текст fallback.
    if !status.is_client_error() || matches!(status.as_u16(), 408 | 425) {
        // Необычный 3xx тоже не доказывает, что API отклонил отправку:
        // безопаснее повторить запрос позже, чем отправить второе сообщение.
        TgError::Network(format!(
            "Telegram временно недоступен или результат доставки неизвестен (HTTP {}): {description}",
            status.as_u16()
        ))
    } else {
        // Только явный клиентский отказ API (кроме таймаутов и rate limit)
        // разрешает sendPhoto → sendMessage fallback.
        TgError::Rejected(format!("Telegram: {description}"))
    }
}

fn parse_retry_after(body_json: &str) -> Option<u64> {
    let value: Value = serde_json::from_str(body_json).ok()?;
    if value.get("error_code").and_then(Value::as_u64) != Some(429) {
        return None;
    }
    value.get("parameters")?.get("retry_after")?.as_u64()
}

fn describe_send_error(err: &reqwest::Error, token: &str) -> String {
    if err.is_timeout() {
        "Таймаут соединения с Telegram. Проверьте интернет и повторите.".into()
    } else if err.is_connect() {
        "Не удалось подключиться к Telegram. Проверьте интернет/VPN.".into()
    } else if err.is_body() || err.is_decode() {
        "Ошибка передачи данных в Telegram.".into()
    } else {
        format!(
            "Ошибка сети при обращении к Telegram: {}",
            sanitize(&err.to_string(), token)
        )
    }
}

/// Убирает токен из любого текста ошибки, чтобы он не попал в интерфейс.
fn sanitize(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    let mut out = text.replace(token, "***");
    // Иногда токен в URL может быть в percent-кодированном виде — на всякий случай.
    if out.contains("bot") {
        if let Some(pos) = out.find("/bot") {
            let rest = &out[pos + 4..];
            if let Some(end) = rest.find('/') {
                let secret = &rest[..end];
                if secret.len() > 8 {
                    out = out.replace(secret, "***");
                }
            }
        }
    }
    out
}

pub fn format_hp(hp_percent: f32) -> String {
    if hp_percent < 0.05 {
        "0%".into()
    } else if hp_percent >= 99.95 {
        "100%".into()
    } else {
        format!("{hp_percent:.1}%")
    }
}

pub fn msg_test_binding() -> String {
    format!(
        "✅ L2 Death Notifier\nСвязь с Telegram работает, привязка к боту настроена верно.\nВремя: {}",
        win::local_time_hms()
    )
}

pub fn msg_test_death() -> String {
    format!(
        "💀 L2 Death Notifier — ТЕСТ\nПерсонаж погиб (имитация). HP: 0%.\nЕсли вы получили это сообщение, уведомления о смерти работают.\nВремя: {}",
        win::local_time_hms()
    )
}

/// Реальные данные для подписи тестовой «смерти»: что показал детектор,
/// какая область/окно сканировались, приложен ли скриншот, соблюдён ли кулдаун.
pub struct TestDeathInfo {
    pub hp_line: String,
    pub detector: String,
    pub region: String,
    pub window: String,
    pub photo: String,
    pub cooldown: String,
}

/// Подпись тестовой «смерти», прошедшей боевой конвейер монитора.
/// Содержит только реальные данные: значения приходят от детектора на
/// настоящем скриншоте, а не захардкожены.
pub fn msg_test_death_caption(info: &TestDeathInfo) -> String {
    format!(
        "🧪 [ТЕСТ] L2: персонаж погиб (имитация смерти)\n{}\n{}\n{}\n{}\n{}\n{}\nВремя: {}",
        info.hp_line,
        info.detector,
        info.region,
        info.window,
        info.photo,
        info.cooldown,
        win::local_time_hms()
    )
}

/// Текст реальной тревоги о смерти. При `killer == Some` строка «Убийца: …»
/// вставляется сразу после строки HP (до строки «Клиент L2 PID»); при None
/// сообщение байт-в-байт прежнее.
pub fn msg_live_alert(hp_percent: f32, pid: u32, killer: Option<&str>) -> String {
    let hp = format_hp(hp_percent);
    let now = win::local_time_hms();
    let killer_line = match killer {
        Some(name) => format!("\nУбийца: {name}"),
        None => String::new(),
    };
    if hp_percent < 0.5 {
        format!("💀 L2: персонаж погиб!\nHP: {hp}{killer_line}\nКлиент L2 PID {pid} • {now}")
    } else {
        format!(
            "⚠️ L2: HP персонажа ниже 15%!\nHP: {hp} (порог 15%){killer_line}\nКлиент L2 PID {pid} • {now}"
        )
    }
}

/// Реальные данные для подписи уведомления о дисконнекте: окно, область
/// сканирования и приложенный кадр.
pub struct DisconnectInfo {
    pub window: String,
    pub region: String,
    pub photo: String,
}

/// Подпись реального дисконнекта (окно «Переподключение» Lineage II).
pub fn msg_disconnect(info: &DisconnectInfo) -> String {
    format!(
        "🔌 [DISCONNECT] L2: обнаружено окно переподключения\nОбнаружен дисконнект / окно переподключения Lineage II\n{}\n{}\n{}\nНажмите «Переподключение» в игре (автоматическое нажатие не выполняется).\nВремя: {}",
        info.window,
        info.region,
        info.photo,
        win::local_time_hms()
    )
}

/// Реальные данные для подписи тестового дисконнекта: детектор, область,
/// окно, фото и кулдаун.
pub struct TestDisconnectInfo {
    pub detector: String,
    pub region: String,
    pub window: String,
    pub photo: String,
    pub cooldown: String,
}

/// Подпись тестового дисконнекта, прошедшего боевой конвейер монитора.
pub fn msg_test_disconnect_caption(info: &TestDisconnectInfo) -> String {
    format!(
        "🧪 [TEST] Дисконнект распознан (симуляция)\n{}\n{}\n{}\n{}\n{}\nВремя: {}",
        info.detector,
        info.region,
        info.window,
        info.photo,
        info.cooldown,
        win::local_time_hms()
    )
}

#[cfg(test)]
mod tests {
    use super::{
        classify_response_failure, encode_frame_jpeg, parse_retry_after, request_is_expired,
        response_error_status, try_enqueue, RawFrame, TelegramQueueError, TelegramRequest, TgError,
        TgKind, DEFAULT_RATE_LIMIT_RETRY_AFTER_SEC,
    };
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn test_request() -> TelegramRequest {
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
    fn queued_request_expiry_is_checked_at_the_deadline() {
        let created = Instant::now();
        let deadline = created + Duration::from_secs(120);
        assert!(!request_is_expired(None, deadline + Duration::from_secs(1)));
        assert!(!request_is_expired(Some(deadline), created));
        assert!(!request_is_expired(
            Some(deadline),
            deadline - Duration::from_nanos(1)
        ));
        assert!(request_is_expired(Some(deadline), deadline));
        assert!(request_is_expired(
            Some(deadline),
            deadline + Duration::from_secs(1)
        ));
    }

    #[test]
    fn bounded_telegram_queue_rejects_full_without_blocking() {
        let (tx, rx) = mpsc::sync_channel(1);
        try_enqueue(&tx, test_request()).expect("first request fits");
        assert_eq!(
            try_enqueue(&tx, test_request()),
            Err(TelegramQueueError::Full)
        );
        assert!(rx.try_recv().is_ok());
        try_enqueue(&tx, test_request()).expect("capacity is available after receive");
    }

    #[test]
    fn telegram_queue_reports_disconnected_worker() {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        assert_eq!(
            try_enqueue(&tx, test_request()),
            Err(TelegramQueueError::Disconnected)
        );
    }

    #[test]
    fn telegram_errors_distinguish_permanent_rejections_from_transient_failures() {
        assert!(TgError::Network("offline".into()).is_retryable());
        assert!(TgError::RateLimited(30).is_retryable());
        assert!(!TgError::Rejected("invalid chat id".into()).is_retryable());
    }

    #[test]
    fn telegram_api_error_code_overrides_misleading_http_success() {
        assert_eq!(
            response_error_status(reqwest::StatusCode::OK, Some(400)),
            reqwest::StatusCode::BAD_REQUEST
        );
        assert_eq!(
            response_error_status(reqwest::StatusCode::OK, Some(401)),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            response_error_status(reqwest::StatusCode::OK, None),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            response_error_status(reqwest::StatusCode::OK, Some(u64::MAX)),
            reqwest::StatusCode::OK
        );
    }

    #[test]
    fn ambiguous_and_server_responses_do_not_allow_photo_fallback() {
        assert!(matches!(
            classify_response_failure(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "temporary server failure",
                "token",
            ),
            TgError::Network(_)
        ));
        assert!(matches!(
            classify_response_failure(reqwest::StatusCode::OK, "missing response body", "token",),
            TgError::Network(_)
        ));
        assert!(matches!(
            classify_response_failure(reqwest::StatusCode::BAD_REQUEST, "photo rejected", "token",),
            TgError::Rejected(_)
        ));
        assert!(matches!(
            classify_response_failure(
                reqwest::StatusCode::TEMPORARY_REDIRECT,
                "unexpected redirect",
                "token",
            ),
            TgError::Network(_)
        ));
    }

    #[test]
    fn rate_limit_without_retry_after_is_still_retryable() {
        assert!(matches!(
            classify_response_failure(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                "rate limited",
                "token",
            ),
            TgError::RateLimited(DEFAULT_RATE_LIMIT_RETRY_AFTER_SEC)
        ));
        assert!(matches!(
            classify_response_failure(
                reqwest::StatusCode::REQUEST_TIMEOUT,
                "request timeout",
                "token",
            ),
            TgError::Network(_)
        ));
        assert!(matches!(
            classify_response_failure(
                reqwest::StatusCode::from_u16(425).unwrap(),
                "too early",
                "token",
            ),
            TgError::Network(_)
        ));
    }

    #[test]
    fn jpeg_encoder_rejects_malformed_and_oversized_frames() {
        let short = RawFrame {
            width: 2,
            height: 2,
            bgra: vec![0; 4],
        };
        assert!(encode_frame_jpeg(&short).is_err());

        let overflow = RawFrame {
            width: usize::MAX,
            height: 2,
            bgra: Vec::new(),
        };
        assert!(encode_frame_jpeg(&overflow).is_err());
    }

    #[test]
    fn parse_retry_after_reads_telegram_rate_limit_parameter() {
        assert_eq!(
            parse_retry_after(r#"{"ok":false,"error_code":429,"parameters":{"retry_after":30}}"#),
            Some(30)
        );
        assert_eq!(parse_retry_after(r#"{"ok":false,"error_code":429}"#), None);
        assert_eq!(
            parse_retry_after(r#"{"ok":false,"error_code":400,"parameters":{"retry_after":30}}"#),
            None
        );
    }
}
