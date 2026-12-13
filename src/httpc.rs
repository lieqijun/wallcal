//! 一个够用的 HTTP 客户端：填了客户端证书就走 SChannel，否则走 ureq。
//!
//! 为什么要自己发请求：CalDAV / ntfy 的 mTLS 证书装在 Windows 证书库里，
//! 私钥不出库。ureq 带的 rustls 只能吃「内存里的私钥」，拿不到证书库句柄，
//! 所以有证书时改成 SChannel 握手 + 手写 HTTP/1.1（照 D:\work\app\ntfy-win 的做法）。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::cert;

pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// 证书指纹是空串就当不需要 mTLS
pub fn thumb(opt: &str) -> Option<&str> {
    let t = opt.trim();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// 全局复用一个 Agent：Agent 内部有连接池和 TLS 配置，每请求新建一次会
/// 丢掉连接复用、还白花 rustls 的 ClientConfig 重建开销。CalDAV 同步一次
/// 要连发好几个请求、ntfy 也在后台线程里，复用收益明显。
fn agent() -> &'static ureq::Agent {
    use std::sync::OnceLock;
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirects(4)
            .build()
    })
}

/// 发一个请求。`thumb` 非空时走 mTLS（此时 url 必须是 https）。
pub fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    thumb_print: Option<&str>,
) -> Result<Resp, String> {
    match thumb_print.and_then(cert::normalize) {
        Some(t) => mtls(method, url, headers, body, &t, 0),
        None => plain(method, url, headers, body),
    }
}

fn plain(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> Result<Resp, String> {
    let a = agent();
    let mut req = a.request(method, url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let res = match body {
        Some(b) => req.send_string(b),
        None => req.call(),
    };
    match res {
        Ok(r) => from_ureq(r),
        // 4xx/5xx 在 ureq 里是 Err，但我们要的是响应本身
        Err(ureq::Error::Status(_, r)) => from_ureq(r),
        Err(ureq::Error::Transport(t)) => Err(t.to_string()),
    }
}

fn from_ureq(r: ureq::Response) -> Result<Resp, String> {
    let status = r.status();
    let mut headers = Vec::new();
    for name in r.headers_names() {
        if let Some(v) = r.header(&name) {
            headers.push((name.clone(), v.to_string()));
        }
    }
    let body = r.into_string().map_err(|e| e.to_string())?;
    Ok(Resp {
        status,
        headers,
        body,
    })
}

// ---------------------------------------------------------------- mTLS 通道

enum Sock {
    Plain(TcpStream),
    Tls(Box<schannel::tls_stream::TlsStream<TcpStream>>),
}

impl Read for Sock {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Sock::Plain(s) => s.read(buf),
            Sock::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Sock {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sock::Plain(s) => s.write(buf),
            Sock::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sock::Plain(s) => s.flush(),
            Sock::Tls(s) => s.flush(),
        }
    }
}

fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("地址要以 http:// 或 https:// 开头".to_string());
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let dflt = if tls { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse::<u16>().unwrap_or(dflt))
        }
        _ => (authority.to_string(), dflt),
    };
    if host.is_empty() {
        return Err("地址里没有主机名".to_string());
    }
    Ok((tls, host, port, path))
}

fn mtls(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    thumb_norm: &str,
    depth: u8,
) -> Result<Resp, String> {
    let (tls, host, port, path) = split_url(url)?;

    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("解析 {} 失败：{}", host, e))?;
    let mut last = String::new();
    let mut tcp: Option<TcpStream> = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e.to_string(),
        }
    }
    let tcp = tcp.ok_or_else(|| format!("连不上 {}:{}（{}）", host, port, last))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));
    let _ = tcp.set_nodelay(true);

    let mut sock = if tls {
        let c = cert::find(thumb_norm).ok_or_else(|| {
            format!(
                "证书库里没找到指纹 {} 的证书（certmgr 里装到「个人」→「证书」）",
                thumb_norm
            )
        })?;
        if !cert::has_private_key(&c) {
            return Err("这张证书没有可用私钥，做不了客户端认证".to_string());
        }
        let cred = cert::client_cred(c).map_err(|e| format!("证书无法用于 TLS 握手：{}", e))?;
        let mut b = schannel::tls_stream::Builder::new();
        b.domain(&host);
        let s = b
            .connect(cred, tcp)
            .map_err(|e| format!("TLS 握手失败（{}）：{}", host, e))?;
        Sock::Tls(Box::new(s))
    } else {
        Sock::Plain(tcp)
    };

    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{} {} HTTP/1.1\r\nHost: {}:{}\r\n", method, path, host, port);
    req.push_str("Connection: close\r\n");
    req.push_str("Accept-Encoding: identity\r\n");
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    for (k, v) in headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    req.push_str("\r\n");

    sock.write_all(req.as_bytes())
        .and_then(|_| sock.write_all(body_bytes))
        .and_then(|_| sock.flush())
        .map_err(|e| format!("发送失败：{}", e))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) => {
                if raw.is_empty() {
                    return Err(format!("读响应失败：{}", e));
                }
                break;
            }
        }
    }

    let resp = parse(&raw)?;

    // 只跟一层重定向，够用就行（ICS 订阅常见 301 到 CDN）
    if (300..400).contains(&resp.status) && depth < 3 {
        if let Some(loc) = resp.header("Location") {
            let next = if loc.starts_with("http://") || loc.starts_with("https://") {
                loc.to_string()
            } else {
                let dflt = if tls { 443 } else { 80 };
                let hostpart = if port == dflt {
                    host.clone()
                } else {
                    format!("{}:{}", host, port)
                };
                if loc.starts_with('/') {
                    format!(
                        "{}://{}{}",
                        if tls { "https" } else { "http" },
                        hostpart,
                        loc
                    )
                } else {
                    return Err(format!("看不懂的重定向地址：{}", loc));
                }
            };
            return mtls(method, &next, headers, body, thumb_norm, depth + 1);
        }
    }

    Ok(resp)
}

fn parse(raw: &[u8]) -> Result<Resp, String> {
    // 头尾分隔：\r\n\r\n
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "响应不完整（没有头部结束标记）".to_string())?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let body_raw = &raw[sep + 4..];

    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("没认出状态行：{}", status_line))?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let mut resp = Resp {
        status,
        headers,
        body: String::new(),
    };

    let chunked = resp
        .header("Transfer-Encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let bytes: Vec<u8> = if chunked {
        dechunk(body_raw)
    } else {
        body_raw.to_vec()
    };
    resp.body = String::from_utf8_lossy(&bytes).to_string();
    Ok(resp)
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let size_str = String::from_utf8_lossy(&b[..i]);
        let size_str = size_str.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_str, 16) {
            Ok(v) => v,
            Err(_) => break,
        };
        b = &b[i + 2..];
        if size == 0 {
            break;
        }
        if b.len() < size {
            out.extend_from_slice(b);
            break;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size..];
        if b.starts_with(b"\r\n") {
            b = &b[2..];
        }
    }
    out
}
