//! CalDAV 双向同步。只做日历集合这一层的读写，不碰发现协议 ——
//! 用户在设置里直接填日历集合地址（Radicale 的 /user/日历名/）。
//!
//! 网络走 httpc：填了客户端证书就用 SChannel（mTLS），否则走 ureq。

use crate::httpc;
use crate::ics;
use crate::store::Calendar;

#[derive(Clone, Debug)]
pub struct RemoteItem {
    pub etag: String,
    pub item: ics::Item,
}

fn base_url(cal: &Calendar) -> String {
    let mut u = cal.url.trim().to_string();
    if u.is_empty() {
        return u;
    }
    if !u.ends_with('/') {
        u.push('/');
    }
    u
}

fn basic(user: &str, pass: &str) -> String {
    format!("Basic {}", b64(format!("{}:{}", user, pass).as_bytes()))
}

/// 用户名密码那一条头部（空用户名就不带）
fn auth(cal: &Calendar) -> Vec<(String, String)> {
    let mut h = Vec::new();
    if !cal.username.is_empty() {
        h.push(("Authorization".to_string(), basic(&cal.username, &cal.password)));
    }
    h
}

fn status_text(status: u16, body: &str) -> String {
    if status == 401 {
        return "认证失败（401），检查用户名 / 密码 / 客户端证书".to_string();
    }
    let brief: String = body.chars().take(120).collect();
    if brief.trim().is_empty() {
        format!("服务器返回 {}", status)
    } else {
        format!("{} {}", status, brief.trim())
    }
}

pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 真正能往上打 REPORT 的集合地址。
///
/// 用户填的往往是「网页上看得到的那个名字」（Radicale 界面上叫 ym 的日历，
/// 实际路径却是 /ym/ceb30ca1-…/），直接 REPORT 会 404。所以这里先探一下：
/// 不是日历集合就往下找一层，找到带 `<calendar/>` 的那个集合再用。
/// 结果按原始地址缓存，省得每次同步都多打一轮请求。
fn collection(cal: &Calendar, cert: &str) -> Result<String, String> {
    let key = cal.url.trim().to_string();
    if let Some(v) = cache().lock().ok().and_then(|m| m.get(&key).cloned()) {
        return Ok(v);
    }

    let base = base_url(cal);
    if base.is_empty() {
        return Err("没填地址".to_string());
    }

    // 1) 本身就是日历集合？
    let (status, xml) = propfind(&base, cal, cert, "0")?;
    if status == 401 || status == 403 {
        return Err(status_text(status, &xml));
    }
    if (200..300).contains(&status) && has_calendar(&xml) {
        remember(&key, &base);
        return Ok(base);
    }

    // 2) 往下找一层（首页 / principal 地址也能这么用）
    let mut dirs = vec![base.clone()];
    // 3) 还不行就退到上一级（用户可能填了 /ym/ym 这种不存在的子目录）
    let trimmed = base.trim_end_matches('/');
    if let Some(i) = trimmed.rfind('/') {
        let parent = format!("{}/", &trimmed[..i]);
        if parent != base && !parent.is_empty() && parent != "/" {
            dirs.push(parent);
        }
    }
    for dir in dirs {
        let (st, body) = propfind(&dir, cal, cert, "1")?;
        if !(200..300).contains(&st) {
            continue;
        }
        if let Some(href) = calendar_hrefs(&body).into_iter().next() {
            let abs = absolute(&dir, &href);
            remember(&key, &abs);
            crate::win::log(&format!(
                "caldav: {} 填的 {} 不是日历集合，改用 {}",
                cal.name, key, abs
            ));
            return Ok(abs);
        }
    }

    Err(format!(
        "这个地址下没找到日历集合（{}）。\n\
         Radicale 的日历地址一般是 https://主机/用户名/一串-uuid/",
        status_text(status, &xml)
    ))
}

fn cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    use std::sync::{Mutex, OnceLock};
    static C: OnceLock<Mutex<std::collections::HashMap<String, String>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn remember(raw: &str, resolved: &str) {
    if let Ok(mut m) = cache().lock() {
        m.insert(raw.to_string(), resolved.to_string());
    }
}

fn propfind(
    url: &str,
    cal: &Calendar,
    cert: &str,
    depth: &str,
) -> Result<(u16, String), String> {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:displayname/></d:prop></d:propfind>"#;
    let mut headers = auth(cal);
    headers.push(("Depth".to_string(), depth.to_string()));
    headers.push((
        "Content-Type".to_string(),
        "application/xml; charset=utf-8".to_string(),
    ));
    let resp = httpc::request("PROPFIND", url, &headers, Some(body), httpc::thumb(cert))?;
    Ok((resp.status, resp.body))
}

/// 这个 multistatus 里有没有日历集合
fn has_calendar(xml: &str) -> bool {
    let lower = xml.to_ascii_lowercase();
    lower.contains("<d:calendar") || lower.contains(":calendar />") || lower.contains(":calendar/")
}

/// 从 Depth:1 的 multistatus 里挑出日历集合的 href
fn calendar_hrefs(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    for block in xml.split("</response>") {
        let lower = block.to_ascii_lowercase();
        // 只认 resourcetype 里带 calendar 的；addressbook 不要
        if !(lower.contains(":calendar />")
            || lower.contains(":calendar/")
            || lower.contains("<calendar"))
        {
            continue;
        }
        if lower.contains("addressbook") {
            continue;
        }
        if let Some(h) = values(block, "href").into_iter().next() {
            let h = h.trim().to_string();
            if !h.is_empty() && !out.contains(&h) {
                out.push(h);
            }
        }
    }
    out
}

/// 把 multistatus 里的 href 变成绝对地址（href 可能只是 /ym/xxx/ 这种路径）
fn absolute(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    let origin = match base.find("://") {
        Some(i) => match base[i + 3..].find('/') {
            Some(j) => &base[..i + 3 + j],
            None => base,
        },
        None => return href.to_string(),
    };
    let mut h = href.to_string();
    if !h.starts_with('/') {
        h.insert(0, '/');
    }
    if !h.ends_with('/') {
        h.push('/');
    }
    format!("{}{}", origin, h)
}

/// 拉整个集合。REPORT 一把拿回 etag 和日历数据，省得再逐个 GET。
pub fn list(cal: &Calendar, cert: &str) -> Result<Vec<RemoteItem>, String> {
    let base = collection(cal, cert)?;
    let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT"/>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#;

    let mut headers = auth(cal);
    headers.push(("Depth".to_string(), "1".to_string()));
    headers.push((
        "Content-Type".to_string(),
        "application/xml; charset=utf-8".to_string(),
    ));
    let resp = httpc::request("REPORT", &base, &headers, Some(body), httpc::thumb(cert))?;
    if !resp.ok() {
        return Err(status_text(resp.status, &resp.body));
    }
    let xml = resp.body;

    let hrefs = values(&xml, "href");
    let etags = values(&xml, "getetag");
    let datas = values(&xml, "calendar-data");

    let mut out = Vec::new();
    for (i, data) in datas.iter().enumerate() {
        if data.trim().is_empty() {
            continue;
        }
        let href = hrefs.get(i).cloned().unwrap_or_default();
        let etag = etags.get(i).cloned().unwrap_or_default();
        let mut items = ics::parse(data);
        if items.is_empty() {
            continue;
        }
        let mut item = items.remove(0);
        if item.uid.is_empty() {
            item.uid = uid_from_href(&href);
        }
        out.push(RemoteItem {
            etag: etag.trim().trim_matches('"').to_string(),
            item,
        });
    }
    Ok(out)
}

fn uid_from_href(href: &str) -> String {
    let name = href.rsplit('/').next().unwrap_or(href);
    name.trim_end_matches(".ics").to_string()
}

/// 写回一条事件。返回新的 etag（服务器没给就返回空串）。
pub fn put(cal: &Calendar, cert: &str, uid: &str, etag: &str, body: &str) -> Result<String, String> {
    let base = collection(cal, cert)?;
    let url = format!("{}{}.ics", base, urlencode(uid));
    let t = httpc::thumb(cert);

    let mut headers = auth(cal);
    headers.push((
        "Content-Type".to_string(),
        "text/calendar; charset=utf-8".to_string(),
    ));
    if etag.is_empty() {
        headers.push(("If-None-Match".to_string(), "*".to_string()));
    } else {
        headers.push(("If-Match".to_string(), format!("\"{}\"", etag)));
    }

    let resp = httpc::request("PUT", &url, &headers, Some(body), t)?;
    if resp.status == 412 {
        // 创建时撞了同名资源：去掉 If-None-Match 改成覆盖写
        let plain: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("If-None-Match") && !k.eq_ignore_ascii_case("If-Match")
            })
            .collect();
        let again = httpc::request("PUT", &url, &plain, Some(body), t)?;
        if !again.ok() {
            return Err(status_text(again.status, &again.body));
        }
        return Ok(again
            .header("ETag")
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string());
    }
    if !resp.ok() {
        return Err(status_text(resp.status, &resp.body));
    }
    Ok(resp
        .header("ETag")
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_string())
}

pub fn delete(cal: &Calendar, cert: &str, uid: &str) -> Result<(), String> {
    let base = collection(cal, cert)?;
    let url = format!("{}{}.ics", base, urlencode(uid));
    let resp = httpc::request("DELETE", &url, &auth(cal), None, httpc::thumb(cert))?;
    // 已经不在了也算删成功
    if resp.ok() || resp.status == 404 {
        Ok(())
    } else {
        Err(status_text(resp.status, &resp.body))
    }
}

/// 直接取一个网址的文本（ICS 订阅用）
pub fn fetch_text(url: &str, user: &str, pass: &str, cert: &str) -> Result<String, String> {
    let mut headers = Vec::new();
    if !user.is_empty() {
        headers.push(("Authorization".to_string(), basic(user, pass)));
    }
    let resp = httpc::request("GET", url, &headers, None, httpc::thumb(cert))?;
    if !resp.ok() {
        return Err(status_text(resp.status, &resp.body));
    }
    Ok(resp.body)
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'@') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

// ---------------------------------------------------------------- XML 取值

/// 取出所有 <xxx:name>…</xxx:name> 里的文本（含 CDATA 里的尖括号也能扛）。
fn values(xml: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(i) = xml[pos..].find('<') {
        let lt = pos + i;
        let rest = &xml[lt + 1..];
        if rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('!') {
            pos = lt + 1;
            continue;
        }
        let gt = match rest.find('>') {
            Some(v) => v,
            None => break,
        };
        let tag = &rest[..gt];
        let tagname = tag.split_whitespace().next().unwrap_or("");
        let last = tagname.rsplit(':').next().unwrap_or(tagname);
        if !last.eq_ignore_ascii_case(name) {
            pos = lt + 1;
            continue;
        }
        if tag.ends_with('/') {
            out.push(String::new());
            pos = lt + 1 + gt + 1;
            continue;
        }
        let body_start = lt + 1 + gt + 1;
        match find_close(xml, name, body_start) {
            Some((close_start, after)) => {
                out.push(unescape_xml(&xml[body_start..close_start]));
                pos = after;
            }
            None => break,
        }
    }
    out
}

fn find_close(xml: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    let mut pos = from;
    while let Some(i) = xml[pos..].find("</") {
        let abs = pos + i;
        let rest = &xml[abs + 2..];
        let end = rest.find('>')?;
        let tag = &rest[..end];
        let last = tag.rsplit(':').next().unwrap_or(tag);
        if last.eq_ignore_ascii_case(name) {
            return Some((abs, abs + 2 + end + 1));
        }
        pos = abs + 2;
    }
    None
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let tail = &s[i..];
        let semi = match tail.find(';') {
            Some(v) if v <= 10 => v,
            _ => {
                out.push('&');
                continue;
            }
        };
        let ent = &tail[1..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                if let Some(num) = ent.strip_prefix('#') {
                    let code = if let Some(hex) = num.strip_prefix('x') {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    if let Some(ch) = code.and_then(char::from_u32) {
                        out.push(ch);
                    }
                } else {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
        }
        // 跳过已经消费的实体字符
        for _ in 1..semi {
            it.next();
        }
    }
    out
}
