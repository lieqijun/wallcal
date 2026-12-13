//! 通知：系统气泡 + ntfy 推送。

use crate::caldav::b64;
use crate::store::Settings;

/// 系统通知气泡。挂在主窗口上，通知中心里也会留一条。
pub fn system(title: &str, body: &str) -> bool {
    #[cfg(windows)]
    {
        imp::balloon(title, body)
    }
    #[cfg(not(windows))]
    {
        let _ = (title, body);
        false
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};

    static ADDED: AtomicBool = AtomicBool::new(false);

    fn fill(buf: &mut [u16], s: &str) {
        let mut n = 0;
        for ch in s.encode_utf16() {
            if n + 1 >= buf.len() {
                break;
            }
            buf[n] = ch;
            n += 1;
        }
        buf[n] = 0;
    }

    pub fn balloon(title: &str, body: &str) -> bool {
        let hwnd = match crate::win::hwnd() {
            Some(h) => h,
            None => return false,
        };
        unsafe {
            let mut d: NOTIFYICONDATAW = std::mem::zeroed();
            d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            d.hWnd = hwnd;
            d.uID = 0x5743;

            if !ADDED.load(Ordering::SeqCst) {
                let mut flags = NIF_TIP;
                if let Ok(ic) = LoadIconW(None, IDI_APPLICATION) {
                    d.hIcon = ic;
                    flags |= NIF_ICON;
                }
                d.uFlags = flags;
                fill(&mut d.szTip, "wallcal");
                if Shell_NotifyIconW(NIM_ADD, &d).as_bool() {
                    ADDED.store(true, Ordering::SeqCst);
                }
            }

            d.uFlags = NIF_INFO;
            fill(&mut d.szInfoTitle, title);
            fill(&mut d.szInfo, body);
            d.dwInfoFlags = NIIF_INFO;
            Shell_NotifyIconW(NIM_MODIFY, &d).as_bool()
        }
    }
}

/// ntfy 推送。走公共实例也行，自建也行。
pub fn ntfy(s: &Settings, title: &str, body: &str) -> Result<(), String> {
    let topic = s.ntfy_topic.trim();
    if topic.is_empty() {
        return Err("没填 topic".to_string());
    }
    let mut base = s.ntfy_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        base = "https://ntfy.sh".to_string();
    }
    let url = format!("{}/{}", base, topic);

    let mut headers: Vec<(String, String)> = vec![
        ("Tags".into(), "calendar".into()),
        ("Priority".into(), "default".into()),
    ];
    if !s.ntfy_token.trim().is_empty() {
        // ntfy 的 access token 走 Bearer；填了 token 就不用 user/pass
        headers.push((
            "Authorization".into(),
            format!("Bearer {}", s.ntfy_token.trim()),
        ));
    } else if !s.ntfy_user.trim().is_empty() {
        headers.push((
            "Authorization".into(),
            format!(
                "Basic {}",
                b64(format!("{}:{}", s.ntfy_user, s.ntfy_pass).as_bytes())
            ),
        ));
    }
    // 头部只放 ASCII，中文按 RFC 2047 编码
    if let Some(t) = header_value(title) {
        headers.push(("Title".into(), t));
    }

    // 填了指纹就走 mTLS（SChannel），否则 httpc 里走 ureq。
    // 证书私钥在 Windows 证书库里，ureq 带的 rustls 拿不到。
    let resp = crate::httpc::request(
        "POST",
        &url,
        &headers,
        Some(body),
        crate::httpc::thumb(&s.ntfy_cert),
    )?;
    if resp.ok() {
        Ok(())
    } else {
        Err(format!("ntfy 返回 {}", resp.status))
    }
}

fn header_value(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.is_ascii() {
        return Some(s.to_string());
    }
    Some(format!("=?UTF-8?B?{}?=", b64(s.as_bytes())))
}

/// 按设置把通知发出去，返回用了哪条通道。
pub fn fire(s: &Settings, title: &str, body: &str) -> String {
    let mut used: Vec<&str> = Vec::new();
    if s.system_notify && system(title, body) {
        used.push("系统通知");
    }
    if s.ntfy_enabled {
        // ntfy 是网络请求（超时 12 秒），放主线程里等会把整个界面冻住 —— 丢给后台线程，
        // 失败只记日志，不打扰用户。
        let s = s.clone();
        let (t, b) = (title.to_string(), body.to_string());
        std::thread::spawn(move || {
            if let Err(e) = ntfy(&s, &t, &b) {
                crate::win::log(&format!("ntfy 失败：{}", e));
            }
        });
        used.push("ntfy");
    }
    if used.is_empty() {
        "通知未发出".to_string()
    } else {
        format!("已通过{}提醒", used.join(" + "))
    }
}
