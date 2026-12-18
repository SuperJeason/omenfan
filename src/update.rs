//! 自动检查更新：用 WinHTTP 请求 GitHub 最新 Release，解析版本号与发布页地址。

use std::ffi::c_void;
use std::ptr;

use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

const FALLBACK_URL: &str = "https://github.com/SuperJeason/omenfan/releases";

pub struct LatestRelease {
    pub version: String,
    pub url: String,
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn http_err(prefix: &str, e: windows::core::Error) -> String {
    let msg = e.message();
    if msg.is_empty() {
        format!("{prefix}（0x{:08X}）", e.code().0 as u32)
    } else {
        format!("{prefix}：{msg}")
    }
}

/// 查询 GitHub 最新 Release；返回版本号（如 v0.1.0）和发布页地址。
pub fn check_latest() -> Result<LatestRelease, String> {
    unsafe {
        let session = WinHttpOpen(
            w!("omenfan"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHTTP 初始化失败".into());
        }
        let session = WinHttpHandle(session);
        let _ = WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 10000);

        let connect = WinHttpConnect(
            session.0,
            w!("api.github.com"),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        );
        if connect.is_null() {
            return Err("连接 GitHub 失败".into());
        }
        let connect = WinHttpHandle(connect);

        let request = WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            w!("/repos/SuperJeason/omenfan/releases/latest"),
            PCWSTR::null(),
            PCWSTR::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err("创建更新请求失败".into());
        }
        let request = WinHttpHandle(request);

        let headers: Vec<u16> = "User-Agent: omenfan\r\nAccept: application/vnd.github+json\r\n"
            .encode_utf16()
            .collect();
        WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)
            .map_err(|e| http_err("发送更新请求失败", e))?;
        WinHttpReceiveResponse(request.0, ptr::null_mut())
            .map_err(|e| http_err("等待更新响应失败", e))?;

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            ptr::null_mut(),
        )
        .map_err(|e| http_err("读取响应状态失败", e))?;

        if status != 200 {
            return Err(match status {
                403 | 429 => "请求过于频繁（GitHub API 限流）".into(),
                404 => "未找到 Release".into(),
                s => format!("GitHub 返回 HTTP {s}"),
            });
        }

        let mut body: Vec<u8> = Vec::new();
        loop {
            let mut available: u32 = 0;
            WinHttpQueryDataAvailable(request.0, &mut available)
                .map_err(|e| http_err("读取响应失败", e))?;
            if available == 0 {
                break;
            }
            let want = available.min(16 * 1024) as usize;
            let mut chunk = vec![0u8; want];
            let mut read: u32 = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr() as *mut c_void,
                want as u32,
                &mut read,
            )
            .map_err(|e| http_err("读取响应内容失败", e))?;
            if read == 0 {
                break;
            }
            chunk.truncate(read as usize);
            body.extend_from_slice(&chunk);
            if body.len() > 512 * 1024 {
                return Err("更新响应过大".into());
            }
        }

        let text = String::from_utf8_lossy(&body);
        let version = extract_json_string(&text, "tag_name")
            .ok_or_else(|| "解析版本号失败".to_string())?;
        let url = extract_json_string(&text, "html_url")
            .filter(|u| u.starts_with("https://"))
            .unwrap_or_else(|| FALLBACK_URL.to_string());
        Ok(LatestRelease { version, url })
    }
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = json.find(&needle)?;
    let rest = &json[idx + needle.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    for _ in 0..4 {
                        chars.next()?;
                    }
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// latest 是否比 current 新（支持 v 前缀与常见的 x.y.z 版本号）。
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(&['v', 'V'][..])
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()
            .unwrap_or("0")
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let newer = parse(latest);
    let older = parse(current);
    let len = newer.len().max(older.len());
    for i in 0..len {
        let a = newer.get(i).copied().unwrap_or(0);
        let b = older.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.0.9", "0.1.0"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(!is_newer("v0.1", "0.1.0"));
    }

    #[test]
    fn parses_release_json() {
        let json = r#"{"url":"https://api.github.com/x","tag_name":"v0.2.0","html_url":"https://github.com/SuperJeason/omenfan/releases/tag/v0.2.0"}"#;
        assert_eq!(
            extract_json_string(json, "tag_name").as_deref(),
            Some("v0.2.0")
        );
        assert_eq!(
            extract_json_string(json, "html_url").as_deref(),
            Some("https://github.com/SuperJeason/omenfan/releases/tag/v0.2.0")
        );
    }
}
