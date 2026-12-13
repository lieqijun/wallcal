//! 农历、传统节日、二十四节气。

use chrono::{Datelike, Days, NaiveDate};
use lunardate::LunarDate;

const DAY_NAMES: [&str; 30] = [
    "初一", "初二", "初三", "初四", "初五", "初六", "初七", "初八", "初九", "初十", "十一", "十二",
    "十三", "十四", "十五", "十六", "十七", "十八", "十九", "二十", "廿一", "廿二", "廿三", "廿四",
    "廿五", "廿六", "廿七", "廿八", "廿九", "三十",
];

// 农历十一叫冬月、十二叫腊月，这是通行叫法
const MONTH_NAMES: [&str; 12] = [
    "正月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "冬月", "腊月",
];

const TERM_NAMES: [&str; 24] = [
    "小寒", "大寒", "立春", "雨水", "惊蛰", "春分", "清明", "谷雨", "立夏", "小满", "芒种", "夏至",
    "小暑", "大暑", "立秋", "处暑", "白露", "秋分", "寒露", "霜降", "立冬", "小雪", "大雪", "冬至",
];

/// 21 世纪各节气系数，配合 [Y*0.2422+C]-L 计算交节日期。
const TERM_C: [f64; 24] = [
    5.4055, 20.12, 3.87, 18.73, 5.63, 20.646, 4.81, 20.1, 5.52, 21.04, 5.678, 21.37, 7.108, 22.83,
    7.5, 23.13, 7.646, 23.042, 8.318, 23.438, 7.438, 22.36, 7.18, 21.94,
];

pub const KIND_LUNAR: u8 = 0;
pub const KIND_FESTIVAL: u8 = 1;
pub const KIND_TERM: u8 = 2;

fn lunar_of(date: NaiveDate) -> Option<LunarDate> {
    LunarDate::from_naive_date(&date).ok()
}

/// 农历"月+日"，如 十一月初五。
pub fn lunar_md(date: NaiveDate) -> String {
    match lunar_of(date) {
        Some(l) => {
            let m = (l.month() as usize).clamp(1, 12);
            let leap = if l.is_leap_month() { "闰" } else { "" };
            let d = l.day() as usize;
            let day = DAY_NAMES.get(d.wrapping_sub(1)).copied().unwrap_or("");
            format!("{}{}{}", leap, MONTH_NAMES[m - 1], day)
        }
        None => String::new(),
    }
}

/// 二十四节气在某年某月某日的名字。
pub fn solar_term(date: NaiveDate) -> Option<&'static str> {
    let year = date.year();
    if !(2000..=2099).contains(&year) {
        return None;
    }
    let y = (year % 100) as f64;
    let leap = (((year % 100) - 1) / 4) as f64;

    for (i, name) in TERM_NAMES.iter().enumerate() {
        let month = (i / 2) as u32 + 1;
        if month != date.month() {
            continue;
        }
        let day = (y * 0.2422 + TERM_C[i]) as i32 - leap as i32;
        if day == date.day() as i32 {
            return Some(name);
        }
    }
    None
}

fn lunar_festival(l: &LunarDate, date: NaiveDate) -> Option<&'static str> {
    // 除夕：明天是正月初一
    if let Some(next) = date.checked_add_days(Days::new(1)) {
        if let Some(n) = lunar_of(next) {
            if n.month() == 1 && n.day() == 1 {
                return Some("除夕");
            }
        }
    }
    match (l.month(), l.day()) {
        (1, 1) => Some("春节"),
        (1, 15) => Some("元宵节"),
        (2, 2) => Some("龙抬头"),
        (5, 5) => Some("端午节"),
        (7, 7) => Some("七夕"),
        (7, 15) => Some("中元节"),
        (8, 15) => Some("中秋节"),
        (9, 9) => Some("重阳节"),
        (12, 8) => Some("腊八节"),
        (12, 23) => Some("小年"),
        _ => None,
    }
}

fn solar_festival(month: u32, day: u32) -> Option<&'static str> {
    match (month, day) {
        (1, 1) => Some("元旦"),
        (2, 14) => Some("情人节"),
        (3, 8) => Some("妇女节"),
        (3, 12) => Some("植树节"),
        (5, 1) => Some("劳动节"),
        (5, 4) => Some("青年节"),
        (6, 1) => Some("儿童节"),
        (7, 1) => Some("建党节"),
        (8, 1) => Some("建军节"),
        (9, 10) => Some("教师节"),
        (10, 1) => Some("国庆节"),
        (12, 24) => Some("平安夜"),
        (12, 25) => Some("圣诞节"),
        _ => None,
    }
}

/// 格子里那行小字。优先级：传统节日 > 公历节日 > 节气 > 农历月日。
pub fn label(date: NaiveDate) -> (String, u8) {
    if let Some(l) = lunar_of(date) {
        if let Some(name) = lunar_festival(&l, date) {
            return (name.to_string(), KIND_FESTIVAL);
        }
    }
    if let Some(name) = solar_festival(date.month(), date.day()) {
        return (name.to_string(), KIND_FESTIVAL);
    }
    if let Some(name) = solar_term(date) {
        return (name.to_string(), KIND_TERM);
    }
    (lunar_md(date), KIND_LUNAR)
}

pub fn weekday_cn(date: NaiveDate) -> &'static str {
    match date.weekday().num_days_from_monday() {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    }
}
