//! Win32 层：把窗口挂进 WorkerW（壁纸层），再用 UpdateLayeredWindow 推 32 位位图。
//!
//! 关键点：
//! * 窗口是 `WS_EX_LAYERED` 的子窗口，父窗口是图标层后面的那个 WorkerW。
//!   这样桌面图标永远在我们上面 —— 图标能看见、能点、能拖。
//! * 位图必须是**预乘 alpha 的 BGRA**，交给 `UpdateLayeredWindow` 才有真透明。
//! * 双击进入编辑时要临时 `SetParent(NULL)` 变回顶层窗口，否则拿不到键盘焦点。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HANDLE, HWND, HINSTANCE, LPARAM, POINT, RECT, SIZE, TRUE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    ClientToScreen, GetPixel, MonitorFromPoint, ReleaseDC, SelectObject, SetDIBitsToDevice, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::Canvas;

const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_LAYERED: u32 = 0x0008_0000;

const WM_SPAWN_WORKER: u32 = 0x052C;

static HWND_SELF: AtomicIsize = AtomicIsize::new(0);
/// 当前是否真的挂在壁纸层里
static EMBEDDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub fn init_process() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// 主显示器工作区（已排除任务栏）。
pub fn work_area() -> Area {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut info).as_bool() {
            let r = info.rcWork;
            return Area {
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            };
        }
        Area {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        }
    }
}

/// 日历占据的区域：主屏右半侧。
pub fn geometry() -> Area {
    let a = work_area();
    let w = (a.width / 2).max(560);
    Area {
        x: a.x + a.width - w,
        y: a.y,
        width: w,
        height: a.height,
    }
}

pub fn dpi_scale() -> f32 {
    let dpi = unsafe { GetDpiForSystem() } as f32;
    if dpi <= 0.0 {
        1.0
    } else {
        (dpi / 96.0).clamp(0.75, 4.0)
    }
}

/// 每次启动清空日志，方便看这一次到底走了哪条路。
pub fn reset_log() {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    let dir = std::path::PathBuf::from(base).join("wallcal");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("layer.log"), "");
}

pub fn log(msg: &str) {
    use std::io::Write;
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    let dir = std::path::PathBuf::from(base).join("wallcal");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("layer.log"))
    {
        let _ = writeln!(f, "{}", msg);
    }
}

// ---------------------------------------------------------------- WorkerW

/// (hwnd, 可见, 宽, 高)
static WORKERS: std::sync::Mutex<Vec<(isize, bool, i32, i32)>> =
    std::sync::Mutex::new(Vec::new());
static DEFVIEW_HOST: AtomicIsize = AtomicIsize::new(0);

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize])
    } else {
        String::new()
    }
}

fn size_of(h: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &mut r) }.is_err() {
        return (0, 0);
    }
    (r.right - r.left, r.bottom - r.top)
}

unsafe extern "system" fn enum_tops(top: HWND, _lp: LPARAM) -> BOOL {
    if class_of(top) == "WorkerW" {
        let (w, h) = size_of(top);
        let vis = IsWindowVisible(top).as_bool();
        if let Ok(mut v) = WORKERS.lock() {
            v.push((top.0 as isize, vis, w, h));
        }
    }
    if let Ok(dv) = FindWindowExW(top, HWND::default(), w!("SHELLDLL_DefView"), PCWSTR::null()) {
        if !dv.0.is_null() {
            DEFVIEW_HOST.store(top.0 as isize, Ordering::Relaxed);
        }
    }
    TRUE
}


/// 窗口当前在屏幕上的左上角。
pub fn window_pos() -> (i32, i32) {
    if let Some(h) = hwnd() {
        let mut r = RECT::default();
        if unsafe { GetWindowRect(h, &mut r) }.is_ok() {
            return (r.left, r.top);
        }
    }
    let g = geometry();
    (g.x, g.y)
}

/// 屏幕这个点上最顶层的窗口类名 —— 用来判断我们的窗口是被盖住了还是压根没画出来。
pub fn class_at(x: i32, y: i32) -> String {
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        if h.0.is_null() {
            return "-".to_string();
        }
        let name = class_of(h);
        if Some(h) == hwnd() {
            format!("{}(self)", name)
        } else {
            name
        }
    }
}

/// 「显示桌面」(Win+D) 不是把窗口藏起来，而是把桌面提到我们上面。
/// 每 16ms 看一眼，桌面压上来了就重新把自己提到最上层。
static BELOW_DESKTOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn raise_if_below_desktop() -> bool {
    let Some(hwnd) = hwnd() else { return false };
    let g = geometry();
    let top = class_at(g.x + 60, g.y + 60);
    let below = matches!(
        top.as_str(),
        "Progman" | "WorkerW" | "SHELLDLL_DefView" | "SysListView32"
    );
    let was = BELOW_DESKTOP.swap(below, Ordering::Relaxed);
    if below && !was {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        log("raise: 桌面跑到我们上面了，重新提到最上层");
        return true;
    }
    false
}

/// 自测用：模拟一次 Win+D（显示桌面）
pub fn send_win_d() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_LWIN};
    unsafe {
        keybd_event(VK_LWIN.0 as u8, 0, Default::default(), 0);
        keybd_event(b'D', 0, Default::default(), 0);
        keybd_event(b'D', 0, KEYEVENTF_KEYUP, 0);
        keybd_event(VK_LWIN.0 as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

/// 读屏幕上一个像素（RGB）。用来自检「到底有没有真的显示出来」。
pub fn screen_pixel(x: i32, y: i32) -> Option<[u8; 3]> {    unsafe {
        let dc = GetDC(HWND::default());
        if dc.0.is_null() {
            return None;
        }
        let c = GetPixel(dc, x, y);
        let _ = ReleaseDC(HWND::default(), dc);
        if c.0 == u32::MAX {
            return None;
        }
        Some([
            (c.0 & 0xff) as u8,
            ((c.0 >> 8) & 0xff) as u8,
            ((c.0 >> 16) & 0xff) as u8,
        ])
    }
}

// ---------------------------------------------------------------- 建窗

/// 是否以 Progman 子窗口形态运行（决定渲染走哪条路、编辑完怎么回来）
static CHILD_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn child_mode() -> bool {
    CHILD_MODE.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------- 编辑窗口
//
// 壁纸层是 Progman 的子窗口，跨线程的父子关系决定了它永远拿不到键盘焦点，
// 也就收不到 WM_CHAR（中文还得靠 IME，更不可能）。
// 所以编辑时另外开一个顶层分层窗口，画同样的内容 + 对话框：
// 它归本线程，能激活、能聚焦、能用输入法；壁纸层那个窗口原地不动，
// 一直挡在编辑器下面，所以 Win+D 依然碰不到日历。

static EDITOR: AtomicIsize = AtomicIsize::new(0);
static EDITING: AtomicBool = AtomicBool::new(false);

pub fn editing() -> bool {
    EDITING.load(Ordering::Relaxed)
}

pub fn editor_hwnd() -> Option<HWND> {
    let e = EDITOR.load(Ordering::Relaxed);
    if e == 0 {
        None
    } else {
        Some(HWND(e as *mut _))
    }
}

pub fn is_editor(h: HWND) -> bool {
    h.0 as isize == EDITOR.load(Ordering::Relaxed) && EDITOR.load(Ordering::Relaxed) != 0
}

/// 这一帧该往哪个窗口画
pub fn active_hwnd() -> Option<HWND> {
    if editing() {
        if let Some(e) = editor_hwnd() {
            return Some(e);
        }
    }
    hwnd()
}

fn ensure_editor() -> Option<HWND> {
    if let Some(e) = editor_hwnd() {
        return Some(e);
    }
    unsafe {
        let hinst =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).ok()?;
        let g = geometry();
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_LAYERED | WS_EX_TOOLWINDOW),
            w!("wallcal_layer"),
            w!("wallcal-edit"),
            WS_POPUP,
            g.x,
            g.y,
            g.width,
            g.height,
            HWND::default(),
            HMENU::default(),
            HINSTANCE(hinst.0),
            None,
        )
        .ok()?;
        EDITOR.store(h.0 as isize, Ordering::Relaxed);
        log(&format!("editor: 建好编辑窗口 {:#x}", h.0 as isize));
        Some(h)
    }
}

/// 进入编辑：把编辑窗口盖到壁纸层上面，并抢焦点
pub fn begin_edit() -> bool {
    let Some(ed) = ensure_editor() else {
        return false;
    };
    let g = geometry();
    unsafe {
        let _ = SetWindowPos(
            ed,
            HWND_TOP,
            g.x,
            g.y,
            g.width,
            g.height,
            SWP_SHOWWINDOW,
        );
        force_focus(ed);
        let fg = GetForegroundWindow();
        log(&format!(
            "begin_edit: 编辑窗口={:#x} 前台={:#x} 抢到={}",
            ed.0 as isize,
            fg.0 as isize,
            fg.0 == ed.0
        ));
    }
    EDITING.store(true, Ordering::Relaxed);
    EMBEDDED.store(false, Ordering::Relaxed);
    true
}

/// 后台进程直接 SetForegroundWindow 会被前台锁挡掉，
/// 先把输入队列挂到当前前台线程上再抢，抢完摘掉。
/// 后台进程直接 SetForegroundWindow 会被前台锁挡掉。
/// 先注入一次空按键，系统就认为本进程「刚收到输入」，前台锁随即放行。
unsafe fn force_focus(hwnd: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP};

    keybd_event(0, 0, Default::default(), 0);
    keybd_event(0, 0, KEYEVENTF_KEYUP, 0);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetFocus(hwnd);
}

/// 退出编辑：藏掉编辑窗口，回到壁纸层
pub fn end_edit() {
    if !EDITING.swap(false, Ordering::Relaxed) {
        return;
    }
    unsafe {
        if let Some(ed) = editor_hwnd() {
            let _ = ShowWindow(ed, SW_HIDE);
        }
    }
    EMBEDDED.store(CHILD_MODE.load(Ordering::Relaxed), Ordering::Relaxed);
    log("end_edit: 回到壁纸层");
}

pub fn create_layer(proc: WNDPROC) -> Option<HWND> {
    unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null()).ok()?;
        let hinstance = HINSTANCE(hinst.0);

        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: proc,
            hInstance: hinstance,
            lpszClassName: w!("wallcal_layer"),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let g = geometry();
        // 优先当 Progman 的子窗口：这样 Win+D（显示桌面）碰不到我们，图标也在我们上面。
        // 子窗口不支持 UpdateLayeredWindow，所以渲染走「壁纸打底 + 混合」那条路。
        if let Some((pm, after)) = plan_parent() {
            match CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW),
                w!("wallcal_layer"),
                w!("wallcal"),
                WS_CHILD | WS_VISIBLE,
                g.x,
                g.y,
                g.width,
                g.height,
                pm,
                HMENU::default(),
                hinstance,
                None,
            ) {
                Ok(h) if !h.0.is_null() => {
                    let _ = SetWindowPos(
                        h,
                        after,
                        g.x,
                        g.y,
                        g.width,
                        g.height,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    HWND_SELF.store(h.0 as isize, Ordering::Relaxed);
                    EMBEDDED.store(true, Ordering::Relaxed);
                    CHILD_MODE.store(true, Ordering::Relaxed);
                    log(&format!(
                        "create: Progman 子窗口 self={:#x}（壁纸打底混合模式）",
                        h.0 as isize
                    ));
                    return Some(h);
                }
                _ => log("create: 子窗口创建失败，改用顶层分层窗口"),
            }
        }

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW),
            w!("wallcal_layer"),
            w!("wallcal"),
            WS_POPUP | WS_VISIBLE,
            g.x,
            g.y,
            g.width,
            g.height,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .ok()?;

        HWND_SELF.store(hwnd.0 as isize, Ordering::Relaxed);
        log("create: 顶层分层窗口");
        Some(hwnd)
    }
}

pub fn hwnd() -> Option<HWND> {
    let v = HWND_SELF.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut _))
    }
}

// ---------------------------------------------------------------- 嵌入壁纸层

/// 候选方案：(父窗口, 插在哪个兄弟窗口后面, 说明)
/// after 用 HWND 的原始值表示：0 = HWND_TOP，1 = HWND_BOTTOM，其它 = 具体窗口
static PLANS: std::sync::Mutex<Vec<(isize, isize, String)>> = std::sync::Mutex::new(Vec::new());

/// 枚举所有能挂的层，返回候选数量。顺序即尝试顺序，越靠前越接近真正的壁纸层。
pub fn build_plans() -> usize {
    let mut plans: Vec<(isize, isize, String)> = Vec::new();
    unsafe {
        // 先请 Explorer 生成壁纸层（很多机器上 WorkerW 是这条消息创建出来的）
        if let Ok(pm) = FindWindowW(w!("Progman"), PCWSTR::null()) {
            for lp in [0isize, 1] {
                let _ = SendMessageTimeoutW(
                    pm,
                    WM_SPAWN_WORKER,
                    WPARAM(0xD),
                    LPARAM(lp),
                    SMTO_NORMAL,
                    1000,
                    None,
                );
            }
        }

        DEFVIEW_HOST.store(0, Ordering::Relaxed);
        if let Ok(mut v) = WORKERS.lock() {
            v.clear();
        }
        let _ = EnumWindows(Some(enum_tops), LPARAM(0));

        let host = DEFVIEW_HOST.load(Ordering::Relaxed);
        let workers: Vec<(isize, bool, i32, i32)> = match WORKERS.lock() {
            Ok(v) => v.clone(),
            Err(_) => Vec::new(),
        };
        let area = work_area();

        let mut dump = String::new();
        for (h, vis, w, hh) in &workers {
            dump.push_str(&format!("{:#x}(v={},{}x{}) ", h, vis, w, hh));
        }
        log(&format!(
            "desktop: defview_host={:#x} need={}x{} workers=[{}]",
            host, area.width, area.height, dump
        ));

        // 1) 可见、铺满屏幕、又不含图标层的 WorkerW —— 真正的壁纸层
        for (h, vis, w, hh) in &workers {
            if *h == host || *h == 0 {
                continue;
            }
            if *vis && *w >= area.width && *hh >= area.height {
                plans.push((*h, HWND_BOTTOM.0 as isize, format!("WorkerW {:#x}", h)));
            }
        }

        // 2) 图标层自己挂在一个可见的 WorkerW 里 —— 压到它里面最底下
        if host != 0 {
            let h = HWND(host as *mut _);
            let (w, hh) = size_of(h);
            if class_of(h) == "WorkerW"
                && IsWindowVisible(h).as_bool()
                && w >= area.width
                && hh >= area.height
            {
                plans.push((
                    host,
                    HWND_BOTTOM.0 as isize,
                    format!("WorkerW(图标层) {:#x}", host),
                ));
            }
        }

        let progman = FindWindowW(w!("Progman"), PCWSTR::null()).ok();
        let defview = if host != 0 {
            FindWindowExW(
                HWND(host as *mut _),
                HWND::default(),
                w!("SHELLDLL_DefView"),
                PCWSTR::null(),
            )
            .ok()
            .filter(|h| !h.0.is_null())
        } else {
            None
        };

        // 3) 挂进 Progman，插在图标层正下方（图标在上面、壁纸在下面，我们夹中间）
        if let (Some(pm), Some(dv)) = (progman, defview) {
            plans.push((
                pm.0 as isize,
                dv.0 as isize,
                "Progman/图标层下方".to_string(),
            ));
        }

        // 4) 直接挂进图标层窗口，插在图标列表正下方
        if let Some(dv) = defview {
            let lv = FindWindowExW(dv, HWND::default(), w!("SysListView32"), PCWSTR::null())
                .ok()
                .filter(|h| !h.0.is_null());
            let after = lv.map(|h| h.0 as isize).unwrap_or(HWND_TOP.0 as isize);
            plans.push((dv.0 as isize, after, "DefView/图标列表下方".to_string()));
        }

        // 5) 挂进 Progman 放最上层 —— 会盖住图标，只作最后手段
        if let Some(pm) = progman {
            plans.push((pm.0 as isize, HWND_TOP.0 as isize, "Progman/最上层".to_string()));
        }
    }

    let n = plans.len();
    let mut labels = String::new();
    for (i, p) in plans.iter().enumerate() {
        labels.push_str(&format!("{}={} ", i, p.2));
    }
    log(&format!("候选层 {} 个: {}", n, labels));
    if let Ok(mut v) = PLANS.lock() {
        *v = plans;
    }
    n
}

/// 建窗时用的父窗口。
/// 优先挂进 SHELLDLL_DefView（图标层）里、插在图标列表正下方：
/// 壁纸是 DefView 画的，挂在 Progman 下面会被它盖住，挂在 DefView 里才能露出来。
pub fn plan_parent() -> Option<(HWND, HWND)> {
    let plans = match PLANS.lock() {
        Ok(v) => v.clone(),
        Err(_) => return None,
    };
    for (parent, after, label) in &plans {
        if label.starts_with("DefView/") {
            return Some((HWND(*parent as *mut _), HWND(*after as *mut _)));
        }
    }
    for (parent, after, label) in &plans {
        if label.starts_with("Progman/") {
            return Some((HWND(*parent as *mut _), HWND(*after as *mut _)));
        }
    }
    None
}

/// 桌面上「刷新」、换壁纸、Explorer 重建图标层时，Progman 会重新浮现一层
/// 壁纸窗口（WorkerW）压在我们头上 —— 视觉上就是「日历突然没了」。
/// 修法：把自己重新插回图标层正下方（壁纸之上、图标之下）。
///
/// 只在确认「那块地方露着桌面、但屏幕上不是我们的像素」时调用，见 Shell::check_layer。
pub fn reassert_layer() -> bool {
    if !CHILD_MODE.load(Ordering::Relaxed) || editing() {
        return false;
    }
    let Some(h) = hwnd() else { return false };
    let g = geometry();
    unsafe {
        if GetParent(h).is_err() {
            return false;
        }
        // 图标层下方 = 壁纸之上。找不到兄弟图标层就退回父窗口最上层，
        // 至少先露出来，别整块消失。
        let after = sibling_defview(h).unwrap_or_default();
        let _ = SetWindowPos(
            h,
            after,
            g.x,
            g.y,
            g.width,
            g.height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    log("reassert: 重新插回图标层下方");
    true
}

/// 找和自己同父的 SHELLDLL_DefView（图标层）。刷新后 hwnd 会变，所以每次现找。
fn sibling_defview(h: HWND) -> Option<HWND> {
    unsafe {
        let parent = GetParent(h).ok()?;
        FindWindowExW(parent, HWND::default(), w!("SHELLDLL_DefView"), PCWSTR::null()).ok()
    }
}

// ---------------------------------------------------------------- 设置弹窗
//
// 设置以前画在日历那张画布上（跟日历叠在一起）。现在给它一个自己的窗口：
// 一块 WS_EX_LAYERED 的独立窗口，画布左上角那块就是设置面板，用
// UpdateLayeredWindow 推上去；输入坐标系也跟着切过去。
static POPUP: AtomicIsize = AtomicIsize::new(0);
static POPUP_W: AtomicI32 = AtomicI32::new(0);
static POPUP_H: AtomicI32 = AtomicI32::new(0);
/// 输入坐标以哪个窗口为原点（平时是日历区域，弹窗打开时是弹窗）
static TARGET_X: AtomicI32 = AtomicI32::new(0);
static TARGET_Y: AtomicI32 = AtomicI32::new(0);
static TARGET_W: AtomicI32 = AtomicI32::new(0);
static TARGET_H: AtomicI32 = AtomicI32::new(0);

pub fn popup_open() -> bool {
    POPUP.load(Ordering::Relaxed) != 0
}

pub fn popup_hwnd() -> Option<HWND> {
    let v = POPUP.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut _))
    }
}

/// 弹窗的物理像素尺寸
pub fn popup_size() -> Option<(i32, i32)> {
    if !popup_open() {
        return None;
    }
    Some((
        POPUP_W.load(Ordering::Relaxed),
        POPUP_H.load(Ordering::Relaxed),
    ))
}

pub fn is_popup(h: HWND) -> bool {
    POPUP.load(Ordering::Relaxed) == h.0 as isize
}

pub fn set_target(x: i32, y: i32, w: i32, h: i32) {
    TARGET_X.store(x, Ordering::Relaxed);
    TARGET_Y.store(y, Ordering::Relaxed);
    TARGET_W.store(w, Ordering::Relaxed);
    TARGET_H.store(h, Ordering::Relaxed);
}

pub fn target() -> (i32, i32, i32, i32) {
    (
        TARGET_X.load(Ordering::Relaxed),
        TARGET_Y.load(Ordering::Relaxed),
        TARGET_W.load(Ordering::Relaxed),
        TARGET_H.load(Ordering::Relaxed),
    )
}

/// 点是不是落在当前输入目标里
pub fn inside_target(x: i32, y: i32) -> bool {
    let (ox, oy, w, h) = target();
    x >= ox && y >= oy && x < ox + w && y < oy + h
}

/// 打开设置窗口。客户区尺寸单位是点，按 DPI 换成像素。
///
/// 用**普通顶层窗口**而不是分层弹窗：
/// * 不要 WS_EX_TOOLWINDOW，且不设 owner → 任务栏里会有它自己的一格
/// * 系统标题栏 = 能拖、能最小化、能关闭，不用自己画
/// * 没有 WS_EX_LAYERED，所以可以用 GDI 直接贴画面（分层窗口只能走 ULW）
fn apply_dark_titlebar(h: HWND, dark: bool) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    let v: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &v as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// 主题变了（系统切深浅色）时调用：设置窗口开着就同步一下标题栏
pub fn sync_popup_theme(dark: bool) {
    POPUP_DARK.store(dark, Ordering::Relaxed);
    if let Some(h) = popup_hwnd() {
        apply_dark_titlebar(h, dark);
    }
}

pub fn open_popup(w_pts: f32, h_pts: f32) -> bool {
    let ppp = dpi_scale();
    let cw = (w_pts * ppp).round() as i32;
    let ch = (h_pts * ppp).round() as i32;
    if cw <= 0 || ch <= 0 {
        return false;
    }
    let a = work_area();
    unsafe {
        if let Some(p) = popup_hwnd() {
            let _ = ShowWindow(p, SW_SHOW);
            let _ = SetForegroundWindow(p);
            apply_dark_titlebar(p, POPUP_DARK.load(Ordering::Relaxed));
            sync_popup_target();
            return true;
        }
        let Ok(hinst) = windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null())
        else {
            return false;
        };
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let mut r = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
        };
        let ex = WS_EX_APPWINDOW;
        if AdjustWindowRectEx(&mut r, style, false, ex).is_err() {
            return false;
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        let x = a.x + (a.width - w) / 2;
        let y = a.y + (a.height - h) / 2;
        let Ok(hw) = CreateWindowExW(
            ex,
            w!("wallcal_layer"),
            w!("wallcal 设置"),
            style,
            x,
            y,
            w,
            h,
            HWND::default(),
            HMENU::default(),
            HINSTANCE(hinst.0),
            None,
        ) else {
            return false;
        };
        POPUP.store(hw.0 as isize, Ordering::Relaxed);
        apply_dark_titlebar(hw, POPUP_DARK.load(Ordering::Relaxed));
        let _ = ShowWindow(hw, SW_SHOW);
        let _ = SetForegroundWindow(hw);
    }
    POPUP_W.store(cw, Ordering::Relaxed);
    POPUP_H.store(ch, Ordering::Relaxed);
    sync_popup_target();
    let (tx, ty, tw, th) = target();
    log(&format!("settings: 窗口客户区 {}x{} @ ({},{})", tw, th, tx, ty));
    true
}

/// 客户区（像素）在屏幕上的位置和大小。窗口被拖动/移动后要重新取。
pub fn sync_popup_target() {
    let Some(p) = popup_hwnd() else { return };
    unsafe {
        let mut r = RECT::default();
        if GetClientRect(p, &mut r).is_err() {
            return;
        }
        let mut tl = POINT {
            x: r.left,
            y: r.top,
        };
        if !ClientToScreen(p, &mut tl).as_bool() {
            return;
        }
        POPUP_W.store(r.right - r.left, Ordering::Relaxed);
        POPUP_H.store(r.bottom - r.top, Ordering::Relaxed);
        set_target(tl.x, tl.y, r.right - r.left, r.bottom - r.top);
    }
}

pub fn close_popup() {
    if let Some(p) = popup_hwnd() {
        unsafe {
            let _ = DestroyWindow(p);
        }
    }
    POPUP.store(0, Ordering::Relaxed);
    POPUP_W.store(0, Ordering::Relaxed);
    POPUP_H.store(0, Ordering::Relaxed);
    // DestroyWindow 会走 WM_DESTROY → 如果那里记了「用户关了窗」，这个一次性
    // 标记会留在队列里，等下次重新打开设置时被误消费，把 settings 状态整块抹掉
    // （表现就是「设置窗口里显示的是日历」）。主动关窗一律清掉它。
    POPUP_CLOSED.store(false, Ordering::Relaxed);
    let g = geometry();
    set_target(g.x, g.y, g.width, g.height);
    log("settings: 窗口已关闭");
}

/// 用户点了标题栏的 × ：wndproc 记一笔，App 下一帧收尾
/// 设置窗口标题栏要不要深色（跟 egui 的那套深浅色一致）
static POPUP_DARK: AtomicBool = AtomicBool::new(true);

static POPUP_CLOSED: AtomicBool = AtomicBool::new(false);

pub fn note_popup_closed() {
    POPUP.store(0, Ordering::Relaxed);
    POPUP_CLOSED.store(true, Ordering::Relaxed);
    // 关键：输入原点必须收回日历区域，否则之后所有点击都会被判「在目标之外」
    // 而静默丢弃 —— 表现就是整个界面卡死点不动。
    let g = geometry();
    set_target(g.x, g.y, g.width, g.height);
}

pub fn take_popup_closed() -> bool {
    POPUP_CLOSED.swap(false, Ordering::Relaxed)
}

/// 把画布的一块直接贴到窗口客户区（普通窗口用 GDI，分层窗口那套不适用）
pub fn present_region(hwnd: HWND, canvas: &Canvas, rx: usize, ry: usize, w: usize, h: usize) -> bool {
    if w == 0 || h == 0 || rx + w > canvas.w || ry + h > canvas.h {
        return false;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let dc = GetDC(hwnd);
        if dc.0.is_null() {
            return false;
        }
        let mut ok = true;
        // 逐行贴：画布一行比要贴的宽，不能整块拷
        for row in 0..h {
            let src = ((ry + row) * canvas.w + rx) * 4;
            let n = SetDIBitsToDevice(
                dc,
                0,
                row as i32,
                w as u32,
                1,
                0,
                0,
                0,
                1,
                canvas.px.as_ptr().add(src) as *const core::ffi::c_void,
                &bmi,
                DIB_RGB_COLORS,
            );
            if n <= 0 {
                ok = false;
                break;
            }
        }
        let _ = ReleaseDC(hwnd, dc);
        ok
    }
}

pub fn is_embedded() -> bool {
    EMBEDDED.load(Ordering::Relaxed)
}

/// 托盘里主动隐藏时置真，让 wndproc 放行 SW_HIDE / 最小化
static ALLOW_HIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 用户通过托盘把日历收起来了（此时不能再被「强制显示」拉回来）
static USER_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn allow_hide() -> bool {
    ALLOW_HIDE.load(Ordering::Relaxed)
}

pub fn user_hidden() -> bool {
    USER_HIDDEN.load(Ordering::Relaxed)
}

pub fn hide() {
    USER_HIDDEN.store(true, Ordering::Relaxed);
    ALLOW_HIDE.store(true, Ordering::Relaxed);
    if let Some(hwnd) = hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    ALLOW_HIDE.store(false, Ordering::Relaxed);
}

pub fn show() {
    USER_HIDDEN.store(false, Ordering::Relaxed);
    if let Some(hwnd) = hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

/// 编辑窗口（日视图那个分层窗口）现在还看得见吗。
/// Win+D、切换虚拟桌面、别的程序抢焦点都可能把它藏起来，
/// 而这时 `day` 还在 → 双击全被 modal 吞掉、面板又看不见 = 用户眼里的「卡住」。
pub fn editor_visible() -> bool {
    match editor_hwnd() {
        Some(h) => unsafe { IsWindowVisible(h).as_bool() },
        None => false,
    }
}

pub fn is_visible() -> bool {
    match hwnd() {
        Some(h) => unsafe { IsWindowVisible(h).as_bool() },
        None => false,
    }
}

// ---------------------------------------------------------------- 送位图

pub struct Presenter {
    mem_dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    pub w: i32,
    pub h: i32,
}

/// 把整个屏幕抓成 BMP（调试用，自己看效果）
pub fn screenshot_bmp(path: &str) -> bool {
    unsafe {
        let cx = GetSystemMetrics(SM_CXSCREEN);
        let cy = GetSystemMetrics(SM_CYSCREEN);
        if cx <= 0 || cy <= 0 {
            return false;
        }
        let screen = GetDC(HWND::default());
        let mem = CreateCompatibleDC(screen);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cx,
                biHeight: -cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
        else {
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(HWND::default(), screen);
            return false;
        };
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        let ok = BitBlt(mem, 0, 0, cx, cy, screen, 0, 0, SRCCOPY).is_ok();
        let n = (cx as usize) * (cy as usize) * 4;
        let mut buf = Vec::new();
        if ok && !bits.is_null() {
            buf.resize(n, 0);
            std::ptr::copy_nonoverlapping(bits as *const u8, buf.as_mut_ptr(), n);
        }
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(HWND::default(), screen);
        if !ok {
            return false;
        }
        use std::io::Write;
        let Ok(mut f) = std::fs::File::create(path) else {
            return false;
        };
        let data = n as u32;
        let mut head = Vec::with_capacity(54);
        head.extend_from_slice(b"BM");
        head.extend_from_slice(&(54u32 + data).to_le_bytes());
        head.extend_from_slice(&0u32.to_le_bytes());
        head.extend_from_slice(&54u32.to_le_bytes());
        head.extend_from_slice(&40u32.to_le_bytes());
        head.extend_from_slice(&cx.to_le_bytes());
        head.extend_from_slice(&(-cy).to_le_bytes());
        head.extend_from_slice(&1u16.to_le_bytes());
        head.extend_from_slice(&32u16.to_le_bytes());
        head.extend_from_slice(&0u32.to_le_bytes());
        head.extend_from_slice(&data.to_le_bytes());
        head.extend_from_slice(&[0u8; 16]);
        let ok = f.write_all(&head).is_ok() && f.write_all(&buf).is_ok();
        log(&format!("截图 {} {}x{} ok={}", path, cx, cy, ok));
        ok
    }
}

/// 当前工作集（MB），显示在设置面板底部，方便反馈占用
pub fn memory_mb() -> f32 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let mut c = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        match GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) {
            Ok(_) => c.WorkingSetSize as f32 / (1024.0 * 1024.0),
            Err(_) => 0.0,
        }
    }
}

/// 把工作集还给系统：字体页、位图页会被换出，任务管理器里的占用立刻降下来，
/// 真正用到时再按需换回。只在启动稳定后调一次 —— 每次重绘都调会拖慢速度。
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
    log("工作集已回收一次");
}

/// 把文件只读映射进地址空间，而不是整块读进堆。
/// 微软雅黑是 19MB 的 ttc，读进堆就是 19MB 私有内存；映射之后是文件页，
/// 用到哪块算哪块，系统缺内存时这些页还能直接丢掉。
pub fn map_readonly(path: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
    };

    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    unsafe {
        let handle = HANDLE(file.as_raw_handle() as *mut _);
        let mapping = CreateFileMappingW(handle, None, PAGE_READONLY, 0, 0, PCWSTR::null()).ok()?;
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
        if view.Value.is_null() {
            return None;
        }
        // 句柄和映射故意不关：字体要用到进程结束
        std::mem::forget(file);
        Some(std::slice::from_raw_parts(view.Value as *const u8, len))
    }
}

impl Presenter {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            let screen = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen);
            let _ = ReleaseDC(HWND::default(), screen);
            if mem_dc.0.is_null() {
                return None;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // 负数 = 自上而下
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: 0, // BI_RGB
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) {
                Ok(b) => b,
                Err(_) => return None,
            };
            if bits.is_null() {
                return None;
            }
            let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
            Some(Presenter {
                mem_dc,
                bmp,
                old,
                bits: bits as *mut u8,
                w,
                h,
            })
        }
    }

    /// 顶层窗口模式：把画布（预乘 BGRA）丢给 UpdateLayeredWindow，透明是真透明。
    pub fn present(&self, hwnd: HWND, canvas: &Canvas) -> bool {
        let need = (self.w as usize) * (self.h as usize) * 4;
        if canvas.px.len() < need {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(canvas.px.as_ptr(), self.bits, need);

            let size = SIZE {
                cx: self.w,
                cy: self.h,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let r = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                None,
                Some(&size),
                self.mem_dc,
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if let Err(e) = r {
                log(&format!("UpdateLayeredWindow 失败：{:?}", e));
                return false;
            }
            true
        }
    }
}

/// 壁纸层（子窗口）模式的呈现：就地合成自绘背景，再直接贴到窗口 DC。
///
/// 子窗口不支持 UpdateLayeredWindow，以前是「抓一块屏幕当底 + 拷进 DIB + BitBlt」，
/// 三块整窗位图（画布 / DIB / 底图）各占一份。现在背景自己画、就地合成、
/// SetDIBitsToDevice 直接贴屏：只剩画布一块，也不必每帧拷一遍全画布。
///
/// 返回 false 只表示「这一帧没画上」，不代表模式不可用 —— 上层会下一帧重试。
pub fn present_direct(hwnd: HWND, canvas: &mut Canvas, bg: [[u8; 3]; 2]) -> bool {
    if canvas.w == 0 || canvas.h == 0 {
        return false;
    }
    canvas.compose_background(bg[0], bg[1]);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: canvas.w as i32,
            biHeight: -(canvas.h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let wdc = GetDC(hwnd);
        if wdc.0.is_null() {
            log("direct: GetDC 拿到空 DC，这一帧跳过");
            return false;
        }
        let lines = SetDIBitsToDevice(
            wdc,
            0,
            0,
            canvas.w as u32,
            canvas.h as u32,
            0,
            0,
            0,
            canvas.h as u32,
            canvas.px.as_ptr() as *const core::ffi::c_void,
            &bmi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(hwnd, wdc);
        if lines <= 0 {
            log("direct: SetDIBitsToDevice 失败，这一帧跳过");
            return false;
        }
        true
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bmp.0));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// 子窗口不支持逐像素 alpha 时调用：以后就当普通顶层窗口用。
pub fn fallback_topmost() {
    EMBEDDED.store(false, Ordering::Relaxed);
    log("退回顶层窗口模式");
    let Some(hwnd) = hwnd() else { return };
    let g = geometry();
    unsafe {
        let _ = SetParent(hwnd, HWND::default());
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let style = (style & !WS_CHILD.0) | WS_POPUP.0 | WS_VISIBLE.0;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
        let ex = (WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        // 注意：不要给它设 owner。实测把 Progman 设成 owner 之后，
        // 顶层窗口的逐像素 alpha 会失效（窗口在最上层却什么都看不到）。
        SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            g.x,
            g.y,
            g.width,
            g.height,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// 主屏分辨率/任务栏变了，重新摆一次窗口。
pub fn relayout() {
    let Some(hwnd) = hwnd() else { return };
    let g = geometry();
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOP, g.x, g.y, g.width, g.height, SWP_NOACTIVATE);
    }
}

/// 这个屏幕坐标是不是落在「桌面」上（我们自己的窗口，或者壁纸/图标层）。
/// 用来过滤掉点在别的程序窗口上的点击。
pub fn is_desktop_under(p: POINT) -> bool {
    unsafe {
        let mut cur = WindowFromPoint(p);
        if cur.0.is_null() {
            return false;
        }
        if Some(cur) == hwnd() {
            return true;
        }
        for _ in 0..8 {
            let mut buf = [0u16; 64];
            let n = GetClassNameW(cur, &mut buf);
            if n > 0 {
                let name = String::from_utf16_lossy(&buf[..n as usize]);
                if name == "Progman" || name == "WorkerW" || name == "SHELLDLL_DefView" {
                    return true;
                }
            }
            cur = match GetParent(cur) {
                Ok(p) => p,
                Err(_) => break,
            };
            if cur.0.is_null() {
                break;
            }
        }
        false
    }
}

// ---------------------------------------------------------------- 剪贴板

const CF_UNICODETEXT: u32 = 13;

/// 把文本放进 Windows 剪贴板（Ctrl+C 从 egui 里复制出来走这条路）。
/// 全局内存必须留给系统，SetClipboardData 成功之后就不能再 GlobalFree。
pub fn set_clipboard_text(s: &str) -> bool {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        if OpenClipboard(HWND::default()).is_err() {
            return false;
        }
        let mut ok = false;
        if EmptyClipboard().is_ok() {
            let mut units: Vec<u16> = s.encode_utf16().collect();
            units.push(0);
            let bytes = units.len() * 2;
            if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let p = GlobalLock(h);
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, p as *mut u8, bytes);
                    let _ = GlobalUnlock(h);
                    if SetClipboardData(CF_UNICODETEXT, HANDLE(h.0)).is_ok() {
                        // 所有权已经交给系统，这里记着「别再 free」
                        ok = true;
                    } else {
                        let _ = windows::Win32::Foundation::GlobalFree(HGLOBAL(h.0));
                    }
                } else {
                    let _ = windows::Win32::Foundation::GlobalFree(HGLOBAL(h.0));
                }
            }
        }
        let _ = CloseClipboard();
        ok
    }
}

/// 读剪贴板里的文本（Ctrl+V）。非文本内容返回 None。
pub fn get_clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    unsafe {
        if OpenClipboard(HWND::default()).is_err() {
            return None;
        }
        let mut out = None;
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok() {
            if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
                let hg = windows::Win32::Foundation::HGLOBAL(h.0);
                let p = GlobalLock(hg) as *const u16;
                if !p.is_null() {
                    let bytes = GlobalSize(hg);
                    let len = bytes / 2;
                    let mut n = 0usize;
                    while n < len && *p.add(n) != 0 {
                        n += 1;
                    }
                    if n > 0 {
                        let slice = std::slice::from_raw_parts(p, n);
                        out = Some(String::from_utf16_lossy(slice));
                    }
                    let _ = GlobalUnlock(hg);
                }
            }
        }
        let _ = CloseClipboard();
        out
    }
}
