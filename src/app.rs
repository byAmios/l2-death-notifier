//! Графический интерфейс L2 Death Notifier (eframe / egui).
//!
//! Тёмная компактная панель: статус мониторинга, текущий HP, поля токена и
//! Chat ID, две кнопки проверки, галочка автозапуска с Windows в трее. Поля
//! читаются из config.json при запуске, а по кнопке «Сохранить» записываются
//! обратно в config.json. Крестик окна сворачивает программу в трей; выход —
//! через меню значка в трее.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Stroke,
    TextStyle,
};

use crate::autostart;
use crate::config::{self, StartupConfig};
use crate::monitor::{MonitorConfig, MonitorStatus, Severity, UiEvent, HP_ALERT_PERCENT};
use crate::telegram::{self, TelegramRequest, TelegramResult, TgKind};
use crate::tray::{self, TrayHandle};
use crate::win;

const BG: Color32 = Color32::from_rgb(13, 16, 22);
const CARD: Color32 = Color32::from_rgb(22, 27, 36);
const CARD_BORDER: Color32 = Color32::from_rgb(40, 48, 62);
const INPUT_BG: Color32 = Color32::from_rgb(12, 16, 23);
const INPUT_BORDER: Color32 = Color32::from_rgb(52, 62, 80);
const TEXT: Color32 = Color32::from_rgb(233, 237, 243);
const MUTED: Color32 = Color32::from_rgb(142, 152, 168);
const DIM: Color32 = Color32::from_rgb(100, 110, 126);
const GOLD: Color32 = Color32::from_rgb(236, 180, 76);
const RED: Color32 = Color32::from_rgb(230, 78, 67);
const RED_DARK: Color32 = Color32::from_rgb(96, 34, 34);
const GREEN: Color32 = Color32::from_rgb(78, 196, 132);
const AMBER: Color32 = Color32::from_rgb(240, 176, 64);
const BLUE: Color32 = Color32::from_rgb(48, 126, 212);
const BLUE_DISABLED: Color32 = Color32::from_rgb(40, 54, 74);
const RED_DISABLED: Color32 = Color32::from_rgb(54, 38, 40);

struct TestOutcome {
    ok: bool,
    title: String,
    text: String,
    hms: String,
}

struct LiveOutcome {
    ok: bool,
    text: String,
    hms: String,
}

struct SaveOutcome {
    ok: bool,
    text: String,
}

pub struct L2NotifierApp {
    token: String,
    chat_id: String,
    show_token: bool,
    config_source: Option<PathBuf>,
    save_feedback: Option<SaveOutcome>,
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    ui_rx: mpsc::Receiver<UiEvent>,
    status: MonitorStatus,
    pending_test: Option<(TgKind, Instant)>,
    test_outcome: Option<TestOutcome>,
    live_outcome: Option<LiveOutcome>,
    validation_error: Option<String>,
    stop: Arc<AtomicBool>,
    tray: Option<TrayHandle>,
    exit_requested: Arc<AtomicBool>,
    exit_close_sent: bool,
    /// Зеркало значения автозапуска в реестре для текущего пути к exe.
    autostart: bool,
    /// При старте с `--minimized` окно нужно спрятать на первом же кадре.
    start_hidden_pending: bool,
}

impl L2NotifierApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        startup: StartupConfig,
        shared: Arc<Mutex<MonitorConfig>>,
        tg_tx: mpsc::Sender<TelegramRequest>,
        ui_rx: mpsc::Receiver<UiEvent>,
        stop: Arc<AtomicBool>,
        tray: Option<TrayHandle>,
        exit_requested: Arc<AtomicBool>,
        start_minimized: bool,
    ) -> Self {
        configure_style(&cc.egui_ctx);
        // Без значка трея прятать окно нельзя: управлять программой было бы нечем.
        let start_hidden_pending = start_minimized && tray.is_some();
        Self {
            token: startup.token,
            chat_id: startup.chat_id,
            show_token: false,
            config_source: startup.source,
            save_feedback: None,
            shared,
            tg_tx,
            ui_rx,
            status: MonitorStatus::default(),
            pending_test: None,
            test_outcome: None,
            live_outcome: None,
            validation_error: None,
            stop,
            tray,
            exit_requested,
            exit_close_sent: false,
            autostart: autostart::is_enabled(),
            start_hidden_pending,
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                UiEvent::Monitor(status) => self.status = status,
                UiEvent::Telegram(result) => self.handle_telegram(result),
            }
        }
        if let Some((kind, started)) = self.pending_test {
            if started.elapsed() > Duration::from_secs(95) {
                self.pending_test = None;
                self.test_outcome = Some(TestOutcome {
                    ok: false,
                    title: test_title(kind).to_string(),
                    text: "Превышено время ожидания ответа Telegram. Проверьте интернет и повторите."
                        .into(),
                    hms: win::local_time_hms(),
                });
            }
        }
    }

    fn handle_telegram(&mut self, res: TelegramResult) {
        let hms = win::local_time_hms();
        match res.kind {
            TgKind::TestTelegram | TgKind::TestDeath => {
                let title = test_title(res.kind).to_string();
                if res.ok {
                    let text = if res.kind == TgKind::TestTelegram {
                        "Сообщение доставлено. Привязка к боту работает.".to_string()
                    } else {
                        "Тестовое сообщение о смерти доставлено в Telegram.".to_string()
                    };
                    self.test_outcome = Some(TestOutcome {
                        ok: true,
                        title,
                        text,
                        hms,
                    });
                } else {
                    self.test_outcome = Some(TestOutcome {
                        ok: false,
                        title,
                        text: res
                            .error
                            .unwrap_or_else(|| "Не удалось отправить сообщение.".into()),
                        hms,
                    });
                }
                if matches!(self.pending_test, Some((k, _)) if k == res.kind) {
                    self.pending_test = None;
                }
            }
            TgKind::LiveAlert => {
                let out = if res.ok {
                    LiveOutcome {
                        ok: true,
                        text: "Уведомление о смерти доставлено в Telegram.".to_string(),
                        hms,
                    }
                } else {
                    LiveOutcome {
                        ok: false,
                        text: res
                            .error
                            .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                        hms,
                    }
                };
                self.live_outcome = Some(out);
            }
        }
    }

    fn sync_config(&mut self) {
        if let Ok(mut cfg) = self.shared.lock() {
            if cfg.token != self.token {
                cfg.token = self.token.clone();
            }
            if cfg.chat_id != self.chat_id {
                cfg.chat_id = self.chat_id.clone();
            }
        }
    }

    /// Кнопка «Сохранить»: пишет токен и Chat ID в config.json
    /// (или создаёт файл, если его ещё нет).
    fn save_settings(&mut self) {
        self.save_feedback = None;
        let token = self.token.trim().to_string();
        let chat_id = self.chat_id.trim().to_string();

        let validation = if token.is_empty() {
            Some("Введите токен бота Telegram.")
        } else if !token.contains(':') {
            Some("Токен выглядит некорректно: ожидается формат 123456789:AA…")
        } else if chat_id.is_empty() {
            Some("Введите Chat ID получателя.")
        } else {
            None
        };
        if let Some(msg) = validation {
            self.save_feedback = Some(SaveOutcome {
                ok: false,
                text: msg.to_string(),
            });
            return;
        }

        match config::save_settings(&token, &chat_id, self.config_source.as_deref()) {
            Ok(path) => {
                self.token = token;
                self.chat_id = chat_id;
                self.config_source = Some(path.clone());
                self.save_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!("Сохранено в {}", path.display()),
                });
            }
            Err(err) => {
                self.save_feedback = Some(SaveOutcome { ok: false, text: err });
            }
        }
    }

    /// Переключает автозапуск при входе в Windows (запись в реестр текущего пользователя).
    /// Результат показывается в той же строке, что и результат сохранения настроек.
    fn toggle_autostart(&mut self) {
        let target = !self.autostart;
        let result = if target {
            autostart::enable()
        } else {
            autostart::disable()
        };
        // Всегда сверяемся с реестром: там могло остаться старое значение.
        self.autostart = autostart::is_enabled();
        if let Err(err) = result {
            self.save_feedback = Some(SaveOutcome { ok: false, text: err });
            return;
        }
        if self.autostart == target {
            let text = if target {
                "Автозапуск включён: при входе в Windows программа стартует свёрнутой в трей."
            } else {
                "Автозапуск отключён."
            };
            self.save_feedback = Some(SaveOutcome {
                ok: true,
                text: text.to_string(),
            });
        } else {
            self.save_feedback = Some(SaveOutcome {
                ok: false,
                text: "Не удалось подтвердить изменение автозапуска в реестре Windows."
                    .to_string(),
            });
        }
    }

    fn start_test(&mut self, kind: TgKind) {
        self.validation_error = None;
        let token = self.token.trim().to_string();
        let chat_id = self.chat_id.trim().to_string();

        if token.is_empty() {
            self.validation_error = Some("Введите токен бота Telegram.".into());
            return;
        }
        if !token.contains(':') {
            self.validation_error =
                Some("Токен выглядит некорректно: ожидается формат 123456789:AA…".into());
            return;
        }
        if chat_id.is_empty() {
            self.validation_error = Some("Введите Chat ID получателя.".into());
            return;
        }
        let text = match kind {
            TgKind::TestTelegram => telegram::msg_test_binding(),
            TgKind::TestDeath => telegram::msg_test_death(),
            TgKind::LiveAlert => return,
        };
        let req = TelegramRequest {
            id: telegram::next_request_id(),
            kind,
            token,
            chat_id,
            text,
            notify_monitor: false,
            client_key: None,
            photo: None,
        };
        match self.tg_tx.send(req) {
            Ok(()) => {
                self.pending_test = Some((kind, Instant::now()));
                self.test_outcome = None;
            }
            Err(_) => {
                self.validation_error =
                    Some("Фоновый поток Telegram недоступен. Перезапустите программу.".into());
            }
        }
    }

    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
            let p = ui.painter_at(rect);
            p.rect_filled(rect, CornerRadius::same(11), Color32::from_rgb(31, 38, 52));
            p.rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.0, Color32::from_rgb(64, 76, 98)),
                egui::StrokeKind::Inside,
            );
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "L2",
                FontId::new(17.0, FontFamily::Proportional),
                GOLD,
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(RichText::new("L2 Death Notifier").size(21.0).color(TEXT));
                ui.label(
                    RichText::new("Уведомления о смерти в Telegram")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, fg, bg) = match self.status.severity {
                    Severity::Ok => ("РАБОТАЕТ", GREEN, Color32::from_rgb(20, 44, 36)),
                    Severity::Info => ("ЗАПУСК", Color32::from_rgb(120, 176, 240), Color32::from_rgb(22, 36, 56)),
                    Severity::Warn => ("ВНИМАНИЕ", AMBER, Color32::from_rgb(52, 42, 20)),
                    Severity::Danger => ("ТРЕВОГА", RED, Color32::from_rgb(58, 26, 28)),
                };
                egui::Frame::new()
                    .fill(bg)
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::symmetric(11, 5))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.horizontal(|ui| {
                            // В RTL-разметке первым ставится правый элемент: сначала текст, затем точка слева.
                            ui.label(RichText::new(text).size(11.0).color(fg));
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.5, fg);
                        });
                    });
            });
        });
    }

    fn status_card(&self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (sev_color, sev_bg, symbol) = match self.status.severity {
                Severity::Ok => (GREEN, Color32::from_rgb(20, 48, 38), "✓"),
                Severity::Info => (
                    Color32::from_rgb(110, 170, 240),
                    Color32::from_rgb(22, 38, 60),
                    "i",
                ),
                Severity::Warn => (AMBER, Color32::from_rgb(56, 44, 20), "!"),
                Severity::Danger => (RED, Color32::from_rgb(64, 26, 28), "!"),
            };
            ui.horizontal(|ui| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(34.0, 34.0), egui::Sense::hover());
                let p = ui.painter_at(icon_rect);
                p.circle_filled(icon_rect.center(), 17.0, sev_bg);
                p.text(
                    icon_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    symbol,
                    FontId::new(16.0, FontFamily::Proportional),
                    sev_color,
                );
                ui.add_space(2.0);
                ui.label(RichText::new(&self.status.headline).size(16.5).color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.status.updated.is_empty() {
                        ui.label(
                            RichText::new(&self.status.updated)
                                .size(12.0)
                                .color(DIM),
                        );
                    }
                });
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(&self.status.detail)
                        .size(12.5)
                        .color(MUTED),
                )
                .wrap(),
            );
        });
    }

    fn hp_card(&self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ЗДОРОВЬЕ ПЕРСОНАЖА (HP)")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("порог тревоги {:.0}%", HP_ALERT_PERCENT))
                            .size(11.0)
                            .color(DIM),
                    );
                });
            });
            ui.add_space(4.0);

            let hp = self.status.hp_percent;
            let (hp_color, state_text, state_color) = match hp {
                None => (DIM, "нет данных HUD", DIM),
                Some(v) if v < HP_ALERT_PERCENT => (RED, "НИЖЕ ПОРОГА", RED),
                Some(v) if v < 35.0 => (AMBER, "низкий уровень", AMBER),
                Some(_) => (TEXT, "в норме", GREEN),
            };
            let hp_text = hp
                .map(telegram::format_hp)
                .unwrap_or_else(|| "—".to_string());

            ui.horizontal(|ui| {
                ui.label(RichText::new(hp_text).size(32.0).color(hp_color));
                ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
                    ui.add_space(4.0);
                    ui.label(RichText::new(state_text).size(12.0).color(state_color));
                });
            });
            ui.add_space(1.0);
            hp_bar(ui, hp);
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                let pid_line = match self.status.pid {
                    Some(pid) => format!("Клиент Lineage II • PID {pid}"),
                    None => "Ожидание окна Lineage II".to_string(),
                };
                ui.label(RichText::new(pid_line).size(12.0).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.status.updated.is_empty() {
                        ui.label(
                            RichText::new(format!("обновлено {}", self.status.updated))
                                .size(11.5)
                                .color(DIM),
                        );
                    }
                });
            });
        });
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        let mut save_clicked = false;
        let mut autostart_clicked = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("ПОДКЛЮЧЕНИЕ К TELEGRAM")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(5.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Токен бота").size(12.5).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if self.show_token { "Скрыть" } else { "Показать" };
                    let resp = ui
                        .add(
                            egui::Button::new(RichText::new(label).size(12.0).color(MUTED))
                                .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Показать или скрыть токен");
                    if resp.clicked() {
                        self.show_token = !self.show_token;
                    }
                });
            });
            ui.add_space(2.0);
            let token_resp = ui.add(
                egui::TextEdit::singleline(&mut self.token)
                    .password(!self.show_token)
                    .hint_text("123456789:AA…")
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(13.5, FontFamily::Monospace))
                    .text_color(TEXT)
                    .margin(Margin::symmetric(10, 6))
                    .frame(input_frame()),
            );
            if token_resp.changed() {
                self.save_feedback = None;
            }
            ui.add_space(6.0);

            ui.label(RichText::new("Chat ID").size(12.5).color(MUTED));
            ui.add_space(1.0);
            let chat_resp = ui.add(
                egui::TextEdit::singleline(&mut self.chat_id)
                    .hint_text("например, 123456789")
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(13.5, FontFamily::Monospace))
                    .text_color(TEXT)
                    .margin(Margin::symmetric(10, 6))
                    .frame(input_frame()),
            );
            if chat_resp.changed() {
                self.save_feedback = None;
            }
            ui.add_space(6.0);

            // В одной строке: либо результат последнего сохранения, либо подсказка.
            if let Some(fb) = &self.save_feedback {
                let color = if fb.ok {
                    GREEN
                } else {
                    Color32::from_rgb(240, 126, 116)
                };
                let prefix = if fb.ok { "✓" } else { "×" };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{prefix} {}", fb.text))
                            .size(11.5)
                            .color(color),
                    )
                    .wrap(),
                );
            } else {
                let note = match &self.config_source {
                    Some(src) => {
                        let name = src
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "config.json".to_string());
                        format!("{name} прочитан. «Сохранить» обновит токен и Chat ID в этом файле.")
                    }
                    None => {
                        "config.json не найден. «Сохранить» создаст его рядом с программой."
                            .to_string()
                    }
                };
                ui.add(egui::Label::new(RichText::new(note).size(11.0).color(DIM)).wrap());
            }

            ui.add_space(7.0);
            ui.horizontal(|ui| {
                // Галочка автозапуска слева от кнопки «Сохранить»: строка не растёт по высоте.
                let toggle = autostart_toggle(ui, self.autostart, "Автозапуск с Windows (в трее)")
                    .on_hover_text(
                        "Запускать программу при входе в Windows свёрнутой в трей (запись в реестр Windows)",
                    );
                if toggle.clicked() {
                    autostart_clicked = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let save_resp = ui
                        .add_sized(
                            [152.0, 32.0],
                            egui::Button::new(
                                RichText::new("Сохранить")
                                    .size(13.5)
                                    .color(Color32::from_rgb(232, 250, 240)),
                            )
                            .fill(Color32::from_rgb(30, 102, 74))
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(72, 184, 132))),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Записать токен и Chat ID в config.json");
                    if save_resp.clicked() {
                        save_clicked = true;
                    }
                });
            });
        });
        if save_clicked {
            self.save_settings();
        }
        if autostart_clicked {
            self.toggle_autostart();
        }
    }

    fn actions_card(&mut self, ui: &mut egui::Ui) {
        let pending_kind = self.pending_test.map(|(k, _)| k);
        let mut clicked: Option<TgKind> = None;

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("ПРОВЕРКА").size(11.0).color(MUTED));
            ui.add_space(6.0);

            let idle = pending_kind.is_none();
            let spacing = ui.spacing().item_spacing.x;
            let btn_w = ((ui.available_width() - spacing) / 2.0).max(120.0);

            ui.horizontal(|ui| {
                // Кнопка 1: тест привязки к Telegram.
                let tg_busy = pending_kind == Some(TgKind::TestTelegram);
                let tg_enabled = idle;
                let tg_label = if tg_busy {
                    "Отправка…"
                } else {
                    "Проверить Telegram"
                };
                let tg_resp = ui.add_sized(
                    [btn_w, 40.0],
                    egui::Button::new(RichText::new(tg_label).size(14.5).color(if tg_enabled {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(170, 180, 194)
                    }))
                    .fill(if tg_enabled { BLUE } else { BLUE_DISABLED })
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(
                        1.0,
                        if tg_enabled {
                            Color32::from_rgb(92, 160, 236)
                        } else {
                            Color32::from_rgb(52, 68, 92)
                        },
                    )),
                );
                if tg_enabled {
                    let clicked_tg = tg_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Отправить в Telegram тестовое сообщение для проверки токена и Chat ID")
                        .clicked();
                    if clicked_tg {
                        clicked = Some(TgKind::TestTelegram);
                    }
                } else {
                    let _ = tg_resp.on_hover_text("Дождитесь завершения отправки");
                }

                // Кнопка 2: тест смерти.
                let death_busy = pending_kind == Some(TgKind::TestDeath);
                let death_enabled = idle;
                let death_label = if death_busy {
                    "Отправка…"
                } else {
                    "Тест смерти"
                };
                let death_resp = ui.add_sized(
                    [btn_w, 40.0],
                    egui::Button::new(
                        RichText::new(death_label)
                            .size(14.5)
                            .color(if death_enabled {
                                Color32::from_rgb(255, 214, 210)
                            } else {
                                Color32::from_rgb(170, 150, 150)
                            }),
                    )
                    .fill(if death_enabled { RED_DARK } else { RED_DISABLED })
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(
                        1.0,
                        if death_enabled {
                            RED
                        } else {
                            Color32::from_rgb(74, 52, 54)
                        },
                    )),
                );
                if death_enabled {
                    let clicked_death = death_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Отправить в Telegram тестовое уведомление о смерти персонажа")
                        .clicked();
                    if clicked_death {
                        clicked = Some(TgKind::TestDeath);
                    }
                } else {
                    let _ = death_resp.on_hover_text("Дождитесь завершения отправки");
                }
            });

            if let Some(err) = &self.validation_error {
                ui.add_space(7.0);
                notice_block(ui, false, "Проверьте поля", err);
            }
            if let Some(out) = &self.test_outcome {
                ui.add_space(7.0);
                notice_block(
                    ui,
                    out.ok,
                    &format!("{} • {}", out.title, out.hms),
                    &out.text,
                );
            }
            if let Some(live) = &self.live_outcome {
                ui.add_space(7.0);
                notice_block(
                    ui,
                    live.ok,
                    &format!("Уведомление о смерти • {}", live.hms),
                    &live.text,
                );
            }
        });

        if let Some(kind) = clicked {
            self.start_test(kind);
        }
    }

    fn footer(&self, ui: &mut egui::Ui) {
        ui.add(
            egui::Label::new(
                RichText::new(
                    "На диск пишется только config.json (кнопка «Сохранить»); автозапуск — запись в реестр Windows по галочке. Крестик окна сворачивает программу в трей, выход — через меню значка. Кадры анализируются в памяти; в Telegram уходят текст и снимок при тревоге.",
                )
                .size(11.0)
                .color(DIM),
            )
            .wrap(),
        );
    }
}

impl eframe::App for L2NotifierApp {
    /// Вся фоновая логика интерфейса. Вызывается и когда окно скрыто в трее,
    /// поэтому закрытие перехватывается и обновление статуса работает в любом режиме.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_hidden_pending {
            // Старт по автозапуску: прячем окно, как только eframe его создал.
            self.start_hidden_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        self.drain_events();
        self.sync_config();

        if let Some(tray) = &self.tray {
            tray.set_info(tray::presentation(&self.token, &self.chat_id, &self.status));
        }

        let exit = self.exit_requested.load(Ordering::SeqCst);
        let close_requested = ctx.input(|i| i.viewport().close_requested());

        if exit {
            // Выход разрешён только из меню трея: закрываемся без перехвата.
            self.stop.store(true, Ordering::Relaxed);
            if !close_requested && !self.exit_close_sent {
                self.exit_close_sent = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if close_requested {
            if self.tray.is_some() {
                // Крестик окна: отменяем закрытие и прячем окно в трей.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                // Трей недоступен — обычное закрытие.
                self.stop.store(true, Ordering::Relaxed);
            }
        }

        // Плавное обновление статусов, даже если фоновый поток молчит.
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(Margin {
                        left: 20,
                        right: 20,
                        top: 12,
                        bottom: 10,
                    }),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.header(ui);
                        ui.add_space(7.0);
                        self.status_card(ui);
                        ui.add_space(5.0);
                        self.hp_card(ui);
                        ui.add_space(5.0);
                        self.settings_card(ui);
                        ui.add_space(5.0);
                        self.actions_card(ui);
                        ui.add_space(5.0);
                        self.footer(ui);
                    });
            });
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut tray) = self.tray.take() {
            tray.shutdown();
        }
    }
}

fn test_title(kind: TgKind) -> &'static str {
    match kind {
        TgKind::TestTelegram => "Проверка связи с Telegram",
        TgKind::TestDeath => "Тест смерти",
        TgKind::LiveAlert => "Тревога",
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(10))
}

fn input_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(INPUT_BG)
        .stroke(Stroke::new(1.0, INPUT_BORDER))
        .corner_radius(CornerRadius::same(8))
}

fn hp_bar(ui: &mut egui::Ui, hp_percent: Option<f32>) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let radius = CornerRadius::same(6);
    painter.rect_filled(rect, radius, Color32::from_rgb(44, 27, 30));

    if let Some(hp) = hp_percent {
        let frac = (hp / 100.0).clamp(0.0, 1.0);
        if frac > 0.001 {
            let mut fill_rect = rect;
            fill_rect.set_width((rect.width() * frac).max(5.0).min(rect.width()));
            let fill_color = if hp < HP_ALERT_PERCENT {
                RED
            } else if hp < 35.0 {
                AMBER
            } else {
                Color32::from_rgb(216, 86, 68)
            };
            painter.rect_filled(fill_rect, radius, fill_color);
            // Мягкий блик в верхней части заполнения.
            let mut gloss = fill_rect.shrink2(egui::vec2(2.0, 2.5));
            gloss.set_height((rect.height() * 0.34).max(1.0));
            if gloss.width() > 3.0 {
                painter.rect_filled(
                    gloss,
                    CornerRadius::same(4),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                );
            }
        }
        // Риска порога 15%.
        let tx = rect.left() + rect.width() * (HP_ALERT_PERCENT / 100.0);
        painter.line_segment(
            [
                egui::pos2(tx, rect.top() + 1.0),
                egui::pos2(tx, rect.bottom() - 1.0),
            ],
            Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
        );
    }
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, Color32::from_rgb(70, 46, 50)),
        egui::StrokeKind::Inside,
    );
}

/// Галочка «Автозапуск с Windows (в трее)» высотой со строку кнопки.
/// Кликабельна вся область: и квадратик, и подпись.
fn autostart_toggle(ui: &mut egui::Ui, checked: bool, label: &str) -> egui::Response {
    let font = FontId::new(12.5, FontFamily::Proportional);
    let text_color = if checked { TEXT } else { MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_color);
    let width = 18.0 + 7.0 + galley.size().x;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered();

    let painter = ui.painter();
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 9.0, rect.center().y),
        egui::vec2(18.0, 18.0),
    );
    if checked {
        painter.rect_filled(
            box_rect,
            CornerRadius::same(5),
            Color32::from_rgb(30, 102, 74),
        );
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(5),
            Stroke::new(
                1.0,
                if hovered {
                    Color32::from_rgb(104, 220, 164)
                } else {
                    GREEN
                },
            ),
            egui::StrokeKind::Inside,
        );
        let c = box_rect.center();
        painter.add(egui::Shape::line(
            vec![
                egui::pos2(c.x - 4.2, c.y + 0.1),
                egui::pos2(c.x - 1.2, c.y + 3.1),
                egui::pos2(c.x + 4.2, c.y - 3.4),
            ],
            Stroke::new(1.8, Color32::from_rgb(232, 250, 240)),
        ));
    } else {
        painter.rect_filled(box_rect, CornerRadius::same(5), INPUT_BG);
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(5),
            Stroke::new(
                1.0,
                if hovered {
                    Color32::from_rgb(98, 116, 148)
                } else {
                    INPUT_BORDER
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let text_pos = egui::pos2(
        box_rect.right() + 7.0,
        rect.center().y - galley.size().y / 2.0,
    );
    painter.galley(text_pos, galley, text_color);
    response
}

fn notice_block(ui: &mut egui::Ui, ok: bool, title: &str, text: &str) {
    let (bg, border, badge, fg) = if ok {
        (
            Color32::from_rgb(18, 42, 34),
            Color32::from_rgb(38, 92, 68),
            GREEN,
            Color32::from_rgb(160, 222, 188),
        )
    } else {
        (
            Color32::from_rgb(54, 26, 28),
            Color32::from_rgb(112, 48, 48),
            RED,
            Color32::from_rgb(244, 168, 160),
        )
    };
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if ok { "✓" } else { "×" })
                        .size(16.0)
                        .color(badge),
                );
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).size(12.5).color(TEXT));
                    ui.add(
                        egui::Label::new(RichText::new(text).size(12.0).color(fg))
                            .wrap(),
                    );
                });
            });
        });
}

fn configure_style(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = egui::Visuals::dark();
        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = INPUT_BG;
        v.faint_bg_color = Color32::from_rgb(28, 34, 45);
        v.text_edit_bg_color = Some(INPUT_BG);
        v.selection.bg_fill = Color32::from_rgb(44, 98, 172);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);

        v.widgets.noninteractive.bg_fill = CARD;
        v.widgets.noninteractive.weak_bg_fill = CARD;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

        v.widgets.inactive.bg_fill = Color32::from_rgb(30, 37, 49);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 37, 49);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, INPUT_BORDER);
        v.widgets.inactive.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.inactive.corner_radius = CornerRadius::same(8);

        v.widgets.hovered.bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(88, 106, 138));
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.hovered.corner_radius = CornerRadius::same(8);

        v.widgets.active.bg_fill = Color32::from_rgb(50, 62, 82);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(50, 62, 82);
        v.widgets.active.bg_stroke = Stroke::new(1.0, BLUE);
        v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.active.corner_radius = CornerRadius::same(8);

        v.widgets.open.bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.open.weak_bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.open.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.open.corner_radius = CornerRadius::same(8);

        style.spacing.item_spacing = egui::vec2(10.0, 6.0);
        style.spacing.button_padding = egui::vec2(14.0, 6.0);
        style.spacing.interact_size.y = 32.0;
        // Тонкая плавающая полоса прокрутки не отнимает ширину у карточек.
        style.spacing.scroll.floating = true;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating_width = 4.0;

        style.text_styles = [
            (TextStyle::Heading, FontId::new(24.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(15.0, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(13.5, FontFamily::Monospace)),
        ]
        .into();
    });
}

/// Подключает системные шрифты Windows (Segoe UI и значки), чтобы русский текст
/// и символы ✓ × выглядели аккуратно. Если файлов нет — остаются встроенные шрифты.
/// Шрифты только читаются с диска, ничего не записывается.
fn install_fonts(ctx: &egui::Context) {
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts_dir = windir.join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;

    if let Ok(bytes) = std::fs::read(fonts_dir.join("segoeui.ttf")) {
        fonts.font_data.insert(
            "segoe_ui".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_string());
        changed = true;
    }
    if let Ok(bytes) = std::fs::read(fonts_dir.join("seguisym.ttf")) {
        fonts.font_data.insert(
            "segoe_symbols".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("segoe_symbols".to_string());
        changed = true;
    }
    if let Ok(bytes) = std::fs::read(fonts_dir.join("consola.ttf")) {
        fonts.font_data.insert(
            "consolas".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_string());
        changed = true;
    }
    if changed {
        ctx.set_fonts(fonts);
    }
}
