//! 软件光栅化：把 egui 吐出来的三角形自己画进一块 BGRA 位图。
//! 没有 GPU、没有交换链，画完直接交给 UpdateLayeredWindow。
//!
//! 输出是 **预乘 alpha** 的 BGRA —— UpdateLayeredWindow 要的就是这个格式，
//! 所以混合公式写成 `dst = src*cov + dst*(1-cov)`，颜色分量必须跟着乘 cov。

/// 一张纹理。字形图集是纯 alpha 的（颜色来自顶点色），所以只存 1 字节/像素；
/// 2048×2048 的图集这样能从 16MB 降到 4MB —— 汉字的图集长得很快。
pub enum Texture {
    Alpha {
        w: usize,
        h: usize,
        px: Vec<u8>,
    },
    Rgba {
        w: usize,
        h: usize,
        px: Vec<[u8; 4]>,
    },
}

impl Texture {
    pub fn from_alpha(w: usize, h: usize, alpha: &[u8]) -> Self {
        let mut px = Vec::with_capacity(w * h);
        px.extend(alpha.iter().take(w * h).copied());
        px.resize(w * h, 0);
        Texture::Alpha { w, h, px }
    }

    pub fn from_rgba(w: usize, h: usize, pixels: &[[u8; 4]]) -> Self {
        let mut px = Vec::with_capacity(w * h);
        px.extend(pixels.iter().take(w * h).copied());
        while px.len() < w * h {
            px.push([255, 255, 255, 255]);
        }
        Texture::Rgba { w, h, px }
    }

    fn size(&self) -> (usize, usize) {
        match self {
            Texture::Alpha { w, h, .. } | Texture::Rgba { w, h, .. } => (*w, *h),
        }
    }

    /// 增量更新（egui 用到新汉字时会补传一小块字形）。
    pub fn patch_alpha(&mut self, x: usize, y: usize, w: usize, h: usize, alpha: &[u8]) {
        let (tw, th) = self.size();
        let Texture::Alpha { px, .. } = self else {
            return;
        };
        for row in 0..h {
            let dy = y + row;
            if dy >= th {
                break;
            }
            for col in 0..w {
                let dx = x + col;
                if dx >= tw {
                    break;
                }
                if let Some(v) = alpha.get(row * w + col) {
                    px[dy * tw + dx] = *v;
                }
            }
        }
    }

    pub fn patch_rgba(&mut self, x: usize, y: usize, w: usize, h: usize, pixels: &[[u8; 4]]) {
        let (tw, th) = self.size();
        let Texture::Rgba { px, .. } = self else {
            return;
        };
        for row in 0..h {
            let dy = y + row;
            if dy >= th {
                break;
            }
            for col in 0..w {
                let dx = x + col;
                if dx >= tw {
                    break;
                }
                if let Some(c) = pixels.get(row * w + col) {
                    px[dy * tw + dx] = *c;
                }
            }
        }
    }

    #[inline]
    fn texel(&self, x: usize, y: usize) -> [f32; 4] {
        match self {
            Texture::Alpha { w, px, .. } => match px.get(y * w + x) {
                // 白字：预乘之后 RGB 和 A 都等于这个 alpha
                Some(a) => {
                    let a = *a as f32;
                    [a, a, a, a]
                }
                None => [255.0; 4],
            },
            Texture::Rgba { w, px, .. } => match px.get(y * w + x) {
                Some(p) => [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32],
                None => [255.0; 4],
            },
        }
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let (tw, th) = self.size();
        if tw == 0 || th == 0 {
            return [255.0; 4];
        }
        let x = (u.clamp(0.0, 1.0) * tw as f32 - 0.5).max(0.0);
        let y = (v.clamp(0.0, 1.0) * th as f32 - 0.5).max(0.0);
        let x0 = (x.floor() as usize).min(tw - 1);
        let y0 = (y.floor() as usize).min(th - 1);
        let x1 = (x0 + 1).min(tw - 1);
        let y1 = (y0 + 1).min(th - 1);
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;

        let a = self.texel(x0, y0);
        let b = self.texel(x1, y0);
        let c = self.texel(x0, y1);
        let d = self.texel(x1, y1);

        let mut out = [0.0f32; 4];
        for i in 0..4 {
            let top = a[i] * (1.0 - fx) + b[i] * fx;
            let bot = c[i] * (1.0 - fx) + d[i] * fx;
            out[i] = top * (1.0 - fy) + bot * fy;
        }
        out
    }
}

#[derive(Clone, Copy)]
pub struct Vert {
    pub x: f32,
    pub y: f32,
    pub u: f32,
    pub v: f32,
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Vert {
    pub const ZERO: Vert = Vert {
        x: 0.0,
        y: 0.0,
        u: 0.0,
        v: 0.0,
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
}

pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Canvas {
    pub fn new(w: usize, h: usize) -> Self {
        Canvas {
            w,
            h,
            px: vec![0; w * h * 4],
        }
    }

    pub fn clear(&mut self) {
        self.px.fill(0);
    }

    /// 就地把自己画的背景合进画布：结果是一张不透明的 BGRA。
    ///
    /// 子窗口做不了逐像素透明（UpdateLayeredWindow 不支持子窗口），以前是靠
    /// 「抓一块屏幕当底」来冒充透明 —— 抓到什么就把什么烤进日历里，还白占
    /// 一整块整窗位图。现在底由我们自己给（上浅下深一点渐变），不依赖桌面。
    ///
    /// 就地做还有一个好处：不必再往 DIB 里拷一遍，直接就能 SetDIBitsToDevice 贴屏。
    pub fn compose_background(&mut self, top: [u8; 3], bottom: [u8; 3]) {
        if self.w == 0 || self.h == 0 {
            return;
        }
        let denom = (self.h - 1).max(1) as u32;
        let w = self.w;
        for y in 0..self.h {
            let t = (y as u32 * 255) / denom;
            let mut bg = [0u8; 3];
            for k in 0..3 {
                bg[k] = ((bottom[k] as u32 * (255 - t) + top[k] as u32 * t + 127) / 255) as u8;
            }
            // 按整像素处理：背景是整行一个色，绝大多数像素 alpha 只有 0 或 255，
            // 这两种情况直接整块写，省掉逐通道的乘加。
            let solid = [bg[0], bg[1], bg[2], 255];
            let row = y * w * 4;
            for px in self.px[row..row + w * 4].chunks_exact_mut(4) {
                match px[3] {
                    0 => px.copy_from_slice(&solid),
                    255 => {}
                    a => {
                        let inv = 255 - a as u32;
                        for k in 0..3 {
                            let v = px[k] as u32 + (bg[k] as u32 * inv + 127) / 255;
                            px[k] = v.min(255) as u8;
                        }
                        px[3] = 255;
                    }
                }
            }
        }
    }

    /// 画一个带纹理的三角形。clip 是 [x0, y0, x1, y1]，单位是像素。
    pub fn draw_tri(&mut self, tex: &Texture, v: &[Vert; 3], clip: [f32; 4]) {
        let (x0, y0) = (v[0].x, v[0].y);
        let (x1, y1) = (v[1].x, v[1].y);
        let (x2, y2) = (v[2].x, v[2].y);

        let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
        if !area.is_finite() || area.abs() < 1e-6 {
            return;
        }
        let sign = if area > 0.0 { 1.0 } else { -1.0 };
        let inv_area = sign / area;

        let cminx = clip[0].max(0.0);
        let cminy = clip[1].max(0.0);
        let cmaxx = clip[2].min(self.w as f32);
        let cmaxy = clip[3].min(self.h as f32);
        if cmaxx <= cminx || cmaxy <= cminy {
            return;
        }

        let minx = x0.min(x1).min(x2).max(cminx).floor() as i64;
        let maxx = x0.max(x1).max(x2).min(cmaxx).ceil() as i64;
        let miny = y0.min(y1).min(y2).max(cminy).floor() as i64;
        let maxy = y0.max(y1).max(y2).min(cmaxy).ceil() as i64;
        if maxx <= minx || maxy <= miny {
            return;
        }

        for py in miny..maxy {
            let sy = py as f32 + 0.5;
            let row = py as usize * self.w;
            for px in minx..maxx {
                let sx = px as f32 + 0.5;

                let w0 = ((x2 - x1) * (sy - y1) - (y2 - y1) * (sx - x1)) * sign;
                let w1 = ((x0 - x2) * (sy - y2) - (y0 - y2) * (sx - x2)) * sign;
                let w2 = ((x1 - x0) * (sy - y0) - (y1 - y0) * (sx - x0)) * sign;
                if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                    continue;
                }

                let b0 = w0 * inv_area;
                let b1 = w1 * inv_area;
                let b2 = w2 * inv_area;

                let ca = v[0].a * b0 + v[1].a * b1 + v[2].a * b2;
                if ca < 0.5 {
                    continue;
                }

                let u = v[0].u * b0 + v[1].u * b1 + v[2].u * b2;
                let vv = v[0].v * b0 + v[1].v * b1 + v[2].v * b2;
                let t = tex.sample(u, vv);

                let sa = ca * t[3] / 255.0;
                if sa < 0.5 {
                    continue;
                }

                // egui 的顶点色和字体图集都是预乘 alpha 的，
                // 直接相乘就是最终要送进 UpdateLayeredWindow 的预乘色。
                let cr = v[0].r * b0 + v[1].r * b1 + v[2].r * b2;
                let cg = v[0].g * b0 + v[1].g * b1 + v[2].g * b2;
                let cb = v[0].b * b0 + v[1].b * b1 + v[2].b * b2;

                let sr = cr * t[0] / 255.0;
                let sg = cg * t[1] / 255.0;
                let sb = cb * t[2] / 255.0;

                let i = (row + px as usize) * 4;
                let inv = 1.0 - sa / 255.0;
                let d = &mut self.px[i..i + 4];
                d[0] = (sb + d[0] as f32 * inv).min(255.0) as u8;
                d[1] = (sg + d[1] as f32 * inv).min(255.0) as u8;
                d[2] = (sr + d[2] as f32 * inv).min(255.0) as u8;
                d[3] = (sa + d[3] as f32 * inv).min(255.0) as u8;
            }
        }
    }
}
