//! 极简 iCalendar 解析。只关心 VEVENT 的摘要、开始时间和基础重复规则。
//!
//! 时区不做真换算：带 TZID 的按字面时间当本地时间用，
//! 挂历上看个大概足够，换来的是零依赖。

use chrono::{Datelike, Duration, NaiveDate, Weekday};

#[derive(Clone, Debug)]
pub struct Item {
    pub uid: String,
    pub summary: String,
    pub start: NaiveDate,
    /// HH:MM，全天为 None
    pub time: Option<String>,
    pub todo: bool,
    pub rule: Option<Rule>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub freq: Freq,
    pub interval: u32,
    pub count: Option<u32>,
    pub until: Option<NaiveDate>,
    pub byday: Vec<Weekday>,
}

impl Item {
    /// 这条事件落在 [from, to] 里的所有日期。重复事件展开，普通事件就一天。
    pub fn dates(&self, from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
        let rule = match &self.rule {
            None => {
                return if self.start >= from && self.start <= to {
                    vec![self.start]
                } else {
                    Vec::new()
                }
            }
            Some(r) => r,
        };
        let mut out: Vec<NaiveDate> = Vec::new();
        if self.start > to {
            return out;
        }
        let interval = rule.interval.max(1) as i64;

        match rule.freq {
            Freq::Weekly => {
                let byday = if rule.byday.is_empty() {
                    vec![self.start.weekday()]
                } else {
                    rule.byday.clone()
                };
                let mut week = self.start
                    - Duration::days(self.start.weekday().num_days_from_monday() as i64);
                let mut step = 0i64;
                while week <= to && step < 4000 {
                    if step % interval == 0 {
                        let mut hits: Vec<NaiveDate> = byday
                            .iter()
                            .map(|w| week + Duration::days(w.num_days_from_monday() as i64))
                            .filter(|d| {
                                *d >= self.start
                                    && *d >= from
                                    && *d <= to
                                    // 每周这一支以前漏了 UNTIL，导致「删未来所有」不生效
                                    && rule.until.is_none_or(|u| *d <= u)
                            })
                            .collect();
                        hits.sort();
                        out.extend(hits);
                    }
                    week += Duration::days(7);
                    step += 1;
                }
            }
            _ => {
                let mut n = 0u32;
                let mut cur = self.start;
                while cur <= to && n < 4000 {
                    if let Some(c) = rule.count {
                        if n >= c {
                            break;
                        }
                    }
                    if let Some(u) = rule.until {
                        if cur > u {
                            break;
                        }
                    }
                    if cur >= from {
                        out.push(cur);
                    }
                    n += 1;
                    cur = match step_date(cur, rule.freq, interval) {
                        Some(d) => d,
                        None => break,
                    };
                }
            }
        }

        if let Some(c) = rule.count {
            // 按次数上限裁剪（周规则是按天展开的，这里统一截一下）
            out.truncate(c as usize);
        }
        out.sort();
        out.dedup();
        out
    }
}

fn step_date(d: NaiveDate, freq: Freq, interval: i64) -> Option<NaiveDate> {
    match freq {
        Freq::Daily => d.checked_add_signed(Duration::days(interval)),
        Freq::Weekly => d.checked_add_signed(Duration::days(7 * interval)),
        Freq::Monthly => add_months(d, interval as i32),
        Freq::Yearly => add_months(d, (interval * 12) as i32),
    }
}

fn add_months(d: NaiveDate, months: i32) -> Option<NaiveDate> {
    let mut y = d.year();
    let mut m = d.month() as i32 + months;
    while m > 12 {
        m -= 12;
        y += 1;
    }
    while m < 1 {
        m += 12;
        y -= 1;
    }
    let last = days_in_month(y, m as u32);
    NaiveDate::from_ymd_opt(y, m as u32, d.day().min(last))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    match (
        NaiveDate::from_ymd_opt(year, month, 1),
        NaiveDate::from_ymd_opt(ny, nm, 1),
    ) {
        (Some(a), Some(b)) => b.signed_duration_since(a).num_days() as u32,
        _ => 30,
    }
}

/// 把折行的 iCalendar 拉平成一行一条属性。
pub fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(raw.trim_start());
            }
            continue;
        }
        lines.push(raw.trim_end_matches('\r').to_string());
    }
    lines
}

/// 在第一个不在引号里的冒号处切开。
fn split_prop(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut quoted = false;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b':' if !quoted => return (&line[..i], &line[i + 1..]),
            _ => {}
        }
    }
    (line, "")
}

fn param<'a>(head: &'a str, key: &str) -> Option<&'a str> {
    for part in head.split(';').skip(1) {
        let (k, v) = match part.split_once('=') {
            Some(x) => x,
            None => continue,
        };
        if k.eq_ignore_ascii_case(key) {
            return Some(v.trim_matches('"'));
        }
    }
    None
}

pub fn parse(text: &str) -> Vec<Item> {
    let lines = unfold(text);
    let mut out = Vec::new();
    let mut cur: Option<Item> = None;
    let mut start_raw = String::new();
    let mut all_day = false;

    for line in lines {
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            cur = Some(Item {
                uid: String::new(),
                summary: String::new(),
                start: NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
                time: None,
                todo: false,
                rule: None,
            });
            start_raw.clear();
            all_day = false;
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            if let Some(mut it) = cur.take() {
                if !start_raw.is_empty() {
                    if let Some((d, t)) = parse_dtstart(&start_raw, all_day) {
                        it.start = d;
                        it.time = t;
                        if it.uid.is_empty() {
                            it.uid = format!("{}-{}", d, it.summary);
                        }
                        out.push(it);
                    }
                }
            }
            continue;
        }
        let it = match cur.as_mut() {
            Some(v) => v,
            None => continue,
        };
        let (head, value) = split_prop(&line);
        let name = head.split(';').next().unwrap_or("").to_ascii_uppercase();
        match name.as_str() {
            "UID" => it.uid = value.trim().to_string(),
            "SUMMARY" => it.summary = unescape(value).trim().to_string(),
            "DTSTART" => {
                start_raw = value.trim().to_string();
                all_day = param(head, "VALUE")
                    .map(|v| v.eq_ignore_ascii_case("DATE"))
                    .unwrap_or_else(|| start_raw.len() == 8);
            }
            "RRULE" => it.rule = parse_rrule(value),
            "CATEGORIES" if value.to_ascii_uppercase().contains("TODO") => {
                it.todo = true;
            }
            _ => {}
        }
    }
    out
}

/// 20240131 / 20240131T090000 / 20240131T090000Z → (日期, 时间)
pub fn parse_dtstart(v: &str, all_day: bool) -> Option<(NaiveDate, Option<String>)> {
    let s: String = v.chars().filter(|c| c.is_ascii_digit() || *c == 'T').collect();
    if s.len() < 8 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(
        s[0..4].parse().ok()?,
        s[4..6].parse().ok()?,
        s[6..8].parse().ok()?,
    )?;
    if all_day || s.len() < 13 {
        return Some((date, None));
    }
    let h: u32 = s[9..11].parse().ok()?;
    let mi: u32 = s[11..13].parse().ok()?;
    Some((date, Some(format!("{:02}:{:02}", h, mi))))
}

/// 给 store 用：从 RRULE 字符串（不带前缀）生成 Rule
pub fn parse_rrule_str(v: &str) -> Option<Rule> {
    parse_rrule(v)
}

fn parse_rrule(v: &str) -> Option<Rule> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut count = None;
    let mut until = None;
    let mut byday = Vec::new();

    for part in v.split(';') {
        let (k, val) = match part.split_once('=') {
            Some(x) => x,
            None => continue,
        };
        match k.to_ascii_uppercase().as_str() {
            "FREQ" => {
                freq = match val.to_ascii_uppercase().as_str() {
                    "DAILY" => Some(Freq::Daily),
                    "WEEKLY" => Some(Freq::Weekly),
                    "MONTHLY" => Some(Freq::Monthly),
                    "YEARLY" => Some(Freq::Yearly),
                    _ => None,
                }
            }
            "INTERVAL" => interval = val.parse().unwrap_or(1).max(1),
            "COUNT" => count = val.parse().ok(),
            "UNTIL" => until = parse_dtstart(val, false).map(|(d, _)| d),
            "BYDAY" => {
                for token in val.split(',') {
                    if let Some(w) = weekday_of(token) {
                        if !byday.contains(&w) {
                            byday.push(w);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    freq.map(|f| Rule {
        freq: f,
        interval,
        count,
        until,
        byday,
    })
}

fn weekday_of(s: &str) -> Option<Weekday> {
    let t = s
        .trim()
        .trim_start_matches(|c: char| c == '+' || c == '-' || c.is_ascii_digit());
    match t.to_ascii_uppercase().as_str() {
        "MO" => Some(Weekday::Mon),
        "TU" => Some(Weekday::Tue),
        "WE" => Some(Weekday::Wed),
        "TH" => Some(Weekday::Thu),
        "FR" => Some(Weekday::Fri),
        "SA" => Some(Weekday::Sat),
        "SU" => Some(Weekday::Sun),
        _ => None,
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') | Some('N') => out.push(' '),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// Rule 转成 RRULE 的值（不带 "RRULE:" 前缀）。
/// 只写我们自己会用的字段，BYDAY 之类原样保留。
pub fn rule_to_string(r: &Rule) -> String {
    let freq = match r.freq {
        Freq::Daily => "DAILY",
        Freq::Weekly => "WEEKLY",
        Freq::Monthly => "MONTHLY",
        Freq::Yearly => "YEARLY",
    };
    let mut s = format!("FREQ={}", freq);
    if r.interval > 1 {
        s.push_str(&format!(";INTERVAL={}", r.interval));
    }
    if let Some(c) = r.count {
        s.push_str(&format!(";COUNT={}", c));
    }
    if let Some(u) = r.until {
        s.push_str(&format!(";UNTIL={}", u.format("%Y%m%d")));
    }
    s
}

/// 把一条事件写成 VCALENDAR。PUT 到 CalDAV 时用。
pub fn build(
    uid: &str,
    date: NaiveDate,
    time: Option<&str>,
    title: &str,
    todo: bool,
    rrule: &str,
    exdates: &[String],
) -> String {
    let mut s = String::new();
    s.push_str("BEGIN:VCALENDAR\r\n");
    s.push_str("VERSION:2.0\r\n");
    s.push_str("PRODID:-//wallcal//ZH-CN\r\n");
    s.push_str("CALSCALE:GREGORIAN\r\n");
    s.push_str("BEGIN:VEVENT\r\n");
    s.push_str(&format!("UID:{}\r\n", uid));
    s.push_str(&format!(
        "DTSTAMP:{}\r\n",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
    ));
    match time {
        Some(t) => {
            let digits: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
            let hhmm = if digits.len() >= 4 {
                format!("{}{}", &digits[0..2], &digits[2..4])
            } else {
                "0000".to_string()
            };
            s.push_str(&format!(
                "DTSTART:{}T{}00\r\n",
                date.format("%Y%m%d"),
                hhmm
            ));
            // DTEND 必须比 DTSTART 晚，给一小时
            let (h, m) = (
                hhmm[0..2].parse::<u32>().unwrap_or(0),
                hhmm[2..4].parse::<u32>().unwrap_or(0),
            );
            let end_min = h * 60 + m + 60;
            let end = format!("{:02}{:02}", (end_min / 60) % 24, end_min % 60);
            let end_date = if end_min >= 24 * 60 {
                date + Duration::days(1)
            } else {
                date
            };
            s.push_str(&format!("DTEND:{}T{}00\r\n", end_date.format("%Y%m%d"), end));
        }
        None => {
            s.push_str(&format!("DTSTART;VALUE=DATE:{}\r\n", date.format("%Y%m%d")));
            s.push_str(&format!(
                "DTEND;VALUE=DATE:{}\r\n",
                (date + Duration::days(1)).format("%Y%m%d")
            ));
        }
    }
    // RRULE 放在 DTSTART/DTEND 之后，位置上没讲究，只要在同一个 VEVENT 里
    if !rrule.trim().is_empty() {
        s.push_str(&format!("RRULE:{}\r\n", rrule.trim()));
    }
    // 被单独删掉的几次
    for d in exdates {
        if let Ok(day) = NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d") {
            s.push_str(&format!("EXDATE;VALUE=DATE:{}\r\n", day.format("%Y%m%d")));
        }
    }
    if todo {
        s.push_str("CATEGORIES:TODO\r\n");
    }
    s.push_str(&format!("SUMMARY:{}\r\n", escape(title)));
    s.push_str("END:VEVENT\r\n");
    s.push_str("END:VCALENDAR\r\n");
    s
}
