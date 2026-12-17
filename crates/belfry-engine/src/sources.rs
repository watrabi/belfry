//! Sources that do not need ffmpeg: images, slideshows, text, colours, and
//! the preview-only placeholders for sources that are missing or unsupported.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use belfry_scene::{Layer, SourceKind, TextAlign, TextStyle};
use parking_lot::Mutex;

use crate::frame::Frame;
use crate::text::{render_text, FontBook};

#[derive(Clone)]
enum Loaded {
    Ok(Arc<Frame>),
    Err(String),
}

#[derive(Default)]
pub struct StaticSources {
    fonts: FontBook,
    images: Mutex<HashMap<String, (Option<SystemTime>, Loaded)>>,
    texts: Mutex<HashMap<u64, Arc<Frame>>>,
    web: crate::webpage::WebPages,
}

fn hash_of<T: Hash>(t: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

impl StaticSources {
    pub fn fonts(&self) -> &FontBook {
        &self.fonts
    }

    /// Load an image, reloading it when the file changes on disk.
    pub fn image(&self, path: &str) -> Result<Arc<Frame>, String> {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if let Some((t, l)) = self.images.lock().get(path) {
            if *t == mtime {
                return match l {
                    Loaded::Ok(f) => Ok(f.clone()),
                    Loaded::Err(e) => Err(e.clone()),
                };
            }
        }
        let loaded = match image::open(Path::new(path)) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                match Frame::from_rgba(w, h, rgba.into_raw()) {
                    Some(f) => Loaded::Ok(Arc::new(f)),
                    None => Loaded::Err("bad image data".into()),
                }
            }
            Err(e) => Loaded::Err(if mtime.is_none() { format!("file not found: {path}") } else { format!("cannot open {path}: {e}") }),
        };
        let mut g = self.images.lock();
        if g.len() > 256 {
            g.clear();
        }
        g.insert(path.to_string(), (mtime, loaded.clone()));
        match loaded {
            Loaded::Ok(f) => Ok(f),
            Loaded::Err(e) => Err(e),
        }
    }

    pub fn text(&self, style: &TextStyle, size: (u32, u32)) -> Arc<Frame> {
        // Rendering text is cheap but not free; cache by content and size.
        let key = hash_of(&(
            &style.text,
            &style.font,
            style.size.to_bits(),
            style.color,
            style.outline_color,
            style.outline.to_bits(),
            style.background,
            style.align as u8,
            size,
        ));
        if let Some(f) = self.texts.lock().get(&key) {
            return f.clone();
        }
        let (w, h) = (size.0.clamp(1, 8192), size.1.clamp(1, 8192));
        let f = Arc::new(render_text(&self.fonts, style, w, h, 1.0));
        let mut g = self.texts.lock();
        if g.len() > 128 {
            g.clear();
        }
        g.insert(key, f.clone());
        f
    }

    /// A dark box with a message, shown only in the preview.
    pub fn placeholder(&self, message: &str, size: (u32, u32)) -> Arc<Frame> {
        let style = TextStyle {
            text: message.to_string(),
            size: ((size.1 as f32) / 8.0).clamp(14.0, 40.0),
            color: 0xFFFF_FFDD,
            background: 0x2020_28C0,
            align: TextAlign::Center,
            ..Default::default()
        };
        self.text(&style, size)
    }

    /// Pictures for every source type except live (ffmpeg) inputs and nested
    /// scenes. `now` is seconds since the engine started (for slideshows).
    pub fn video(&self, layer: &Layer, size: (u32, u32), program: bool, now: f64) -> Option<Arc<Frame>> {
        let placeholder = |msg: String| if program { None } else { Some(self.placeholder(&msg, size)) };
        match &layer.source {
            SourceKind::Color { rgba } => Some(Arc::new(Frame::solid(2, 2, *rgba))),
            SourceKind::Text(style) => Some(self.text(style, size)),
            SourceKind::Image { path } => match self.image(path) {
                Ok(f) => Some(f),
                Err(e) => placeholder(e),
            },
            SourceKind::Slideshow { paths, seconds_per_image, random } => {
                if paths.is_empty() {
                    return placeholder("Slideshow has no pictures".into());
                }
                let secs = seconds_per_image.max(0.5) as f64;
                let step = (now / secs) as u64;
                let n = paths.len() as u64;
                let idx = if *random { hash_of(&(step / n, step % n, &layer.id)) % n } else { step % n };
                match self.image(&paths[idx as usize]) {
                    Ok(f) => Some(f),
                    Err(e) => placeholder(e),
                }
            }
            SourceKind::Browser { url } => match self.web.get(url, size) {
                crate::webpage::PageState::Ready(f) => Some(f),
                crate::webpage::PageState::Loading => placeholder(format!("Loading web page…\n{url}")),
                crate::webpage::PageState::Failed(e) => placeholder(format!("Web page: {e}\n{url}")),
            },
            SourceKind::Ndi { name } => placeholder(format!("NDI (not supported yet)\n{name}")),
            SourceKind::Unsupported { origin, .. } => placeholder(format!("Could not import\n{origin}")),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_load_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255])).save(&p).unwrap();
        let s = StaticSources::default();
        let f = s.image(p.to_str().unwrap()).unwrap();
        assert_eq!((f.width, f.height), (3, 2));
        assert_eq!(f.pixel(2, 1), [1, 2, 3, 255]);
        assert!(s.image("/nope/missing.png").unwrap_err().contains("not found"));
    }

    #[test]
    fn placeholders_only_in_preview() {
        let s = StaticSources::default();
        let l = Layer::new("b", "b", SourceKind::Ndi { name: "cam".into() });
        assert!(s.video(&l, (200, 100), true, 0.0).is_none());
        assert!(s.video(&l, (200, 100), false, 0.0).is_some());
    }

    #[test]
    fn slideshow_advances() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for (i, c) in [[255u8, 0, 0, 255], [0, 255, 0, 255]].iter().enumerate() {
            let p = dir.path().join(format!("{i}.png"));
            image::RgbaImage::from_pixel(1, 1, image::Rgba(*c)).save(&p).unwrap();
            paths.push(p.to_string_lossy().into_owned());
        }
        let s = StaticSources::default();
        let l = Layer::new("s", "s", SourceKind::Slideshow { paths, seconds_per_image: 5.0, random: false });
        let a = s.video(&l, (10, 10), true, 1.0).unwrap();
        let b = s.video(&l, (10, 10), true, 6.0).unwrap();
        assert_eq!(a.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(b.pixel(0, 0), [0, 255, 0, 255]);
    }
}
