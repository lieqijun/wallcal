//! 远端同步的执行部分。放在后台线程里跑，结果原样交回主线程落库。

use chrono::NaiveDate;

use crate::caldav;
use crate::ics;
use crate::store::{Calendar, Event};

/// 一个日历这次要干的活
pub struct Job {
    pub cal: Calendar,
    pub uploads: Vec<Event>,
    pub deletes: Vec<Event>,
    /// mTLS 客户端证书指纹（设置里那一项，空 = 不用）
    pub cert: String,
}

/// 一个日历干完的结果
pub struct Outcome {
    pub cal_id: u64,
    pub name: String,
    /// 拉下来、已经展开成具体日期的事件
    pub incoming: Vec<Event>,
    /// (本地 id, uid, etag)
    pub uploaded: Vec<(u64, String, String)>,
    /// 远端已经删掉的 uid
    pub deleted: Vec<String>,
    pub error: Option<String>,
}

impl Outcome {
    fn new(cal: &Calendar) -> Outcome {
        Outcome {
            cal_id: cal.id,
            name: cal.name.clone(),
            incoming: Vec::new(),
            uploaded: Vec::new(),
            deleted: Vec::new(),
            error: None,
        }
    }

    fn fail(cal: &Calendar, msg: String) -> Outcome {
        let mut o = Outcome::new(cal);
        o.error = Some(msg);
        o
    }
}

pub fn run(job: Job, from: NaiveDate, to: NaiveDate) -> Outcome {
    let cal = &job.cal;
    if cal.is_ics() {
        return run_ics(cal, &job.cert, from, to);
    }
    run_caldav(&job, from, to)
}

fn run_ics(cal: &Calendar, cert: &str, from: NaiveDate, to: NaiveDate) -> Outcome {
    let text = match caldav::fetch_text(&cal.url, &cal.username, &cal.password, cert) {
        Ok(t) => t,
        Err(e) => return Outcome::fail(cal, e),
    };
    let items = ics::parse(&text);
    if items.is_empty() {
        return Outcome::fail(cal, "订阅里没有解析到事件".to_string());
    }
    let mut o = Outcome::new(cal);
    o.incoming = expand(
        cal.id,
        items.into_iter().map(|i| (i, String::new())).collect(),
        from,
        to,
        true,
    );
    o
}

fn run_caldav(job: &Job, from: NaiveDate, to: NaiveDate) -> Outcome {
    let cal = &job.cal;
    let mut o = Outcome::new(cal);

    // 1) 先把本地改动推上去
    for ev in &job.uploads {
        let uid = if ev.uid.trim().is_empty() {
            format!("wallcal-{}-{}@wallcal", ev.id, date_stamp())
        } else {
            ev.uid.clone()
        };
        // 重复事件：DTSTART 用系列的第一天，绝不能写成当前展开到的那一天，
        // 否则服务器上整串会跟着漂。
        let anchor = if ev.series_start.trim().is_empty() {
            ev.day().unwrap_or(from)
        } else {
            NaiveDate::parse_from_str(ev.series_start.trim(), "%Y-%m-%d").unwrap_or(from)
        };
        let body = ics::build(
            &uid,
            anchor,
            ev.time.as_deref(),
            &ev.title,
            ev.todo,
            &ev.rrule,
            &ev.exdates,
        );
        match caldav::put(cal, &job.cert, &uid, &ev.etag, &body) {
            Ok(etag) => o.uploaded.push((ev.id, uid, etag)),
            Err(e) => {
                if o.error.is_none() {
                    o.error = Some(format!("上传失败：{}", e));
                }
            }
        }
    }

    // 2) 再处理删除
    for ev in &job.deletes {
        match caldav::delete(cal, &job.cert, &ev.uid) {
            Ok(_) => o.deleted.push(ev.uid.clone()),
            Err(e) => {
                if o.error.is_none() {
                    o.error = Some(format!("删除失败：{}", e));
                }
            }
        }
    }

    // 3) 最后拉全量
    match caldav::list(cal, &job.cert) {
        Ok(items) => {
            let list: Vec<(ics::Item, String)> =
                items.into_iter().map(|r| (r.item, r.etag)).collect();
            o.incoming = expand(cal.id, list, from, to, false);
        }
        Err(e) => {
            if o.error.is_none() {
                o.error = Some(e);
            }
        }
    }
    o
}

fn date_stamp() -> String {
    chrono::Utc::now().format("%Y%m%d%H%M%S").to_string()
}

/// 把解析出来的条目展开成「一天一条」的本地事件。
fn expand(
    cal_id: u64,
    items: Vec<(ics::Item, String)>,
    from: NaiveDate,
    to: NaiveDate,
    readonly: bool,
) -> Vec<Event> {
    let mut out = Vec::new();
    for (it, etag) in items {
        if it.summary.trim().is_empty() {
            continue;
        }
        // 重复事件也要能编辑：改的是整串（PUT 时会带上 RRULE）。
        // 只有 ICS 订阅是真的只读。
        let ro = readonly;
        let rrule = it
            .rule
            .as_ref()
            .map(crate::ics::rule_to_string)
            .unwrap_or_default();
        let mut dates = it.dates(from, to);
        // 窗口内没命中也要留一天，否则跨窗口的重复事件会消失
        if dates.is_empty() {
            dates.push(it.start);
        }
        for d in dates {
            if d < from || d > to {
                continue;
            }
            out.push(Event {
                id: 0,
                cal_id,
                date: d.format("%Y-%m-%d").to_string(),
                time: it.time.clone(),
                title: it.summary.clone(),
                done: false,
                todo: it.todo,
                uid: it.uid.clone(),
                etag: etag.clone(),
                dirty: false,
                deleted: false,
                readonly: ro,
                rrule: rrule.clone(),
                series_start: if rrule.is_empty() {
                    String::new()
                } else {
                    it.start.format("%Y-%m-%d").to_string()
                },
                exdates: Vec::new(),
            });
        }
    }
    // 防止订阅里塞了太多东西
    let cap = 4000;
    if out.len() > cap {
        out.truncate(cap);
    }
    out
}
