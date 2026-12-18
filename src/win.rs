//! Win32 小工具：管理员检查、UAC 重新拉起自己、单实例互斥。

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONERROR, MB_OK, SW_SHOWNORMAL,
    SW_SHOW,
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
                        let _ = ShowWindow(hwnd, SW_SHOW);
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
