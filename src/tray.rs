//! 托盘图标与右键菜单。
//!
//! 菜单只留「显示 / 隐藏 + 设置 + 退出」—— 同步、添加日历、节假日这些
//! 都挪进设置窗口了，托盘菜单里翻功能反而慢。

use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum Action {
    Toggle,
    Settings,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    toggle: MenuItem,
    settings: MenuItem,
    quit: MenuItem,
}

impl Tray {
    pub fn create() -> Option<Tray> {
        let menu = Menu::new();
        let toggle = MenuItem::new("显示 / 隐藏", true, None);
        let settings = MenuItem::new("设置…", true, None);
        let quit = MenuItem::new("退出", true, None);

        let _ = menu.append(&toggle);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&settings);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit);

        let icon = Icon::from_rgba(icon_rgba(32), 32, 32).ok()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // 左键只用于切换显示/隐藏，不要弹出菜单（菜单只留给右键）。
            // tray-icon 默认 menu_on_left_click=true，会把左键当成一次菜单呼出。
            .with_menu_on_left_click(false)
            .with_tooltip("wallcal · 桌面挂历")
            .with_icon(icon)
            .build()
            .ok()?;

        Some(Tray {
            _icon: tray,
            toggle,
            settings,
            quit,
        })
    }

    /// 窥视托盘是否有事件待处理（不消费）。16ms 输入轮询据此立刻安排一次
    /// 轻量 tick，避免左键点击要等下一秒的定时器节拍才响应。
    pub fn has_pending() -> bool {
        !TrayIconEvent::receiver().is_empty() || !MenuEvent::receiver().is_empty()
    }

    pub fn poll(&self) -> Option<Action> {
        // 托盘图标左键：单击和双击都切换显示/隐藏。
        // Windows 双击的事件序列是 Down、Up、DoubleClick、Up —— 只认 Left+Down
        // 就让两种手势各切换一次（DoubleClick 和 Up 都忽略），不需要防抖。
        let icon_rx = TrayIconEvent::receiver();
        while let Ok(ev) = icon_rx.try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Down,
                ..
            } = ev
            {
                return Some(Action::Toggle);
            }
        }

        let rx = MenuEvent::receiver();
        while let Ok(ev) = rx.try_recv() {
            if ev.id == *self.quit.id() {
                return Some(Action::Quit);
            }
            if ev.id == *self.toggle.id() {
                return Some(Action::Toggle);
            }
            if ev.id == *self.settings.id() {
                return Some(Action::Settings);
            }
        }
        None
    }
}

fn in_rrect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if x < x0 || x > x1 || y < y0 || y > y1 {
        return false;
    }
    let cx = if x < x0 + r {
        x0 + r
    } else if x > x1 - r {
        x1 - r
    } else {
        x
    };
    let cy = if y < y0 + r {
        y0 + r
    } else if y > y1 - r {
        y1 - r
    } else {
        y
    };
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

fn icon_rgba(size: u32) -> Vec<u8> {
    let n = size as i32;
    let mut buf = vec![0u8; (size * size * 4) as usize];
    let f = n as f32;
    let accent = (37u8, 99u8, 235u8);
    let head = (23u8, 74u8, 190u8);

    for y in 0..n {
        for x in 0..n {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            if !in_rrect(px, py, 1.5, 1.5, f - 1.5, f - 1.5, 6.0) {
                continue;
            }
            let (r, g, b) = if py < f * 0.34 { head } else { accent };
            let i = ((y * n + x) * 4) as usize;
            buf[i] = r;
            buf[i + 1] = g;
            buf[i + 2] = b;
            buf[i + 3] = 255;
        }
    }

    let dots = [
        (0.34f32, 0.52f32),
        (0.5, 0.52),
        (0.66, 0.52),
        (0.34, 0.72),
        (0.5, 0.72),
        (0.66, 0.72),
    ];
    for (dx, dy) in dots {
        let cx = (f * dx) as i32;
        let cy = (f * dy) as i32;
        for yy in (cy - 1)..=(cy + 1) {
            for xx in (cx - 1)..=(cx + 1) {
                if xx < 0 || yy < 0 || xx >= n || yy >= n {
                    continue;
                }
                let i = ((yy * n + xx) * 4) as usize;
                buf[i] = 255;
                buf[i + 1] = 255;
                buf[i + 2] = 255;
                buf[i + 3] = 255;
            }
        }
    }

    buf
}
