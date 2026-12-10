//! RGBA frames and the pixel loops that draw them.

use rayon::prelude::*;

/// An 8-bit RGBA image with straight (not premultiplied) alpha.
#[derive(Clone, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame({}x{})", self.width, self.height)
    }
}

/// A rectangle in pixels, with fractional edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PxRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PxRect {
    pub fn intersect(&self, o: &PxRect) -> PxRect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        PxRect { x: x0, y: y0, w: (x1 - x0).max(0.0), h: (y1 - y0).max(0.0) }
    }
}

impl Frame {
    pub fn new(width: u32, height: u32) -> Self {
        Frame { width, height, data: vec![0; width as usize * height as usize * 4] }
    }

    pub fn solid(width: u32, height: u32, rgba: u32) -> Self {
        let mut f = Frame::new(width, height);
        f.fill(rgba);
        f
    }

    pub fn from_rgba(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        (data.len() == width as usize * height as usize * 4).then_some(Frame { width, height, data })
    }

    pub fn fill(&mut self, rgba: u32) {
        let px = rgba.to_be_bytes();
        for c in self.data.chunks_exact_mut(4) {
            c.copy_from_slice(&px);
        }
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [self.data[i], self.data[i + 1], self.data[i + 2], self.data[i + 3]]
    }

    pub fn bounds(&self) -> PxRect {
        PxRect { x: 0.0, y: 0.0, w: self.width as f32, h: self.height as f32 }
    }

    /// Draw `src` (the part given by `src_rect`, in source pixels) scaled into
    /// `dst` (in this frame's pixels), clipped to `clip`, blended over what is
    /// already here with `opacity`. Bilinear filtering on premultiplied colour
    /// so transparent edges do not bleed dark fringes.
    pub fn draw_scaled(&mut self, src: &Frame, src_rect: PxRect, dst: PxRect, clip: PxRect, opacity: f32) {
        if src.width == 0 || src.height == 0 || dst.w <= 0.0 || dst.h <= 0.0 || src_rect.w <= 0.0 || src_rect.h <= 0.0 {
            return;
        }
        let op = (opacity.clamp(0.0, 1.0) * 256.0).round() as u32;
        if op == 0 {
            return;
        }
        let area = dst.intersect(&clip).intersect(&self.bounds());
        let x0 = area.x.floor().max(0.0) as u32;
        let y0 = area.y.floor().max(0.0) as u32;
        let x1 = ((area.x + area.w).ceil() as u32).min(self.width);
        let y1 = ((area.y + area.h).ceil() as u32).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        // Pixel-exact fast path: same size, integer position, no partial edges.
        let exact = (src_rect.w - dst.w).abs() < 1e-3
            && (src_rect.h - dst.h).abs() < 1e-3
            && dst.x.fract() == 0.0
            && dst.y.fract() == 0.0
            && src_rect.x.fract() == 0.0
            && src_rect.y.fract() == 0.0;

        let sx_scale = src_rect.w / dst.w;
        let sy_scale = src_rect.h / dst.h;
        // Sampling limits inside the source (keep inside the crop).
        let lim_x0 = src_rect.x.max(0.0);
        let lim_y0 = src_rect.y.max(0.0);
        let lim_x1 = (src_rect.x + src_rect.w).min(src.width as f32) - 1.0;
        let lim_y1 = (src_rect.y + src_rect.h).min(src.height as f32) - 1.0;
        if lim_x1 < lim_x0 || lim_y1 < lim_y0 {
            return;
        }
        let width = self.width as usize;
        let sw = src.width as usize;

        self.data
            .par_chunks_mut(width * 4)
            .enumerate()
            .skip(y0 as usize)
            .take((y1 - y0) as usize)
            .for_each(|(y, row)| {
                if exact {
                    let sy = (src_rect.y as i64 + (y as i64 - dst.y as i64)) as usize;
                    if sy >= src.height as usize {
                        return;
                    }
                    for x in x0..x1 {
                        let sx = (src_rect.x as i64 + (x as i64 - dst.x as i64)) as usize;
                        if sx >= sw {
                            continue;
                        }
                        let si = (sy * sw + sx) * 4;
                        let s = [src.data[si], src.data[si + 1], src.data[si + 2], src.data[si + 3]];
                        blend_px(&mut row[x as usize * 4..x as usize * 4 + 4], s, op);
                    }
                    return;
                }
                let fy = ((y as f32 + 0.5 - dst.y) * sy_scale + src_rect.y - 0.5).clamp(lim_y0, lim_y1);
                let sy0 = fy.floor() as usize;
                let sy1 = (sy0 + 1).min(lim_y1 as usize);
                let wy = ((fy - sy0 as f32) * 256.0) as u32;
                for x in x0..x1 {
                    let fx = ((x as f32 + 0.5 - dst.x) * sx_scale + src_rect.x - 0.5).clamp(lim_x0, lim_x1);
                    let sx0 = fx.floor() as usize;
                    let sx1 = (sx0 + 1).min(lim_x1 as usize);
                    let wx = ((fx - sx0 as f32) * 256.0) as u32;
                    let s = bilinear(&src.data, sw, sx0, sx1, sy0, sy1, wx, wy);
                    blend_px(&mut row[x as usize * 4..x as usize * 4 + 4], s, op);
                }
            });
    }

    /// Cross-fade: self = a * (1 - t) + b * t.
    pub fn mix_of(&mut self, a: &Frame, b: &Frame, t: f32) {
        assert!(a.data.len() == b.data.len() && a.data.len() == self.data.len());
        let t = (t.clamp(0.0, 1.0) * 256.0) as u32;
        self.data
            .par_chunks_mut(64 * 1024)
            .zip(a.data.par_chunks(64 * 1024).zip(b.data.par_chunks(64 * 1024)))
            .for_each(|(o, (a, b))| {
                for i in 0..o.len() {
                    o[i] = ((a[i] as u32 * (256 - t) + b[i] as u32 * t) >> 8) as u8;
                }
            });
    }

    /// Half-size copy (2x2 box filter), used for on-screen monitors.
    pub fn half(&self) -> Frame {
        let w = (self.width / 2).max(1);
        let h = (self.height / 2).max(1);
        let mut out = Frame::new(w, h);
        let sw = self.width as usize;
        out.data.par_chunks_mut(w as usize * 4).enumerate().for_each(|(y, row)| {
            let sy0 = (y * 2).min(self.height as usize - 1);
            let sy1 = (y * 2 + 1).min(self.height as usize - 1);
            for x in 0..w as usize {
                let sx0 = (x * 2).min(sw - 1);
                let sx1 = (x * 2 + 1).min(sw - 1);
                for c in 0..4 {
                    let s = self.data[(sy0 * sw + sx0) * 4 + c] as u32
                        + self.data[(sy0 * sw + sx1) * 4 + c] as u32
                        + self.data[(sy1 * sw + sx0) * 4 + c] as u32
                        + self.data[(sy1 * sw + sx1) * 4 + c] as u32;
                    row[x * 4 + c] = ((s + 2) / 4) as u8;
                }
            }
        });
        out
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn bilinear(d: &[u8], sw: usize, x0: usize, x1: usize, y0: usize, y1: usize, wx: u32, wy: u32) -> [u8; 4] {
    let p = |x: usize, y: usize| {
        let i = (y * sw + x) * 4;
        [d[i] as u32, d[i + 1] as u32, d[i + 2] as u32, d[i + 3] as u32]
    };
    let (a, b, c, e) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
    let w = [(256 - wx) * (256 - wy), wx * (256 - wy), (256 - wx) * wy, wx * wy];
    let px = [a, b, c, e];
    let mut alpha = 0u64;
    let mut col = [0u64; 3];
    for k in 0..4 {
        let wa = w[k] as u64 * px[k][3] as u64;
        alpha += wa;
        for ch in 0..3 {
            col[ch] += wa * px[k][ch] as u64;
        }
    }
    if alpha == 0 {
        return [0, 0, 0, 0];
    }
    [
        (col[0] / alpha) as u8,
        (col[1] / alpha) as u8,
        (col[2] / alpha) as u8,
        ((alpha + 32768) >> 16) as u8,
    ]
}

/// Source-over blend of a straight-alpha pixel, with extra opacity `op` in 0..=256.
#[inline]
fn blend_px(dst: &mut [u8], s: [u8; 4], op: u32) {
    let sa = (s[3] as u32 * op) >> 8;
    if sa == 0 {
        return;
    }
    if sa >= 255 {
        dst[..3].copy_from_slice(&s[..3]);
        dst[3] = 255;
        return;
    }
    let da = dst[3] as u32;
    let inv = 255 - sa;
    let out_a = sa + (da * inv + 127) / 255;
    if out_a == 0 {
        return;
    }
    for c in 0..3 {
        let v = (s[c] as u32 * sa * 255 + dst[c] as u32 * da * inv) / (out_a * 255);
        dst[c] = v.min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_copy() {
        let src = Frame::solid(4, 4, 0xFF0000FF);
        let mut dst = Frame::solid(8, 8, 0x000000FF);
        dst.draw_scaled(&src, src.bounds(), PxRect { x: 2.0, y: 2.0, w: 4.0, h: 4.0 }, dst.bounds(), 1.0);
        assert_eq!(dst.pixel(2, 2), [255, 0, 0, 255]);
        assert_eq!(dst.pixel(5, 5), [255, 0, 0, 255]);
        assert_eq!(dst.pixel(1, 1), [0, 0, 0, 255]);
        assert_eq!(dst.pixel(6, 6), [0, 0, 0, 255]);
    }

    #[test]
    fn scaled_up_and_clipped() {
        let src = Frame::solid(2, 2, 0x00FF00FF);
        let mut dst = Frame::solid(10, 10, 0x000000FF);
        let clip = PxRect { x: 0.0, y: 0.0, w: 5.0, h: 10.0 };
        dst.draw_scaled(&src, src.bounds(), dst.bounds(), clip, 1.0);
        assert_eq!(dst.pixel(4, 9), [0, 255, 0, 255]);
        assert_eq!(dst.pixel(5, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn half_opacity_blends() {
        let src = Frame::solid(1, 1, 0xFFFFFFFF);
        let mut dst = Frame::solid(1, 1, 0x000000FF);
        dst.draw_scaled(&src, src.bounds(), dst.bounds(), dst.bounds(), 0.5);
        let p = dst.pixel(0, 0);
        assert!((126..=129).contains(&p[0]), "{p:?}");
        assert_eq!(p[3], 255);
    }

    #[test]
    fn transparent_source_leaves_destination() {
        let src = Frame::solid(3, 3, 0xFF000000);
        let mut dst = Frame::solid(3, 3, 0x0000FFFF);
        dst.draw_scaled(&src, src.bounds(), dst.bounds(), dst.bounds(), 1.0);
        assert_eq!(dst.pixel(1, 1), [0, 0, 255, 255]);
    }

    #[test]
    fn crop_samples_only_inside() {
        // Left half red, right half blue; draw only the right half.
        let mut src = Frame::new(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                let i = (y * 4 + x) * 4;
                let c = if x < 2 { [255, 0, 0, 255] } else { [0, 0, 255, 255] };
                src.data[i..i + 4].copy_from_slice(&c);
            }
        }
        let mut dst = Frame::new(8, 8);
        dst.draw_scaled(&src, PxRect { x: 2.0, y: 0.0, w: 2.0, h: 2.0 }, dst.bounds(), dst.bounds(), 1.0);
        for x in 0..8 {
            assert_eq!(dst.pixel(x, 4), [0, 0, 255, 255], "x={x}");
        }
    }

    #[test]
    fn crossfade_and_half() {
        let a = Frame::solid(4, 4, 0x000000FF);
        let b = Frame::solid(4, 4, 0xFFFFFFFF);
        let mut o = Frame::new(4, 4);
        o.mix_of(&a, &b, 0.5);
        assert_eq!(o.pixel(0, 0)[0], 127);
        let h = b.half();
        assert_eq!((h.width, h.height), (2, 2));
        assert_eq!(h.pixel(1, 1), [255, 255, 255, 255]);
    }
}
