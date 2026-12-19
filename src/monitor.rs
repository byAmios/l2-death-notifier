//! Фоновый монитор окна Lineage II.
//!
//! Раз в ~0.5 с находит видимое окно клиента, снимает в оперативную память
//! только верхнюю левую область (где расположен HUD), ищет полосы CP/HP/MP и
//! считает процент HP. Если HP ниже 15% два скана подряд — ставит тревогу в
//! очередь Telegram. Повторно не отправляет, пока HP не восстановится (два
//! скана >= 15%) или HUD не пропадёт с экрана. При ошибке отправки — повторяет
//! с нарастающей паузой, пока HP остаётся низким. На диск ничего не пишется.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::HudRegion;
use crate::detector::{detect_hud, HudDetection};
use crate::telegram::{self, RawFrame, TelegramRequest, TelegramResult, TgKind};
use crate::win::{self, L2Window};

/// Порог тревоги: уведомление при HP строго ниже 15%.
pub const HP_ALERT_PERCENT: f32 = 15.0;

const SCAN_INTERVAL: Duration = Duration::from_millis(500);
/// Сколько сканов подряд нужно для подтверждения низкого HP / восстановления.
const CONFIRM_SCANS: u32 = 2;
/// Сколько сканов окно должно отсутствовать (закрыто), чтобы снова взвести тревогу.
const CLOSED_REARM_SCANS: u32 = 4;
/// Сколько сканов HUD может быть не виден при существующем окне (загрузка, перекрытие),
/// прежде чем тревога снова взведётся. Короткий alt-tab не приводит к повторной отправке.
const HIDDEN_REARM_SCANS: u32 = 40;
/// Сколько сканов без окна хранить состояние, прежде чем забыть его.
const PRUNE_SCANS: u32 = 12;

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
        }
    }
}

/// События фоновых потоков для интерфейса.
#[derive(Clone, Debug)]
pub enum UiEvent {
    Telegram(TelegramResult),
    Monitor(MonitorStatus),
}

/// Актуальные данные подключения (общие для GUI и фонового монитора).
#[derive(Clone, Debug, Default)]
pub struct MonitorConfig {
    pub token: String,
    pub chat_id: String,
    /// Ручная область сканирования HP (None = авто-поиск в левом верхнем углу).
    pub hp_region: Option<HudRegion>,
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

/// Снимает область HUD окна L2 и ищет в ней полоски. Только чтение экрана.
///
/// Если задана `region` (пиксели клиентской области), снимается только она; иначе —
/// верхний левый угол 60%×50%. Пороги `detect_hud` привязаны к `client_w`, поэтому
/// вырезанная подобласть анализируется так же, как полный снимок.
pub fn scan_window(w: &L2Window, region: Option<HudRegion>) -> WindowScan {
    // Начало захвата (смещение от левого верхнего угла клиента) и размеры кадра.
    let (ox, oy, cw, ch) = match region {
        Some(r) => {
            let x = r.x.clamp(0, w.client_w.saturating_sub(1));
            let y = r.y.clamp(0, w.client_h.saturating_sub(1));
            let cw = r.w.clamp(1, w.client_w - x);
            let ch = r.h.clamp(1, w.client_h - y);
            (x, y, cw, ch)
        }
        None => {
            let cw = (w.client_w * CAPTURE_W_PERCENT / 100)
                .max(120)
                .min(w.client_w);
            let ch = (w.client_h * CAPTURE_H_PERCENT / 100)
                .max(60)
                .min(w.client_h);
            (0, 0, cw, ch)
        }
    };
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
            let (hx, hy) = d.hp_rect.center();
            let (mx, my) = d.mp_rect.center();
            win::is_l2_on_top_at(w.hwnd, w.origin_x + ox + hx, w.origin_y + oy + hy)
                && win::is_l2_on_top_at(w.hwnd, w.origin_x + ox + mx, w.origin_y + oy + my)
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

/// Состояние тревоги для одного клиента L2 (по HWND).
struct ClientState {
    low_streak: u32,
    high_streak: u32,
    missing_streak: u32,
    /// Тревога взведена: при HP < 15% можно отправлять уведомление.
    armed: bool,
    /// Уведомление отправлено в очередь Telegram и ждёт ответа.
    awaiting_ack: bool,
    /// Последняя отправка не удалась — нужен повтор, когда HP всё ещё низкий.
    retry_pending: bool,
    attempts: u32,
    next_retry: Option<Instant>,
    last_ack_ok: Option<bool>,
    last_error: Option<String>,
    last_alert_hms: Option<String>,
}

impl ClientState {
    fn new() -> Self {
        Self {
            low_streak: 0,
            high_streak: 0,
            missing_streak: 0,
            armed: true,
            awaiting_ack: false,
            retry_pending: false,
            attempts: 0,
            next_retry: None,
            last_ack_ok: None,
            last_error: None,
            last_alert_hms: None,
        }
    }

    fn rearm(&mut self) {
        self.armed = true;
        self.retry_pending = false;
        self.attempts = 0;
        self.next_retry = None;
        self.last_error = None;
        self.last_ack_ok = None;
        self.last_alert_hms = None;
    }
}

struct MonitorEngine {
    states: HashMap<usize, ClientState>,
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
}

/// Запускает фоновый поток мониторинга. Поток живёт до установки `stop` в true.
pub fn spawn_monitor(
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("l2-monitor".into())
        .spawn(move || {
            let mut engine = MonitorEngine {
                states: HashMap::new(),
                shared,
                tg_tx,
                ack_rx,
                ui_tx,
                ctx,
            };
            let mut next_tick = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                engine.handle_acks(now);
                if now >= next_tick {
                    engine.scan_once(now);
                    next_tick = Instant::now() + SCAN_INTERVAL;
                }
                // Короткий сон, чтобы быстро забирать ответы Telegram и реагировать на выход.
                std::thread::sleep(Duration::from_millis(40));
            }
        })
        .expect("не удалось запустить поток мониторинга")
}

impl MonitorEngine {
    fn handle_acks(&mut self, now: Instant) {
        while let Ok(res) = self.ack_rx.try_recv() {
            if res.kind != TgKind::LiveAlert {
                continue;
            }
            let Some(hwnd) = res.client_key else {
                continue;
            };
            let st = self
                .states
                .entry(hwnd)
                .or_insert_with(ClientState::new);
            st.awaiting_ack = false;
            if res.ok {
                st.retry_pending = false;
                st.attempts = 0;
                st.next_retry = None;
                st.last_error = None;
                st.last_ack_ok = Some(true);
            } else {
                st.retry_pending = true;
                st.last_ack_ok = Some(false);
                let attempts = st.attempts.max(1);
                let secs = (3 * attempts).min(15) as u64;
                st.next_retry = Some(now + Duration::from_secs(secs));
                st.last_error = Some(
                    res.error
                        .clone()
                        .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                );
            }
        }
    }

    fn scan_once(&mut self, now: Instant) {
        let windows = win::find_l2_windows();
        let cfg = self
            .shared
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        let hp_region = cfg.hp_region;

        let mut detected: Vec<(L2Window, HudDetection)> = Vec::new();
        for w in &windows {
            let scan = scan_window(w, hp_region);
            if let Some(d) = scan.detected {
                if scan.on_top {
                    detected.push((w.clone(), d));
                }
            }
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
                st.missing_streak = st.missing_streak.saturating_add(1);
                let window_gone = !all_hwnds.contains(&hwnd);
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
            let st = self
                .states
                .entry(w.hwnd)
                .or_insert_with(ClientState::new);
            st.missing_streak = 0;

            if hp < HP_ALERT_PERCENT {
                st.low_streak = st.low_streak.saturating_add(1);
                st.high_streak = 0;
            } else {
                st.high_streak = st.high_streak.saturating_add(1);
                st.low_streak = 0;
                if st.high_streak >= CONFIRM_SCANS && (!st.armed || st.retry_pending) {
                    st.rearm();
                }
            }

            let retry_due = st.retry_pending && st.next_retry.is_none_or(|t| now >= t);
            if st.low_streak >= CONFIRM_SCANS
                && !st.awaiting_ack
                && (st.armed || retry_due)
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
                } else {
                    let text = telegram::msg_live_alert(hp, w.pid);
                    // Полный кадр клиента — только в память, для отправки фото в Telegram.
                    let photo = win::capture_screen_region(
                        w.origin_x,
                        w.origin_y,
                        w.client_w,
                        w.client_h,
                    )
                    .map(|img| {
                        Arc::new(RawFrame {
                            width: img.width,
                            height: img.height,
                            bgra: img.bgra,
                        })
                    });
                    let req = TelegramRequest {
                        id: telegram::next_request_id(),
                        kind: TgKind::LiveAlert,
                        token,
                        chat_id,
                        text,
                        notify_monitor: true,
                        client_key: Some(w.hwnd),
                        photo,
                    };
                    let sent = self.tg_tx.send(req).is_ok();
                    st.armed = false;
                    st.attempts = st.attempts.saturating_add(1);
                    st.last_ack_ok = None;
                    if sent {
                        st.awaiting_ack = true;
                        st.retry_pending = false;
                        st.next_retry = None;
                        st.last_error = None;
                        st.last_alert_hms = Some(win::local_time_hms());
                    } else {
                        st.retry_pending = true;
                        st.next_retry = Some(now + Duration::from_secs(5));
                        st.last_error = Some("Очередь Telegram недоступна".into());
                    }
                }
            }
        }

        // Забываем состояния давно закрытых окон (кроме тех, что ждут ответа Telegram).
        let states = &mut self.states;
        states.retain(|hwnd, st| {
            all_hwnds.contains(hwnd) || st.missing_streak < PRUNE_SCANS || st.awaiting_ack
        });

        let status = self.build_status(&windows, &detected);
        let _ = self.ui_tx.send(UiEvent::Monitor(status));
        self.ctx.request_repaint();
    }

    fn build_status(
        &self,
        windows: &[L2Window],
        detected: &[(L2Window, HudDetection)],
    ) -> MonitorStatus {
        let updated = win::local_time_hms();

        if windows.is_empty() {
            return MonitorStatus {
                severity: Severity::Warn,
                state: MonitorState::NoGameWindow,
                headline: "Окно Lineage II не найдено".into(),
                detail: "Запустите игру — мониторинг начнётся автоматически.".into(),
                hp_percent: None,
                pid: None,
                updated,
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
                Some(s) if s.retry_pending => {
                    let wait = s
                        .next_retry
                        .map(|t| t.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64)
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
                    (
                        Severity::Warn,
                        "HP ниже 15% — подтверждение".to_string(),
                    )
                }
            }
        } else {
            let recovering = st.is_some_and(|s| !s.armed && s.high_streak < CONFIRM_SCANS);
            if recovering {
                extra = "HP восстанавливается — тревога перевзведётся после двух сканов ≥ 15%."
                    .into();
            } else if st.is_some_and(|s| !s.armed) {
                extra = "Ожидание подтверждения восстановления HP.".into();
            } else {
                extra = "Тревога взведена: при HP ниже 15% придёт уведомление в Telegram.".into();
            }
            (Severity::Ok, "Мониторинг активен".to_string())
        };

        let detail = if extra.is_empty() {
            base
        } else {
            format!("{base} • {extra}")
        };

        let state = if hp < HP_ALERT_PERCENT {
            match st {
                Some(s) if s.awaiting_ack => MonitorState::SendingAlert,
                Some(s) if s.retry_pending => MonitorState::AlertSendFailed,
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
        }
    }
}
