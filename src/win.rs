//! Win32 小工具：管理员检查、UAC 重新拉起自己、单实例互斥、自启动与打开链接。

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, IsWindowVisible, MessageBoxW, SetForegroundWindow, ShowWindow,
    MB_ICONERROR, MB_OK, SW_HIDE, SW_RESTORE, SW_SHOWNORMAL,
};

/// 当前进程是否带着提升后的管理员令牌。
pub fn is_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

/// 用 UAC 重新拉起自己；用户点了「是」返回 true。
pub fn relaunch_elevated() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let file = HSTRING::from(exe.as_os_str().to_string_lossy().as_ref());
    let op = HSTRING::from("runas");
    let res = unsafe {
        ShellExecuteW(
            None,
            &op,
            &file,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    res.0 as isize > 32
}

/// 用系统默认浏览器打开 URL。
pub fn open_url(url: &str) -> bool {
    let op = HSTRING::from("open");
    let target = HSTRING::from(url);
    let res = unsafe {
        ShellExecuteW(
            None,
            &op,
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    res.0 as isize > 32
}

const AUTOSTART_TASK: &str = "omenfan-autostart";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn schtasks() -> Command {
    let mut cmd = Command::new("schtasks.exe");
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null());
    cmd
}

/// 是否已设置登录自启动（任务计划程序最高权限任务）。
pub fn is_autostart_enabled() -> bool {
    schtasks()
        .args(["/Query", "/TN", AUTOSTART_TASK])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// 开启/关闭登录自启动。开启时创建最高权限计划任务，登录后静默以管理员身份运行。
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败：{e}"))?;
        let exe = exe.to_string_lossy();
        let tr = format!("\"{exe}\"");
        let output = schtasks()
            .args([
                "/Create",
                "/F",
                "/TN",
                AUTOSTART_TASK,
                "/TR",
                &tr,
                "/SC",
                "ONLOGON",
                "/RL",
                "HIGHEST",
            ])
            .output()
            .map_err(|e| format!("调用 schtasks 失败：{e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let detail = schtasks_error(&output);
        Err(if detail.is_empty() {
            "创建自启动任务失败".into()
        } else {
            format!("创建自启动任务失败：{detail}")
        })
    } else {
        if !is_autostart_enabled() {
            return Ok(());
        }
        let output = schtasks()
            .args(["/Delete", "/F", "/TN", AUTOSTART_TASK])
            .output()
            .map_err(|e| format!("调用 schtasks 失败：{e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let detail = schtasks_error(&output);
        Err(if detail.is_empty() {
            "删除自启动任务失败".into()
        } else {
            format!("删除自启动任务失败：{detail}")
        })
    }
}

fn schtasks_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = stderr.trim();
    if !text.is_empty() {
        return text.lines().last().unwrap_or(text).to_string();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.trim().lines().last().unwrap_or("").to_string()
}

/// 主窗口当前是否隐藏或处于最小化状态。
pub fn is_window_hidden_or_minimized(title: &str) -> bool {
    let title = HSTRING::from(title);
    unsafe {
        match FindWindowW(PCWSTR::null(), &title) {
            Ok(hwnd) => !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool(),
            Err(_) => false,
        }
    }
}

/// 将主窗口隐藏到系统托盘（从任务栏移除，仅保留托盘图标）。
pub fn hide_window(title: &str) -> bool {
    let title = HSTRING::from(title);
    unsafe {
        match FindWindowW(PCWSTR::null(), &title) {
            Ok(hwnd) => ShowWindow(hwnd, SW_HIDE).as_bool(),
            Err(_) => false,
        }
    }
}

pub fn error_box(title: &str, text: &str) {
    let text = HSTRING::from(text);
    let title = HSTRING::from(title);
    unsafe {
        MessageBoxW(None, &text, &title, MB_OK | MB_ICONERROR);
    }
}

pub struct SingleInstance {
    _handle: HANDLE,
}

/// 已经有实例在跑就把它叫到前面并返回 None。
pub fn acquire_single_instance(title: &str, demo: bool) -> Option<SingleInstance> {
    let name = if demo {
        w!("Local\\omenfan_single_demo")
    } else {
        w!("Local\\omenfan_single")
    };
    unsafe {
        match CreateMutexW(None, false, name) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let title = HSTRING::from(title);
                    if let Ok(hwnd) = FindWindowW(PCWSTR::null(), &title) {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    let _ = CloseHandle(handle);
                    None
                } else {
                    Some(SingleInstance { _handle: handle })
                }
            }
            Err(_) => Some(SingleInstance {
                _handle: HANDLE::default(),
            }),
        }
    }
}
