//! Значок в системной области уведомлений Windows (трей).
//!
//! Фоновый поток создаёт скрытое служебное окно с иконкой и цветными
//! состояниями: зелёный, оранжевый, синий, красный. Клик по значку
//! разворачивает главное окно, правая кнопка открывает меню с пунктами
//! «Открыть окно» и «Выход из программы». На диск ничего не пишется.

#![allow(
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::upper_case_acronyms
)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::monitor::{MonitorState, MonitorStatus};
use crate::win;
use eframe::egui;

type HWND = *mut c_void;
type HINSTANCE = *mut c_void;
type HICON = *mut c_void;
type HBITMAP = *mut c_void;
type HGDIOBJ = *mut c_void;
type HDC = *mut c_void;
type HMENU = *mut c_void;
type HANDLE = *mut c_void;
type HBRUSH = *mut c_void;
type HCURSOR = *mut c_void;

/// Заголовок главного окна программы (по нему трей находит окно для показа).
pub const MAIN_WINDOW_TITLE: &str = "L2 Death Notifier";

const TRAY_CLASS: &str = "L2DeathNotifierTrayHost";
const TRAY_HOST_TITLE: &str = "L2 Death Notifier Tray Host";
const TRAY_ICON_ID: u32 = 1;

const WM_NULL: u32 = 0x0000;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_QUIT: u32 = 0x0012;
const WM_COMMAND: u32 = 0x0111;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_APP: u32 = 0x8000;
const TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const ID_OPEN: u32 = 0x1001;
const ID_EXIT: u32 = 0x1002;

const PM_REMOVE: u32 = 0x0001;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIF_MESSAGE: u32 = 0x0001;
const NIF_ICON: u32 = 0x0002;
const NIF_TIP: u32 = 0x0004;

const MF_STRING: u32 = 0x0000;
const MF_SEPARATOR: u32 = 0x0800;
const TPM_LEFTALIGN: u32 = 0x0000;
const TPM_RIGHTBUTTON: u32 = 0x0002;

const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;

const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;

const ICON_SIZE: i32 = 32;

#[repr(C)]
#[derive(Clone, Copy)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct WNDCLASSEXW {
    cbSize: u32,
    style: u32,
    lpfnWndProc: Option<unsafe extern "system" fn(HWND, u32, usize, isize) -> isize>,
    cbClsExtra: i32,
    cbWndExtra: i32,
    hInstance: HINSTANCE,
    hIcon: HICON,
    hCursor: HCURSOR,
    hbrBackground: HBRUSH,
    lpszMenuName: *const u16,
    lpszClassName: *const u16,
    hIconSm: HICON,
}

#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: u32,
    wParam: usize,
    lParam: isize,
    time: u32,
    pt: POINT,
    lPrivate: u32,
}

/// Точная раскладка NOTIFYICONDATAW (x64, 976 байт).
#[repr(C)]
struct NOTIFYICONDATAW {
    cbSize: u32,
    hWnd: HWND,
    uID: u32,
    uFlags: u32,
    uCallbackMessage: u32,
    hIcon: HICON,
    szTip: [u16; 128],
    dwState: u32,
    dwStateMask: u32,
    szInfo: [u16; 256],
    uVersion: u32,
    szInfoTitle: [u16; 64],
    dwInfoFlags: u32,
    guidItem: GUID,
    hBalloonIcon: HICON,
}

#[repr(C)]
struct ICONINFO {
    fIcon: i32,
    xHotspot: u32,
    yHotspot: u32,
    hbmMask: HBITMAP,
    hbmColor: HBITMAP,
}

#[repr(C)]
struct BITMAPINFOHEADER {
    biSize: u32,
    biWidth: i32,
    biHeight: i32,
    biPlanes: u16,
    biBitCount: u16,
    biCompression: u32,
    biSizeImage: u32,
    biXPelsPerMeter: i32,
    biYPelsPerMeter: i32,
    biClrUsed: u32,
    biClrImportant: u32,
}

#[repr(C)]
struct BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER,
    bmiColors: [u32; 3],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(lpWndClass: *const WNDCLASSEXW) -> u16;
    fn UnregisterClassW(lpClassName: *const u16, hInstance: HINSTANCE) -> i32;
    fn CreateWindowExW(
        dwExStyle: u32,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: u32,
        x: i32,
        y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: HWND,
        hMenu: HMENU,
        hInstance: HINSTANCE,
        lpParam: *mut c_void,
    ) -> HWND;
    fn DefWindowProcW(hWnd: HWND, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn DestroyWindow(hWnd: HWND) -> i32;
    fn PeekMessageW(
        lpMsg: *mut MSG,
        hWnd: HWND,
        wMsgFilterMin: u32,
        wMsgFilterMax: u32,
        wRemoveMsg: u32,
    ) -> i32;
    fn TranslateMessage(lpMsg: *const MSG) -> i32;
    fn DispatchMessageW(lpMsg: *const MSG) -> isize;
    fn PostQuitMessage(nExitCode: i32);
    fn PostMessageW(hWnd: HWND, Msg: u32, wParam: usize, lParam: isize) -> i32;
    fn RegisterWindowMessageW(lpString: *const u16) -> u32;
    fn Shell_NotifyIconW(dwMessage: u32, lpData: *const NOTIFYICONDATAW) -> i32;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(hMenu: HMENU, uFlags: u32, uIDNewItem: usize, lpNewItem: *const u16) -> i32;
    fn SetMenuDefaultItem(hMenu: HMENU, uItem: u32, fByPos: u32) -> i32;
    fn TrackPopupMenu(
        hMenu: HMENU,
        uFlags: u32,
        x: i32,
        y: i32,
        nReserved: i32,
        hWnd: HWND,
        prcRect: *const c_void,
    ) -> i32;
    fn DestroyMenu(hMenu: HMENU) -> i32;
    fn GetCursorPos(lpPoint: *mut POINT) -> i32;
    fn SetForegroundWindow(hWnd: HWND) -> i32;
    fn ShowWindow(hWnd: HWND, nCmdShow: i32) -> i32;
    fn IsIconic(hWnd: HWND) -> i32;
    fn BringWindowToTop(hWnd: HWND) -> i32;
    fn CreateIconIndirect(piconinfo: *const ICONINFO) -> HICON;
    fn DestroyIcon(hIcon: HICON) -> i32;
    fn GetDC(hWnd: HWND) -> HDC;
    fn ReleaseDC(hWnd: HWND, hDC: HDC) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: HDC) -> HDC;
    fn CreateDIBSection(
        hdc: HDC,
        pbmi: *const BITMAPINFO,
        usage: u32,
        ppvBits: *mut *mut c_void,
        hSection: HANDLE,
        offset: u32,
    ) -> HBITMAP;
    fn CreateBitmap(
        nWidth: i32,
        nHeight: i32,
        nPlanes: u32,
        nBitCount: u32,
        lpBits: *const c_void,
    ) -> HBITMAP;
    fn DeleteObject(ho: HGDIOBJ) -> i32;
    fn DeleteDC(hdc: HDC) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> HINSTANCE;
    fn Sleep(dwMilliseconds: u32);
}

/// Цвет значка в трее.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrayState {
    /// Всё работает: HUD виден, мониторинг активен (или тревога доставлена).
    Green = 0,
    /// Что-то видно, но работает не полностью: запуск, HUD не найден,
    /// подтверждение низкого HP, отправка тревоги.
    Orange = 1,
    /// Telegram не подключён: не заполнены или некорректны токен / Chat ID.
    Blue = 2,
    /// Совсем не работает: окно Lineage II не найдено или тревога не отправлена.
    Red = 3,
    /// Тревога: HP ниже порога, смерть персонажа, защёлка смерти — розовый,
    /// чтобы не путать с оранжевым «внимание» и красным «ошибка».
    Pink = 4,
}

impl TrayState {
    pub const ALL: [TrayState; 5] = [
        TrayState::Green,
        TrayState::Orange,
        TrayState::Blue,
        TrayState::Red,
        TrayState::Pink,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            TrayState::Green => "работает",
            TrayState::Orange => "внимание",
            TrayState::Blue => "Telegram не подключён",
            TrayState::Red => "не работает",
            TrayState::Pink => "тревога",
        }
    }

    fn base_rgb(self) -> [f32; 3] {
        match self {
            TrayState::Green => [58.0, 196.0, 112.0],
            TrayState::Orange => [246.0, 158.0, 44.0],
            TrayState::Blue => [60.0, 142.0, 240.0],
            TrayState::Red => [234.0, 74.0, 68.0],
            TrayState::Pink => [255.0, 105.0, 180.0],
        }
    }
}

/// Что показывать в трее: цвет значка и всплывающая подсказка.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayInfo {
    pub state: TrayState,
    pub tooltip: String,
}

fn telegram_configured(token: &str, chat_id: &str) -> bool {
    let token = token.trim();
    let chat = chat_id.trim();
    if chat.is_empty() || token.is_empty() || token.chars().any(char::is_whitespace) {
        return false;
    }
    match token.split_once(':') {
        Some((id, secret)) => !id.is_empty() && !secret.is_empty(),
        None => false,
    }
}

/// Определяет цвет значка и подсказку по полям подключения и статусу монитора.
/// Токен и Chat ID в подсказку не попадают.
pub fn presentation(token: &str, chat_id: &str, status: &MonitorStatus) -> TrayInfo {
    if !telegram_configured(token, chat_id) {
        return TrayInfo {
            state: TrayState::Blue,
            tooltip: "L2 Death Notifier — Telegram не подключён: укажите токен бота и Chat ID"
                .to_string(),
        };
    }

    let state = match status.state {
        MonitorState::Monitoring | MonitorState::AlertSent => TrayState::Green,
        MonitorState::Starting | MonitorState::HudNotFound => TrayState::Orange,
        MonitorState::LowHpConfirming | MonitorState::SendingAlert | MonitorState::AlertArmed => {
            TrayState::Pink
        }
        MonitorState::NoGameWindow | MonitorState::AlertSendFailed => TrayState::Red,
    };
    let headline = status.headline.trim();
    let headline = if headline.is_empty() {
        "мониторинг"
    } else {
        headline
    };
    TrayInfo {
        state,
        tooltip: format!("L2 Death Notifier — {}: {headline}", state.label()),
    }
}

struct TrayContext {
    ctx: egui::Context,
    exit_requested: Arc<AtomicBool>,
}

thread_local! {
    static TRAY_CONTEXT: RefCell<Option<TrayContext>> = const { RefCell::new(None) };
}

fn with_tray_context(f: impl FnOnce(&TrayContext)) {
    TRAY_CONTEXT.with(|cell| {
        let borrow = cell.borrow();
        if let Some(ctx) = borrow.as_ref() {
            f(ctx);
        }
    });
}

fn clear_tray_context() {
    TRAY_CONTEXT.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Показывает и поднимает главное окно программы (из скрытого или свёрнутого состояния).
fn show_main_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    if let Some(hwnd) = win::find_window_by_pid_and_title(std::process::id(), MAIN_WINDOW_TITLE) {
        let hwnd = hwnd as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }
    }
    ctx.request_repaint();
}

/// Просит программу закрыться: взводит общий флаг выхода и шлёт WM_CLOSE главному окну.
fn request_exit(ctx: &egui::Context, exit_requested: &Arc<AtomicBool>) {
    exit_requested.store(true, Ordering::SeqCst);
    if let Some(hwnd) = win::find_window_by_pid_and_title(std::process::id(), MAIN_WINDOW_TITLE) {
        unsafe {
            PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
    }
    ctx.request_repaint();
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let open = to_wide("Открыть окно");
    let exit = to_wide("Выход из программы");
    AppendMenuW(menu, MF_STRING, ID_OPEN as usize, open.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, ID_EXIT as usize, exit.as_ptr());
    SetMenuDefaultItem(menu, ID_OPEN, 0);

    let mut pt = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut pt) != 0 {
        // Обязательная последовательность для корректного закрытия меню трея.
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
    }
    DestroyMenu(menu);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        TRAY_CALLBACK => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                with_tray_context(|c| show_main_window(&c.ctx));
            } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_tray_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            match id {
                ID_OPEN => with_tray_context(|c| show_main_window(&c.ctx)),
                ID_EXIT => with_tray_context(|c| {
                    request_exit(&c.ctx, &c.exit_requested);
                }),
                _ => {}
            }
            0
        }
        // Закрытие служебного окна ведёт только к штатному завершению цикла значка.
        WM_CLOSE => 0,
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Рисует значок 32×32 (RGBA): цветной круг с белой линией пульса.
fn make_tray_rgba(state: TrayState) -> [u8; 4096] {
    const PULSE: [(f32, f32); 7] = [
        (5.0, 17.0),
        (11.0, 17.0),
        (14.0, 10.5),
        (17.0, 22.5),
        (20.0, 15.0),
        (22.0, 17.0),
        (27.0, 17.0),
    ];
    let base = state.base_rgb();
    let mut out = [0u8; 4096];
    for y in 0..ICON_SIZE as usize {
        for x in 0..ICON_SIZE as usize {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = fx - 16.0;
            let dy = fy - 16.0;
            let dist = (dx * dx + dy * dy).sqrt();
            let circle = (15.0 - dist + 0.5).clamp(0.0, 1.0);
            if circle <= 0.0 {
                continue;
            }
            // Лёгкий объём: светлее сверху-слева, темнее по краю.
            let gradient = (-(dx + dy) / 34.0).clamp(-1.0, 1.0);
            let mut factor = 1.0 + 0.20 * gradient;
            let edge = ((dist - 12.3) / 1.8).clamp(0.0, 1.0);
            factor *= 1.0 - 0.38 * edge;

            let mut r = base[0] * factor;
            let mut g = base[1] * factor;
            let mut b = base[2] * factor;

            let mut pulse_dist = f32::MAX;
            for pair in PULSE.windows(2) {
                let d = dist_to_segment(fx, fy, pair[0], pair[1]);
                if d < pulse_dist {
                    pulse_dist = d;
                }
            }
            let ink = (1.25 - pulse_dist + 0.5).clamp(0.0, 1.0);
            if ink > 0.0 {
                r = r * (1.0 - ink) + 250.0 * ink;
                g = g * (1.0 - ink) + 252.0 * ink;
                b = b * (1.0 - ink) + 255.0 * ink;
            }

            let idx = (y * ICON_SIZE as usize + x) * 4;
            out[idx] = r.round().clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[idx + 3] = (circle * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn dist_to_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let wx = px - a.0;
    let wy = py - a.1;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = a.0 + vx * t;
    let cy = a.1 + vy * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

unsafe fn create_icon_from_rgba(rgba: &[u8; 4096]) -> Option<HICON> {
    let screen = GetDC(null_mut());
    if screen.is_null() {
        return None;
    }
    let mem = CreateCompatibleDC(screen);
    if mem.is_null() {
        ReleaseDC(null_mut(), screen);
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: ICON_SIZE,
            biHeight: -ICON_SIZE, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [0; 3],
    };
    let mut bits: *mut c_void = null_mut();
    let color_bmp = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if color_bmp.is_null() || bits.is_null() {
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        return None;
    }

    // DIB хранит BGRA, а исходник — RGBA (оба top-down).
    let dst = std::slice::from_raw_parts_mut(bits as *mut u8, 4096);
    for px in 0..(ICON_SIZE as usize * ICON_SIZE as usize) {
        let o = px * 4;
        dst[o] = rgba[o + 2];
        dst[o + 1] = rgba[o + 1];
        dst[o + 2] = rgba[o];
        dst[o + 3] = rgba[o + 3];
    }

    // Для 32-битных иконок маска прозрачности не обязательна, но нужна пустая.
    let mask_bits = [0u8; 32 * 32 / 8];
    let mask_bmp = CreateBitmap(
        ICON_SIZE,
        ICON_SIZE,
        1,
        1,
        mask_bits.as_ptr() as *const c_void,
    );
    let icon = if mask_bmp.is_null() {
        null_mut()
    } else {
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(mask_bmp);
        icon
    };
    DeleteObject(color_bmp);
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);
    if icon.is_null() {
        None
    } else {
        Some(icon)
    }
}

fn build_nid(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK;
    nid.hIcon = icon;
    let max_len = nid.szTip.len() - 1;
    let tip: Vec<u16> = tooltip.encode_utf16().take(max_len).collect();
    for (dst, src) in nid.szTip.iter_mut().zip(tip) {
        *dst = src;
    }
    nid
}

fn current_info(info: &Arc<Mutex<TrayInfo>>) -> TrayInfo {
    match info.lock() {
        Ok(cur) => cur.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

unsafe fn cleanup_tray(hwnd: HWND, icons: &[HICON; 5], hinst: HINSTANCE) {
    if !hwnd.is_null() {
        DestroyWindow(hwnd);
    }
    for &icon in icons {
        if !icon.is_null() {
            DestroyIcon(icon);
        }
    }
    if !hinst.is_null() {
        let class_name = to_wide(TRAY_CLASS);
        UnregisterClassW(class_name.as_ptr(), hinst);
    }
}

unsafe fn init_tray_runtime() -> Result<(HWND, [HICON; 5], HINSTANCE), String> {
    let hinst = GetModuleHandleW(null());
    if hinst.is_null() {
        return Err("не удалось получить дескриптор модуля процесса".to_string());
    }
    let class_name = to_wide(TRAY_CLASS);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: null_mut(),
    };
    if RegisterClassExW(&wc) == 0 {
        return Err("не удалось зарегистрировать класс окна трея".to_string());
    }
    let title = to_wide(TRAY_HOST_TITLE);
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        0,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        hinst,
        null_mut(),
    );
    if hwnd.is_null() {
        UnregisterClassW(class_name.as_ptr(), hinst);
        return Err("не удалось создать служебное окно трея".to_string());
    }

    let mut icons: [HICON; 5] = [null_mut(); 5];
    for (i, state) in TrayState::ALL.iter().enumerate() {
        let rgba = make_tray_rgba(*state);
        match create_icon_from_rgba(&rgba) {
            Some(icon) => icons[i] = icon,
            None => {
                cleanup_tray(hwnd, &icons, hinst);
                return Err("не удалось создать значки трея".to_string());
            }
        }
    }
    Ok((hwnd, icons, hinst))
}

struct WorkerArgs {
    ctx: egui::Context,
    exit_requested: Arc<AtomicBool>,
    info: Arc<Mutex<TrayInfo>>,
    stop: Arc<AtomicBool>,
    hwnd_shared: Arc<AtomicIsize>,
    ready_tx: mpsc::Sender<Result<(), String>>,
}

fn run_tray_worker(args: WorkerArgs) {
    let WorkerArgs {
        ctx,
        exit_requested,
        info,
        stop,
        hwnd_shared,
        ready_tx,
    } = args;

    TRAY_CONTEXT.with(|cell| {
        *cell.borrow_mut() = Some(TrayContext {
            ctx: ctx.clone(),
            exit_requested: exit_requested.clone(),
        });
    });

    let (hwnd, icons, hinst) = match unsafe { init_tray_runtime() } {
        Ok(v) => v,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            clear_tray_context();
            return;
        }
    };
    hwnd_shared.store(hwnd as isize, Ordering::SeqCst);

    // Добавляем значок; проводник может быть ещё не готов сразу после входа в
    // систему (в том числе при автозапуске), поэтому ждём до ~4 секунд.
    let initial = current_info(&info);
    let mut added = false;
    for attempt in 0..20 {
        let nid = build_nid(hwnd, icons[initial.state.index()], &initial.tooltip);
        if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } != 0 {
            added = true;
            break;
        }
        if attempt < 19 {
            unsafe { Sleep(200) };
        }
    }
    if !added {
        unsafe { cleanup_tray(hwnd, &icons, hinst) };
        hwnd_shared.store(0, Ordering::SeqCst);
        let _ = ready_tx.send(Err(
            "не удалось добавить значок в область уведомлений".to_string()
        ));
        clear_tray_context();
        return;
    }

    let taskbar_created = unsafe { RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr()) };
    let _ = ready_tx.send(Ok(()));

    let mut applied_state: Option<TrayState> = Some(initial.state);
    let mut applied_tip: String = initial.tooltip;
    let mut msg: MSG = unsafe { std::mem::zeroed() };

    loop {
        let mut quit = false;
        unsafe {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    quit = true;
                    break;
                }
                if taskbar_created != 0 && msg.message == taskbar_created {
                    // Проводник перезапустился — заново регистрируем значок.
                    let cur = current_info(&info);
                    let nid = build_nid(hwnd, icons[cur.state.index()], &cur.tooltip);
                    if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                        applied_state = Some(cur.state);
                        applied_tip = cur.tooltip;
                    } else {
                        applied_state = None;
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if quit || stop.load(Ordering::SeqCst) {
            break;
        }

        let cur = current_info(&info);
        if applied_state != Some(cur.state) || applied_tip != cur.tooltip {
            let nid = build_nid(hwnd, icons[cur.state.index()], &cur.tooltip);
            let mut ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } != 0;
            if !ok {
                ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } != 0;
            }
            if ok {
                applied_state = Some(cur.state);
                applied_tip = cur.tooltip;
            }
        }
        unsafe { Sleep(80) };
    }

    let last_state = applied_state.unwrap_or(initial.state);
    let nid = build_nid(hwnd, icons[last_state.index()], &applied_tip);
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        cleanup_tray(hwnd, &icons, hinst);
    }
    hwnd_shared.store(0, Ordering::SeqCst);
    clear_tray_context();
}

/// Управление фоновым потоком значка. При удалении значок убирается из трея.
pub struct TrayHandle {
    info: Arc<Mutex<TrayInfo>>,
    stop: Arc<AtomicBool>,
    hwnd: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// Обновляет цвет и подсказку значка (потокобезопасно).
    pub fn set_info(&self, info: TrayInfo) {
        if let Ok(mut cur) = self.info.lock() {
            if *cur != info {
                *cur = info;
            }
        }
    }

    pub fn shutdown(&mut self) {
        let Some(handle) = self.thread.take() else {
            return;
        };
        self.stop.store(true, Ordering::SeqCst);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        let _ = handle.join();
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Создаёт значок в трее и запускает его фоновый поток.
/// Возвращает ошибку, если значок добавить не удалось — тогда программа
/// работает без трея и закрывается обычным образом.
pub fn spawn(
    ctx: egui::Context,
    exit_requested: Arc<AtomicBool>,
    initial: TrayInfo,
) -> Result<TrayHandle, String> {
    let info = Arc::new(Mutex::new(initial));
    let stop = Arc::new(AtomicBool::new(false));
    let hwnd: Arc<AtomicIsize> = Arc::new(AtomicIsize::new(0));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let args = WorkerArgs {
        ctx,
        exit_requested,
        info: info.clone(),
        stop: stop.clone(),
        hwnd_shared: hwnd.clone(),
        ready_tx,
    };
    let thread = thread::Builder::new()
        .name("l2-tray".to_string())
        .spawn(move || run_tray_worker(args))
        .map_err(|e| format!("не удалось запустить поток трея: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(TrayHandle {
            info,
            stop,
            hwnd,
            thread: Some(thread),
        }),
        Ok(Err(err)) => {
            let _ = thread.join();
            Err(err)
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            let raw = hwnd.load(Ordering::SeqCst);
            if raw != 0 {
                unsafe {
                    PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
                }
            }
            let _ = thread.join();
            Err("поток значка трея не ответил вовремя".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_for(state: MonitorState) -> MonitorStatus {
        MonitorStatus {
            state,
            headline: "Проверка статуса".to_string(),
            ..MonitorStatus::default()
        }
    }

    #[test]
    fn presentation_colors_follow_connection_and_monitor_state() {
        let status = status_for(MonitorState::Monitoring);

        // Без корректных данных Telegram значок всегда синий, независимо от мониторинга.
        for (token, chat) in [
            ("", ""),
            ("123456:ABC", ""),
            ("", "123"),
            ("123456ABC", "123"),
            (" :ABC", "123"),
            ("123456:", "123"),
            ("123456:AB C", "123"),
            ("123456:ABC", "   "),
        ] {
            let info = presentation(token, chat, &status);
            assert_eq!(info.state, TrayState::Blue, "token={token:?} chat={chat:?}");
            assert!(info.tooltip.contains("Telegram не подключён"));
        }

        let token = "123456:ABC";
        let chat = "987654321";
        let expected = [
            (MonitorState::Monitoring, TrayState::Green),
            (MonitorState::AlertSent, TrayState::Green),
            (MonitorState::Starting, TrayState::Orange),
            (MonitorState::HudNotFound, TrayState::Orange),
            (MonitorState::LowHpConfirming, TrayState::Pink),
            (MonitorState::SendingAlert, TrayState::Pink),
            (MonitorState::AlertArmed, TrayState::Pink),
            (MonitorState::NoGameWindow, TrayState::Red),
            (MonitorState::AlertSendFailed, TrayState::Red),
        ];
        for (monitor_state, tray_state) in expected {
            let info = presentation(token, chat, &status_for(monitor_state));
            assert_eq!(info.state, tray_state, "{monitor_state:?}");
            assert!(info.tooltip.contains("Проверка статуса"));
            assert!(!info.tooltip.contains(token));
            assert!(!info.tooltip.contains(chat));
        }
    }

    #[test]
    fn tray_icons_are_valid_rgba_with_distinct_colors_and_pulse() {
        let mut base_pixels = Vec::new();
        for state in TrayState::ALL {
            let rgba = make_tray_rgba(state);
            assert_eq!(rgba.len(), 4096);
            // Углы прозрачные.
            assert_eq!(rgba[3], 0, "{state:?} top-left alpha");
            assert_eq!(
                rgba[(31 * 32 + 31) * 4 + 3],
                0,
                "{state:?} bottom-right alpha"
            );
            // Внутри круга есть непрозрачные цветные пиксели, отличные от белой линии.
            let o = (24 * 32 + 16) * 4;
            let pixel = [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]];
            assert_eq!(pixel[3], 255, "{state:?} sample alpha");
            base_pixels.push(pixel);
            // Белая линия пульса присутствует.
            let white = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] >= 200 && p[0] > 225 && p[1] > 225 && p[2] > 225)
                .count();
            assert!(white >= 15, "{state:?}: белых пикселей {white}");
        }
        for i in 0..base_pixels.len() {
            for j in (i + 1)..base_pixels.len() {
                assert_ne!(base_pixels[i], base_pixels[j], "цвета состояний совпали");
            }
        }
        let green = base_pixels[0];
        let orange = base_pixels[1];
        let blue = base_pixels[2];
        let red = base_pixels[3];
        assert!(green[1] > green[0], "зелёный должен быть зелёным");
        assert!(orange[0] > orange[2], "оранжевый должен быть тёплым");
        assert!(blue[2] > blue[0], "синий должен быть синим");
        assert!(
            red[0] > red[1] && red[0] > red[2],
            "красный должен быть красным"
        );
    }

    #[test]
    fn notifyicondata_size_matches_windows_x64() {
        assert_eq!(std::mem::size_of::<NOTIFYICONDATAW>(), 976);
        let info = presentation("", "", &MonitorStatus::default());
        assert_eq!(info.state, TrayState::Blue);
    }

    /// Необязательный тест: сохраняет увеличенные превью значков в папку из
    /// переменной L2_TRAY_PREVIEW_DIR (только для визуальной проверки).
    #[test]
    fn save_tray_icon_previews_when_requested() {
        let Ok(dir) = std::env::var("L2_TRAY_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        let scale = 8usize;
        for state in TrayState::ALL {
            let rgba = make_tray_rgba(state);
            let size = 32 * scale;
            let mut big = vec![0u8; size * size * 4];
            for y in 0..32 {
                for x in 0..32 {
                    let src = (y * 32 + x) * 4;
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let dst = ((y * scale + sy) * size + (x * scale + sx)) * 4;
                            big[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
                        }
                    }
                }
            }
            let img = image::RgbaImage::from_raw(size as u32, size as u32, big).unwrap();
            img.save(dir.join(format!("tray-{}.png", state.index())))
                .unwrap();
        }
    }
}
