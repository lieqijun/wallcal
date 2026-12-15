//! 输入桥：把 Win32 消息和鼠标轮询攒成 egui 的 `RawInput`。
//!
//! 壁纸层里的子窗口收不到鼠标消息（点击被桌面图标层吃掉），所以贴壁纸时
//! 用定时轮询 `GetAsyncKeyState` 取左键状态，自己判单击和双击；
//! 双击打开编辑时窗口会临时变成顶层窗口，那时才走正常的 WM_* 消息。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use egui::{
    Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2, ViewportId, ViewportInfo,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_LBUTTON, VK_MENU,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// 需要重绘（egui 排版 + 软件光栅 + 贴屏）。只有画面真变了才置位。
static NEED: AtomicBool = AtomicBool::new(true);
/// 需要跑一次轻量逻辑检查（托盘、同步结果、提醒、主题、可见性、跨天）。
/// 与 NEED 分开：tick 不碰画布，空闲时每秒一次也不会烧 CPU。
static TICK: AtomicBool = AtomicBool::new(true);
/// 对话框开着时为 true，定时器节拍同时请求重绘（光标闪烁/输入回显）。
static FAST: AtomicBool = AtomicBool::new(false);
/// 系统主题（深/浅色）变了，取一次去读注册表并换配色。
/// 事件驱动，取代原来每 3 秒轮询注册表。
static THEME: AtomicBool = AtomicBool::new(false);
static MOVED: AtomicBool = AtomicBool::new(false);
static WANT_MOVE: AtomicBool = AtomicBool::new(false);
static RELAYOUT: AtomicBool = AtomicBool::new(false);
static BTN: AtomicBool = AtomicBool::new(false);
static MX: AtomicI32 = AtomicI32::new(0);
static MY: AtomicI32 = AtomicI32::new(0);
/// 滚轮。只给对话框里的滚动区用 —— 日历本身不再响应滚轮。
static WHEEL: AtomicI32 = AtomicI32::new(0);
static LAST_MS: AtomicU64 = AtomicU64::new(0);
static DOUBLE: AtomicIsize = AtomicIsize::new(0);

/// 自定义消息：被「显示桌面」藏掉后，延后一拍把自己显示回来
const WM_RESHOW: u32 = WM_APP + 1;
/// 上一次轮询时窗口是不是可见的（只在状态翻转时动作，避免刷屏）
static WAS_HIDDEN: AtomicBool = AtomicBool::new(false);
/// 可见性轮询计数，用来把「桌面压在上面」的检查降频
static VIS_TICK: AtomicU32 = AtomicU32::new(0);

static CLICKS: Mutex<Vec<(f32, f32, bool)>> = Mutex::new(Vec::new());
static CHARS: Mutex<String> = Mutex::new(String::new());
/// 待交给 egui 的粘贴内容（Ctrl+V）。egui 的 TextEdit 只认 Event::Paste，
/// 不会自己去读 Windows 剪贴板 —— 得我们在窗口过程里读了递过去。
static PASTE: Mutex<Option<String>> = Mutex::new(None);
static KEYS: Mutex<Vec<Key>> = Mutex::new(Vec::new());
static LAST_CLICK: Mutex<(u64, i32, i32)> = Mutex::new((0, 0, 0));

const LETTERS: [Key; 26] = [
    Key::A,
    Key::B,
    Key::C,
    Key::D,
    Key::E,
    Key::F,
    Key::G,
    Key::H,
    Key::I,
    Key::J,
    Key::K,
    Key::L,
    Key::M,
    Key::N,
    Key::O,
    Key::P,
    Key::Q,
    Key::R,
    Key::S,
    Key::T,
    Key::U,
    Key::V,
    Key::W,
    Key::X,
    Key::Y,
    Key::Z,
];

fn clock() -> &'static std::time::Instant {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now)
}

pub fn now_ms() -> u64 {
    clock().elapsed().as_millis() as u64
}

fn mods() -> Modifiers {
    unsafe {
        let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
        let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
        let alt = GetKeyState(VK_MENU.0 as i32) < 0;
        Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: false,
            command: ctrl,
        }
    }
}

fn map_key(vk: i32) -> Option<Key> {
    match vk {
        0x08 => Some(Key::Backspace),
        0x09 => Some(Key::Tab),
        0x0D => Some(Key::Enter),
        0x1B => Some(Key::Escape),
        0x2E => Some(Key::Delete),
        0x25 => Some(Key::ArrowLeft),
        0x26 => Some(Key::ArrowUp),
        0x27 => Some(Key::ArrowRight),
        0x28 => Some(Key::ArrowDown),
        0x24 => Some(Key::Home),
        0x23 => Some(Key::End),
        0x21 => Some(Key::PageUp),
        0x22 => Some(Key::PageDown),
        0x20 => Some(Key::Space),
        0x41..=0x5A => Some(LETTERS[(vk - 0x41) as usize]),
        _ => None,
    }
}

fn xy(lp: LPARAM) -> (i32, i32) {
    let v = lp.0 as u32;
    let x = (v & 0xffff) as u16 as i16 as i32;
    let y = ((v >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

/// 光标在窗口客户区里的位置（物理像素），顺带给出屏幕坐标。
fn cursor() -> (POINT, i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    // 原点跟着当前输入目标走：平时是日历区域，设置弹窗打开时是弹窗
    let (ox, oy, _, _) = crate::win::target();
    (p, p.x - ox, p.y - oy)
}

// ---------------------------------------------------------------- 对外

pub fn request() {
    NEED.store(true, Ordering::Relaxed);
}

/// 有输入或状态变化就返回 true，主循环据此跑一帧完整重绘。
pub fn take_need() -> bool {
    NEED.swap(false, Ordering::Relaxed)
}

/// 逻辑节拍到点就返回 true，主循环据此跑一次轻量检查。
pub fn take_tick() -> bool {
    TICK.swap(false, Ordering::Relaxed)
}

/// 主题变了就返回 true。
pub fn take_theme() -> bool {
    THEME.swap(false, Ordering::Relaxed)
}

/// 对话框开关：开着时定时器 2 的每一拍都要重绘，否则光标不会闪。
pub fn set_fast(on: bool) {
    FAST.store(on, Ordering::Relaxed);
}

/// 编辑对话框开着的时候才需要在鼠标移动时重绘。
pub fn want_move_frames(on: bool) {
    WANT_MOVE.store(on, Ordering::Relaxed);
}

pub fn take_relayout() -> bool {
    RELAYOUT.swap(false, Ordering::Relaxed)
}

pub fn mark_frame() {
    LAST_MS.store(now_ms(), Ordering::Relaxed);
}

/// 双击的位置（客户区物理像素）。取走一次就清掉。
pub fn take_double_click() -> Option<(f32, f32)> {
    let v = DOUBLE.swap(0, Ordering::Relaxed);
    if v == 0 {
        return None;
    }
    let x = (v & 0xffff) as i32;
    let y = ((v >> 16) & 0xffff) as i32;
    Some((x as f32, y as f32))
}

/// 定时器里调，采一次左键状态。600ms、8px 内两次按下算双击。
/// 每 16ms 查一次：窗口被「显示桌面」藏掉或最小化就立刻显示回来。
/// 走轮询而不是靠消息，因为不同 Windows 版本收起桌面的方式不一样。
fn poll_visibility(hwnd: HWND) {
    if crate::win::allow_hide() || crate::win::user_hidden() || crate::win::editing() {
        return;
    }
    let vis = unsafe { IsWindowVisible(hwnd).as_bool() };
    let min = unsafe { IsIconic(hwnd).as_bool() };
    let bad = !vis || min;
    // 只在状态翻转时动作：每帧都 ShowWindow 会把自己拖成全速重绘，界面会发卡
    if bad != WAS_HIDDEN.load(Ordering::Relaxed) {
        WAS_HIDDEN.store(bad, Ordering::Relaxed);
        if bad {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            NEED.store(true, Ordering::Relaxed);
        }
    }
    // Win+D 是把桌面提到我们上面，不是隐藏我们 —— 单独处理。
    // 子窗口模式本来就夹在壁纸和图标之间，不能提（提上去会盖住图标）。
    // 这个判断要 WindowFromPoint + 取窗口类名，桌面压上来的情况又很少变，
    // 每 4 次轮询（约 64ms）看一次足够，不必跟着 16ms 定时器空转。
    let tick = VIS_TICK.fetch_add(1, Ordering::Relaxed);
    if tick.is_multiple_of(4) && !crate::win::is_embedded() && crate::win::raise_if_below_desktop() {
        NEED.store(true, Ordering::Relaxed);
    }
}

pub fn poll_mouse() {
    // 低位置 1 表示「上次查询之后按下过」，能抓住两次采样之间的快速点击
    let st = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) };
    let down = st < 0;
    let tapped = (st & 1) != 0;
    let was = BTN.swap(down, Ordering::Relaxed);

    let press_now = down && !was;
    let release_now = !down && was;
    let quick = !down && !was && tapped;
    if !press_now && !release_now && !quick {
        return;
    }

    let (screen, x, y) = cursor();
    // 三种输入场景各用各的判定，不能混：
    // - 设置窗口 / 编辑态：编辑器或设置窗口是顶层窗口，坐标落在矩形内就认
    // - 平时（日历贴壁纸）：只认「光标下面是桌面」—— 日历画在壁纸/图标层下面，
    //   别的程序窗口盖在日历上时，这个点最顶层是那个窗口、不是桌面，会被挡掉；
    //   反过来桌面上的正常点击（哪怕坐标和目标矩形有 DPI 偏差）也能放行。
    //   这里刻意不用 inside（矩形判定），因为矩形是 geometry() 算的物理像素，
    //   和实际点击位置在高 DPI 下会有出入，一收紧桌面点击就全没了。
    let inside = crate::win::inside_target(screen.x, screen.y);
    let allowed = if crate::win::popup_open() || crate::win::editing() {
        inside
    } else {
        crate::win::is_desktop_under(screen)
    };
    if (press_now || quick) && !allowed {
        BTN.store(false, Ordering::Relaxed);
        return;
    }

    MX.store(x, Ordering::Relaxed);
    MY.store(y, Ordering::Relaxed);
    MOVED.store(true, Ordering::Relaxed);

    if press_now {
        press(x, y);
    } else if release_now {
        release(x, y);
    } else {
        press(x, y);
        release(x, y);
    }

    NEED.store(true, Ordering::Relaxed);
}

fn press(x: i32, y: i32) {
    if let Ok(mut q) = CLICKS.lock() {
        q.push((x as f32, y as f32, true));
    }
    let now = now_ms();
    if let Ok(mut last) = LAST_CLICK.lock() {
        let close = (x - last.1).abs() <= 8 && (y - last.2).abs() <= 8;
        let gap = now.saturating_sub(last.0);
        if last.0 != 0 && close && gap <= 600 {
            DOUBLE.store(
                ((x & 0xffff) | ((y & 0xffff) << 16)) as isize,
                Ordering::Relaxed,
            );
            *last = (0, 0, 0);
        } else {
            *last = (now, x, y);
        }
    }
}

fn release(x: i32, y: i32) {
    if let Ok(mut q) = CLICKS.lock() {
        q.push((x as f32, y as f32, false));
    }
}

pub fn build(w_pts: f32, h_pts: f32, ppp: f32) -> RawInput {
    let ppp = if ppp > 0.0 { ppp } else { 1.0 };
    let mut events: Vec<Event> = Vec::new();

    if MOVED.swap(false, Ordering::Relaxed) {
        events.push(Event::PointerMoved(Pos2::new(
            MX.load(Ordering::Relaxed) as f32 / ppp,
            MY.load(Ordering::Relaxed) as f32 / ppp,
        )));
    }

    if let Ok(mut q) = CLICKS.lock() {
        for (x, y, pressed) in q.drain(..) {
            events.push(Event::PointerButton {
                pos: Pos2::new(x / ppp, y / ppp),
                button: PointerButton::Primary,
                pressed,
                modifiers: mods(),
            });
        }
    }

    // 滚轮只转给 egui 里的滚动区（设置面板 / 日编辑），日历本身不再翻月
    let wheel = WHEEL.swap(0, Ordering::Relaxed);
    if wheel != 0 {
        events.push(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, wheel as f32 / 120.0 * 40.0),
            modifiers: mods(),
        });
    }

    if let Ok(mut s) = CHARS.lock() {
        if !s.is_empty() {
            events.push(Event::Text(std::mem::take(&mut *s)));
        }
    }

    // 粘贴要在 Text 之后压进事件流：egui 会把它插到当前光标处
    if let Ok(mut p) = PASTE.lock() {
        if let Some(text) = p.take() {
            if !text.is_empty() {
                events.push(Event::Paste(text));
            }
        }
    }

    if let Ok(mut v) = KEYS.lock() {
        for k in v.drain(..) {
            events.push(Event::Key {
                key: k,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(),
            });
        }
    }

    // 关键：ppp 必须通过 viewport 的 native_pixels_per_point 上报。
    // 若改用 ctx.set_pixels_per_point()，egui 会走「缩放补偿」分支，用上一帧的
    // screen_rect（首帧是默认 10000×10000）乘上缩放比覆盖掉我们设的值，
    // 布局就会被撑成 8000×8000。
    let mut viewports = RawInput::default().viewports;
    viewports.insert(
        ViewportId::ROOT,
        ViewportInfo {
            native_pixels_per_point: Some(ppp),
            inner_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(w_pts.max(1.0), h_pts.max(1.0)),
            )),
            focused: Some(true),
            ..Default::default()
        },
    );

    RawInput {
        viewport_id: ViewportId::ROOT,
        viewports,
        screen_rect: Some(Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(w_pts.max(1.0), h_pts.max(1.0)),
        )),
        time: Some(now_ms() as f64 / 1000.0),
        focused: true,
        modifiers: mods(),
        events,
        ..Default::default()
    }
}

// ---------------------------------------------------------------- 窗口过程

pub unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            MX.store(x, Ordering::Relaxed);
            MY.store(y, Ordering::Relaxed);
            MOVED.store(true, Ordering::Relaxed);
            if WANT_MOVE.load(Ordering::Relaxed) {
                let now = now_ms();
                if now.saturating_sub(LAST_MS.load(Ordering::Relaxed)) >= 40 {
                    NEED.store(true, Ordering::Relaxed);
                }
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = xy(lp);
            MX.store(x, Ordering::Relaxed);
            MY.store(y, Ordering::Relaxed);
            SetCapture(hwnd);
            NEED.store(true, Ordering::Relaxed);
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(lp);
            MX.store(x, Ordering::Relaxed);
            MY.store(y, Ordering::Relaxed);
            let _ = ReleaseCapture();
            NEED.store(true, Ordering::Relaxed);
        }
        WM_MOUSEWHEEL => {
            // 壁纸层的日历不响应滚轮（翻月改成标题栏箭头 / 点标题回今天）。
            // 对话框开着时要转给 egui，否则面板里的滚动区只能拖滚动条。
            // 壁纸层是 Progman 的子窗口，平时根本拿不到焦点，也收不到这条消息。
            //
            // 注意：日编辑走的是「编辑器窗口」（editing()），设置是另一个独立窗口（popup）。
            // 只判 editing() 的话，设置窗口里滚轮会被整条丢掉 —— 表现就是「滚不动」。
            let raw = ((wp.0 >> 16) & 0xffff) as u16 as i16 as i32;
            if crate::win::editing() || crate::win::popup_open() {
                WHEEL.fetch_add(raw, Ordering::Relaxed);
                NEED.store(true, Ordering::Relaxed);
            }
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wp.0 as u32) {
                if !c.is_control() {
                    if let Ok(mut s) = CHARS.lock() {
                        s.push(c);
                    }
                }
            }
            NEED.store(true, Ordering::Relaxed);
        }
        WM_KEYDOWN => {
            // Ctrl+V：读系统剪贴板，包成 Event::Paste 交给 egui（不然设置里粘不进去）
            let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 };
            if ctrl && wp.0 as u32 == 0x56 {
                if let Some(t) = crate::win::get_clipboard_text() {
                    if let Ok(mut p) = PASTE.lock() {
                        *p = Some(t);
                    }
                }
            }
            if let Some(k) = map_key(wp.0 as i32) {
                if let Ok(mut v) = KEYS.lock() {
                    v.push(k);
                }
            }
            NEED.store(true, Ordering::Relaxed);
        }
        WM_TIMER => {
            if wp.0 == 1 {
                poll_mouse();
                poll_visibility(hwnd);
                // 托盘左键/菜单事件一到就立刻安排一次轻量 tick，
                // 不必等下一秒的节拍（点击手感）。
                if crate::tray::Tray::has_pending() {
                    TICK.store(true, Ordering::Relaxed);
                }
            } else {
                // 2 号定时器：先跑轻量逻辑；对话框开着时这一拍还要重绘。
                TICK.store(true, Ordering::Relaxed);
                if FAST.load(Ordering::Relaxed) {
                    NEED.store(true, Ordering::Relaxed);
                }
            }
        }
        WM_DISPLAYCHANGE => {
            // 分辨率/缩放变了要重排。背景是自己画的，换壁纸不用管。
            RELAYOUT.store(true, Ordering::Relaxed);
        }
        WM_SETTINGCHANGE => {
            // 系统设置变化很多，只有深浅色主题跟我们有关。lParam 指向变更项名字
            // （如 "ImmersiveColorSet"）。用 PCWSTR 只读地取，不拷贝不信任长度。
            let changed = if lp.0 == 0 {
                String::new()
            } else {
                unsafe { windows::core::PCWSTR(lp.0 as *const u16).to_string() }
                    .unwrap_or_default()
            };
            if changed == "ImmersiveColorSet" {
                THEME.store(true, Ordering::Relaxed);
            } else {
                // 其它设置里也有一部分是缩放/字体相关，保留原来重排行为
                RELAYOUT.store(true, Ordering::Relaxed);
            }
        }
        // 「显示桌面」(Win+D) 会隐藏/最小化顶层窗口 —— 全部挡掉，日历要像壁纸一样留着。
        // 托盘里主动隐藏时 win::allow_hide() 为真，那时放行。
        WM_WINDOWPOSCHANGING => {
            // 编辑窗口要能被正常藏起来，别拦它
            if !crate::win::allow_hide()
                && !crate::win::is_editor(hwnd)
                && !crate::win::is_popup(hwnd)
                && lp.0 != 0
            {
                let pos = &mut *(lp.0 as *mut WINDOWPOS);
                pos.flags = SET_WINDOW_POS_FLAGS(pos.flags.0 & !SWP_HIDEWINDOW.0);
            }
        }
        WM_SYSCOMMAND => {
            // SC_MINIMIZE = 0xF020
            if (wp.0 & 0xFFF0) as u32 == 0xF020
                && !crate::win::allow_hide()
                && !crate::win::is_popup(hwnd)
            {
                return LRESULT(0);
            }
        }
        WM_SIZE => {
            // SIZE_MINIMIZED = 1
            if wp.0 == 1 && !crate::win::allow_hide() {
                let _ = PostMessageW(hwnd, WM_RESHOW, WPARAM(0), LPARAM(0));
            }
        }
        WM_SHOWWINDOW => {
            // wParam = FALSE 表示正在被隐藏
            if wp.0 == 0
                && !crate::win::allow_hide()
                && !crate::win::is_editor(hwnd)
                && !crate::win::is_popup(hwnd)
            {
                let _ = PostMessageW(hwnd, WM_RESHOW, WPARAM(0), LPARAM(0));
            }
        }
        WM_RESHOW => {
            // 不直接在 WM_SHOWWINDOW 里调 ShowWindow（会重入），延后一拍再拉回来
            if !crate::win::allow_hide()
                && !crate::win::user_hidden()
                && !crate::win::is_editor(hwnd)
                && !crate::win::is_popup(hwnd)
            {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                NEED.store(true, Ordering::Relaxed);
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            // 子窗口模式是自己 BitBlt 上去的，被遮挡/刷新后要重画一次
            NEED.store(true, Ordering::Relaxed);
            let _ = ValidateRect(hwnd, None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_CLOSE => {
            if crate::win::is_popup(hwnd) {
                // 顺序很重要：先 DestroyWindow，再记状态。
                // DestroyWindow 里会同步走 WM_DESTROY，那时 POPUP 句柄还在，
                // is_popup() 为真 → 不会走到 PostQuitMessage。
                // 反过来先 note_popup_closed()（它会把 POPUP 清 0）就会让
                // WM_DESTROY 认不出这是弹窗，直接 PostQuitMessage —— 关个设置窗口
                // 把整个程序带走。这个顺序不能动。
                let _ = DestroyWindow(hwnd);
                crate::win::note_popup_closed();
                return LRESULT(0);
            }
        }
        WM_DESTROY => {
            if crate::win::is_popup(hwnd) {
                // 自己 DestroyWindow 关的：不记状态，交给 close_popup 收尾
                return LRESULT(0);
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}
