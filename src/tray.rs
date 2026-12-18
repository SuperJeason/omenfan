//! 系统托盘：独立 Win32 消息线程，托盘图标、提示文本、右键菜单，
//! 以及用原生 GDI 绘制的轻量风扇读数弹出窗（仅弹出时绘制，最小化时不渲染 GPUI）。

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, GetDC, GetDeviceCaps, GetMonitorInfoW, MonitorFromPoint, Rectangle, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_CHARSET,
    DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
    LOGPIXELSY, MONITOR_DEFAULTTONEAREST, MONITORINFO, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    FindWindowW, GetClientRect, GetCursorPos, GetMessageW, GetSystemMetrics, IsWindowVisible,
    LoadCursorW, LoadIconW, MoveWindow, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, ShowWindow, TrackPopupMenu,
    TranslateMessage, HICON, IDC_ARROW, IDI_APPLICATION, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MSG, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN,
    TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS, WA_INACTIVE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP,
};

use crate::engine::{clamp_pct, Mode, Snapshot};

const BG: u32 = 0xF7F6F3;
const BORDER: u32 = 0xD7D4CB;
const GRID_LINE: u32 = 0xEFECE6;
const INK: u32 = 0x161618;
const INK_SOFT: u32 = 0x3D3C39;
const MUTED: u32 = 0x6D6B65;
const FAINT: u32 = 0x9B9890;
const AUTO_MAIN: u32 = 0x1B5EBF;
const MANUAL_MAIN: u32 = 0xC2570A;

const TRAY_ICON_ID: u32 = 1;
const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;
const POPUP_W: f32 = 236.0;
const POPUP_H: f32 = 148.0;

struct Shared {
    snapshot: Arc<Mutex<Snapshot>>,
    exit_requested: Arc<AtomicBool>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static MAIN_TITLE: OnceLock<String> = OnceLock::new();
static POPUP_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_ICON_ADDED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_TIP: Mutex<String> = Mutex::new(String::new());

/// 启动托盘线程。
pub fn start(snapshot: Arc<Mutex<Snapshot>>, exit_requested: Arc<AtomicBool>, title: String) {
    let _ = MAIN_TITLE.set(title);
    let _ = SHARED.set(Shared {
        snapshot,
        exit_requested,
    });
    let _ = thread::Builder::new()
        .name("omenfan-tray".into())
        .spawn(|| unsafe { run_tray_loop() });
}

unsafe fn run_tray_loop() {
    let hinst = GetModuleHandleW(PCWSTR::null())
        .map(|h| HINSTANCE(h.0))
        .unwrap_or_default();

    let wc = WNDCLASSW {
        style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(0),
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: HICON::default(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: w!("OmenfanTrayWindow"),
    };
    let _ = RegisterClassW(&wc);

    let tray = match CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("OmenfanTrayWindow"),
        w!("omenfan-tray"),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        None,
        None,
        Some(hinst),
        None,
    ) {
        Ok(h) => h,
        Err(_) => return,
    };

    let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::SeqCst);

    create_popup_window(hinst);
    add_tray_icon(tray);
    let _ = SetTimer(Some(tray), 1, 1000, None);

    let mut msg = MSG::default();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret.0 <= 0 {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe fn create_popup_window(hinst: HINSTANCE) {
    let wc = WNDCLASSW {
        style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(0),
        lpfnWndProc: Some(popup_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: HICON::default(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: w!("OmenfanTrayPopup"),
    };
    let _ = RegisterClassW(&wc);

    if let Ok(hwnd) = CreateWindowExW(
        WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0),
        w!("OmenfanTrayPopup"),
        w!("omenfan"),
        WINDOW_STYLE(WS_POPUP.0),
        0,
        0,
        100,
        100,
        None,
        None,
        Some(hinst),
        None,
    ) {
        POPUP_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    }
}

unsafe fn load_tray_icon() -> HICON {
    let hinst = GetModuleHandleW(PCWSTR::null())
        .ok()
        .map(|h| HINSTANCE(h.0));
    LoadIconW(hinst, PCWSTR(1 as _))
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
        .unwrap_or_default()
}

fn write_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (slot, code) in dst.iter_mut().take(127).zip(text.encode_utf16()) {
        *slot = code;
    }
}

fn tooltip_text(snap: &Snapshot) -> String {
    let mode = match snap.mode {
        Mode::Manual => format!("手动 {}%", clamp_pct(snap.last_manual)),
        Mode::Auto => "自动曲线".into(),
    };
    if snap.shown >= 0 {
        let mut extra = String::new();
        if snap.fan1 >= 0 {
            extra.push_str(&format!(" · F2 {}%", snap.fan1));
        }
        if snap.zone_c > 0.0 {
            extra.push_str(&format!(" · {:.1}°C", snap.zone_c));
        }
        format!("omenfan · {mode} · 风扇 {}%{extra}", snap.shown)
    } else {
        format!("omenfan · {mode}")
    }
}

unsafe fn add_tray_icon(hwnd: HWND) -> bool {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_ICON.0 | NIF_MESSAGE.0 | NIF_TIP.0);
    nid.uCallbackMessage = TRAY_CALLBACK_MSG;
    nid.hIcon = load_tray_icon();
    let tip = SHARED
        .get()
        .and_then(|s| s.snapshot.lock().ok().map(|g| tooltip_text(&g)))
        .unwrap_or_else(|| "omenfan".into());
    write_tip(&mut nid.szTip, &tip);
    let ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
    TRAY_ICON_ADDED.store(ok, Ordering::SeqCst);
    ok
}

unsafe fn update_tray_icon(hwnd: HWND, tip: &str) {
    if !TRAY_ICON_ADDED.load(Ordering::SeqCst) {
        add_tray_icon(hwnd);
        return;
    }
    if let Ok(mut last) = LAST_TIP.lock() {
        if *last == tip {
            return;
        }
        *last = tip.to_string();
    }
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_TIP;
    write_tip(&mut nid.szTip, tip);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn refresh_tray(hwnd: HWND) {
    let snap = SHARED
        .get()
        .and_then(|s| s.snapshot.lock().ok().map(|g| g.clone()));
    if let Some(snap) = snap {
        update_tray_icon(hwnd, &tooltip_text(&snap));
    }
    let raw = POPUP_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let popup = HWND(raw as *mut c_void);
        if IsWindowVisible(popup).as_bool() {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(
                Some(popup),
                None,
                false,
            );
        }
    }
}

unsafe fn hide_popup() {
    let raw = POPUP_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let popup = HWND(raw as *mut c_void);
        let _ = ShowWindow(popup, SW_HIDE);
    }
}

unsafe fn toggle_popup() {
    let raw = POPUP_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let popup = HWND(raw as *mut c_void);
    if IsWindowVisible(popup).as_bool() {
        let _ = ShowWindow(popup, SW_HIDE);
        return;
    }

    let hdc = GetDC(None);
    let dpi = if hdc.0.is_null() {
        96
    } else {
        let d = GetDeviceCaps(Some(hdc), LOGPIXELSY);
        let _ = ReleaseDC(None, hdc);
        if d > 0 { d } else { 96 }
    };
    let scale = dpi as f32 / 96.0;
    let w = (POPUP_W * scale).round() as i32;
    let h = (POPUP_H * scale).round() as i32;

    let mut work = RECT::default();
    let _ = windows::Win32::UI::WindowsAndMessaging::SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut work as *mut _ as *mut c_void),
        windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt).is_err() || (pt.x == 0 && pt.y == 0) {
        pt = POINT {
            x: work.right - 24,
            y: work.bottom - 8,
        };
    }
    let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(monitor, &mut mi).as_bool() {
        work = mi.rcWork;
    }
    if work.right <= work.left || work.bottom <= work.top {
        work = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
    }
    let margin = (8.0 * scale).round() as i32;
    let mut x = pt.x - w + (20.0 * scale) as i32;
    let mut y = pt.y - h - (12.0 * scale) as i32;
    if x + w > work.right - margin {
        x = work.right - w - margin;
    }
    if x < work.left + margin {
        x = work.left + margin;
    }
    if y < work.top + margin {
        y = work.top + margin;
    }
    if y + h > work.bottom - margin {
        y = work.bottom - h - margin;
    }

    let _ = MoveWindow(popup, x, y, w, h, false);
    let _ = ShowWindow(popup, SW_SHOW);
    let _ = SetForegroundWindow(popup);
    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(popup), None, true);
    let _ = windows::Win32::Graphics::Gdi::UpdateWindow(popup);
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let info = SHARED
        .get()
        .and_then(|s| s.snapshot.lock().ok().map(|g| tooltip_text(&g)))
        .unwrap_or_else(|| "omenfan".into());
    let info = HSTRING::from(info.as_str());
    let gray = windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS(MF_STRING.0 | MF_GRAYED.0);
    let _ = AppendMenuW(menu, gray, 0, &info);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, 1, w!("打开主界面"));
    let _ = AppendMenuW(menu, MF_STRING, 2, w!("退出 omenfan"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let flags = TRACK_POPUP_MENU_FLAGS(TPM_RIGHTBUTTON.0 | TPM_BOTTOMALIGN.0 | TPM_RIGHTALIGN.0);
    let _ = TrackPopupMenu(menu, flags, pt.x, pt.y, None, hwnd, None);
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

fn main_window() -> Option<HWND> {
    let title = MAIN_TITLE.get()?;
    let title = HSTRING::from(title.as_str());
    unsafe { FindWindowW(PCWSTR::null(), &title).ok() }
}

fn restore_main_window() {
    if let Some(hwnd) = main_window() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn exit_app() {
    if let Some(shared) = SHARED.get() {
        shared.exit_requested.store(true, Ordering::SeqCst);
    }
    if let Some(hwnd) = main_window() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_msg != 0 && msg == taskbar_msg {
        TRAY_ICON_ADDED.store(false, Ordering::SeqCst);
        add_tray_icon(hwnd);
        return LRESULT(0);
    }
    if msg == TRAY_CALLBACK_MSG {
        match lparam.0 as u32 {
            WM_LBUTTONUP => toggle_popup(),
            WM_LBUTTONDBLCLK => {
                hide_popup();
                restore_main_window();
            }
            WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_menu(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }
    match msg {
        WM_TIMER => {
            if wparam.0 == 1 {
                refresh_tray(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match (wparam.0 & 0xFFFF) as u32 {
                1 => {
                    hide_popup();
                    restore_main_window();
                }
                2 => {
                    hide_popup();
                    exit_app();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.0.is_null() {
                paint_popup(hwnd, hdc);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            restore_main_window();
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn colorref(rgb: u32) -> COLORREF {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    COLORREF(r | (g << 8) | (b << 16))
}

fn dt(parts: &[windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT]) -> windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT {
    let mut v = 0u32;
    for p in parts {
        v |= p.0;
    }
    windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(v)
}

unsafe fn draw_text(
    hdc: HDC,
    text: &str,
    font: HFONT,
    color: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    SetTextColor(hdc, colorref(color));
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rc = RECT {
        left,
        top,
        right,
        bottom,
    };
    let _ = DrawTextW(hdc, &mut wide, &mut rc, flags);
    SelectObject(hdc, old);
}

unsafe fn paint_popup(hwnd: HWND, hdc: HDC) {
    let snap = SHARED
        .get()
        .and_then(|s| s.snapshot.lock().ok().map(|g| g.clone()))
        .unwrap_or_else(Snapshot::initial);

    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = rc.right;
    let h = rc.bottom;
    if w <= 0 || h <= 0 {
        return;
    }
    let scale = (w as f32 / POPUP_W).max(0.5);
    let s = |v: f32| ((v * scale).round() as i32).max(1);

    let accent_hex = match snap.mode {
        Mode::Manual => MANUAL_MAIN,
        Mode::Auto => AUTO_MAIN,
    };

    // 背景 + 1px 边框
    let bg_brush = CreateSolidBrush(colorref(BG));
    let _ = FillRect(hdc, &rc, bg_brush);
    let border_pen: HPEN = CreatePen(PS_SOLID, 1, colorref(BORDER));
    let old_pen = SelectObject(hdc, HGDIOBJ(border_pen.0));
    let old_brush = SelectObject(hdc, HGDIOBJ(bg_brush.0));
    let _ = Rectangle(hdc, 0, 0, w, h);
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
    let _ = DeleteObject(HGDIOBJ(border_pen.0));

    // 顶部模式色条
    let accent_brush = CreateSolidBrush(colorref(accent_hex));
    let strip = RECT {
        left: 1,
        top: 1,
        right: w - 1,
        bottom: 1 + s(3.),
    };
    let _ = FillRect(hdc, &strip, accent_brush);
    let _ = DeleteObject(HGDIOBJ(accent_brush.0));
    let _ = DeleteObject(HGDIOBJ(bg_brush.0));

    SetBkMode(hdc, TRANSPARENT);

    let font_ui = |px: f32, weight: i32| {
        CreateFontW(
            -s(px),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        )
    };
    let font_num = |px: f32, weight: i32| {
        CreateFontW(
            -s(px),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    };

    let f_brand = font_ui(11.5, 600);
    let f_mode = font_ui(10.5, 600);
    let f_label = font_ui(10.0, FW_NORMAL.0 as i32);
    let f_big = font_num(32.0, 600);
    let f_sec = font_ui(10.5, FW_NORMAL.0 as i32);
    let f_hint = font_ui(9.5, FW_NORMAL.0 as i32);

    let mode_text = match snap.mode {
        Mode::Manual => format!("手动 {}%", clamp_pct(snap.last_manual)),
        Mode::Auto => "自动曲线".into(),
    };
    let speed_text = if snap.shown >= 0 {
        format!("{}%", snap.shown)
    } else {
        "—".into()
    };
    let mut sec_parts: Vec<String> = Vec::new();
    if snap.fan1 >= 0 {
        sec_parts.push(format!("风扇 2  {}%", snap.fan1));
    }
    if snap.zone_c > 0.0 {
        sec_parts.push(format!("热区  {:.1}°C", snap.zone_c));
    }
    if sec_parts.is_empty() {
        sec_parts.push("等待读数".into());
    }
    let secondary = sec_parts.join("  ·  ");

    let left = s(14.);
    let right = w - s(14.);
    let line = dt(&[DT_LEFT, DT_SINGLELINE, DT_VCENTER]);
    draw_text(
        hdc,
        "omenfan",
        f_brand,
        INK,
        left,
        s(12.),
        right,
        s(28.),
        line,
    );
    draw_text(
        hdc,
        &mode_text,
        f_mode,
        accent_hex,
        left,
        s(12.),
        right,
        s(28.),
        dt(&[DT_RIGHT, DT_SINGLELINE, DT_VCENTER]),
    );
    draw_text(
        hdc,
        "当前转速",
        f_label,
        MUTED,
        left,
        s(31.),
        right,
        s(45.),
        line,
    );
    draw_text(
        hdc,
        &speed_text,
        f_big,
        INK,
        s(13.),
        s(42.),
        right,
        s(88.),
        line,
    );
    draw_text(
        hdc,
        &secondary,
        f_sec,
        INK_SOFT,
        left,
        s(92.),
        right,
        s(108.),
        line,
    );

    // 细分隔线
    let divider = RECT {
        left,
        top: s(114.),
        right,
        bottom: s(115.),
    };
    let line_brush = CreateSolidBrush(colorref(GRID_LINE));
    let _ = FillRect(hdc, &divider, line_brush);
    let _ = DeleteObject(HGDIOBJ(line_brush.0));

    draw_text(
        hdc,
        "单击打开主界面",
        f_hint,
        FAINT,
        left,
        s(121.),
        right,
        s(137.),
        line,
    );

    for f in [f_brand, f_mode, f_label, f_big, f_sec, f_hint] {
        if !f.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(f.0));
        }
    }
}
