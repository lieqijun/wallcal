#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod caldav;
mod cert;
mod httpc;
mod ics;
mod input;
mod lunar;
mod notify;
mod render;
mod store;
mod sync;
mod tray;
mod win;

use std::collections::HashMap;

use egui::epaint::{ImageData, ImageDelta, Primitive};
use egui::{Context, TextureId};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::*;

use render::{Canvas, Texture, Vert};

/// 空闲时的「逻辑节拍」间隔（毫秒）。只跑托盘/同步/提醒/主题/可见性这类
/// 轻量检查，不跑 egui 排版和软件光栅化；画面没变化就不请求重绘。
const IDLE_TICK_MS: u32 = 1000;
/// 对话框开着时的重绘间隔：要跟得上光标闪烁和输入回显
const BUSY_FRAME_MS: u32 = 250;

fn main() {
    win::init_process();

    if !single_instance() {
        return;
    }

    let g = win::geometry();
    // 先枚举桌面层，建窗时就要决定父窗口（建完再 SetParent 会打断分层表面）
    win::build_plans();
    let Some(hwnd) = win::create_layer(Some(input::wndproc)) else {
        return;
    };
    // 壁纸层（子窗口）模式：画布合成好直接 SetDIBitsToDevice 贴屏，不需要 DIB 和内存 DC。
    // 顶层窗口模式才要 DIB（UpdateLayeredWindow 只认 DIB 里的预乘 alpha）。
    let presenter = if win::child_mode() {
        None
    } else {
        match win::Presenter::new(g.width, g.height) {
            Some(p) => Some(p),
            None => {
                return;
            }
        }
    };

    win::set_target(g.x, g.y, g.width, g.height);
    let ppp = win::dpi_scale();
    let canvas = Canvas::new(g.width as usize, g.height as usize);
    let ctx = Context::default();
    // 不用 ctx.set_pixels_per_point()：那会触发 egui 的缩放补偿，把 screen_rect
    // 改成「上一帧的 rect × 缩放比」。ppp 通过 RawInput 的 viewport 上报。
    let app = app::WallcalApp::new(&ctx);

    let mut shell = Shell {
        ctx,
        app,
        canvas,
        presenter,
        textures: HashMap::new(),
        ppp,
        hwnd,
        fast: false,
        fell_back: false,
        frames: 0,
        last_layer_check: std::time::Instant::now(),
    };

    shell.frame();

    unsafe {
        SetTimer(hwnd, 1, 16, None);
        // 2 号定时器只驱动轻量逻辑节拍（托盘、同步结果、提醒、主题、可见性兜底、
        // 跨天存盘）。它不再直接请求重绘：画面真变了才由 app 自己 request。
        // 重绘整条链路（排版 → 三角化 → 软件光栅化 → 贴屏）只在该画时才跑。
        SetTimer(hwnd, 2, IDLE_TICK_MS, None);
    }

    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if r.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if input::take_tick() {
            shell.tick();
        }
        if input::take_relayout() {
            shell.relayout();
        }
        if input::take_need() {
            shell.frame();
        }
    }

    shell.app.shutdown();
}

struct Shell {
    ctx: Context,
    app: app::WallcalApp,
    canvas: Canvas,
    /// 只有顶层窗口模式才需要（UpdateLayeredWindow 要 DIB）。
    /// 壁纸层模式用 SetDIBitsToDevice 直接贴画布，省掉一整块整窗位图。
    presenter: Option<win::Presenter>,
    textures: HashMap<TextureId, Texture>,
    ppp: f32,
    hwnd: HWND,
    fast: bool,
    fell_back: bool,
    frames: u32,
    last_layer_check: std::time::Instant,
}

impl Shell {
    /// 呈现一帧。
    ///
    /// 分层窗口（顶层窗口 / 日编辑窗口，都是 WS_EX_LAYERED）**只能**用
    /// UpdateLayeredWindow 画：GDI 往分层窗口上贴像素是完全没有效果的（会变成
    /// 一个全透明的空窗口 —— 双击日期「没反应」就是这么来的）。
    /// 壁纸层子窗口则反过来，用 SetDIBitsToDevice 直接把画布贴上去。
    fn present(&mut self) -> bool {
        // 设置窗口：普通窗口，把画布左上角那块用 GDI 直接贴进客户区
        if let Some((pw, ph)) = win::popup_size() {
            if let Some(hwnd) = win::popup_hwnd() {
                return win::present_region(hwnd, &self.canvas, 0, 0, pw as usize, ph as usize);
            }
            return false;
        }

        let target = win::active_hwnd().unwrap_or(self.hwnd);
        if !win::is_embedded() {
            // 分层窗口要 DIB：用到才建（编辑/顶层模式），不编辑的时候不占这块钱
            if self.presenter.is_none() {
                self.presenter = win::Presenter::new(self.canvas.w as i32, self.canvas.h as i32);
            }
            if let Some(p) = self.presenter.as_ref() {
                return p.present(target, &self.canvas);
            }
            return false;
        }
        // 回到壁纸层：DIB（整窗一块位图）就用不上了，放掉
        self.presenter.take();
        win::present_direct(target, &mut self.canvas, self.app.backdrop())
    }

    /// 壁纸层模式下每 1.5 秒确认一次「日历还在桌面上吗」。
    /// 桌面刷新 / 换壁纸 / Explorer 重建图标层都会让新浮现的 WorkerW 盖住我们，
    /// 表现就是「界面突然没了」。发现被盖住就重新插回图标层下方再重画。
    ///
    /// 判断必须用屏幕像素：图标层正常浮在日历上方时，采样点读到的是日历像素；
    /// 只有当屏幕像素≠画布像素，才说明日历真被盖住。单看窗口类名区分不了这两种状态
    /// （刷新前后采样点都可能落在 WorkerW/SysListView32 上），所以这里回到像素比对，
    /// 但把三个点的 GetDC 合并成一次，降低开销。
    fn check_layer(&mut self) {
        // 用户主动隐藏时，「桌面上没有日历」是预期状态，不能当成被盖住
        // 而 reassert_layer 把它重新显示出来（否则托盘的隐藏会过一两秒自动复活）。
        if win::user_hidden() || win::editing() || win::popup_open() || !win::is_embedded() {
            return;
        }
        let (px, py) = win::window_pos();
        let (cw, ch) = (self.canvas.w, self.canvas.h);
        let mut samples: Vec<(i32, i32, u8, u8, u8)> = Vec::new();
        for (fx, fy) in [(0.25f32, 0.30f32), (0.5, 0.55), (0.75, 0.75)] {
            let cx = (cw as f32 * fx) as usize;
            let cy = (ch as f32 * fy) as usize;
            let i = (cy * cw + cx) * 4;
            let (Some(r), Some(g), Some(b)) = (
                self.canvas.px.get(i).copied(),
                self.canvas.px.get(i + 1).copied(),
                self.canvas.px.get(i + 2).copied(),
            ) else {
                continue;
            };
            let (sx, sy) = (px + cx as i32, py + cy as i32);
            // 被别的程序窗口挡着就不归我们管（那是用户自己的窗口）
            let top = win::class_at(sx, sy);
            let desktop = top.ends_with("(self)")
                || matches!(
                    top.as_str(),
                    "SysListView32" | "SHELLDLL_DefView" | "Progman" | "WorkerW"
                );
            if desktop {
                samples.push((sx, sy, r, g, b));
            }
        }
        if samples.is_empty() {
            return;
        }
        let pts: Vec<(i32, i32)> = samples.iter().map(|(x, y, _, _, _)| (*x, *y)).collect();
        let screen = win::screen_pixels(&pts);
        let mut checked = 0;
        let mut bad = 0;
        for (n, (_, _, r, g, b)) in samples.iter().enumerate() {
            let same = matches!(
                screen.get(n).and_then(|v| *v),
                Some([a, c, d]) if (a as i32 - *r as i32).abs() <= 3
                    && (c as i32 - *g as i32).abs() <= 3
                    && (d as i32 - *b as i32).abs() <= 3
            );
            checked += 1;
            if !same {
                bad += 1;
            }
        }
        if checked > 0 && bad == checked && win::reassert_layer() {
            input::request();
        }
    }

    /// 轻量逻辑节拍：不跑 egui、不光栅化、不贴屏。
    /// 只有状态真的变了，app 才会 request() 一帧重绘。
    fn tick(&mut self) {
        let ctx = self.ctx.clone();
        self.app.tick(&ctx);
        // 定期确认自己还在桌面上（桌面刷新会把我们盖掉）。
        // 放在节拍里而不是每帧：校验要读屏幕像素，没必要跟着重绘走。
        if self.last_layer_check.elapsed().as_millis() >= 1500 {
            self.last_layer_check = std::time::Instant::now();
            self.check_layer();
        }
    }

    fn frame(&mut self) {
        // 设置窗口可能被拖动过，客户区原点每帧重新取一次
        if win::popup_open() {
            win::sync_popup_target();
        }
        // 弹窗打开时，这一帧画的是设置面板：逻辑尺寸按弹窗算
        let (w_pts, h_pts) = match win::popup_size() {
            Some((pw, ph)) => (pw as f32 / self.ppp, ph as f32 / self.ppp),
            None => (
                self.canvas.w as f32 / self.ppp,
                self.canvas.h as f32 / self.ppp,
            ),
        };
        let raw = input::build(w_pts, h_pts, self.ppp);
        self.app.screen = egui::Vec2::new(w_pts, h_pts);
        let ctx = self.ctx.clone();
        let out = ctx.run(raw, |c| self.app.update(c));

        // 复制 / 剪切：egui 只把要复制的文本放进 platform_output，写进系统剪贴板得我们来。
        // 不接这一段的话，设置里 Ctrl+C 看着像没反应（选中高亮有，剪贴板里是空的）。
        if !out.platform_output.copied_text.is_empty() {
            win::set_clipboard_text(&out.platform_output.copied_text);
        }

        for (id, delta) in &out.textures_delta.set {
            self.upload(*id, delta);
        }
        for id in &out.textures_delta.free {
            self.textures.remove(id);
        }

        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        self.canvas.clear();

        let ppp = self.ppp;
        for p in &prims {
            let Primitive::Mesh(mesh) = &p.primitive else {
                continue;
            };
            let Some(tex) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let clip = [
                p.clip_rect.min.x * ppp,
                p.clip_rect.min.y * ppp,
                p.clip_rect.max.x * ppp,
                p.clip_rect.max.y * ppp,
            ];
            for tri in mesh.indices.chunks_exact(3) {
                let mut v = [Vert::ZERO; 3];
                for k in 0..3 {
                    let idx = tri[k] as usize;
                    let Some(src) = mesh.vertices.get(idx) else {
                        continue;
                    };
                    v[k] = Vert {
                        x: src.pos.x * ppp,
                        y: src.pos.y * ppp,
                        u: src.uv.x,
                        v: src.uv.y,
                        r: src.color.r() as f32,
                        g: src.color.g() as f32,
                        b: src.color.b() as f32,
                        a: src.color.a() as f32,
                    };
                }
                self.canvas.draw_tri(tex, &v, clip);
            }
        }

        // 壁纸层模式是就地合成的：合成完画布就全不透明了。
        let ok = self.present();
        // 已经挂进壁纸层时，一次贴屏失败绝不能退回顶层窗口 —— fallback_topmost 会
        // SetParent(NULL) + HWND_TOP，之后日历就永久浮在所有窗口上面（盖着资源管理器、
        // 还吃掉点击）。下一帧重画就行。
        if !ok && !self.fell_back && !win::is_embedded() {
            self.fell_back = true;
            win::fallback_topmost();
            if self.presenter.is_none() {
                // 退回顶层窗口就得靠 UpdateLayeredWindow，这时候才需要 DIB
                self.presenter = win::Presenter::new(self.canvas.w as i32, self.canvas.h as i32);
            }
            self.present();
        }

        let fast = self.app.busy();
        if fast != self.fast {
            self.fast = fast;
            input::set_fast(fast);
            unsafe {
                SetTimer(
                    self.hwnd,
                    2,
                    if fast { BUSY_FRAME_MS } else { IDLE_TICK_MS },
                    None,
                );
            }
        }
        input::want_move_frames(fast);
        input::mark_frame();

        self.frames += 1;
        if self.frames == 3 {
            // 头几帧过后字形图集、位图都分配完了，这时候把工作集还给系统。
            // 只是把页换出去，不是骗数字：后面真用到会自己换回来。
            win::trim_working_set();
        }
    }

    fn upload(&mut self, id: TextureId, delta: &ImageDelta) {
        match &delta.image {
            // 字形图集：纯 alpha，颜色由顶点色给。按 1 字节/像素存。
            ImageData::Font(f) => {
                let a: Vec<u8> = f
                    .pixels
                    .iter()
                    .map(|&v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
                    .collect();
                let (w, h) = (f.size[0], f.size[1]);
                match delta.pos {
                    None => {
                        self.textures
                            .insert(id, Texture::from_alpha(w, h, &a));
                    }
                    Some(pos) => {
                        if let Some(tex) = self.textures.get_mut(&id) {
                            tex.patch_alpha(pos[0], pos[1], w, h, &a);
                        }
                    }
                }
            }
            ImageData::Color(c) => {
                let px: Vec<[u8; 4]> = c.pixels.iter().map(|p| p.to_array()).collect();
                let (w, h) = (c.size[0], c.size[1]);
                match delta.pos {
                    None => {
                        self.textures.insert(id, Texture::from_rgba(w, h, &px));
                    }
                    Some(pos) => {
                        if let Some(tex) = self.textures.get_mut(&id) {
                            tex.patch_rgba(pos[0], pos[1], w, h, &px);
                        }
                    }
                }
            }
        }
    }

    fn relayout(&mut self) {
        let g = win::geometry();
        if self.canvas.w == g.width as usize && self.canvas.h == g.height as usize {
            win::relayout();
            return;
        }
        self.canvas = Canvas::new(g.width as usize, g.height as usize);
        // DIB 只有顶层窗口模式才有；壁纸层模式重建画布就够，别为它再分一块整窗位图。
        if self.presenter.is_some() {
            self.presenter = win::Presenter::new(g.width, g.height);
        }
        self.ppp = win::dpi_scale();
        win::relayout();
        input::request();
    }
}

/// 只允许跑一份。两份会去抢同一块壁纸层，画面互相盖住，托盘里也会出现两个图标。
/// 用命名互斥体（不用窗口查找：我们的窗口是 Progman 的子窗口，FindWindow 找不到）。
fn single_instance() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    unsafe {
        // 句柄故意不关：进程退出时系统自动回收，留着它才是「单实例」的凭据
        match CreateMutexW(None, true, w!("Local\\wallcal-single-instance")) {
            Ok(_) => GetLastError() != ERROR_ALREADY_EXISTS,
            // 互斥体建不出来就别拦着用户用
            Err(_) => true,
        }
    }
}
