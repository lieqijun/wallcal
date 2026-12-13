//! 本地存储。v0.1 用单个 JSON 文件，接同步时再换 SQLite。

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};

fn default_color() -> [u8; 3] {
    [76, 141, 255]
}

/// 日历可选颜色。新建时按 id 轮转取色，设置里也能手动选。
pub const CAL_PALETTE: [[u8; 3]; 6] = [
    [76, 141, 255],
    [61, 220, 132],
    [255, 176, 32],
    [226, 111, 143],
    [167, 139, 250],
    [45, 212, 191],
];

fn default_cal() -> u64 {
    1
}

fn default_true() -> bool {
    true
}

fn default_kind() -> String {
    "local".to_string()
}

fn d_interval() -> u32 {
    30
}

fn d_remind() -> u32 {
    10
}

fn d_ntfy() -> String {
    "https://ntfy.sh".to_string()
}

/// 全局设置。全都带默认值，老文件读进来也不会炸。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    /// CalDAV 同步间隔（分钟），0 = 关闭自动同步
    #[serde(default = "d_interval")]
    pub caldav_interval: u32,
    /// ICS 订阅刷新间隔（分钟），0 = 关闭
    #[serde(default = "d_interval")]
    pub ics_interval: u32,
    /// 事件开始前多少分钟提醒，0 = 不提醒
    #[serde(default = "d_remind")]
    pub remind_min: u32,
    #[serde(default = "default_true")]
    pub system_notify: bool,
    #[serde(default)]
    pub ntfy_enabled: bool,
    #[serde(default = "d_ntfy")]
    pub ntfy_url: String,
    #[serde(default)]
    pub ntfy_topic: String,
    /// ntfy access token（Authorization: Bearer）。填了它就不再用 user/pass
    #[serde(default)]
    pub ntfy_token: String,
    #[serde(default)]
    pub ntfy_user: String,
    #[serde(default)]
    pub ntfy_pass: String,
    /// mTLS 客户端证书指纹（SHA-1，40 位十六进制；留空则不用 mTLS）。
    /// 证书装在 Windows 证书库「个人」里，私钥不出库，见 cert.rs
    #[serde(default)]
    pub ntfy_cert: String,
    /// CalDAV / ICS 的 mTLS 客户端证书指纹（SHA-1，留空则不用 mTLS）
    #[serde(default)]
    pub caldav_cert: String,
    #[serde(default = "default_true")]
    pub autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            caldav_interval: 30,
            ics_interval: 30,
            remind_min: 10,
            system_notify: true,
            ntfy_enabled: false,
            ntfy_url: d_ntfy(),
            ntfy_topic: String::new(),
            ntfy_token: String::new(),
            ntfy_user: String::new(),
            ntfy_pass: String::new(),
            ntfy_cert: String::new(),
            caldav_cert: String::new(),
            autostart: true,
        }
    }
}

/// 一个日历。本地日历和 CalDAV 日历在数据上是同一种东西，
/// 区别只在 kind 和是否有远端地址。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Calendar {
    pub id: u64,
    pub name: String,
    /// "local" | "caldav" | "ics"
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default = "default_color")]
    pub color: [u8; 3],
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

impl Calendar {
    pub fn is_caldav(&self) -> bool {
        self.kind == "caldav"
    }

    pub fn is_ics(&self) -> bool {
        self.kind == "ics"
    }

    /// 需要联网同步的日历
    pub fn is_remote(&self) -> bool {
        self.is_caldav() || self.is_ics()
    }

    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "caldav" => "CalDAV",
            "ics" => "ICS 订阅",
            _ => "本地",
        }
    }
}

/// 法定节假日的一天。数据来自 holiday-cn 数据集，手动同步。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HolidayDay {
    #[serde(default)]
    pub name: String,
    pub date: String,
    #[serde(rename = "isOffDay", default)]
    pub is_off_day: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub id: u64,
    /// 属于哪个日历
    #[serde(default = "default_cal")]
    pub cal_id: u64,
    /// YYYY-MM-DD
    pub date: String,
    /// HH:MM，全天事件为 None
    #[serde(default)]
    pub time: Option<String>,
    pub title: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub todo: bool,
    /// CalDAV 的 UID，本地事件为空
    #[serde(default)]
    pub uid: String,
    /// 远端 etag，用来判断是否需要上传
    #[serde(default)]
    pub etag: String,
    /// 本地改过、还没上传
    #[serde(default)]
    pub dirty: bool,
    /// 远端删掉了（等同步时一起删）或者本地删掉了（等同步时推给远端）
    #[serde(default)]
    pub deleted: bool,
    /// ICS 订阅来的只读事件
    #[serde(default)]
    pub readonly: bool,
    /// 重复规则（RRULE 的值，如 FREQ=WEEKLY;COUNT=5）。空 = 不重复
    #[serde(default)]
    pub rrule: String,
    /// 重复系列的第一次日期（YYYY-MM-DD）。改整串时按它重建 DTSTART。
    /// 单个重复事件本身为空，靠它自己。
    #[serde(default)]
    pub series_start: String,
    /// 被单独删掉的某几次（YYYY-MM-DD）。展开时跳过，上传时写成 EXDATE
    #[serde(default)]
    pub exdates: Vec<String>,
}

impl Event {
    pub fn new(cal_id: u64, date: String, title: String) -> Event {
        Event {
            id: 0,
            cal_id,
            date,
            time: None,
            title,
            done: false,
            todo: false,
            uid: String::new(),
            etag: String::new(),
            dirty: false,
            deleted: false,
            readonly: false,
            rrule: String::new(),
            series_start: String::new(),
            exdates: Vec::new(),
        }
    }

    pub fn day(&self) -> Option<NaiveDate> {
        NaiveDate::parse_from_str(&self.date, "%Y-%m-%d").ok()
    }

    pub fn minutes(&self) -> i32 {
        match &self.time {
            None => -1,
            Some(t) => {
                let mut it = t.split(':');
                let h: i32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let m: i32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                h * 60 + m
            }
        }
    }

    pub fn label(&self) -> String {
        match &self.time {
            Some(t) => format!("{} {}", t, self.title),
            None => self.title.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    next_cal_id: u64,
    #[serde(default)]
    calendars: Vec<Calendar>,
    #[serde(default)]
    events: Vec<Event>,
    #[serde(default)]
    holidays: Vec<HolidayDay>,
    #[serde(default)]
    holiday_synced: String,
    #[serde(default = "default_true")]
    auto_holiday_sync: bool,
    #[serde(default)]
    settings: Settings,
}

pub struct Store {
    pub events: Vec<Event>,
    pub calendars: Vec<Calendar>,
    pub holidays: Vec<HolidayDay>,
    pub holiday_synced: String,
    pub auto_holiday_sync: bool,
    pub settings: Settings,
    pub next_id: u64,
    next_cal_id: u64,
    path: PathBuf,
    dirty: bool,
    /// 日期 → holidays 下标。渲染时每帧要查 42 次，避免每次都格式化日期再全表扫。
    holiday_idx: HashMap<NaiveDate, usize>,
    /// 日期（YYYY-MM-DD）→ 落在这一天的事件 id。只有带 rrule 的事件会进这里，
    /// 普通事件仍然按 date 直接匹配（那样更省）。脏了才重建。
    occ_idx: HashMap<String, Vec<u64>>,
    /// 正在被展开的远端系列 uid。它们按天存下来的副本行在查询时要忽略，
    /// 否则「副本行」和「展开结果」会同时出现，日子上越积越多。
    series_cover: std::collections::HashSet<String>,
}

fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("wallcal")
}

impl Store {
    pub fn load() -> Self {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("events.json");
        // 读不出来时先把原文件挪到一边，别让下次保存把用户数据直接抹掉
        let file = match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<File>(&s) {
                Ok(f) => f,
                Err(e) => {
                    let stamp = Local::now().format("%Y%m%d-%H%M%S");
                    let bak = dir.join(format!("events.corrupt-{}.json", stamp));
                    let _ = std::fs::rename(&path, &bak);
                    crate::win::log(&format!(
                        "events.json 解析失败（{}），已备份到 {}",
                        e,
                        bak.display()
                    ));
                    File::default()
                }
            },
            Err(_) => File::default(),
        };

        let next_id = file.next_id.max(file.events.iter().map(|e| e.id + 1).max().unwrap_or(1));
        let next_cal_id = file
            .next_cal_id
            .max(file.calendars.iter().map(|c| c.id + 1).max().unwrap_or(1));

        let mut store = Store {
            events: file.events,
            calendars: file.calendars,
            holidays: file.holidays,
            holiday_synced: file.holiday_synced,
            auto_holiday_sync: file.auto_holiday_sync,
            settings: file.settings,
            next_id,
            next_cal_id,
            path,
            dirty: false,
            holiday_idx: HashMap::new(),
            occ_idx: HashMap::new(),
            series_cover: std::collections::HashSet::new(),
        };
        store.ensure_default_calendar();
        store.rebuild_holiday_idx();
        store.rebuild_occ();
        store
    }

    fn rebuild_holiday_idx(&mut self) {
        self.holiday_idx.clear();
        self.holiday_idx.reserve(self.holidays.len());
        for (i, h) in self.holidays.iter().enumerate() {
            if let Ok(d) = NaiveDate::parse_from_str(&h.date, "%Y-%m-%d") {
                self.holiday_idx.insert(d, i);
            }
        }
    }

    fn ensure_default_calendar(&mut self) {
        if self.calendars.is_empty() {
            self.calendars.push(Calendar {
                id: 1,
                name: "本地日历".to_string(),
                kind: "local".to_string(),
                color: default_color(),
                visible: true,
                url: String::new(),
                username: String::new(),
                password: String::new(),
            });
            self.next_cal_id = 2;
            self.mark_dirty();
        }
    }

    pub fn touch(&mut self) {
        self.mark_dirty();
    }

    pub fn save_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let file = File {
            next_id: self.next_id,
            next_cal_id: self.next_cal_id,
            calendars: self.calendars.clone(),
            events: self.events.clone(),
            holidays: self.holidays.clone(),
            holiday_synced: self.holiday_synced.clone(),
            auto_holiday_sync: self.auto_holiday_sync,
            settings: self.settings.clone(),
        };
        let Ok(s) = serde_json::to_string_pretty(&file) else {
            return;
        };
        // 先写临时文件再改名：直接覆盖写的时候崩一下就是半个 JSON，
        // 下次启动全部事件都读不回来。
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_err() {
            return;
        }
        if std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn holiday(&self, date: NaiveDate) -> Option<&HolidayDay> {
        self.holiday_idx
            .get(&date)
            .and_then(|i| self.holidays.get(*i))
    }

    /// 上次同步的年份，用来判断今年是否已经同步过。
    pub fn holiday_synced_year(&self) -> i32 {
        self.holiday_synced
            .get(0..4)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0)
    }

    pub fn set_holidays(&mut self, days: Vec<HolidayDay>, synced_at: String) {
        let mut merged: Vec<HolidayDay> = self
            .holidays
            .iter()
            .filter(|old| !days.iter().any(|d| d.date == old.date))
            .cloned()
            .collect();
        merged.extend(days);
        merged.sort_by(|a, b| a.date.cmp(&b.date));
        self.holidays = merged;
        self.holiday_synced = synced_at;
        self.rebuild_holiday_idx();
        self.mark_dirty();
    }

    pub fn get(&self, id: u64) -> Option<&Event> {
        self.events.iter().find(|e| e.id == id)
    }

    pub fn calendar(&self, id: u64) -> Option<&Calendar> {
        self.calendars.iter().find(|c| c.id == id)
    }

    pub fn add_calendar(
        &mut self,
        name: String,
        kind: String,
        url: String,
        username: String,
        password: String,
    ) -> u64 {
        let id = self.next_cal_id;
        self.next_cal_id += 1;
        self.calendars.push(Calendar {
            id,
            name,
            kind,
            color: CAL_PALETTE[(id as usize - 1) % CAL_PALETTE.len()],
            visible: true,
            url,
            username,
            password,
        });
        self.mark_dirty();
        id
    }

    pub fn remove_calendar(&mut self, id: u64) {
        if self.calendars.len() <= 1 {
            return;
        }
        self.calendars.retain(|c| c.id != id);
        self.events.retain(|e| e.cal_id != id);
        self.mark_dirty();
    }

    pub fn insert(&mut self, ev: Event) {
        self.next_id += 1;
        self.events.push(Event {
            id: self.next_id,
            ..ev
        });
        self.mark_dirty();
    }

    pub fn update(&mut self, ev: Event) {
        if let Some(slot) = self.events.iter_mut().find(|e| e.id == ev.id) {
            *slot = ev;
            self.mark_dirty();
        }
    }

    /// 删除。远端日历的事件留个墓碑，等同步时把 DELETE 推上去；
    /// 本地事件直接扔掉。
    pub fn remove_or_tombstone(&mut self, id: u64) {
        let remote = self
            .get(id)
            .and_then(|e| self.calendar(e.cal_id))
            .map(|c| c.is_caldav())
            .unwrap_or(false);
        if remote {
            if let Some(slot) = self.events.iter_mut().find(|e| e.id == id) {
                slot.deleted = true;
                slot.dirty = true;
            }
        } else {
            self.events.retain(|e| e.id != id);
        }
        self.mark_dirty();
    }

    /// 这个日历里等着上传的事件（新增或改过）
    pub fn pending_upload(&self, cal_id: u64) -> Vec<Event> {
        self.events
            .iter()
            .filter(|e| e.cal_id == cal_id && e.dirty && !e.deleted)
            .cloned()
            .collect()
    }

    /// 这个日历里等着远端删除的事件
    pub fn pending_delete(&self, cal_id: u64) -> Vec<Event> {
        self.events
            .iter()
            .filter(|e| e.cal_id == cal_id && e.deleted && !e.uid.is_empty())
            .cloned()
            .collect()
    }

    /// 上传成功后回填 uid / etag，清掉 dirty。
    pub fn mark_synced(&mut self, id: u64, uid: String, etag: String) {
        if let Some(slot) = self.events.iter_mut().find(|e| e.id == id) {
            if !uid.is_empty() {
                slot.uid = uid;
            }
            slot.etag = etag;
            slot.dirty = false;
        }
        self.mark_dirty();
    }

    /// 删除成功后把墓碑清掉。
    pub fn purge_deleted(&mut self, cal_id: u64, uids: &[String]) {
        self.events
            .retain(|e| !(e.cal_id == cal_id && e.deleted && uids.contains(&e.uid)));
        self.mark_dirty();
    }

    /// 用远端拉下来的列表覆盖这个日历。按 (uid, 日期) 对齐：
    /// 远端有的更新进来，远端没有的本地副本删掉，本地还没同步过的留着。
    ///
    /// 全部走 HashSet/HashMap 索引：订阅一份几千条事件的课表时，
    /// 原来的「逐条线性扫全部事件」是 O(条数 × 条数)，
    /// 每次同步都会把界面卡住好几秒。
    pub fn apply_remote(&mut self, cal_id: u64, incoming: Vec<Event>) {
        use std::collections::HashSet;

        let key = |e: &Event| format!("{}\u{1}{}", e.uid, e.date);

        // 远端这一批有哪些 (uid, 日期)
        let seen: HashSet<String> = incoming.iter().map(key).collect();

        // 远端没有的、之前同步过的副本：删掉
        self.events.retain(|e| {
            !(e.cal_id == cal_id
                && !e.uid.is_empty()
                && !e.dirty
                && !e.deleted
                && !seen.contains(&key(e)))
        });

        // 本地现有的副本：(uid, 日期) → 在 events 里的下标
        let mut idx: HashMap<String, usize> = HashMap::new();
        for (i, e) in self.events.iter().enumerate() {
            if e.cal_id == cal_id && !e.uid.is_empty() {
                idx.insert(key(e), i);
            }
        }

        for mut ev in incoming {
            match idx.get(&key(&ev)).copied() {
                Some(i) => {
                    let slot = &mut self.events[i];
                    // 本地有未上传改动时别覆盖
                    if slot.dirty {
                        slot.etag = ev.etag;
                        continue;
                    }
                    ev.id = slot.id;
                    *slot = ev;
                }
                None => {
                    self.next_id += 1;
                    ev.id = self.next_id;
                    let k = key(&ev);
                    self.events.push(ev);
                    idx.insert(k, self.events.len() - 1);
                }
            }
        }
        self.mark_dirty();
    }

    /// 某天的事件，全天在前、然后按时间排。只看可见的日历。
    pub fn on(&self, day: NaiveDate) -> Vec<&Event> {
        let visible = self.visible_ids();
        self.on_visible(day, &visible)
    }

    /// 可见日历的 id，一帧取一次就够。
    pub fn visible_ids(&self) -> Vec<u64> {
        self.calendars
            .iter()
            .filter(|c| c.visible)
            .map(|c| c.id)
            .collect()
    }

    /// 同 `on`，但用调用方预先算好的可见日历集合。
    pub fn on_visible(&self, day: NaiveDate, visible: &[u64]) -> Vec<&Event> {
        let key = day.format("%Y-%m-%d").to_string();
        let mut list: Vec<&Event> = self
            .events
            .iter()
            .filter(|e| {
                !e.deleted
                    && visible.contains(&e.cal_id)
                    && !self.is_series_copy(e)
                    // EXDATE（「只删本次」）对第一天也生效：第一天那行是 date==key
                    // 直接命中的，不走展开索引，所以必须在这里显式挡掉
                    && !e.exdates.iter().any(|x| x == &key)
                    && (e.date == key || self.repeats_on(e.id, &key))
            })
            .collect();
        list.sort_by_key(|e| (e.minutes(), e.id));
        list
    }

    /// 某天的全部事件，不管日历是否可见。日编辑视图用。
    pub fn on_raw(&self, day: NaiveDate) -> Vec<&Event> {
        let key = day.format("%Y-%m-%d").to_string();
        let mut list: Vec<&Event> = self
            .events
            .iter()
            .filter(|e| {
                !e.deleted
                    && !self.is_series_copy(e)
                    && !e.exdates.iter().any(|x| x == &key)
                    && (e.date == key || self.repeats_on(e.id, &key))
            })
            .collect();
        list.sort_by_key(|e| (e.minutes(), e.id));
        list
    }

    /// 是不是「远端系列按天存下来的副本行」（首日那行不算，它负责展开）
    fn is_series_copy(&self, e: &Event) -> bool {
        !e.uid.is_empty()
            && !e.series_start.is_empty()
            && e.date != e.series_start
            && self.series_cover.contains(&e.uid)
    }

    /// 这条重复事件的展开结果里有没有这一天
    fn repeats_on(&self, id: u64, key: &str) -> bool {
        self.occ_idx
            .get(key)
            .map(|ids| ids.contains(&id))
            .unwrap_or(false)
    }

    /// 重建重复事件索引。带 rrule 的事件按日历窗口展开（往前 400 天、往后 800 天），
    /// 只记「不是第一天」的那些日子 —— 第一天本来就在 events 里。
    fn rebuild_occ(&mut self) {
        self.occ_idx.clear();
        self.series_cover.clear();
        let today = chrono::Local::now().date_naive();
        let from = today - chrono::Duration::days(400);
        let to = today + chrono::Duration::days(800);
        let mut pairs: Vec<(u64, String)> = Vec::new();
        for e in &self.events {
            if e.rrule.trim().is_empty() || e.deleted {
                continue;
            }
            // 远端重复事件是按天展开存成多行的，每行都带同一个 RRULE。
            // 只让「系列第一天那一行」负责展开，否则每行都再展开一遍，
            // 越往后日子上的条数越多（用户看到的「狗驱虫 x5」）。
            if !e.uid.is_empty() && !e.series_start.is_empty() {
                if e.date != e.series_start {
                    continue;
                }
                self.series_cover.insert(e.uid.clone());
            }
            let Ok(start) = NaiveDate::parse_from_str(e.date.trim(), "%Y-%m-%d") else {
                continue;
            };
            let Some(rule) = crate::ics::parse_rrule_str(&e.rrule) else {
                continue;
            };
            let item = crate::ics::Item {
                uid: e.uid.clone(),
                summary: e.title.clone(),
                start,
                time: e.time.clone(),
                todo: e.todo,
                rule: Some(rule),
            };
            for d in item.dates(from, to) {
                if d == start {
                    continue;
                }
                if e.exdates.iter().any(|x| x == &d.format("%Y-%m-%d").to_string()) {
                    continue;
                }
                pairs.push((e.id, d.format("%Y-%m-%d").to_string()));
            }
        }
        for (id, key) in pairs {
            self.occ_idx.entry(key).or_default().push(id);
        }
    }

    /// 「只删本次」：在系列主事件上记一个 EXDATE，其余日子照旧。
    /// `id` 可以是被展开出来的那一次（它指向主事件），也可以是主事件自己。
    pub fn exclude_occurrence(&mut self, id: u64, date: &str) {
        let Some(owner) = self.series_owner(id) else {
            return;
        };
        let mut ev = owner.clone();
        if !ev.exdates.iter().any(|x| x == date) {
            ev.exdates.push(date.to_string());
        }
        if self
            .calendar(ev.cal_id)
            .map(|c| c.is_caldav())
            .unwrap_or(false)
        {
            ev.dirty = true;
        }
        self.update(ev);
        // 远端系列是按天存成多行的，把这一天那行硬删掉（不要墓碑，
        // 墓碑会推一个 DELETE 把整串删掉）
        let drop: Vec<u64> = self
            .events
            .iter()
            .filter(|e| {
                !e.uid.is_empty()
                    && e.uid == self.get(id).map(|x| x.uid.clone()).unwrap_or_default()
                    && e.date == date
                    && e.id != id
            })
            .map(|e| e.id)
            .collect();
        for d in drop {
            self.events.retain(|e| e.id != d);
        }
        self.mark_dirty();
    }

    /// 「删未来所有」：把 UNTIL 收到这一天之前；如果删的就是第一天，整串删掉。
    pub fn truncate_series(&mut self, id: u64, date: &str) {
        let Some(owner) = self.series_owner(id) else {
            return;
        };
        let start = if owner.series_start.trim().is_empty() {
            owner.date.clone()
        } else {
            owner.series_start.clone()
        };
        if start.as_str() >= date {
            self.remove_or_tombstone(owner.id);
            return;
        }
        let Ok(d) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
            return;
        };
        let until = (d - chrono::Duration::days(1)).format("%Y%m%d").to_string();
        let base = owner.rrule.split(";UNTIL=").next().unwrap_or("").to_string();
        let mut ev = owner.clone();
        ev.rrule = format!("{};UNTIL={}", base.trim_end_matches(';'), until);
        if self
            .calendar(ev.cal_id)
            .map(|c| c.is_caldav())
            .unwrap_or(false)
        {
            ev.dirty = true;
        }
        let uid = ev.uid.clone();
        self.update(ev);
        // 之后的远端副本行一起删掉（硬删，理由同上）
        if !uid.is_empty() {
            self.events
                .retain(|e| !(e.uid == uid && e.date.as_str() >= date));
        }
        self.mark_dirty();
    }

    /// 找这个 id 所属系列的「主事件」：同 uid 且 date == series_start 的那条。
    /// 本地事件没有 uid，就是它自己。
    fn series_owner(&self, id: u64) -> Option<&Event> {
        let ev = self.get(id)?;
        if ev.rrule.trim().is_empty() && ev.uid.is_empty() {
            return Some(ev);
        }
        let start = if ev.series_start.trim().is_empty() {
            ev.date.clone()
        } else {
            ev.series_start.clone()
        };
        self.events
            .iter()
            .find(|e| !e.deleted && !e.uid.is_empty() && e.uid == ev.uid && e.date == start)
            .or(Some(ev))
    }

    /// 数据改了：标脏 + 重建重复事件索引（事件量很小，重建不到 1ms）
    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.rebuild_occ();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_store(events: Vec<Event>) -> Store {
        let mut st = Store {
            events,
            calendars: vec![Calendar {
                id: 1,
                name: "本地".to_string(),
                kind: "local".to_string(),
                color: default_color(),
                visible: true,
                url: String::new(),
                username: String::new(),
                password: String::new(),
            }],
            holidays: Vec::new(),
            holiday_synced: String::new(),
            auto_holiday_sync: false,
            settings: Settings::default(),
            next_id: 10,
            next_cal_id: 2,
            path: PathBuf::from("."),
            dirty: false,
            holiday_idx: HashMap::new(),
            occ_idx: HashMap::new(),
            series_cover: std::collections::HashSet::new(),
        };
        st.rebuild_occ();
        st
    }

    fn repeating(date: &str, rrule: &str) -> Event {
        let mut e = Event::new(1, date.to_string(), "重复".to_string());
        e.id = 1;
        e.rrule = rrule.to_string();
        e.series_start = date.to_string();
        e
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn weekly_count_lands_on_every_seven_days() {
        // 今天附近的日期，才落在 rebuild_occ 的展开窗口里
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let st = empty_store(vec![repeating(&d0, "FREQ=WEEKLY;COUNT=5")]);

        assert_eq!(st.on_raw(base).len(), 1, "起点当天");
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 1, "+7 天");
        assert_eq!(st.on_raw(base + chrono::Duration::days(14)).len(), 1, "+14 天");
        // COUNT=5 只到第 5 次（+28 天），再往后就没有了
        assert_eq!(st.on_raw(base + chrono::Duration::days(28)).len(), 1, "第 5 次");
        assert_eq!(st.on_raw(base + chrono::Duration::days(35)).len(), 0, "第 6 次超了");
        // 中间那天不该有
        assert_eq!(st.on_raw(base + chrono::Duration::days(3)).len(), 0);
    }

    #[test]
    fn monthly_until_stops() {
        let base = chrono::Local::now().date_naive();
        let until = (base + chrono::Duration::days(40)).format("%Y%m%d").to_string();
        let d0 = base.format("%Y-%m-%d").to_string();
        let st = empty_store(vec![repeating(&d0, &format!("FREQ=MONTHLY;UNTIL={}", until))]);
        assert_eq!(st.on_raw(base).len(), 1);
        assert_eq!(st.on_raw(base + chrono::Duration::days(70)).len(), 0, "过了截止");
    }

    #[test]
    fn no_rule_only_shows_once() {
        let base = chrono::Local::now().date_naive();
        let st = empty_store(vec![repeating(
            &base.format("%Y-%m-%d").to_string(),
            "",
        )]);
        assert_eq!(st.on_raw(base).len(), 1);
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 0);
    }

    #[test]
    fn rrule_string_roundtrip() {
        let r = crate::ics::parse_rrule_str("FREQ=WEEKLY;COUNT=5").unwrap();
        assert_eq!(crate::ics::rule_to_string(&r), "FREQ=WEEKLY;COUNT=5");
        let r = crate::ics::parse_rrule_str("FREQ=DAILY;UNTIL=20261231").unwrap();
        assert_eq!(crate::ics::rule_to_string(&r), "FREQ=DAILY;UNTIL=20261231");
    }

    #[test]
    fn remote_series_copies_do_not_multiply() {
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let mut a = repeating(&d0, "FREQ=WEEKLY");
        a.uid = "u-1".to_string();
        // 远端系列会一天一行存下来，每行都带同一个 RRULE
        let mut b = repeating(&(base + chrono::Duration::days(7)).format("%Y-%m-%d").to_string(), "FREQ=WEEKLY");
        b.id = 2;
        b.uid = "u-1".to_string();
        b.series_start = d0.clone();
        let mut c = repeating(&(base + chrono::Duration::days(14)).format("%Y-%m-%d").to_string(), "FREQ=WEEKLY");
        c.id = 3;
        c.uid = "u-1".to_string();
        c.series_start = d0.clone();
        let st = empty_store(vec![a, b, c]);
        // 每一周只该有一条，而不是越往后越多
        for k in [0i64, 7, 14, 21, 28] {
            assert_eq!(
                st.on_raw(base + chrono::Duration::days(k)).len(),
                1,
                "+{} 天",
                k
            );
        }
    }

    #[test]
    fn exclude_first_occurrence_remote_series() {
        // 远端 CalDAV 系列按天存副本行，首日行负责展开。删首日「只删本次」
        // 也要让当天消失、后续照旧（is_series_copy 只挡非首日副本）。
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let mut a = repeating(&d0, "FREQ=WEEKLY");
        a.uid = "u-x".to_string();
        let mut b = repeating(&(base + chrono::Duration::days(7)).format("%Y-%m-%d").to_string(), "FREQ=WEEKLY");
        b.id = 2;
        b.uid = "u-x".to_string();
        b.series_start = d0.clone();
        let mut st = empty_store(vec![a, b]);
        assert_eq!(st.on_raw(base).len(), 1);
        st.exclude_occurrence(1, &d0);
        assert_eq!(st.on_raw(base).len(), 0, "远端首日也该被 EXDATE 挡住");
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 1, "后面还在");
    }

    #[test]
    fn exclude_one_occurrence_keeps_series() {
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let mut st = empty_store(vec![repeating(&d0, "FREQ=WEEKLY;COUNT=5")]);
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 1);
        st.exclude_occurrence(1, &(base + chrono::Duration::days(7)).format("%Y-%m-%d").to_string());
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 0, "这一次没了");
        assert_eq!(st.on_raw(base + chrono::Duration::days(14)).len(), 1, "后面还有");
        assert_eq!(st.get(1).map(|e| e.exdates.len()), Some(1));
    }

    #[test]
    fn exclude_first_occurrence_hides_first_day() {
        // 「只删本次」删的是循环第一天：EXDATE 写进去了，但第一天那行是
        // 靠 e.date == key 直接命中的，必须也被 EXDATE 挡住才行。
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let mut st = empty_store(vec![repeating(&d0, "FREQ=WEEKLY;COUNT=5")]);
        assert_eq!(st.on_raw(base).len(), 1, "删之前第一天在");
        st.exclude_occurrence(1, &d0);
        assert_eq!(st.on_raw(base).len(), 0, "只删本次后第一天该没了");
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 1, "后面照旧");
    }

    #[test]
    fn truncate_series_stops_after_this_one() {
        let base = chrono::Local::now().date_naive();
        let d0 = base.format("%Y-%m-%d").to_string();
        let mut st = empty_store(vec![repeating(&d0, "FREQ=WEEKLY")]);
        st.truncate_series(1, &(base + chrono::Duration::days(14)).format("%Y-%m-%d").to_string());
        assert_eq!(st.on_raw(base).len(), 1, "第一天还在");
        assert_eq!(st.on_raw(base + chrono::Duration::days(7)).len(), 1, "上一次还在");
        assert_eq!(st.on_raw(base + chrono::Duration::days(14)).len(), 0, "这一天起没了");
        assert_eq!(st.on_raw(base + chrono::Duration::days(21)).len(), 0);
    }

    #[test]
    fn calendar_colors_do_not_repeat_after_delete() {
        // 删掉一个日历再新建，颜色不该和剩下的重复（旧代码用 len 取色会重复）
        let mut st = empty_store(vec![]);
        st.next_cal_id = 4;
        let a = st.add_calendar("A".into(), "local".into(), String::new(), String::new(), String::new());
        let b = st.add_calendar("B".into(), "local".into(), String::new(), String::new(), String::new());
        assert_ne!(
            st.calendars.iter().find(|x| x.id == a).unwrap().color,
            st.calendars.iter().find(|x| x.id == b).unwrap().color,
            "相邻两个日历颜色必须不同"
        );
        st.remove_calendar(a);
        let c3 = st.add_calendar("C".into(), "local".into(), String::new(), String::new(), String::new());
        assert_ne!(
            st.calendars.iter().find(|x| x.id == b).unwrap().color,
            st.calendars.iter().find(|x| x.id == c3).unwrap().color,
            "删一个再建，颜色也不该撞"
        );
    }

    #[test]
    fn ics_carries_rrule() {
        let body = crate::ics::build("u1", day("2026-12-14"), None, "测试", false, "FREQ=DAILY;COUNT=3", &[]);
        assert!(body.contains("RRULE:FREQ=DAILY;COUNT=3"), "{}", body);
        let body = crate::ics::build("u2", day("2026-12-14"), None, "测试", false, "", &[]);
        assert!(!body.contains("RRULE"), "不重复时不该写 RRULE");
    }
}
