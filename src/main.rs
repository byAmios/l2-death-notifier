#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! L2 Death Notifier — уведомления о смерти персонажа Lineage II в Telegram.
//!
//! Запуск без аргументов открывает окно программы. Аргумент `--check` выполняет
//! одну диагностику (в консольной/debug-сборке) и ничего не отправляет.
//! Аргумент `--minimized` (его использует автозапуск Windows) запускает
//! программу сразу в трее, без показа окна, если значок трея удалось создать.

use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};

use l2_death_notifier::app::L2NotifierApp;
use l2_death_notifier::monitor::{
    self, MonitorConfig, MonitorStatus, TestDeathEvent, TestDisconnectEvent, UiEvent,
};
use l2_death_notifier::telegram::{self, TelegramRequest, TelegramResult};
use l2_death_notifier::tray;
use l2_death_notifier::{config, single_instance, win};

fn main() {
    win::enable_dpi_awareness();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--check") {
        std::process::exit(run_check());
    }

    // Единственный экземпляр: именованный мьютекс. Вторая копия активирует
    // окно работающей копии и выходит — без мониторов, Telegram и записи
    // config.json. Guard держит handle мьютекса до конца жизни процесса:
    // биндинг ОБЯЗАН жить на уровне тела main, а не арма match (иначе
    // Drop закрывает handle сразу после match и мьютекс освобождается).
    let _single_instance = match single_instance::SingleInstanceGuard::acquire(
        single_instance::MUTEX_NAME,
    ) {
        Ok(single_instance::SingleInstance::Created(guard)) => Some(guard),
        Ok(single_instance::SingleInstance::AlreadyRunning) => {
            eprintln!("Обнаружен уже запущенный экземпляр — активирую окно и выхожу");
            if win::activate_window_by_title(tray::MAIN_WINDOW_TITLE) {
                eprintln!("Окно существующей копии активировано (развёрнуто с трея/фона).");
            } else {
                eprintln!("Окно существующей копии не найдено — просто выхожу.");
            }
            std::process::exit(0);
        }
        Err(error) => {
            eprintln!("Не удалось создать системный мьютекс единственного экземпляра (Win32 error {error}). Запуск отменён, чтобы не допустить две копии программы.");
            std::process::exit(1);
        }
    };

    let start_minimized = args.iter().any(|a| a == "--minimized");

    let startup = config::load_startup_config();
    let shared = Arc::new(Mutex::new(MonitorConfig {
        token: startup.token.clone(),
        chat_id: startup.chat_id.clone(),
        telegram_config_revision: 0,
        scan_region: startup.scan_region.clone(),
        hp_region: startup.hp_region,
        enable_disconnect_detection: startup.enable_disconnect_detection,
        min_alert_interval_sec: startup.min_alert_interval_sec,
        enable_killer_ocr: startup.enable_killer_ocr,
        chat_region: startup.chat_region.clone(),
        ocr_language: startup.ocr_language.clone(),
    }));

    // Telegram API обслуживается одним worker: неограниченная очередь могла
    // накапливать скриншоты во время сетевого сбоя. 4 ожидания + 1 активный запрос.
    let (tg_tx, tg_rx) = mpsc::sync_channel::<TelegramRequest>(telegram::TELEGRAM_QUEUE_CAPACITY);
    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
    let (ack_tx, ack_rx) = mpsc::channel::<TelegramResult>();
    // Тестовые события «смерти»: кнопка UI → фоновый монитор (пайплайн как у реальной тревоги).
    let (test_tx, test_rx) = mpsc::channel::<TestDeathEvent>();
    // Тестовые события «дисконнекта»: кнопка UI → фоновый монитор.
    let (test_disc_tx, test_disc_rx) = mpsc::channel::<TestDisconnectEvent>();
    // Сигнал «Тест OCR»: кнопка UI → фоновый монитор (захват области чата + OCR).
    let (test_ocr_tx, test_ocr_rx) = mpsc::channel::<()>();
    let stop = Arc::new(AtomicBool::new(false));
    let exit_requested = Arc::new(AtomicBool::new(false));
    let tg_tx_app = tg_tx.clone();

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(tray::MAIN_WINDOW_TITLE)
            .with_inner_size([580.0, 800.0])
            .with_min_inner_size([480.0, 640.0])
            .with_resizable(true),
        centered: true,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    let result = eframe::run_native(
        tray::MAIN_WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let _telegram =
                match telegram::spawn_telegram_worker(tg_rx, ui_tx.clone(), ack_tx, ctx.clone()) {
                    Ok(handle) => handle,
                    Err(err) => {
                        eprintln!("Не удалось запустить поток telegram-worker: {err}");
                        let boxed: Box<dyn std::error::Error + Send + Sync> =
                            Box::new(std::io::Error::new(
                                std::io::ErrorKind::Other,
                                format!("поток telegram-worker: {err}"),
                            ));
                        return Err(boxed);
                    }
                };
            let _monitor = match monitor::spawn_monitor(
                shared.clone(),
                tg_tx,
                ack_rx,
                ui_tx,
                ctx.clone(),
                stop.clone(),
                test_rx,
                test_disc_rx,
                test_ocr_rx,
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    eprintln!("Не удалось запустить поток l2-monitor: {err}");
                    let boxed: Box<dyn std::error::Error + Send + Sync> =
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            format!("поток l2-monitor: {err}"),
                        ));
                    return Err(boxed);
                }
            };

            // Значок в трее: зелёный / оранжевый / синий / красный.
            let initial_tray =
                tray::presentation(&startup.token, &startup.chat_id, &MonitorStatus::default());
            let tray = match tray::spawn(ctx.clone(), exit_requested.clone(), initial_tray) {
                Ok(handle) => Some(handle),
                Err(err) => {
                    eprintln!("Значок трея недоступен: {err}. Окно закроется обычным образом.");
                    None
                }
            };

            Ok(Box::new(L2NotifierApp::new(
                cc,
                startup,
                shared,
                tg_tx_app,
                test_tx,
                test_disc_tx,
                test_ocr_tx,
                ui_rx,
                stop,
                tray,
                exit_requested,
                start_minimized,
            )))
        }),
    );

    if let Err(err) = result {
        eprintln!("Не удалось запустить интерфейс L2 Death Notifier: {err}");
        std::process::exit(1);
    }
}

/// Один диагностический скан: печатает найденные окна L2, результат поиска HUD и HP.
/// Ничего не отправляет в Telegram и ничего не пишет на диск.
fn run_check() -> i32 {
    println!(
        "L2 Death Notifier — диагностика ({})",
        win::local_time_hms()
    );
    println!("ОС: Windows, DPI-осведомлённость включена. На диск ничего не записывается.");

    let startup = config::load_startup_config();
    match startup.hp_region {
        Some(r) => println!(
            "Ручная область сканирования: {}×{} px в точке ({}, {}).",
            r.w, r.h, r.x, r.y
        ),
        None => println!("Область сканирования: авто (левый верхний угол окна)."),
    }

    let windows = win::find_l2_windows();
    if windows.is_empty() {
        println!("Окна Lineage II не найдены.");
        println!("Нужно видимое, не свёрнутое окно клиента размером не меньше 640×480.");
        return 2;
    }

    println!("Найдено окон Lineage II: {}", windows.len());
    let mut any_visible_hud = false;
    for (i, w) in windows.iter().enumerate() {
        println!(
            "Окно #{}: hwnd=0x{:X}, PID {}, клиент {}×{} в точке ({}, {})",
            i + 1,
            w.hwnd,
            w.pid,
            w.client_w,
            w.client_h,
            w.origin_x,
            w.origin_y
        );
        let scan = monitor::scan_window(w, startup.scan_region.as_ref(), startup.hp_region);
        if !scan.capture_ok {
            println!("  Захват области HUD не удался (окно вне экрана или GDI недоступен).");
            continue;
        }
        match scan.detected {
            None => {
                println!(
                    "  Снимок {}×{}: полосы CP/HP/MP не найдены. Уберите перекрытие HUD или дождитесь загрузки персонажа.",
                    scan.capture_w, scan.capture_h
                );
            }
            Some(d) => {
                println!(
                    "  Снимок {}×{}: HUD найден (уверенность {:.2}), полоса {}×{} px",
                    scan.capture_w, scan.capture_h, d.score, d.bar_width, d.bar_height
                );
                println!(
                    "  HP: {:.1}% (порог тревоги {:.0}%)",
                    d.hp_percent,
                    monitor::HP_ALERT_PERCENT
                );
                println!(
                    "  Полосы на снимке: CP y={}..{}, HP y={}..{}, MP y={}..{}",
                    d.cp_rect.y0,
                    d.cp_rect.y1,
                    d.hp_rect.y0,
                    d.hp_rect.y1,
                    d.mp_rect.y0,
                    d.mp_rect.y1
                );
                if scan.on_top {
                    any_visible_hud = true;
                    println!("  HUD видим: окно L2 не перекрыто в области полос.");
                } else {
                    println!(
                        "  ВНИМАНИЕ: область HUD перекрыта другим окном — монитор её игнорирует."
                    );
                }
            }
        }
    }
    println!("Готово. В Telegram ничего не отправлялось.");
    if any_visible_hud {
        0
    } else {
        1
    }
}
