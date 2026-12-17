//! Text layers: find a font on the system and draw wrapped, aligned text with
//! an optional outline and background.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use belfry_scene::{TextAlign, TextStyle};
use parking_lot::Mutex;

use crate::frame::Frame;

fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        dirs.push(PathBuf::from(windir).join("Fonts"));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join(r"Microsoft\Windows\Fonts"));
        }
    } else if cfg!(target_os = "macos") {
        dirs.push("/System/Library/Fonts".into());
        dirs.push("/Library/Fonts".into());
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
    } else {
        dirs.push("/usr/share/fonts".into());
        dirs.push("/usr/local/share/fonts".into());
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(PathBuf::from(&home).join(".local/share/fonts"));
            dirs.push(PathBuf::from(home).join(".fonts"));
        }
    }
    dirs
}

fn walk_fonts(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_fonts(&p, out, depth + 1);
        } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            if matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc") {
                out.push(p);
            }
        }
    }
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// Loads fonts by family name or path and caches them.
#[derive(Default)]
pub struct FontBook {
    files: Mutex<Option<Vec<PathBuf>>>,
    loaded: Mutex<HashMap<String, Option<Arc<FontVec>>>>,
}

impl FontBook {
    fn all_files(&self) -> Vec<PathBuf> {
        let mut g = self.files.lock();
        if g.is_none() {
            let mut v = Vec::new();
            for d in font_dirs() {
                walk_fonts(&d, &mut v, 0);
            }
            *g = Some(v);
        }
        g.clone().unwrap_or_default()
    }

    fn load(path: &Path) -> Option<Arc<FontVec>> {
        let data = std::fs::read(path).ok()?;
        FontVec::try_from_vec_and_index(data, 0).ok().map(Arc::new)
    }

    fn find_family(&self, family: &str) -> Option<PathBuf> {
        let want = squash(family);
        if want.is_empty() {
            return None;
        }
        let files = self.all_files();
        let stem = |p: &PathBuf| squash(p.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
        // Prefer the regular face: exact stem, then "<family>regular", then any prefix match.
        files
            .iter()
            .find(|p| stem(p) == want)
            .or_else(|| files.iter().find(|p| stem(p) == format!("{want}regular")))
            .or_else(|| {
                let mut c: Vec<&PathBuf> = files.iter().filter(|p| stem(p).starts_with(&want)).collect();
                c.sort_by_key(|p| stem(p).len());
                c.into_iter().next()
            })
            .cloned()
    }

    /// The font for a family name or file path, falling back to a common
    /// sans-serif font. `None` only if the system has no usable fonts.
    /// The bold face of a family when the system has one, else the regular face.
    pub fn get_styled(&self, family: &str, bold: bool) -> Option<Arc<FontVec>> {
        if bold && !family.is_empty() && !Path::new(family).is_file() {
            let key = format!("{family}\u{1}bold");
            if let Some(f) = self.loaded.lock().get(&key) {
                if f.is_some() {
                    return f.clone();
                }
                return self.get(family);
            }
            let want = squash(family);
            let files = self.all_files();
            let stem = |p: &PathBuf| squash(p.file_stem().and_then(|s| s.to_str()).unwrap_or(""));
            let found = [format!("{want}bold"), format!("{want}bd"), format!("{want}b")]
                .iter()
                .find_map(|w| files.iter().find(|p| stem(p) == *w))
                .and_then(|p| Self::load(p));
            self.loaded.lock().insert(key, found.clone());
            if found.is_some() {
                return found;
            }
        }
        self.get(family)
    }

    pub fn get(&self, family: &str) -> Option<Arc<FontVec>> {
        if let Some(f) = self.loaded.lock().get(family) {
            return f.clone();
        }
        let mut found = None;
        let p = Path::new(family);
        if !family.is_empty() && p.is_file() {
            found = Self::load(p);
        }
        if found.is_none() {
            found = self.find_family(family).and_then(|p| Self::load(&p));
        }
        if found.is_none() {
            for fallback in ["segoeui", "arial", "dejavusans", "liberationsans", "notosans", "helvetica", "freesans"] {
                if let Some(f) = self.find_family(fallback).and_then(|p| Self::load(&p)) {
                    found = Some(f);
                    break;
                }
            }
        }
        if found.is_none() {
            found = self.all_files().iter().find_map(|p| Self::load(p));
        }
        self.loaded.lock().insert(family.to_string(), found.clone());
        found
    }
}

fn rgba(c: u32) -> [u8; 4] {
    c.to_be_bytes()
}

/// Draw `style` into a `width` x `height` frame. `scale` multiplies the font
/// size and outline (use it when the frame is smaller than canvas size).
pub fn render_text(fonts: &FontBook, style: &TextStyle, width: u32, height: u32, scale: f32) -> Frame {
    let width = width.max(1);
    let height = height.max(1);
    let mut frame = Frame::solid(width, height, style.background);
    let Some(font) = fonts.get_styled(&style.font, style.bold) else { return frame };
    let px = (style.size * scale).max(1.0);
    let sf = font.as_scaled(PxScale::from(px));
    let outline = (style.outline * scale).round().max(0.0) as i32;
    let pad = outline as f32;

    // Word-wrap each paragraph to the box width.
    let max_w = (width as f32 - 2.0 * pad).max(1.0);
    let measure = |s: &str| -> f32 {
        let mut w = 0.0;
        let mut prev = None;
        for ch in s.chars() {
            let id = sf.glyph_id(ch);
            if let Some(p) = prev {
                w += sf.kern(p, id);
            }
            w += sf.h_advance(id);
            prev = Some(id);
        }
        w
    };
    let mut lines: Vec<String> = Vec::new();
    for para in style.text.split('\n') {
        let mut cur = String::new();
        for word in para.split(' ') {
            let candidate = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if measure(&candidate) <= max_w || cur.is_empty() {
                cur = candidate;
            } else {
                lines.push(std::mem::take(&mut cur));
                cur = word.to_string();
            }
        }
        lines.push(cur);
    }

    let line_h = sf.height() + sf.line_gap();
    let total_h = line_h * lines.len() as f32;
    let top = ((height as f32 - total_h) / 2.0).max(pad);

    // Coverage mask for the glyphs.
    let (w, h) = (width as usize, height as usize);
    let mut mask = vec![0f32; w * h];
    for (i, line) in lines.iter().enumerate() {
        let lw = measure(line);
        let x0 = match style.align {
            TextAlign::Left => pad,
            TextAlign::Center => (width as f32 - lw) / 2.0,
            TextAlign::Right => width as f32 - pad - lw,
        };
        let baseline = top + i as f32 * line_h + sf.ascent();
        let mut x = x0;
        let mut prev = None;
        for ch in line.chars() {
            let id = sf.glyph_id(ch);
            if let Some(p) = prev {
                x += sf.kern(p, id);
            }
            let g = id.with_scale_and_position(px, ab_glyph::point(x, baseline));
            x += sf.h_advance(id);
            prev = Some(id);
            if let Some(og) = font.outline_glyph(g) {
                let b = og.px_bounds();
                og.draw(|gx, gy, c| {
                    let xx = b.min.x as i32 + gx as i32;
                    let yy = b.min.y as i32 + gy as i32;
                    if xx >= 0 && yy >= 0 && (xx as usize) < w && (yy as usize) < h {
                        let m = &mut mask[yy as usize * w + xx as usize];
                        *m = (*m + c).min(1.0);
                    }
                });
            }
        }
    }

    let paint = |frame: &mut Frame, cov: &[f32], color: u32| {
        let c = rgba(color);
        for (i, &a) in cov.iter().enumerate() {
            if a <= 0.0 {
                continue;
            }
            let sa = a * c[3] as f32 / 255.0;
            let d = &mut frame.data[i * 4..i * 4 + 4];
            let da = d[3] as f32 / 255.0;
            let oa = sa + da * (1.0 - sa);
            if oa <= 0.0 {
                continue;
            }
            for k in 0..3 {
                d[k] = ((c[k] as f32 * sa + d[k] as f32 * da * (1.0 - sa)) / oa).round().clamp(0.0, 255.0) as u8;
            }
            d[3] = (oa * 255.0).round() as u8;
        }
    };

    if outline > 0 {
        let dil = dilate(&mask, w, h, outline as usize);
        paint(&mut frame, &dil, style.outline_color);
    }
    paint(&mut frame, &mask, style.color);
    frame
}

/// Separable max filter (square dilation) of radius `r`.
fn dilate(m: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut tmp = vec![0f32; m.len()];
    for y in 0..h {
        for x in 0..w {
            let lo = x.saturating_sub(r);
            let hi = (x + r).min(w - 1);
            tmp[y * w + x] = m[y * w + lo..=y * w + hi].iter().cloned().fold(0.0, f32::max);
        }
    }
    let mut out = vec![0f32; m.len()];
    for y in 0..h {
        let lo = y.saturating_sub(r);
        let hi = (y + r).min(h - 1);
        for x in 0..w {
            out[y * w + x] = (lo..=hi).map(|yy| tmp[yy * w + x]).fold(0.0, f32::max);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_some_pixels_when_a_font_exists() {
        let fonts = FontBook::default();
        if fonts.get("").is_none() {
            eprintln!("no system fonts; skipping");
            return;
        }
        let style = TextStyle { text: "Hello church".into(), size: 32.0, outline: 2.0, ..Default::default() };
        let f = render_text(&fonts, &style, 300, 60, 1.0);
        let lit = f.data.chunks(4).filter(|p| p[3] > 0).count();
        assert!(lit > 100, "expected text pixels, got {lit}");
        // Background stays transparent away from the text.
        assert_eq!(f.pixel(0, 0)[3], 0);
    }
}
