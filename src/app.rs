//! 主界面：把整月网格直接画到壁纸层上。
//!
//! 渲染管线是「甲方案」：egui 只负责布局和生成三角形，
//! 真正的像素由 `render::Canvas` 自己光栅化，再交给 UpdateLayeredWindow。

use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, NaiveDate, Timelike};
use egui::{pos2, Align2, Color32, FontFamily, FontId, Pos2, Rect, Rounding, Sense, Stroke, Vec2};

use crate::autostart;
use crate::input;
use crate::lunar;
use crate::notify;
use crate::store::{Event, HolidayDay, Settings, Store, CAL_PALETTE};
use crate::sync;
use crate::tray::{Action, Tray};
use crate::win;

const PAD: f32 = 18.0;
/// 设置面板尺寸（点）
const SETTINGS_W: f32 = 620.0;
const SETTINGS_H: f32 = 470.0;
const TOP_H: f32 = 34.0;
const WEEK_H: f32 = 24.0;

/// 格子里三行的纵向位置（相对格子顶部）
const LINE_DAY: f32 = 4.0;
/// 第二行：农历（始终显示）
const LINE_SUB: f32 = 21.0;
/// 第三行：法定节假日 / 节日 / 节气（有才画）
const LINE_FEST: f32 = 35.0;
const LINE_EVENTS: f32 = 52.0;
const EVENT_STEP: f32 = 15.0;

struct Palette {
    fg: Color32,
    sub: Color32,
    line: Color32,
    accent: Color32,
    term: Color32,
    holiday: Color32,
    shadow: Color32,
    /// 对话框底色 / 描边
    panel: Color32,
    border: Color32,
}

struct Row {
    id: Option<u64>,
    time: String,
    title: String,
    todo: bool,
    cal_id: u64,
    readonly: bool,
    /// 重复规则（RRULE 值）。空 = 不重复
    rrule: String,
    /// 重复系列的第一天，改整串时当 DTSTART
    series_start: String,
}

/// 循环频率：面板里那个下拉的文字
const FREQ_NAMES: [&str; 5] = ["不循环", "每天", "每周", "每月", "每年"];
/// 循环怎么结束
const END_NAMES: [&str; 3] = ["无限", "限定次数", "截止日期"];

pub struct DayView {
    date: NaiveDate,
    /// 当天的事件，一行一个。打开面板时就是当天已有的事件；
    /// 一条都没有时放一行空的，直接能填
    rows: Vec<Row>,
    /// 正在问「这只循环事件删本次还是删未来」
    ask: Option<usize>,
}

/// 哪个时间框正拿着键盘：第几行
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Row(usize),
}

/// 面板上的循环设置 → RRULE（不带前缀）
fn build_rrule(freq: u8, end: u8, count: u32, until: &str) -> String {
    if freq == 0 {
        return String::new();
    }
    let f = ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"]
        .get(freq as usize - 1)
        .copied()
        .unwrap_or("DAILY");
    let mut s = format!("FREQ={}", f);
    match end {
        1 => s.push_str(&format!(";COUNT={}", count.max(1))),
        2 => {
            if let Ok(d) = NaiveDate::parse_from_str(until.trim(), "%Y-%m-%d") {
                s.push_str(&format!(";UNTIL={}", d.format("%Y%m%d")));
            }
        }
        _ => {}
    }
    s
}

/// RRULE → 面板状态（freq, end, count, until）
fn rrule_to_ui(rr: &str) -> (u8, u8, u32, String) {
    let up = rr.to_ascii_uppercase();
    if up.trim().is_empty() {
        return (0, 0, 10, String::new());
    }
    let freq = if up.contains("FREQ=DAILY") {
        1
    } else if up.contains("FREQ=WEEKLY") {
        2
    } else if up.contains("FREQ=MONTHLY") {
        3
    } else if up.contains("FREQ=YEARLY") {
        4
    } else {
        1
    };
    let count = up
        .find("COUNT=")
        .map(|i| {
            up[i + 6..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .and_then(|s| s.parse::<u32>().ok());
    let until = up
        .find("UNTIL=")
        .map(|i| up[i + 6..].chars().take(8).collect::<String>())
        .filter(|s| s.len() == 8);
    match (count, until) {
        (Some(c), _) => (freq, 1, c.max(1), String::new()),
        (None, Some(u)) => (
            freq,
            2,
            10,
            format!("{}-{}-{}", &u[0..4], &u[4..6], &u[6..8]),
        ),
        _ => (freq, 0, 10, String::new()),
    }
}

/// RRULE → (频率, 结束方式, 次数, 截止日期)，别名给行内循环下拉用
fn rep_data(rr: &str) -> (u8, u8, u32, String) {
    rrule_to_ui(rr)
}

fn empty_row(cal_id: u64) -> Row {
    Row {
        id: None,
        time: String::new(),
        title: String::new(),
        todo: false,
        cal_id,
        readonly: false,
        rrule: String::new(),
        series_start: String::new(),
    }
}

pub struct NewCal {
    /// Some = 改已有的日历；None = 新增
    edit_id: Option<u64>,
    name: String,
    kind: String,
    url: String,
    username: String,
    password: String,
    color: [u8; 3],
}

impl Default for NewCal {
    fn default() -> Self {
        NewCal {
            edit_id: None,
            name: String::new(),
            kind: "local".to_string(),
            url: String::new(),
            username: String::new(),
            password: String::new(),
            color: CAL_PALETTE[0],
        }
    }
}

pub struct WallcalApp {
    today: NaiveDate,
    view_year: i32,
    view_month: u32,
    store: Store,
    dark: bool,
    last_theme: Instant,
    last_tick: Instant,
    last_guard: Instant,
    day: Option<DayView>,
    new_cal: Option<NewCal>,
    tray: Option<Tray>,
    hidden: bool,
    editing: bool,
    status: String,
    sync_rx: Option<std::sync::mpsc::Receiver<Result<Vec<HolidayDay>, String>>>,
    last_sync_try: Option<Instant>,
    logged_layout: bool,
    /// 设置面板：打开时编辑的是这份草稿，保存才写回
    settings_draft: Option<Settings>,
    /// 设置面板里「显示」勾的草稿。不能直接用 store 里那份 ——
    /// 每帧都会重新收集日历列表，勾完下一帧就被原值盖回去了（表现为「勾去不掉」）。
    cal_vis: std::collections::HashMap<u64, bool>,
    /// 设置面板里日历顺序的草稿：每帧从它构造列表，点 ↑↓ 改它，保存才写回 store
    cal_order: Vec<u64>,
    /// 远端同步线程
    remote_rx: Option<std::sync::mpsc::Receiver<Vec<sync::Outcome>>>,
    last_remote: Option<Instant>,
    /// 已经提醒过的事件 id
    reminded: std::collections::HashSet<u64>,
    /// `reminded` 对应的日期。跨天就清空 —— 事件 id 不跨天复用，
    /// 昨天的记录只会占内存、还可能在某天攒到阈值后被整体清掉而重复提醒。
    remind_day: NaiveDate,
    last_remind: Instant,
    /// 托盘创建失败时的下次重试时间，避免每帧重建一遍菜单
    tray_try: Option<Instant>,
    /// 设置是否在自己的独立窗口里（而不是画在日历画布上）
    settings_window: bool,
    /// 日编辑视图开了几帧（用来避开打开它的那一次点击）
    day_ticks: u32,
    /// 哪一行的时间框正拿着键盘（点过它才算）
    time_focus: Option<Focus>,
    /// 窗口建不出来时退回「画在日历里」那种
    settings_inline: bool,
    last_settings_rect: Option<Rect>,
    /// 自检用：启动时直接打开某个面板（WALLCAL_OPEN=settings / day）
    debug_open: Option<String>,
    /// 由 main 每帧写入的窗口逻辑尺寸；布局以此为准，不依赖 egui 的 screen_rect。
    pub screen: egui::Vec2,
}

impl WallcalApp {
    pub fn new(ctx: &egui::Context) -> Self {
        install_fonts(ctx);
        let today = Local::now().date_naive();
        let mut app = WallcalApp {
            today,
            view_year: today.year(),
            view_month: today.month(),
            store: Store::load(),
            dark: read_theme_dark(),
            last_theme: Instant::now(),
            last_tick: Instant::now(),
            last_guard: Instant::now(),
            day: None,
            new_cal: None,
            tray: None,
            hidden: false,
            editing: false,
            status: String::new(),
            sync_rx: None,
            last_sync_try: None,
            logged_layout: false,
            settings_draft: None,
            cal_vis: std::collections::HashMap::new(),
            cal_order: Vec::new(),
            remote_rx: None,
            last_remote: None,
            reminded: std::collections::HashSet::new(),
            remind_day: today,
            last_remind: Instant::now(),
            tray_try: None,
            settings_window: false,
            day_ticks: 0,
            time_focus: None,
            settings_inline: false,
            last_settings_rect: None,
            debug_open: std::env::var("WALLCAL_OPEN").ok(),
            screen: egui::Vec2::new(1024.0, 1104.0),
        };
        win::log(&format!(
            "store: events={} calendars={} visible={:?}",
            app.store.events.len(),
            app.store.calendars.len(),
            app.store.visible_ids()
        ));
        app.apply_theme(ctx);
        app.apply_autostart();
        // 自测钩子：不点界面直接发一条 ntfy，结果写日志。
        // 用来验 mTLS / 手写 HTTP 这条路（配一个本地 http 服务就能全链路跑通）。
        if std::env::var("WALLCAL_NTFYTEST").is_ok() {
            let s = app.store.settings.clone();
            let r = crate::notify::ntfy(&s, "wallcal", "worker self test");
            win::log(&format!("ntfy 自测：{:?}", r));
        }
        app
    }

    /// 让注册表里的自启项跟设置保持一致
    fn apply_autostart(&mut self) {
        let want = self.store.settings.autostart;
        if autostart::enabled() != want {
            if let Err(e) = autostart::apply(want) {
                self.status = format!("自启设置失败：{}", e);
            }
        }
    }

    /// 对话框开着的时候要更勤快地重绘（光标闪烁、输入回显）。
    pub fn busy(&self) -> bool {
        self.day.is_some() || self.new_cal.is_some() || self.settings_draft.is_some()
    }

    pub fn shutdown(&mut self) {
        self.store.save_if_dirty();
    }

    /// 壁纸层模式下的背景色（上、下两个色，画一点点渐变）。
    /// 子窗口做不了逐像素透明，与其去截一块屏幕冒充透明，不如自己给一块干净的底：
    /// 既不会把别人的窗口烤进日历里，也省掉一整块整窗位图。
    pub fn backdrop(&self) -> [[u8; 3]; 2] {
        if self.dark {
            [[36, 38, 44], [15, 16, 19]]
        } else {
            [[253, 253, 254], [234, 237, 242]]
        }
    }

    fn palette(&self) -> Palette {
        if self.dark {
            Palette {
                fg: Color32::from_rgb(232, 234, 237),
                sub: Color32::from_rgb(150, 156, 163),
                line: Color32::from_rgba_unmultiplied(255, 255, 255, 26),
                accent: Color32::from_rgb(96, 165, 250),
                term: Color32::from_rgb(255, 184, 77),
                holiday: Color32::from_rgb(255, 120, 120),
                shadow: Color32::from_rgba_unmultiplied(0, 0, 0, 120),
                panel: Color32::from_rgb(34, 36, 41),
                border: Color32::from_rgba_unmultiplied(255, 255, 255, 46),
            }
        } else {
            Palette {
                fg: Color32::from_rgb(30, 31, 34),
                sub: Color32::from_rgb(96, 100, 106),
                line: Color32::from_rgba_unmultiplied(0, 0, 0, 32),
                accent: Color32::from_rgb(26, 115, 232),
                term: Color32::from_rgb(178, 106, 0),
                holiday: Color32::from_rgb(200, 40, 40),
                shadow: Color32::from_rgba_unmultiplied(255, 255, 255, 160),
                panel: Color32::from_rgb(252, 252, 253),
                border: Color32::from_rgba_unmultiplied(0, 0, 0, 40),
            }
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let mut visuals = if self.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = Color32::TRANSPARENT;
        visuals.window_fill = if self.dark {
            Color32::from_rgb(32, 34, 38)
        } else {
            Color32::from_rgb(250, 250, 252)
        };
        // 鼠标移上去不要有高亮 —— 壁纸上的日历不该像按钮
        visuals.widgets.hovered = visuals.widgets.inactive;
        visuals.widgets.active = visuals.widgets.inactive;
        ctx.set_visuals(visuals);
        // 系统标题栏不归 egui 管，得单独告诉 DWM
        win::sync_popup_theme(self.dark);
    }

    fn shift_month(&mut self, delta: i32) {
        let t = input::last_press_ms();
        if t != 0 {
            win::log(&format!("shift_month: 点击后 {}ms 生效", input::now_ms().saturating_sub(t)));
        }
        let mut y = self.view_year;
        let mut m = self.view_month as i32 + delta;
        while m < 1 {
            m += 12;
            y -= 1;
        }
        while m > 12 {
            m -= 12;
            y += 1;
        }
        self.view_year = y;
        self.view_month = m as u32;
        // 换月是整屏内容都变，立刻要一帧，别等下一个定时器
        input::request();
    }

    /// 进入编辑：切到能拿键盘焦点的顶层窗口（壁纸层子窗口拿不到焦点）
    fn enter_edit(&mut self) {
        if !self.editing {
            win::begin_edit();
            self.editing = true;
        }
        input::want_move_frames(true);
        input::request();
    }

    fn leave_edit(&mut self) {
        if self.editing {
            win::end_edit();
            self.editing = false;
        }
        input::want_move_frames(false);
        input::request();
    }

    /// 对话框的位置：屏幕正中
    fn dialog_rect(&self, ctx: &egui::Context, size: Vec2) -> Rect {
        Rect::from_center_size(ctx.screen_rect().center(), size)
    }

    fn dialog_bg(&self, ui: &egui::Ui, rect: Rect) {
        let pal = self.palette();
        ui.painter()
            .rect_filled(rect, Rounding::same(10.0), pal.panel);
        ui.painter().rect_stroke(
            rect,
            Rounding::same(10.0),
            Stroke::new(1.0_f32, pal.border),
        );
    }

    /// 有对话框开着的时候，壁纸层不响应点击
    fn modal(&self) -> bool {
        self.day.is_some() || self.new_cal.is_some() || self.settings_draft.is_some()
    }

    fn open_day(&mut self, date: NaiveDate) {
        win::log(&format!("open_day: {}", date));
        self.day_ticks = 0;
        let mut rows: Vec<Row> = self
            .store
            .on_raw(date)
            .into_iter()
            .map(|e| Row {
                id: Some(e.id),
                time: time_digits(&e.time.clone().unwrap_or_default()),
                title: e.title.clone(),
                todo: e.todo,
                cal_id: e.cal_id,
                readonly: e.readonly,
                rrule: e.rrule.clone(),
                series_start: e.series_start.clone(),
            })
            .collect();
        let cal = self.store.calendars.first().map(|c| c.id).unwrap_or(1);
        // 双击打开就是当天第一个事件；一条都没有就留一行空的直接填
        if rows.is_empty() {
            rows.push(empty_row(cal));
        }
        self.day = Some(DayView { date, rows, ask: None });
        self.time_focus = None;
        self.enter_edit();
    }

    fn close_day(&mut self) {
        self.day = None;
        self.time_focus = None;
        self.leave_edit();
    }

    fn start_sync(&mut self) {
        if self.sync_rx.is_some() {
            return;
        }
        self.last_sync_try = Some(Instant::now());
        self.status = "正在同步节假日…".to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.sync_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(fetch_holidays());
        });
    }

    fn poll_sync(&mut self) {
        let rx = match self.sync_rx.take() {
            Some(v) => v,
            None => return,
        };
        match rx.try_recv() {
            Ok(Ok(days)) => {
                let n = days.len();
                self.store
                    .set_holidays(days, Local::now().format("%Y-%m-%d %H:%M").to_string());
                self.store.save_if_dirty();
                self.status = format!("节假日已同步 {} 天", n);
            }
            Ok(Err(e)) => {
                self.status = format!("节假日同步失败：{}", shorten(&e));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.sync_rx = Some(rx);
            }
            Err(_) => {}
        }
    }

    /// 每年 12 月 1 日起同步一次当年数据；从没同步过也会补一次。
    fn auto_sync_due(&self) -> bool {
        if !self.store.auto_holiday_sync {
            return false;
        }
        let today = Local::now().date_naive();
        if self.store.holidays.is_empty() {
            return true;
        }
        today.month() == 12 && self.store.holiday_synced_year() < today.year()
    }

    // ------------------------------------------------------------ 远端同步

    fn start_remote_sync(&mut self, manual: bool, only: Option<&str>) {
        if self.remote_rx.is_some() {
            return;
        }
        let today = Local::now().date_naive();
        let from = today - chrono::Duration::days(120);
        let to = today + chrono::Duration::days(400);

        let mut jobs: Vec<sync::Job> = Vec::new();
        for cal in self
            .store
            .calendars
            .iter()
            .filter(|c| c.is_remote() && only.is_none_or(|k| c.kind == k))
        {
            jobs.push(sync::Job {
                cal: cal.clone(),
                uploads: self.store.pending_upload(cal.id),
                deletes: self.store.pending_delete(cal.id),
                cert: self.store.settings.caldav_cert.clone(),
            });
        }
        if jobs.is_empty() {
            if manual {
                self.status = "还没有添加 CalDAV 或 ICS 日历".to_string();
            }
            return;
        }

        self.last_remote = Some(Instant::now());
        self.status = "正在同步…".to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.remote_rx = Some(rx);
        std::thread::spawn(move || {
            let mut out = Vec::new();
            for j in jobs {
                out.push(sync::run(j, from, to));
            }
            let _ = tx.send(out);
        });
    }

    fn poll_remote_sync(&mut self) {
        let rx = match self.remote_rx.take() {
            Some(v) => v,
            None => return,
        };
        match rx.try_recv() {
            Ok(list) => {
                let mut ok = 0usize;
                let mut total = 0usize;
                let mut errs: Vec<String> = Vec::new();
                for o in list {
                    for (id, uid, etag) in &o.uploaded {
                        self.store.mark_synced(*id, uid.clone(), etag.clone());
                    }
                    if !o.deleted.is_empty() {
                        self.store.purge_deleted(o.cal_id, &o.deleted);
                    }
                    if !o.incoming.is_empty() {
                        total += o.incoming.len();
                        self.store.apply_remote(o.cal_id, o.incoming);
                    }
                    match o.error {
                        Some(e) => errs.push(format!("{}：{}", o.name, shorten(&e))),
                        None => ok += 1,
                    }
                }
                self.store.save_if_dirty();
                // 出错原因也写进日志：状态栏只能显示一小段，排查 CalDAV 时全靠这个
                for e in &errs {
                    win::log(&format!("远端同步失败：{}", e));
                }
                win::log(&format!(
                    "远端同步：成功 {} 个 · 拉回 {} 条 · 失败 {} 个",
                    ok,
                    total,
                    errs.len()
                ));
                self.status = if errs.is_empty() {
                    format!("已同步 {} 个日历 · {} 条", ok, total)
                } else {
                    format!("同步出错 · {}", errs.join("；"))
                };
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.remote_rx = Some(rx);
            }
            Err(_) => {}
        }
    }

    /// 有远端日历时按设置的间隔自动同步
    fn remote_sync_due(&self) -> bool {
        let s = &self.store.settings;
        let mut interval = 0u32;
        for c in &self.store.calendars {
            let want = if c.is_caldav() {
                s.caldav_interval
            } else if c.is_ics() {
                s.ics_interval
            } else {
                0
            };
            if want > 0 {
                interval = if interval == 0 {
                    want
                } else {
                    interval.min(want)
                };
            }
        }
        if interval == 0 {
            return false;
        }
        match self.last_remote {
            Some(t) => t.elapsed() > Duration::from_secs(interval as u64 * 60),
            None => true,
        }
    }

    // ------------------------------------------------------------ 提醒

    fn check_reminders(&mut self) {
        if self.last_remind.elapsed() < Duration::from_secs(25) {
            return;
        }
        self.last_remind = Instant::now();

        let settings = self.store.settings.clone();
        // 注意：remind_min = 0 是「到点提醒」（提前量 0），不是「不提醒」。
        // 以前这里把 0 当成关掉，结果默认设置下一条提醒都发不出去。
        if !settings.system_notify && !settings.ntfy_enabled {
            return;
        }
        let now = Local::now();
        let today = now.date_naive();
        // 跨天了：昨天的「已提醒」记录全部作废，清掉防重复集合。
        // 事件 id 是单调递增的，不会跨天复用，留着只是白占内存；
        // 以前用「条数 > 2000 就整清」会把当天还在提醒窗口里的也一并清掉，
        // 下一轮又重复提醒一遍。
        if self.remind_day != today {
            self.remind_day = today;
            self.reminded.clear();
        }
        let now_min = (now.hour() * 60 + now.minute()) as i32;
        let lead = settings.remind_min as i32;
        // 休眠/关机错过的：只补最近 5 分钟，再久就没意义了，也会变成刷屏
        let catch_up = 5;

        let mut hits: Vec<(u64, String, String)> = Vec::new();
        for e in self.store.on(today) {
            if e.done || e.time.is_none() || self.reminded.contains(&e.id) {
                continue;
            }
            let m = e.minutes();
            let due = (m >= now_min && m <= now_min + lead) // 正常提前提醒
                || (m < now_min && m >= now_min - catch_up); // 错过补发
            if !due {
                continue;
            }
            let body = format!("{} {}", e.time.clone().unwrap_or_default(), e.title);
            hits.push((e.id, e.title.clone(), body));
        }

        let n = hits.len();
        for (id, title, body) in hits {
            self.reminded.insert(id);
            let msg = notify::fire(&settings, &title, &body);
            self.status = msg;
        }
        if n > 1 {
            self.status = format!("已提醒 {} 条日程", n);
        }
    }

    // ------------------------------------------------------------ 每帧

    pub fn update(&mut self, ctx: &egui::Context) {
        // 托盘建不出来（explorer 还没起、被别的程序占了）时不要每帧都试，
        // 每帧重建一遍菜单和图标很吃 CPU，隔 30 秒再试就行。
        if self.tray.is_none()
            && self
                .tray_try
                .map(|t| t.elapsed() > Duration::from_secs(30))
                .unwrap_or(true)
        {
            self.tray_try = Some(Instant::now());
            self.tray = Tray::create();
        }
        if let Some(t) = &self.tray {
            match t.poll() {
                Some(Action::Quit) => {
                    self.store.save_if_dirty();
                    std::process::exit(0);
                }
                Some(Action::Toggle) => {
                    if self.hidden {
                        win::show();
                        self.hidden = false;
                    } else {
                        win::hide();
                        self.hidden = true;
                    }
                }
                Some(Action::Settings) => {
                    self.open_settings();
                }
                None => {}
            }
        }

        if self.settings_window && win::take_popup_closed() {
            win::log("settings: 收到「用户关窗」标记");
            // 用户点了标题栏的 ×
            self.settings_draft = None;
            self.settings_window = false;
            input::request();
            if self.settings_inline {
                // 退化成画在日历里的那种，要收回编辑态
                self.settings_inline = false;
                self.leave_edit();
            }
        }

        self.poll_sync();
        self.poll_remote_sync();

        if let Some(what) = self.debug_open.take() {
            match what.as_str() {
                "settings" => self.open_settings(),
                "day" => self.open_day(self.today),
                "newcal" => {
                    self.open_settings();
                    self.new_cal = Some(NewCal::default());
                }
                _ => {}
            }
        }
        let cooled = match self.last_sync_try {
            Some(t) => t.elapsed() > Duration::from_secs(1800),
            None => true,
        };
        if self.sync_rx.is_none() && cooled && self.auto_sync_due() {
            self.start_sync();
        }
        if self.remote_rx.is_none() && self.remote_sync_due() {
            self.start_remote_sync(false, None);
        }
        self.check_reminders();

        if self.last_theme.elapsed() > Duration::from_secs(3) {
            self.last_theme = Instant::now();
            let d = read_theme_dark();
            if d != self.dark {
                self.dark = d;
                self.apply_theme(ctx);
            }
        }

        // 万一被显示桌面之类藏起来了，拉回来
        if self.last_guard.elapsed() > Duration::from_millis(900) {
            self.last_guard = Instant::now();
            if !self.hidden && !self.editing && !win::is_visible() {
                win::show();
            }
            // 编辑窗口被 Win+D / 别的程序藏起来时：day 还在 → 双击全被当成
            // 「有对话框开着」丢掉，而面板又看不见 —— 用户看到的就是「卡住」。
            if self.editing && !win::editor_visible() {
                win::log("编辑窗口丢了（被藏起来），重新显示");
                win::begin_edit();
                input::request();
            }
        }

        if self.last_tick.elapsed() > Duration::from_secs(20) {
            self.last_tick = Instant::now();
            let now = Local::now().date_naive();
            if now != self.today {
                self.today = now;
                self.view_year = now.year();
                self.view_month = now.month();
            }
            self.store.save_if_dirty();
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                // 以「设置窗口是否真的存在」为准，别只看 settings_window 这个标志：
                // 两者不一致时，画出来的内容和接收输入的窗口就对不上
                // （曾经表现为「设置窗口里显示的是日历」）。
                if win::popup_open() {
                    self.settings_window = true;
                    self.settings_inline = false;
                    if self.settings_draft.is_none() {
                        self.settings_draft = Some(self.store.settings.clone());
                        self.reset_cal_vis();
                    }
                }
                if self.settings_window {
                    // 设置窗口是一块独立的画布，只画设置；添加日历也画在这里
                    self.paint_settings(ctx, ui);
                    if self.new_cal.is_some() {
                        self.paint_new_cal(ctx, ui);
                    }
                    return;
                }
                self.paint_calendar(ctx, ui);
                // 对话框画在同一个图层里：egui 的 Window 在本项目的渲染管线里
                // 生成不出三角形，自己排反而更可控。
                self.paint_day_view(ctx, ui);
                self.paint_new_cal(ctx, ui);
                self.paint_settings(ctx, ui);
            });
    }

    fn paint_calendar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let pal = self.palette();
        let painter = ui.painter().clone();
        let full = egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen);
        // 每帧只算一次：可见日历 id 和日历颜色。
        // 42 个格子挨个去 store 里线性找日历，等于 42 次重复扫描。
        let visible = self.store.visible_ids();
        // 每帧只算一次：事件点要按所属日历上色
        let cal_colors: Vec<(u64, Color32)> = self
            .store
            .calendars
            .iter()
            .map(|c| (c.id, Color32::from_rgb(c.color[0], c.color[1], c.color[2])))
            .collect();

        let first = NaiveDate::from_ymd_opt(self.view_year, self.view_month, 1)
            .unwrap_or_else(|| Local::now().date_naive());
        let offset = first.weekday().num_days_from_monday() as i64;
        let dim = days_in_month(self.view_year, self.view_month) as i64;
        let rows = (((offset + dim + 6) / 7) as usize).clamp(4, 6);
        let start = first
            .checked_sub_days(Days::new(offset as u64))
            .unwrap_or(first);

        // ---- 顶栏
        let title = format!("{} 年 {} 月", self.view_year, self.view_month);
        draw_text(
            &painter,
            pos2(full.left() + PAD, full.top() + PAD - 2.0),
            Align2::LEFT_TOP,
            &title,
            17.0,
            pal.fg,
            pal.shadow,
        );
        let tw = measure(&painter, &title, 17.0);
        // 点月份标题回到今天
        let title_rect = Rect::from_min_size(
            pos2(full.left() + PAD - 4.0, full.top() + PAD - 4.0),
            Vec2::new(tw + 8.0, 24.0),
        );
        if ui
            .interact(title_rect, ui.id().with("title"), Sense::click())
            .clicked()
        {
            let today = Local::now().date_naive();
            self.today = today;
            self.view_year = today.year();
            self.view_month = today.month();
        }
        let cy = full.top() + PAD + 9.0;
        let gear_rect =
            Rect::from_center_size(pos2(full.right() - PAD - 10.0, cy), Vec2::splat(26.0));
        // 命中区比图标本身大一圈：22 点见方的箭头很容易点偏，
        // 点偏了程序什么都不做，看起来就是「切换月反应慢」
        let next_rect = Rect::from_center_size(pos2(full.right() - PAD - 42.0, cy), Vec2::splat(30.0));
        let prev_rect = Rect::from_center_size(pos2(full.right() - PAD - 68.0, cy), Vec2::splat(30.0));
        draw_text(
            &painter,
            next_rect.center(),
            Align2::CENTER_CENTER,
            "›",
            15.0,
            pal.sub,
            pal.shadow,
        );
        draw_text(
            &painter,
            prev_rect.center(),
            Align2::CENTER_CENTER,
            "‹",
            15.0,
            pal.sub,
            pal.shadow,
        );

        // 设置按钮：齿轮自己画（字体里不一定有 ⚙）
        draw_gear(&painter, gear_rect.center(), 7.0, pal.sub, pal.shadow);
        if ui
            .interact(gear_rect, ui.id().with("gear"), Sense::click())
            .clicked()
        {
            self.open_settings();
        }

        if ui
            .interact(next_rect, ui.id().with("next"), Sense::click())
            .clicked()
        {
            self.shift_month(1);
        }
        if ui
            .interact(prev_rect, ui.id().with("prev"), Sense::click())
            .clicked()
        {
            self.shift_month(-1);
        }

        // ---- 网格
        let grid_top = full.top() + PAD + TOP_H + WEEK_H;
        let grid = Rect::from_min_max(
            pos2(full.left() + PAD, grid_top),
            pos2(full.right() - PAD, full.bottom() - PAD),
        );
        let cw = grid.width() / 7.0;
        let ch = grid.height() / rows as f32;

        if !self.logged_layout {
            self.logged_layout = true;
            win::log(&format!(
                "layout: full={:?} grid={:?} rows={} cw={:.1} ch={:.1} ppp={:.2}",
                full,
                grid,
                rows,
                cw,
                ch,
                ctx.pixels_per_point()
            ));
        }

        let names = ["一", "二", "三", "四", "五", "六", "日"];
        for (c, name) in names.iter().enumerate() {
            draw_text(
                &painter,
                pos2(grid.left() + cw * (c as f32 + 0.5), grid_top - WEEK_H + 2.0),
                Align2::CENTER_TOP,
                name,
                10.5,
                if c >= 5 { pal.holiday } else { pal.sub },
                pal.shadow,
            );
        }

        for i in 0..=7 {
            let x = grid.left() + cw * i as f32;
            painter.line_segment(
                [pos2(x, grid.top()), pos2(x, grid.bottom())],
                Stroke::new(0.7_f32, pal.line),
            );
        }
        for j in 0..=rows {
            let y = grid.top() + ch * j as f32;
            painter.line_segment(
                [pos2(grid.left(), y), pos2(grid.right(), y)],
                Stroke::new(0.7_f32, pal.line),
            );
        }

        // ---- 双击命中：自己算，不依赖 egui 的 300ms 判定
        let mut open: Option<NaiveDate> = None;
        if let Some((px, py)) = input::take_double_click() {
            let ppp = ctx.pixels_per_point();
            let p = pos2(px / ppp, py / ppp);
            win::log(&format!(
                "dblclick: px=({},{}) ppp={} pt=({:.1},{:.1}) grid={:?} in={} modal={}",
                px,
                py,
                ppp,
                p.x,
                p.y,
                grid,
                grid.contains(p),
                self.modal()
            ));
            if !self.modal() && grid.contains(p) {
                let c = ((p.x - grid.left()) / cw).floor() as i64;
                let r = ((p.y - grid.top()) / ch).floor() as i64;
                if (0..7).contains(&c) && (0..rows as i64).contains(&r) {
                    open = Some(start + chrono::Duration::days(r * 7 + c));
                }
            }
        }

        for r in 0..rows {
            for c in 0..7 {
                let date = start + chrono::Duration::days((r * 7 + c) as i64);
                let rect = Rect::from_min_size(
                    pos2(grid.left() + cw * c as f32, grid.top() + ch * r as f32),
                    Vec2::new(cw, ch),
                );

                let other = date.month() != self.view_month;
                let a = if other { 0.42 } else { 1.0 };

                let hol = self.store.holiday(date);
                let weekend = matches!(
                    date.weekday(),
                    chrono::Weekday::Sat | chrono::Weekday::Sun
                );
                // 只有「休息日」标红：法定休假，或者没有调休记录的普通周末。
                // 调休上班的周六周日跟工作日一个颜色。
                let rest = match hol {
                    Some(h) => h.is_off_day,
                    None => weekend,
                };

                // 第一行：日号。本月的日期用浅色（亮）显示，上下月补位的灰掉 ——
                // 一眼就能看出哪几天属于当前这一屏的月份。
                // 休息日一律标红（含跨月补位的那几天，只是压暗一档），
                // 否则「元旦 1/2/3」这种跨月的法定假期在月末那行看不出来。
                let dnum_color = if rest {
                    fade(pal.holiday, if other { 0.72 } else { 1.0 })
                } else if other {
                    fade(pal.fg, 0.32)
                } else {
                    pal.fg
                };
                let dnum = format!("{}", date.day());
                draw_text(
                    &painter,
                    rect.min + Vec2::new(8.0, LINE_DAY),
                    Align2::LEFT_TOP,
                    &dnum,
                    if other { 12.5 } else { 14.0 },
                    dnum_color,
                    pal.shadow,
                );

                // 第二行：农历，始终显示（冬月 / 腊月）
                let lunar_text = fit_text(&painter, &lunar::lunar_md(date), 10.0, cw - 14.0);
                if !lunar_text.is_empty() {
                    draw_text(
                        &painter,
                        rect.min + Vec2::new(8.0, LINE_SUB),
                        Align2::LEFT_TOP,
                        &lunar_text,
                        10.0,
                        fade(pal.sub, a),
                        pal.shadow,
                    );
                }

                // 第三行：法定节假日 / 节日 / 节气占一行，不再挤掉农历
                let fest = match hol {
                    Some(h) => Some((
                        format!("{}{}", h.name, if h.is_off_day { " 休" } else { " 班" }),
                        if h.is_off_day { pal.holiday } else { pal.term },
                    )),
                    None => {
                        let (t, kind) = lunar::label(date);
                        // 农历上面那行已经显示了，这行只放节日/节气，别再重复一遍
                        if t.is_empty() || kind == lunar::KIND_LUNAR {
                            None
                        } else if kind == lunar::KIND_TERM {
                            Some((t, pal.term))
                        } else {
                            Some((t, pal.accent))
                        }
                    }
                };
                if date == self.today {
                    painter.rect_stroke(
                        rect.shrink(3.0),
                        Rounding::same(4.0),
                        Stroke::new(1.2_f32, pal.accent),
                    );
                }

                if let Some((text, color)) = fest {
                    let text = fit_text(&painter, &text, 9.5, cw - 14.0);
                    draw_text(
                        &painter,
                        rect.min + Vec2::new(8.0, LINE_FEST),
                        Align2::LEFT_TOP,
                        &text,
                        9.5,
                        fade(color, a),
                        pal.shadow,
                    );
                }

                // 事件 / 待办：排在农历、节日下面，一条一行，超出用 +n。
                // （放回下面是因为挤在日号右边会把标题截得没法看。）
                let events = self.store.on_visible(date, &visible);
                let ev_top = rect.top() + LINE_EVENTS;
                let room = (rect.bottom() - 6.0 - ev_top).max(0.0);
                let max_lines = (room / EVENT_STEP).floor() as usize;
                let shown = events.len().min(max_lines);

                for (i, e) in events.iter().enumerate().take(shown) {
                    let y = ev_top + i as f32 * EVENT_STEP;
                    let dot = if e.todo {
                        pal.term
                    } else {
                        cal_colors
                            .iter()
                            .find(|(id, _)| *id == e.cal_id)
                            .map(|(_, c)| *c)
                            .unwrap_or(Color32::from_rgb(76, 141, 255))
                    };
                    painter.circle_filled(pos2(rect.left() + 10.0, y + 5.0), 2.2, fade(dot, a));
                    let text = fit_text(&painter, &e.label(), 10.5, cw - 26.0);
                    // 事件文字也按所属日历上色，不同日历一眼能分开
                    let tc = if e.done {
                        fade(pal.sub, a * 0.7)
                    } else {
                        fade(dot, a)
                    };
                    draw_text(
                        &painter,
                        pos2(rect.left() + 16.0, y),
                        Align2::LEFT_TOP,
                        &text,
                        10.5,
                        tc,
                        pal.shadow,
                    );
                }

                if events.len() > shown && max_lines > 0 {
                    let y = ev_top + shown as f32 * EVENT_STEP;
                    draw_text(
                        &painter,
                        pos2(rect.left() + 16.0, y),
                        Align2::LEFT_TOP,
                        &format!("+{}", events.len() - shown),
                        10.0,
                        fade(pal.sub, a),
                        pal.shadow,
                    );
                }
            }
        }

        if let Some(d) = open {
            if !self.modal() {
                self.open_day(d);
            }
        }
    }

    fn paint_day_view(&mut self, ctx: &egui::Context, root: &mut egui::Ui) {
        if self.day.is_none() {
            return;
        }
        let mut dv = match self.day.take() {
            Some(v) => v,
            None => return,
        };

        let cals: Vec<(u64, String, String)> = self
            .store
            .calendars
            .iter()
            .map(|c| (c.id, c.name.clone(), c.kind_label().to_string()))
            .collect();

        let mut do_save = false;
        let mut do_cancel = false;
        let mut remove: Vec<usize> = Vec::new();
        let mut time_focus = self.time_focus;
        let mut clicked_time = false;
        let mut ask = dv.ask;
        // (行号, 0=只删本次 1=删未来所有)
        let mut del_kind: Option<(usize, u8)> = None;

        let title = format!(
            "编辑 · {} {}",
            dv.date.format("%m 月 %d 日"),
            lunar::weekday_cn(dv.date)
        );

        // 面板拉宽到 980：时间/标题/待办/日历/循环/结束 全在一行里
        let list_max = if ask.is_some() { 190.0 } else { 224.0 };
        let list_h = (dv.rows.len() as f32 * 30.0).min(list_max);
        let rect = self.dialog_rect(ctx, Vec2::new(980.0, 340.0));
        self.dialog_bg(root, rect);
        root.allocate_ui_at_rect(rect.shrink(18.0), |ui| {
            ui.set_width(rect.width() - 36.0);
            ui.label(egui::RichText::new(title).size(15.0).strong());
            ui.add_space(6.0);

            // 标签行：和下面每一行的列对齐
            ui.horizontal(|ui| {
                field_label(ui, 58.0, "时间");
                field_label(ui, 288.0, "事件标题");
            });
            ui.add_space(2.0);

            ui.add_space(2.0);

            // ---- 一行一个事件。打开面板时第一行就是当天第一个事件。
            egui::ScrollArea::vertical()
                .max_height(list_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for i in 0..dv.rows.len() {
                        let rid = dv.rows[i].id;
                        let rd = rep_data(&dv.rows[i].rrule);
                        let mut freq = rd.0;
                        let mut end = rd.1;
                        let mut count = rd.2;
                        let mut until = rd.3.clone();
                        let mut row_del = false;
                        {
                            let row = &mut dv.rows[i];
                            ui.horizontal(|ui| {
                                if row.readonly {
                                    // ICS 订阅来的：只读，不给改也不给删
                                    let t = digits_to_time(&row.time)
                                        .unwrap_or_else(|| "全天".to_string());
                                    ui.add_sized(
                                        [56.0, 18.0],
                                        egui::Label::new(egui::RichText::new(t).weak()),
                                    );
                                    ui.add_sized(
                                        [288.0, 18.0],
                                        egui::Label::new(
                                            egui::RichText::new(row.title.clone()).weak(),
                                        ),
                                    );
                                    ui.label(
                                        egui::RichText::new("只读（ICS 订阅）")
                                            .size(10.0)
                                            .weak(),
                                    );
                                    return;
                                }
                                if time_field(
                                    ui,
                                    &mut row.time,
                                    true,
                                    time_focus == Some(Focus::Row(i)),
                                ) {
                                    time_focus = Some(Focus::Row(i));
                                    clicked_time = true;
                                }
                                let r = ui.add_sized(
                                    [288.0, 20.0],
                                    egui::TextEdit::singleline(&mut row.title)
                                        .hint_text("事件标题"),
                                );
                                if r.gained_focus() {
                                    time_focus = None;
                                }
                                ui.checkbox(&mut row.todo, "待办");
                                let cur = cals
                                    .iter()
                                    .find(|(id, _, _)| *id == row.cal_id)
                                    .map(|(_, n, _)| n.clone())
                                    .unwrap_or_default();
                                egui::ComboBox::from_id_source(("day_cal", i))
                                    .selected_text(cur)
                                    .width(80.0)
                                    .show_ui(ui, |ui| {
                                        for (id, name, kind) in &cals {
                                            ui.selectable_value(
                                                &mut row.cal_id,
                                                *id,
                                                format!("{} · {}", name, kind),
                                            );
                                        }
                                    });

                                // ---- 循环：一个下拉直接选「不循环/每天/…」，
                                // 选了重复的才在同一行接着显示结束方式，不再单独占一行。
                                egui::ComboBox::from_id_source(("day_freq", i))
                                    .selected_text(FREQ_NAMES[freq as usize])
                                    .width(62.0)
                                    .show_ui(ui, |ui| {
                                        for (n, name) in FREQ_NAMES.iter().enumerate() {
                                            ui.selectable_value(&mut freq, n as u8, *name);
                                        }
                                    });
                                if freq != 0 {
                                    field_label(ui, 26.0, "结束");
                                    egui::ComboBox::from_id_source(("day_end", i))
                                        .selected_text(END_NAMES[end as usize])
                                        .width(70.0)
                                        .show_ui(ui, |ui| {
                                            for (n, name) in END_NAMES.iter().enumerate() {
                                                ui.selectable_value(&mut end, n as u8, *name);
                                            }
                                        });
                                    match end {
                                        1 => {
                                            ui.add(
                                                egui::DragValue::new(&mut count)
                                                    .range(1..=999)
                                                    .speed(1.0)
                                                    .suffix(" 次"),
                                            );
                                        }
                                        2 => {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut until)
                                                    .hint_text("2026-12-31")
                                                    .desired_width(96.0),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                                if ui.button("×").clicked() {
                                    win::log(&format!(
                                        "day_view: 点 × 第 {} 行 id={:?} 标题={}",
                                        i, row.id, row.title
                                    ));
                                    row_del = true;
                                }
                            });
                        }
                        // 循环设置写回这一行
                        {
                            let row = &mut dv.rows[i];
                            let rr = build_rrule(freq, end, count, &until);
                            if row.rrule != rr {
                                row.rrule = rr;
                            }
                            if !row.rrule.is_empty() && row.series_start.is_empty() {
                                row.series_start = dv.date.format("%Y-%m-%d").to_string();
                            }
                        }
                        if row_del {
                            // 没保存的（新增的）循环事件直接删；已保存的循环事件才问一句
                            if rid.is_some() && !dv.rows[i].rrule.trim().is_empty() {
                                ask = Some(i);
                            } else {
                                remove.push(i);
                            }
                        }
                    }
                });

            // ---- 删已保存的循环事件前问一句
            if let Some(i) = ask {
                if i < dv.rows.len() {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("这是循环事件，删哪一段？")
                                .size(11.0)
                                .weak(),
                        );
                        if ui.button("只删本次").clicked() {
                            del_kind = Some((i, 0));
                            ask = None;
                        }
                        if ui.button("未来所有").clicked() {
                            del_kind = Some((i, 1));
                            ask = None;
                        }
                        if ui.button("不删了").clicked() {
                            ask = None;
                        }
                    });
                } else {
                    ask = None;
                }
            }

            ui.add_space(6.0);
            // ---- 添加 / 保存 / 取消：都在最下面
            ui.horizontal(|ui| {
                if ui.button("＋ 添加").clicked() {
                    let cal = cals.first().map(|c| c.0).unwrap_or(1);
                    dv.rows.push(empty_row(cal));
                }
                ui.add_space(8.0);
                if ui.button("保存").clicked() {
                    do_save = true;
                }
                if ui.button("取消").clicked() {
                    do_cancel = true;
                }
            });
        });

        // 删除询问的结果
        if let Some((i, kind)) = del_kind {
            if i < dv.rows.len() {
                let id = dv.rows[i].id;
                let date_s = dv.date.format("%Y-%m-%d").to_string();
                if let Some(id) = id {
                    if kind == 0 {
                        self.store.exclude_occurrence(id, &date_s);
                        win::log(&format!("day_view: 只删本次 id={} date={}", id, date_s));
                    } else {
                        self.store.truncate_series(id, &date_s);
                        win::log(&format!("day_view: 删未来所有 id={} date={}", id, date_s));
                    }
                    self.store.save_if_dirty();
                }
                dv.rows.remove(i);
            }
        }

        // 行被删掉后焦点可能越界
        if let Some(Focus::Row(k)) = time_focus {
            if k >= dv.rows.len() {
                time_focus = None;
            }
        }
        if !clicked_time && ctx.input(|i| i.pointer.any_pressed()) {
            time_focus = None;
        }
        self.time_focus = time_focus;

        for i in remove.into_iter().rev() {
            if i >= dv.rows.len() {
                continue;
            }
            let row = dv.rows.remove(i);
            if !row.readonly {
                if let Some(id) = row.id {
                    // 立刻落库：保存只遍历还在列表里的行，删掉的必须当场删
                    self.store.remove_or_tombstone(id);
                    self.store.save_if_dirty();
                    win::log(&format!("day_view: 已删除事件 id={}", id));
                }
            }
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            do_cancel = true;
        }

        // 点面板外面 = 保存并关闭。前几帧不吃：打开它的双击还在事件队列里。
        self.day_ticks = self.day_ticks.saturating_add(1);
        if !do_save && self.day_ticks > 2 && ctx.input(|i| i.pointer.any_pressed()) {
            if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                if !rect.contains(p) && ctx.screen_rect().contains(p) {
                    do_save = true;
                }
            }
        }

        dv.ask = ask;

        if do_save {
            let date_s = dv.date.format("%Y-%m-%d").to_string();
            for row in dv.rows.iter() {
                if row.readonly {
                    continue;
                }
                let title = row.title.trim().to_string();
                if title.is_empty() {
                    if let Some(id) = row.id {
                        self.store.remove_or_tombstone(id);
                    }
                    continue;
                }
                // 四位数字 → "HH:MM"；没填满或越界就当全天
                let time = digits_to_time(&row.time);
                match row.id {
                    Some(id) => {
                        let mut ev = self.store.get(id).cloned().unwrap_or_else(|| {
                            Event::new(row.cal_id, date_s.clone(), title.clone())
                        });
                        ev.cal_id = row.cal_id;
                        // 重复事件不能改 date：面板日期是展开到的那天，写回会挪走整串起点
                        if ev.rrule.trim().is_empty() {
                            ev.date = date_s.clone();
                        }
                        ev.time = time;
                        ev.title = title;
                        ev.todo = row.todo;
                        ev.deleted = false;
                        if !row.rrule.trim().is_empty() {
                            ev.rrule = row.rrule.clone();
                            if ev.series_start.trim().is_empty() {
                                ev.series_start = if row.series_start.trim().is_empty() {
                                    ev.date.clone()
                                } else {
                                    row.series_start.clone()
                                };
                            }
                        } else {
                            // 取消循环
                            ev.rrule.clear();
                        }
                        if self
                            .store
                            .calendar(ev.cal_id)
                            .map(|c| c.is_caldav())
                            .unwrap_or(false)
                        {
                            ev.dirty = true;
                        }
                        self.store.update(ev);
                    }
                    None => {
                        let mut ev = Event::new(row.cal_id, date_s.clone(), title);
                        ev.time = time;
                        ev.todo = row.todo;
                        ev.rrule = row.rrule.clone();
                        if !row.rrule.trim().is_empty() {
                            ev.series_start = date_s.clone();
                        }
                        if self
                            .store
                            .calendar(row.cal_id)
                            .map(|c| c.is_caldav())
                            .unwrap_or(false)
                        {
                            ev.dirty = true;
                        }
                        self.store.insert(ev);
                    }
                }
            }
            self.store.save_if_dirty();
            self.close_day();
        } else if do_cancel {
            self.close_day();
        } else {
            self.day = Some(dv);
        }
    }

    fn paint_new_cal(&mut self, ctx: &egui::Context, root: &mut egui::Ui) {
        if self.new_cal.is_none() {
            return;
        }
        let mut nc = match self.new_cal.take() {
            Some(v) => v,
            None => return,
        };

        let mut do_add = false;
        let mut do_close = false;

        // 在设置窗口里时，这个对话框要落在设置窗口内（也就是画布的左上角那块），
        // 不能按整块桌面居中 —— 否则一半跑到设置窗口外面去。
        let dh = match nc.kind.as_str() {
            "caldav" => 285.0,
            "ics" => 230.0,
            _ => 168.0,
        };
        let rect = if win::popup_open() {
            Rect::from_center_size(ctx.screen_rect().center(), Vec2::new(520.0, dh))
        } else {
            self.dialog_rect(ctx, Vec2::new(560.0, dh + 30.0))
        };
        self.dialog_bg(root, rect);
        root.allocate_ui_at_rect(rect.shrink(18.0), |ui| {
                ui.set_width(rect.width() - 36.0);
                ui.label(
                    egui::RichText::new(if nc.edit_id.is_some() {
                        "编辑日历"
                    } else {
                        "添加日历"
                    })
                    .size(15.0)
                    .strong(),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("名称");
                    ui.add(
                        egui::TextEdit::singleline(&mut nc.name)
                            .hint_text("工作 / 家庭 / 课程表")
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("颜色");
                    for c in CAL_PALETTE.iter() {
                        let col = Color32::from_rgb(c[0], c[1], c[2]);
                        let resp = ui.add(
                            egui::Button::new("")
                                .fill(col)
                                .min_size(Vec2::new(20.0, 20.0))
                                .rounding(4.0),
                        );
                        if resp.clicked() {
                            nc.color = *c;
                        }
                        if nc.color == *c {
                            ui.painter().rect_stroke(
                                resp.rect.expand(2.0_f32),
                                5.0,
                                Stroke::new(2.0_f32, Color32::WHITE),
                            );
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("类型");
                    ui.selectable_value(&mut nc.kind, "local".to_string(), "本地日历");
                    ui.selectable_value(&mut nc.kind, "caldav".to_string(), "CalDAV");
                    ui.selectable_value(&mut nc.kind, "ics".to_string(), "ICS 订阅");
                });

                if nc.kind != "local" {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("地址");
                        let hint = if nc.kind == "ics" {
                            "https://example.com/calendar.ics"
                        } else {
                            "https://dav.example.com/user/日历名/"
                        };
                        ui.add(
                            egui::TextEdit::singleline(&mut nc.url)
                                .hint_text(hint)
                                .desired_width(f32::INFINITY),
                        );
                    });
                }

                if nc.kind == "caldav" {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("用户");
                        ui.add(
                            egui::TextEdit::singleline(&mut nc.username)
                                .desired_width(f32::INFINITY),
                        );
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("密码");
                        ui.add(
                            egui::TextEdit::singleline(&mut nc.password)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                    });
                }

                if nc.kind == "ics" {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("订阅是只读的，事件会按重复规则展开到日历上。")
                            .size(11.0)
                            .weak(),
                    );
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("添加").clicked() {
                        do_add = true;
                    }
                    if ui.button("取消").clicked() {
                        do_close = true;
                    }
                });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            do_close = true;
        }

        if do_add {
            let name = if nc.name.trim().is_empty() {
                match nc.kind.as_str() {
                    "caldav" => "CalDAV 日历".to_string(),
                    "ics" => "ICS 订阅".to_string(),
                    _ => "本地日历".to_string(),
                }
            } else {
                nc.name.trim().to_string()
            };
            let remote = nc.kind != "local";
            match nc.edit_id {
                Some(id) => {
                    if let Some(c) = self.store.calendars.iter_mut().find(|c| c.id == id) {
                        c.name = name;
                        c.kind = nc.kind.clone();
                        c.url = nc.url.trim().to_string();
                        c.username = nc.username.clone();
                        c.password = nc.password.clone();
                        c.color = nc.color;
                    }
                    self.store.touch();
                    win::log(&format!("calendar: 已修改 id={}", id));
                }
                None => {
                    let new_id = self.store.add_calendar(
                        name,
                        nc.kind.clone(),
                        nc.url.trim().to_string(),
                        nc.username.clone(),
                        nc.password.clone(),
                    );
                    if let Some(c) = self.store.calendars.iter_mut().find(|c| c.id == new_id) {
                        c.color = nc.color;
                    }
                }
            }
            self.store.save_if_dirty();
            self.new_cal = None;
            self.back_to_settings();
            if remote {
                self.start_remote_sync(true, None);
            }
        } else if do_close {
            self.new_cal = None;
            self.back_to_settings();
        } else {
            self.new_cal = Some(nc);
        }
    }

    // ------------------------------------------------------------ 设置面板

    fn open_settings(&mut self) {
        self.settings_draft = Some(self.store.settings.clone());
        self.reset_cal_vis();
        // 设置是一个独立窗口，不再画在日历那张画布上。
        // 620×680 是面板本身，外圈留 24 让圆角和边缘不贴死。
        self.settings_window = true;
        self.settings_inline = false;
        win::sync_popup_theme(self.dark);
        if !win::open_popup(SETTINGS_W, SETTINGS_H) {
            // 窗口建不出来（极少见）就退回画在日历里，功能不能没有
            self.settings_window = false;
            self.settings_inline = true;
            self.enter_edit();
        }
        input::request();
        win::log("open_settings: 已打开设置");
    }

    /// 打开设置时把「显示」勾和日历顺序都拷一份当草稿
    fn reset_cal_vis(&mut self) {
        self.cal_vis = self
            .store
            .calendars
            .iter()
            .map(|c| (c.id, c.visible))
            .collect();
        self.cal_order = self.store.calendars.iter().map(|c| c.id).collect();
    }

    /// 从设置里点进来的对话框结束之后：回去接着显示设置
    fn back_to_settings(&mut self) {
        self.new_cal = None;
        if self.settings_draft.is_some() {
            if win::popup_open() {
                // 添加日历是画在设置窗口里的，弹窗一直开着 —— 不用重建
            } else {
                self.settings_window = true;
                self.settings_inline = false;
                win::sync_popup_theme(self.dark);
                if !win::open_popup(SETTINGS_W, SETTINGS_H) {
                    self.settings_window = false;
                    self.settings_inline = true;
                    self.enter_edit();
                }
            }
        } else if self.settings_inline {
            self.settings_inline = false;
            self.leave_edit();
        }
        input::request();
    }

    fn close_settings(&mut self) {
        self.settings_draft = None;
        if self.settings_window {
            self.settings_window = false;
            win::close_popup();
        }
        if self.settings_inline {
            self.settings_inline = false;
            self.leave_edit();
        }
        input::request();
    }

    fn paint_settings(&mut self, ctx: &egui::Context, root: &mut egui::Ui) {
        let mut draft = match self.settings_draft.take() {
            Some(v) => v,
            None => return,
        };
        // 按草稿顺序构造列表：点 ↑↓ 改的是 cal_order，下一帧从这里重建不丢。
        // （之前直接改临时 cals，下一帧就被 store 原顺序盖回去了 → 箭头看着没用。）
        let mut cals: Vec<(u64, String, String, bool, [u8; 3])> = self
            .cal_order
            .iter()
            .filter_map(|id| self.store.calendars.iter().find(|c| c.id == *id))
            .map(|c| {
                (
                    c.id,
                    c.name.clone(),
                    c.kind_label().to_string(),
                    *self.cal_vis.get(&c.id).unwrap_or(&c.visible),
                    c.color,
                )
            })
            .collect();
        // cal_order 里没有的（比如刚加的日历）补到末尾，别弄丢
        for c in self.store.calendars.iter() {
            if !cals.iter().any(|x| x.0 == c.id) {
                cals.push((
                    c.id,
                    c.name.clone(),
                    c.kind_label().to_string(),
                    *self.cal_vis.get(&c.id).unwrap_or(&c.visible),
                    c.color,
                ));
            }
        }

        let mut do_save = false;
        let mut do_cancel = false;
        let mut add_cal = false;
        let mut remove_cal: Option<u64> = None;
        let mut edit_cal: Option<u64> = None;
        let mut sync_caldav = false;
        let mut sync_ics = false;
        let mut sync_holiday = false;
        // auto_holiday_sync 存在 Store 上（不是 Settings），面板里先拿一份副本
        let mut auto_holiday = self.store.auto_holiday_sync;

        let windowed = self.settings_window;
        let rect = if windowed {
            ctx.screen_rect()
        } else {
            self.dialog_rect(ctx, Vec2::new(SETTINGS_W, SETTINGS_H))
        };
        if self.last_settings_rect != Some(rect) {
            self.last_settings_rect = Some(rect);
            win::log(&format!(
                "settings layout: screen={:?} rect={:?}",
                ctx.screen_rect(),
                rect
            ));
        }
        if windowed {
            // 独立窗口：整块铺满客户区，别留透明角
            root.painter()
                .rect_filled(rect, Rounding::ZERO, self.palette().panel);
        } else {
            self.dialog_bg(root, rect);
        }
        root.allocate_ui_at_rect(rect.shrink(18.0), |ui| {
                ui.set_width(rect.width() - 36.0);
                // 日历多、或开了 ntfy，内容会超过对话框高度。
                // 没有滚动区时「保存」会被裁在框外，根本点不到。
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                ui.label(egui::RichText::new("设置").size(15.0).strong());
                ui.add_space(6.0);

                ui.label(egui::RichText::new("日历").strong());
                ui.add_space(2.0);
                egui::Grid::new("settings_cals")
                    .num_columns(7)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        let n = cals.len();
                        for idx in 0..n {
                            let (id, name, kind, color) = {
                                let c = &cals[idx];
                                (c.0, c.1.clone(), c.2.clone(), c.4)
                            };
                            // 日历颜色小方块：设置里一眼看清每个日历是什么色
                            let (crect, _) = ui.allocate_exact_size(
                                Vec2::new(12.0, 12.0),
                                Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                crect,
                                3.0,
                                Color32::from_rgb(color[0], color[1], color[2]),
                            );
                            ui.label(name.as_str());
                            ui.label(egui::RichText::new(kind.as_str()).size(11.0).weak());
                            ui.checkbox(&mut cals[idx].3, "显示");
                            // 上移/下移：交换本地顺序，保存时写回 store.calendars
                            ui.horizontal(|ui| {
                                if ui.button("↑").clicked() && idx > 0 {
                                    cals.swap(idx, idx - 1);
                                }
                                if ui.button("↓").clicked() && idx + 1 < n {
                                    cals.swap(idx, idx + 1);
                                }
                            });
                            if ui.button("编辑").clicked() {
                                edit_cal = Some(id);
                            }
                            if ui.button("删除").clicked() {
                                remove_cal = Some(id);
                            }
                            ui.end_row();
                        }
                    });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("＋ 添加日历").clicked() {
                        add_cal = true;
                    }
                });
                // 勾和顺序都马上记到草稿：下一帧 cals 从草稿重建，
                // 否则勾会被盖回去、↑↓ 排好的顺序也会弹回原样
                self.cal_order = cals.iter().map(|c| c.0).collect();
                for (id, _, _, vis, _) in &cals {
                    self.cal_vis.insert(*id, *vis);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(egui::RichText::new("同步").strong());
                ui.add_space(2.0);
                egui::Grid::new("settings_sync")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("CalDAV 间隔");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.caldav_interval)
                                    .range(0..=1440)
                                    .speed(1.0),
                            );
                            ui.label(egui::RichText::new("分钟（0 = 不自动同步）").size(11.0).weak());
                            if ui.button("同步 CalDAV").clicked() {
                                sync_caldav = true;
                            }
                        });
                        ui.end_row();

                        ui.label("ICS 刷新间隔");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.ics_interval)
                                    .range(0..=1440)
                                    .speed(1.0),
                            );
                            ui.label(egui::RichText::new("分钟（0 = 不自动刷新）").size(11.0).weak());
                            if ui.button("同步 ICS").clicked() {
                                sync_ics = true;
                            }
                        });
                        ui.end_row();

                        ui.label("法定节假日");
                        ui.horizontal(|ui| {
                            if ui.button("手动同步").clicked() {
                                sync_holiday = true;
                            }
                            ui.checkbox(&mut auto_holiday, "每年 12 月自动同步");
                        });
                        ui.end_row();

                        // CalDAV / ICS 走 mTLS：证书在 Windows 证书库里，这里只填指纹
                        ui.label("客户端证书");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.caldav_cert)
                                    .hint_text("SHA-1 指纹，留空 = 不用 mTLS")
                                    .desired_width(240.0),
                            );
                            ui.label(
                                egui::RichText::new(crate::cert::status(&draft.caldav_cert))
                                    .size(11.0)
                                    .weak(),
                            );
                        });
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(egui::RichText::new("提醒").strong());
                ui.add_space(2.0);
                ui.checkbox(&mut draft.system_notify, "系统通知（时间到就提醒）");

                ui.add_space(4.0);
                ui.checkbox(&mut draft.ntfy_enabled, "ntfy 推送");
                if draft.ntfy_enabled {
                    ui.indent("ntfy_box", |ui| {
                        egui::Grid::new("settings_ntfy")
                            .num_columns(2)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("服务器");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ntfy_url)
                                        .hint_text("https://ntfy.sh")
                                        .desired_width(300.0),
                                );
                                ui.end_row();

                                ui.label("topic");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ntfy_topic)
                                        .desired_width(300.0),
                                );
                                ui.end_row();

                                ui.label("token");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.ntfy_token)
                                            .password(true)
                                            .hint_text("tk_…")
                                            .desired_width(300.0),
                                    );
                                    ui.label(
                                        egui::RichText::new("ntfy access token（可留空）")
                                            .size(11.0)
                                            .weak(),
                                    );
                                });
                                ui.end_row();

                                // mTLS：证书装在 Windows 证书库里，这里只填指纹。
                                // 私钥不出库，所以没有密码、没有 pfx 文件。
                                ui.label("客户端证书");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.ntfy_cert)
                                            .hint_text("SHA-1 指纹，留空 = 不用 mTLS")
                                            .desired_width(300.0),
                                    );
                                    ui.label(
                                        egui::RichText::new(crate::cert::status(&draft.ntfy_cert))
                                            .size(11.0)
                                            .weak(),
                                    );
                                });
                                ui.end_row();


                            });
                        ui.add_space(2.0);
                        if ui.button("发一条测试通知").clicked() {
                            match crate::notify::ntfy(&draft, "wallcal", "这是一条测试通知") {
                                Ok(_) => self.status = "测试通知已发送".to_string(),
                                Err(e) => self.status = format!("测试失败：{}", e),
                            }
                        }
                    });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(egui::RichText::new("启动").strong());
                ui.add_space(2.0);
                ui.checkbox(&mut draft.autostart, "开机自启");

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button("保存").clicked() {
                        do_save = true;
                    }
                    if ui.button("取消").clicked() {
                        do_cancel = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "v{} · 画布 {}×{} @{:.2}x · {} · 内存 {:.0}MB",
                            env!("CARGO_PKG_VERSION"),
                            (self.screen.x * ctx.pixels_per_point()).round() as i32,
                            (self.screen.y * ctx.pixels_per_point()).round() as i32,
                            ctx.pixels_per_point(),
                            if win::child_mode() {
                                "壁纸层·自绘底"
                            } else {
                                "顶层窗口·透明"
                            },
                            win::memory_mb()
                        ))
                        .size(10.0)
                        .weak(),
                    );
                });
                ui.add_space(2.0);
                    });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            do_cancel = true;
        }

        if do_save || do_cancel {
            win::log(&format!("settings: 收尾 do_save={} do_cancel={}", do_save, do_cancel));
        }

        if self.store.auto_holiday_sync != auto_holiday {
            self.store.auto_holiday_sync = auto_holiday;
            self.store.save_if_dirty();
        }

        if let Some(id) = remove_cal {
            self.store.remove_calendar(id);
            self.store.save_if_dirty();
        }

        if add_cal {
            self.settings_draft = Some(draft);
            self.new_cal = Some(NewCal::default());
            // 就在设置窗口里弹出「添加日历」，不再跳回日历画布
            input::request();
            return;
        }

        if sync_caldav {
            self.settings_draft = Some(draft);
            self.start_remote_sync(true, Some("caldav"));
            return;
        }

        if sync_ics {
            self.settings_draft = Some(draft);
            self.start_remote_sync(true, Some("ics"));
            return;
        }

        if let Some(id) = edit_cal {
            if let Some(c) = self.store.calendars.iter().find(|c| c.id == id) {
                self.new_cal = Some(NewCal {
                    edit_id: Some(id),
                    name: c.name.clone(),
                    kind: c.kind.clone(),
                    url: c.url.clone(),
                    username: c.username.clone(),
                    password: c.password.clone(),
                    color: c.color,
                });
            }
        }

        if sync_holiday {
            self.settings_draft = Some(draft);
            self.start_sync();
            return;
        }

        if do_save {
            // 不再做「提前 N 分钟」，到点提醒
            draft.remind_min = 0;
            let autostart_changed = self.store.settings.autostart != draft.autostart;
            self.store.settings = draft;
            // 按草稿顺序重排日历：Vec 的顺序就是显示顺序，
            // 也是「新增事件默认第一个日历」依据的顺序。
            self.store.calendars.sort_by_key(|c| {
                self.cal_order
                    .iter()
                    .position(|id| *id == c.id)
                    .unwrap_or(usize::MAX)
            });
            for (id, _, _, vis, _) in cals {
                if let Some(c) = self.store.calendars.iter_mut().find(|c| c.id == id) {
                    if c.visible != vis {
                        c.visible = vis;
                    }
                }
            }
            self.store.touch();
            self.store.save_if_dirty();
            if autostart_changed {
                self.apply_autostart();
            }
            self.status = "设置已保存".to_string();
            self.close_settings();
        } else if do_cancel {
            self.close_settings();
        } else {
            self.settings_draft = Some(draft);
        }
    }
}

const HOLIDAY_URL: &str = "https://yangh9.github.io/ChinaCalendar/cal_holiday.ics";

fn fetch_holidays() -> Result<Vec<HolidayDay>, String> {
    let resp = ureq::get(HOLIDAY_URL)
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| e.to_string())?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    let days = parse_holiday_ics(&text);
    if days.is_empty() {
        return Err("返回内容里没解析到节假日".to_string());
    }
    Ok(days)
}

/// 极简 iCalendar 解析，只取 DTSTART 和 SUMMARY。
fn parse_holiday_ics(text: &str) -> Vec<HolidayDay> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(raw.trim_start());
                continue;
            }
        }
        lines.push(raw.trim_end().to_string());
    }

    let mut out = Vec::new();
    let mut in_event = false;
    let mut dtstart = String::new();
    let mut summary = String::new();

    for line in lines {
        if line == "BEGIN:VEVENT" {
            in_event = true;
            dtstart.clear();
            summary.clear();
            continue;
        }
        if line == "END:VEVENT" {
            if in_event && !dtstart.is_empty() {
                if let Some(date) = ics_date(&dtstart) {
                    let (name, off) = ics_summary(&summary);
                    if !name.is_empty() {
                        out.push(HolidayDay {
                            name,
                            date,
                            is_off_day: off,
                        });
                    }
                }
            }
            in_event = false;
            continue;
        }
        if !in_event {
            continue;
        }
        if line.starts_with("DTSTART") {
            dtstart = line.split(':').nth(1).unwrap_or("").to_string();
        } else if let Some(v) = line.strip_prefix("SUMMARY:") {
            summary = v.to_string();
        }
    }
    out
}

fn ics_date(v: &str) -> Option<String> {
    // 用 get 而不是直接切片：万一来的是带时区名或非 ASCII 的值，
    // 按字节切片会直接 panic。
    Some(format!(
        "{}-{}-{}",
        v.get(0..4)?,
        v.get(4..6)?,
        v.get(6..8)?
    ))
}

/// 「国庆节 假期」 第1天/共7天 → ("国庆节", true)
fn ics_summary(s: &str) -> (String, bool) {
    let off = s.contains("假期");
    let inner = match s.find('「') {
        Some(a) => {
            let rest = &s[a + 3..]; // 「 是 3 字节
            match rest.find('」') {
                Some(b) => &rest[..b],
                None => rest,
            }
        }
        None => s,
    };
    let name = inner.split_whitespace().next().unwrap_or("").to_string();
    (name, off)
}

fn shorten(s: &str) -> String {
    let mut out: String = s.chars().take(40).collect();
    if s.chars().count() > 40 {
        out.push('…');
    }
    out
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

fn fade(c: Color32, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * a) as u8)
}

fn draw_text(
    p: &egui::Painter,
    pos: Pos2,
    align: Align2,
    text: &str,
    size: f32,
    color: Color32,
    shadow: Color32,
) {
    let f = FontId::new(size, FontFamily::Proportional);
    if shadow.a() > 0 {
        p.text(pos + Vec2::new(0.7, 0.7), align, text, f.clone(), shadow);
    }
    p.text(pos, align, text, f, color);
}

/// 画一个齿轮：一圈外环 + 八根短齿。自己画而不是用 ⚙，
/// 免得字体里没有这个字形变成一个方框。
fn draw_gear(p: &egui::Painter, c: Pos2, r: f32, color: Color32, shadow: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    if shadow.a() > 0 {
        let sc = c + Vec2::new(0.7, 0.7);
        p.circle_stroke(sc, r * 0.62, Stroke::new(1.3_f32, shadow));
        for i in 0..8 {
            let a = i as f32 * std::f32::consts::TAU / 8.0;
            let (sn, cs) = a.sin_cos();
            p.line_segment(
                [
                    pos2(sc.x + cs * r * 0.62, sc.y + sn * r * 0.62),
                    pos2(sc.x + cs * r, sc.y + sn * r),
                ],
                Stroke::new(1.3_f32, shadow),
            );
        }
    }
    p.circle_stroke(c, r * 0.62, stroke);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let (sn, cs) = a.sin_cos();
        p.line_segment(
            [
                pos2(c.x + cs * r * 0.62, c.y + sn * r * 0.62),
                pos2(c.x + cs * r, c.y + sn * r),
            ],
            stroke,
        );
    }
}

// ------------------------------------------------------------ 时间输入

/// "09:30" / "930" / "" → 四位数字串（最多四位）
fn time_digits(t: &str) -> String {
    t.chars().filter(|c| c.is_ascii_digit()).take(4).collect()
}

/// 四位数字串 → "HH:MM"；没填满或是非法时刻（25:70）返回 None
fn digits_to_time(d: &str) -> Option<String> {
    let b = d.as_bytes();
    if b.len() != 4 {
        return None;
    }
    let hh = (b[0] as char).to_digit(10)? * 10 + (b[1] as char).to_digit(10)?;
    let mm = (b[2] as char).to_digit(10)? * 10 + (b[3] as char).to_digit(10)?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(format!("{:02}:{:02}", hh, mm))
}

/// 时间输入：固定四位「时:分」，填一位光标就往右走一位。
///
/// 没用 TextEdit：这里要的是「定长 + 自动补冒号 + 只收数字 + 关掉时的灰态」，
/// 用 TextEdit 得反复改光标位置，反而不如自己画省事。
/// 返回 true 表示这一帧被点了（调用方据此切换焦点）。
/// 一个和下面控件同宽的左对齐小标签。
/// `ui.add_sized([w,h], Label)` 是居中排的，短文字会飘到中间，和输入框对不齐，
/// 所以这里自己占位、自己画。
///
/// 颜色跟标题那行一样（strong），别用 weak —— 压在深色面板上几乎看不见。
fn field_label(ui: &mut egui::Ui, w: f32, text: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 13.0), Sense::hover());
    ui.painter().text(
        rect.left_center(),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(10.5),
        ui.visuals().strong_text_color(),
    );
}

fn time_field(ui: &mut egui::Ui, digits: &mut String, enabled: bool, focused: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(58.0, 18.0), Sense::click());
    let clicked = enabled && resp.clicked();
    let focused = enabled && focused;

    if focused {
        // 只认数字键和退格，别的按键照常往下走
        let events = ui.input(|i| i.events.clone());
        for ev in events {
            match ev {
                egui::Event::Text(t) => {
                    for ch in t.chars() {
                        if ch.is_ascii_digit() && digits.chars().count() < 4 {
                            digits.push(ch);
                        }
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    ..
                } => match key {
                    egui::Key::Backspace => {
                        digits.pop();
                    }
                    egui::Key::Delete => digits.clear(),
                    _ => {}
                },
                _ => {}
            }
        }
    }

    let v = ui.visuals().clone();
    let bg = if enabled {
        v.extreme_bg_color
    } else {
        v.faint_bg_color
    };
    let stroke = if focused {
        Stroke::new(1.2_f32, v.selection.bg_fill)
    } else {
        Stroke::new(1.0_f32, v.widgets.noninteractive.bg_stroke.color)
    };
    let color = if enabled {
        v.text_color()
    } else {
        v.widgets.noninteractive.fg_stroke.color
    };
    let weak = v.widgets.noninteractive.bg_stroke.color;

    let p = ui.painter();
    p.rect(rect, Rounding::same(3.0), bg, stroke);

    // 四个数位 + 固定冒号：每格等宽，光标停在「下一个要填的位」上
    let font = FontId::proportional(12.5);
    let dw = p
        .layout_no_wrap("0".to_string(), font.clone(), color)
        .size()
        .x
        .max(5.0);
    let colon_w = p
        .layout_no_wrap(":".to_string(), font.clone(), color)
        .size()
        .x
        .max(2.0);
    let chars: Vec<char> = digits.chars().collect();
    let mut x = rect.left() + 5.0;
    let mut caret = x;
    for i in 0..4 {
        if i == 2 {
            p.text(
                pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                ":",
                font.clone(),
                color,
            );
            x += colon_w;
            if chars.len() == 2 {
                caret = x;
            }
        }
        match chars.get(i) {
            Some(c) => {
                p.text(
                    pos2(x + dw * 0.5, rect.center().y),
                    Align2::CENTER_CENTER,
                    c.to_string(),
                    font.clone(),
                    color,
                );
                if chars.len() == i + 1 {
                    caret = x + dw;
                }
            }
            None => {
                // 空位用一个浅点占着，位置固定 —— 光标跟着位数走才对得上
                p.text(
                    pos2(x + dw * 0.5, rect.center().y),
                    Align2::CENTER_CENTER,
                    "·",
                    font.clone(),
                    weak,
                );
            }
        }
        x += dw;
    }
    if focused {
        p.line_segment(
            [pos2(caret, rect.top() + 3.0), pos2(caret, rect.bottom() - 3.0)],
            Stroke::new(1.0_f32, v.text_color()),
        );
    }
    clicked
}

fn measure(p: &egui::Painter, text: &str, size: f32) -> f32 {
    let f = FontId::new(size, FontFamily::Proportional);
    p.layout_no_wrap(text.to_owned(), f, Color32::WHITE)
        .size()
        .x
}

/// 超宽就截断加省略号。二分找最长能放下的前缀 —— 逐字回退最坏要测几十次布局，
/// 每帧每格都要调，太浪费（每次都生成新的 galley，缓存也跟着涨）。
fn fit_text(p: &egui::Painter, text: &str, size: f32, max_w: f32) -> String {
    if measure(p, text, size) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(p, &s, size) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        String::new()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

fn install_fonts(ctx: &egui::Context) {
    let candidates = [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/msyh.ttf",
        "C:/Windows/Fonts/deng.ttf",
        "C:/Windows/Fonts/simhei.ttf",
    ];
    for path in candidates {
        // 首选只读映射：雅黑是 19MB 的 ttc，整块读进堆就是 19MB 私有内存，
        // 映射之后是文件页，占用的常驻内存小得多。映射失败再退回整块读。
        let data = match win::map_readonly(std::path::Path::new(path)) {
            Some(bytes) => egui::FontData::from_static(bytes),
            None => match std::fs::read(path) {
                Ok(bytes) => egui::FontData::from_owned(bytes),
                Err(_) => continue,
            },
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("cjk".to_owned(), data);
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "cjk".to_owned());
        }
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.push("cjk".to_owned());
        }
        ctx.set_fonts(fonts);
        return;
    }
}

fn read_theme_dark() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(key) =
        hkcu.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
    {
        if let Ok(v) = key.get_value::<u32, _>("AppsUseLightTheme") {
            return v == 0;
        }
    }
    true
}
