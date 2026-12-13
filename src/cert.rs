//! mTLS 客户端证书：按指纹从 Windows 证书库取，私钥不出库。
//!
//! 移植自 `D:\work\app\ntfy-win\src\cert.rs`（同一套做法）：
//! * 用户在 certmgr 里装好证书（当前用户 / 本地计算机的「个人」库）
//! * 设置里填证书详情里那串「指纹」（SHA-1，40 个十六进制字符）
//! * 握手时把证书句柄交给 SChannel，私钥始终留在证书库，程序不经手 pfx 密码
//!
//! 所以这里没有「导入 / 删除」这类操作，只有查找和取用。

use schannel::cert_context::{CertContext, HashAlgorithm};
use schannel::cert_store::CertStore;
use schannel::schannel_cred::{Builder as CredBuilder, Direction, SchannelCred};

/// 规范化用户输入的指纹：忽略空格、冒号、连字符，统一大写。
/// 只接受 SHA-1（40 个十六进制字符）—— certmgr 证书详情里显示的那串就是它。
pub fn normalize(input: &str) -> Option<String> {
    let hex: String = input
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (hex.len() == 40).then_some(hex)
}

fn decode(hex: &str) -> Option<Vec<u8>> {
    let b = hex.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i + 1 < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// 在「当前用户 → 个人」和「本地计算机 → 个人」两个库里按指纹找证书。
pub fn find(thumb_norm: &str) -> Option<CertContext> {
    let want = decode(thumb_norm)?;
    for machine in [false, true] {
        let store = if machine {
            CertStore::open_local_machine("My")
        } else {
            CertStore::open_current_user("My")
        };
        let Ok(store) = store else {
            continue;
        };
        for cert in store.certs() {
            if let Ok(digest) = cert.fingerprint(HashAlgorithm::sha1()) {
                if digest == want {
                    return Some(cert);
                }
            }
        }
    }
    None
}

/// 有没有可用的私钥。没有私钥的证书做不了客户端认证，得提前拦住。
/// silent(true)：避免某些 CSP 弹 PIN 输入框。
pub fn has_private_key(cert: &CertContext) -> bool {
    let mut opts = cert.private_key();
    opts.silent(true);
    opts.acquire().is_ok()
}

/// 一句人能看懂的回显，用来说明「你填的指纹对应哪张证书」。
pub fn describe(cert: &CertContext) -> String {
    let name = cert.friendly_name().unwrap_or_default().trim().to_string();
    let expired = !cert.is_time_valid().unwrap_or(true);

    let mut parts: Vec<String> = Vec::new();
    if !name.is_empty() {
        parts.push(name);
    }
    if expired {
        parts.push("已过期".into());
    }
    if !has_private_key(cert) {
        parts.push("没有私钥".into());
    }
    if parts.is_empty() {
        "证书可用".into()
    } else {
        parts.join("，")
    }
}

/// 设置面板用：把一串指纹翻成人话，顺便说清「能不能用」。
/// 带缓存：这个函数每帧都会被调用，而枚举证书库 + 取私钥是慢操作。
pub fn status(input: &str) -> String {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(String, String)>> = Mutex::new(None);

    if let Ok(c) = CACHE.lock() {
        if let Some((k, v)) = c.as_ref() {
            if k == input {
                return v.clone();
            }
        }
    }
    let v = status_uncached(input);
    if let Ok(mut c) = CACHE.lock() {
        *c = Some((input.to_string(), v.clone()));
    }
    v
}

fn status_uncached(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() {
        return "未启用 mTLS".to_string();
    }
    let Some(norm) = normalize(t) else {
        return "指纹要 40 个十六进制字符（certmgr 里证书详情那串）".to_string();
    };
    match find(&norm) {
        Some(c) => describe(&c),
        None => "证书库里没找到这张证书".to_string(),
    }
}

/// 造一个带这张证书的客户端凭据
pub fn client_cred(cert: CertContext) -> std::io::Result<SchannelCred> {
    let mut b = CredBuilder::new();
    b.cert(cert);
    b.acquire(Direction::Outbound)
}
