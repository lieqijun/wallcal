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

/// 空闲时的帧间隔（毫秒）。提醒检查内部还有 25 秒节流，跨天换日、同步到期
/// 都以分钟为单位，4 秒的粒度完全够，能省下大部分空闲重绘。
const IDLE_FRAME_MS: u32 = 4000;
/// 对话框开着时的帧间隔：要跟得上光标闪烁和输入回显
const BUSY_FRAME_MS: u32 = 250;

fn main() {
    win::init_process();
    install_panic_log();

    // 无窗口自测：只跑一次远端同步，把结果写日志就退出。
    // 放在单实例检查之前 —— 用户那份正在跑的时候也能用它验证书/网络。
    if std::env::var("WALLCAL_CALDAVTEST").is_ok() {
        caldav_selftest();
        return;
    }

    // 自测用：允许再起一份（用户自己那份正在跑时也要能截图/量耗时）。
    // 只给诊断用，正常启动不会设这个变量。
    let multi = std::env::var("WALLCAL_MULTI").is_ok();
    if !multi && !single_instance() {
        // 日志在这里是追加写：别把正在跑的那份的日志清掉
        win::log("已经有一份在跑了，本次退出");
        return;
    }

    win::reset_log();

    let g = win::geometry();
    // 先枚举桌面层，建窗时就要决定父窗口（建完再 SetParent 会打断分层表面）
    win::build_plans();
    let Some(hwnd) = win::create_layer(Some(input::wndproc)) else {
        win::log("窗口创建失败");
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
                win::log("Presenter 创建失败");
                return;
            }
        }
    };
    // 嵌入壁纸层放到 Shell 建好之后：要先用像素读回验证哪一层真的能显示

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
        first: true,
        frames: 0,
        verified: false,
        last_verify: std::time::Instant::now(),
        last_layer_check: std::time::Instant::now(),
    };

    shell.try_embed();
    shell.frame();
    if std::env::var("WALLCAL_SELFTEST").is_ok() {
        shell.selftest();
    }
    if std::env::var("WALLCAL_CLICKTEST").is_ok() {
        // 1.2 秒后在自己中间那格上合成一次双击：验证「双击 → 命中格子 → 打开日视图」
        // 这条链本身通不通，不碰真实鼠标、也不依赖窗口层级。
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1200));
            let g = win::geometry();
            let (cx, cy) = (g.width / 2, g.height / 2);
            win::log(&format!("clicktest: 合成双击 client=({},{})", cx, cy));
            input::inject_double(cx, cy);
        });
    }

    unsafe {
        SetTimer(hwnd, 1, 16, None);
        // 2 号定时器只驱动「后台节拍」（提醒、同步到期、跨天换日、状态刷新），
        // 不必每秒全量重绘一遍。空闲 4 秒一帧足够，重绘本身要走完
        // 排版 → 三角化 → 软件光栅化 → 混壁纸 → BitBlt 整条链路。
        SetTimer(hwnd, 2, IDLE_FRAME_MS, None);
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
    first: bool,
    frames: u32,
    verified: bool,
    last_verify: std::time::Instant,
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
            win::log("分层窗口缺 DIB，这一帧画不上");
            return false;
        }
        // 回到壁纸层：DIB（整窗一块位图）就用不上了，放掉
        if self.presenter.take().is_some() {
            win::log("回到壁纸层，DIB 已释放");
        }
        win::present_direct(target, &mut self.canvas, self.app.backdrop())
    }

    /// 壁纸层模式下每 1.5 秒确认一次「日历还在桌面上吗」。
    /// 桌面刷新 / 换壁纸 / Explorer 重建图标层都会让新浮现的 WorkerW 盖住我们，
    /// 表现就是「界面突然没了」。发现被盖住就重新插回图标层下方再重画。
    fn check_layer(&mut self) {
        if win::editing() || win::popup_open() || !win::is_embedded() {
            return;
        }
        let (px, py) = win::window_pos();
        let (cw, ch) = (self.canvas.w, self.canvas.h);
        let mut checked = 0;
        let mut bad = 0;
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
            if !desktop {
                continue;
            }
            checked += 1;
            let same = matches!(
                win::screen_pixel(sx, sy),
                Some([a, c, d]) if (a as i32 - r as i32).abs() <= 3
                    && (c as i32 - g as i32).abs() <= 3
                    && (d as i32 - b as i32).abs() <= 3
            );
            if !same {
                bad += 1;
            }
        }
        if checked > 0 && bad == checked && win::reassert_layer() {
            win::log(&format!("check_layer: 桌面没人露出来（{} 个点都不符），已重新插回", bad));
            input::request();
        }
    }

    fn frame(&mut self) {
        let t_frame = std::time::Instant::now();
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
        let t0 = std::time::Instant::now();
        let raw = input::build(w_pts, h_pts, self.ppp);
        self.app.screen = egui::Vec2::new(w_pts, h_pts);
        let ctx = self.ctx.clone();
        let out = ctx.run(raw, |c| self.app.update(c));
        let t_ui = t0.elapsed();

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

        let shape_n = out.shapes.len();
        let t1 = std::time::Instant::now();
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let t_tess = t1.elapsed();
        if self.first {
            win::log(&format!("shapes={} prims={}", shape_n, prims.len()));
        }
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

        if self.first {
            self.first = false;
            let inked = self.canvas.px.chunks_exact(4).filter(|p| p[3] > 8).count();
            let tris: usize = prims
                .iter()
                .map(|p| match &p.primitive {
                    Primitive::Mesh(m) => m.indices.len() / 3,
                    _ => 0,
                })
                .sum();
            win::log(&format!(
                "first frame: prims={} tris={} inked={}/{} textures={} bbox={:?}",
                prims.len(),
                tris,
                inked,
                self.canvas.w * self.canvas.h,
                self.textures.len(),
                ink_bbox(&self.canvas)
            ));
            win::log(&self.screen_vs_canvas());
            win::log(&ascii_map(&self.canvas));
        }

        let t_draw = t_frame.elapsed();
        // 壁纸层模式是就地合成的：合成完画布就全不透明了，
        // 所以呈现放在上面那些「内容覆盖率」诊断之后。
        let ok = self.present();
        if std::env::var_os("WALLCAL_PROF").is_some() {
            let total = t_frame.elapsed();
            if total.as_millis() >= 20 {
                win::log(&format!(
                    "prof: ui={}ms tess={}ms draw={}ms total={}ms shapes={}",
                    t_ui.as_millis(),
                    t_tess.as_millis(),
                    (t_draw - t_tess - t_ui).as_millis(),
                    total.as_millis(),
                    shape_n
                ));
            }
        }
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

        // 定期确认自己还在桌面上（桌面刷新会把我们盖掉）
        if self.last_layer_check.elapsed().as_millis() >= 1500 {
            self.last_layer_check = std::time::Instant::now();
            self.check_layer();
        }

        // 每 3 秒试一次：桌面一旦露出来就做真实可见性验证
        if !self.verified && self.last_verify.elapsed().as_secs() >= 3 {
            self.last_verify = std::time::Instant::now();
            self.verify_if_exposed();
        }

        let fast = self.app.busy();
        if fast != self.fast {
            self.fast = fast;
            unsafe {
                SetTimer(
                    self.hwnd,
                    2,
                    if fast { BUSY_FRAME_MS } else { IDLE_FRAME_MS },
                    None,
                );
            }
        }
        input::want_move_frames(fast);
        input::mark_frame();

        // 慢帧记一笔（1 秒最多一条）：切月卡顿、重绘变慢都能从这里看出来
        let ms = t_frame.elapsed().as_millis();
        if ms >= 25 {
            static LAST_SLOW: std::sync::OnceLock<std::sync::Mutex<std::time::Instant>> =
                std::sync::OnceLock::new();
            let m = LAST_SLOW.get_or_init(|| std::sync::Mutex::new(std::time::Instant::now()));
            if let Ok(mut last) = m.lock() {
                if last.elapsed().as_secs() >= 1 {
                    *last = std::time::Instant::now();
                    win::log(&format!("frame: {} ms", ms));
                }
            }
        }

        self.frames += 1;
        if self.frames == 3 && std::env::var("WALLCAL_DUMP").is_ok() {
            let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
            let p = format!("{}/wallcal/canvas.bmp", base.replace('\\', "/"));
            let ok = dump_canvas(&self.canvas, &p);
            win::log(&format!("dump: {} ok={}", p, ok));
        }
        if self.frames == 3 {
            // 头几帧过后字形图集、位图都分配完了，这时候把工作集还给系统。
            // 只是把页换出去，不是骗数字：后面真用到会自己换回来。
            win::trim_working_set();
        }
    }

    /// 窗口建好之后确认一下到底能不能看见。
    /// 只用顶层分层窗口：UpdateLayeredWindow 对子窗口直接返回 E_INVALIDARG，
    /// 所以挂进桌面当子窗口这条路走不通，Win+D 交给轮询兜底。
    fn try_embed(&mut self) {
        if self.probe() {
            win::log("顶层分层窗口模式（可见）");
        } else {
            win::log("顶层窗口模式下没读到记号，可能被别的窗口挡住了");
        }
    }

    /// 对比画布和屏幕上同一位置的像素，确认日历真的显示在桌面上。
    /// 只挑画布上不透明的点，否则比的是壁纸，没有意义。
    fn screen_vs_canvas(&self) -> String {
        let (px, py) = win::window_pos();
        let (cw, ch) = (self.canvas.w, self.canvas.h);
        let mut picks: Vec<(usize, usize)> = Vec::new();
        'outer: for gy in 0..6 {
            for gx in 0..6 {
                let (bx, by) = (gx * cw / 6, gy * ch / 6);
                let (ex, ey) = ((bx + cw / 6).min(cw), (by + ch / 6).min(ch));
                let mut hit = None;
                for y in by..ey {
                    for x in bx..ex {
                        if self.canvas.px.get((y * cw + x) * 4 + 3).copied().unwrap_or(0) > 200 {
                            hit = Some((x, y));
                            break;
                        }
                    }
                    if hit.is_some() {
                        break;
                    }
                }
                if let Some(p) = hit {
                    picks.push(p);
                }
                if picks.len() >= 6 {
                    break 'outer;
                }
            }
        }
        let mut s = String::from("screen-vs-canvas:");
        for (cx, cy) in picks {
            let i = (cy * cw + cx) * 4;
            let b = self.canvas.px.get(i).copied().unwrap_or(0);
            let g = self.canvas.px.get(i + 1).copied().unwrap_or(0);
            let r = self.canvas.px.get(i + 2).copied().unwrap_or(0);
            s.push_str(&format!(
                " ({},{})canvas={},{},{} screen={:?} top={}",
                cx,
                cy,
                r,
                g,
                b,
                win::screen_pixel(px + cx as i32, py + cy as i32),
                win::class_at(px + cx as i32, py + cy as i32)
            ));
        }
        s
    }

    /// 自测：自己按一次 Win+D，等桌面露出来，读屏幕像素验证，再按一次恢复。
    fn selftest(&mut self) {
        win::log("selftest: 模拟 Win+D");
        win::send_win_d();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        self.frame();
        win::log(&self.screen_vs_canvas());
        let dir = std::env::var("APPDATA").unwrap_or_default();
        win::screenshot_bmp(&format!("{}\\wallcal\\shot_desktop.bmp", dir));
        win::log("selftest: 恢复桌面");
        win::send_win_d();
        std::thread::sleep(std::time::Duration::from_millis(800));
        self.frame();
        win::screenshot_bmp(&format!("{}\\wallcal\\shot_normal.bmp", dir));
    }

    /// 画一块品红 → present → 从屏幕读回来，确认窗口真的显示在桌面上。
    fn probe(&mut self) -> bool {
        let w = self.canvas.w;
        self.canvas.clear();
        for y in 0..6usize {
            for x in 0..6usize {
                let i = (y * w + x) * 4;
                if i + 3 < self.canvas.px.len() {
                    self.canvas.px[i] = 255;
                    self.canvas.px[i + 1] = 0;
                    self.canvas.px[i + 2] = 255;
                    self.canvas.px[i + 3] = 255;
                }
            }
        }
        if !self.present() {
            win::log("probe: 呈现失败");
            return false;
        }
        let (px, py) = win::window_pos();
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if matches!(win::screen_pixel(px + 2, py + 2), Some([r, g, b]) if r > 150 && g < 80 && b > 150)
            {
                return true;
            }
        }
        win::log(&format!(
            "probe: pixel({},{})={:?} 最顶层窗口={}",
            px + 2,
            py + 2,
            win::screen_pixel(px + 2, py + 2),
            win::class_at(px + 2, py + 2)
        ));
        false
    }

    /// 桌面上没有别的窗口挡着时，做一次真实的可见性验证（画布 vs 屏幕像素）。
    /// 有窗口盖住时读到的只是那个窗口，验证没有意义，等下一次。
    fn verify_if_exposed(&mut self) {
        if self.verified {
            return;
        }
        let (px, py) = win::window_pos();
        let (cw, ch) = (self.canvas.w, self.canvas.h);
        let mut checked = 0;
        let mut bad = 0;
        'outer: for gy in 1..5 {
            for gx in 1..5 {
                let (bx, by) = (gx * cw / 5, gy * ch / 5);
                let (ex, ey) = ((bx + cw / 5).min(cw), (by + ch / 5).min(ch));
                let mut hit = None;
                for y in by..ey {
                    for x in bx..ex {
                        let i = (y * cw + x) * 4;
                        if self.canvas.px.get(i + 3).copied().unwrap_or(0) > 240 {
                            hit = Some((x, y));
                            break;
                        }
                    }
                    if hit.is_some() {
                        break;
                    }
                }
                let Some((x, y)) = hit else { continue };
                let sx = px + x as i32;
                let sy = py + y as i32;
                let top = win::class_at(sx, sy);
                let exposed = top.ends_with("(self)")
                    || matches!(
                        top.as_str(),
                        "Progman" | "WorkerW" | "SHELLDLL_DefView" | "SysListView32"
                    );
                if !exposed {
                    continue;
                }
                let i = (y * cw + x) * 4;
                let c = [
                    self.canvas.px[i + 2],
                    self.canvas.px[i + 1],
                    self.canvas.px[i],
                ];
                let got = win::screen_pixel(sx, sy);
                let near = match got {
                    Some(s) => {
                        (s[0] as i32 - c[0] as i32).abs() <= 24
                            && (s[1] as i32 - c[1] as i32).abs() <= 24
                            && (s[2] as i32 - c[2] as i32).abs() <= 24
                    }
                    None => false,
                };
                if !near {
                    bad += 1;
                }
                checked += 1;
                win::log(&format!(
                    "verify: ({},{}) canvas={:?} screen={:?} top={} ok={}",
                    x, y, c, got, top, near
                ));
                if checked >= 3 {
                    break 'outer;
                }
            }
        }
        if checked > 0 {
            self.verified = true;
            win::log(&format!(
                "verify 结论: 采样 {} 个点，不符 {} 个 → {}",
                checked,
                bad,
                if bad == 0 { "日历确实显示在桌面上" } else { "画出来了但屏幕上看不到" }
            ));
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

fn install_panic_log() {
    std::panic::set_hook(Box::new(|info| {
        let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
        let dir = std::path::PathBuf::from(base).join("wallcal");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("panic.log"), format!("{}\n", info));
    }));
}

/// `WALLCAL_CALDAVTEST=1`：不建窗口，只对每个远端日历跑一次同步，
/// 结果（条数或具体错误）写进 layer.log 后退出。调 CalDAV / 证书时用它，
/// 不用在界面上点，也不受「单实例」限制。
fn caldav_selftest() {
    let store = store::Store::load();
    let cert = store.settings.caldav_cert.clone();
    win::log(&format!(
        "caldav 自测开始：证书指纹={} 日历 {} 个",
        if cert.trim().is_empty() {
            "（未设置）"
        } else {
            cert.trim()
        },
        store.calendars.len()
    ));
    for cal in store.calendars.iter().filter(|c| c.is_remote()) {
        win::log(&format!(
            "caldav 自测：{} [{}] {}",
            cal.name, cal.kind, cal.url
        ));
        let r = if cal.is_ics() {
            caldav::fetch_text(&cal.url, &cal.username, &cal.password, &cert)
                .map(|t| format!("ICS {} 字节", t.len()))
        } else {
            caldav::list(cal, &cert).map(|items| format!("拉到 {} 条事件", items.len()))
        };
        match r {
            Ok(s) => win::log(&format!("caldav 自测结果：{} -> {}", cal.name, s)),
            Err(e) => win::log(&format!("caldav 自测结果：{} -> 失败：{}", cal.name, e)),
        }
    }
    win::log("caldav 自测结束");
}

/// 把画布的 alpha 抽稀成 ASCII，方便在没有截图的情况下判断到底画在哪。
/// 有像素区域的包围盒，用来判断内容是否铺满了整个画布
fn ink_bbox(c: &Canvas) -> (usize, usize, usize, usize) {
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for y in 0..c.h {
        for x in 0..c.w {
            if c.px.get((y * c.w + x) * 4 + 3).copied().unwrap_or(0) > 8 {
                if x < x0 {
                    x0 = x;
                }
                if y < y0 {
                    y0 = y;
                }
                if x > x1 {
                    x1 = x;
                }
                if y > y1 {
                    y1 = y;
                }
            }
        }
    }
    if x0 == usize::MAX {
        (0, 0, 0, 0)
    } else {
        (x0, y0, x1, y1)
    }
}

/// 把画布存成 32bpp 自顶向下的 BMP。
/// 自测用：屏幕被别的窗口挡着时，这是唯一能看清「到底画成什么样」的办法。
fn dump_canvas(c: &Canvas, path: &str) -> bool {
    let hdr = 54usize;
    let body = c.w * c.h * 4;
    let mut out = Vec::with_capacity(hdr + body);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((hdr + body) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(hdr as u32).to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(c.w as i32).to_le_bytes());
    out.extend_from_slice(&(-(c.h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(body as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&c.px);
    std::fs::write(path, out).is_ok()
}

fn ascii_map(c: &Canvas) -> String {
    let cols = 78usize;
    let rows = 44usize;
    let mut out = String::from("canvas:");
    for r in 0..rows {
        out.push('\n');
        let y0 = r * c.h / rows;
        let y1 = ((r + 1) * c.h / rows).max(y0 + 1).min(c.h);
        for col in 0..cols {
            let x0 = col * c.w / cols;
            let x1 = ((col + 1) * c.w / cols).max(x0 + 1).min(c.w);
            // 取块内最大 alpha，否则 0.5px 细线和文字会被单点采样漏掉
            let mut best = 0u8;
            for y in y0..y1 {
                let row = y * c.w;
                for x in x0..x1 {
                    if let Some(a) = c.px.get((row + x) * 4 + 3) {
                        if *a > best {
                            best = *a;
                        }
                    }
                }
            }
            out.push(if best > 24 { '#' } else { '.' });
        }
    }
    out
}
