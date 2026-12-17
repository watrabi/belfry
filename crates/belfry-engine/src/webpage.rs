//! Web page sources, drawn as a picture of the page that is taken every few
//! seconds by the Edge or Chrome already on the computer, running headless
//! with its own empty profile. Nothing is installed and the user's own
//! browser profile is never touched.
//!
//! This suits pages that change slowly (a chat, a schedule, a scoreboard).
//! Video and animation on the page are not shown moving.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::frame::Frame;

/// How often a page that is on screen is pictured again.
pub const REFRESH: Duration = Duration::from_secs(5);
/// A page nobody has drawn for this long stops being pictured.
const IDLE: Duration = Duration::from_secs(15);
/// Longest one picture may take before the browser is stopped.
const SHOT_TIMEOUT: Duration = Duration::from_secs(30);

/// Find Edge or Chrome. `BELFRY_BROWSER` overrides the search.
pub fn find_browser() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BELFRY_BROWSER") {
        let p = PathBuf::from(p);
        return p.exists().then_some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(var) {
                let base = PathBuf::from(base);
                candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
                candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            }
        }
    } else if cfg!(target_os = "macos") {
        candidates.push("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into());
        candidates.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        candidates.push("/Applications/Chromium.app/Contents/MacOS/Chromium".into());
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            for name in ["microsoft-edge", "google-chrome", "google-chrome-stable", "chromium", "chromium-browser"] {
                candidates.push(dir.join(name));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Arguments for one headless picture of `url` at `width` x `height`.
pub fn screenshot_args(url: &str, width: u32, height: u32, out: &Path, profile: &Path) -> Vec<String> {
    vec![
        "--headless=new".into(),
        "--disable-gpu".into(),
        "--hide-scrollbars".into(),
        "--mute-audio".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-sync".into(),
        format!("--user-data-dir={}", profile.display()),
        "--default-background-color=00000000".into(),
        format!("--window-size={width},{height}"),
        "--virtual-time-budget=4000".into(),
        format!("--screenshot={}", out.display()),
        url.to_string(),
    ]
}

/// What a web page source shows right now.
pub enum PageState {
    Loading,
    Ready(Arc<Frame>),
    Failed(String),
}

struct Page {
    frame: Arc<Mutex<Option<Arc<Frame>>>>,
    error: Arc<Mutex<Option<String>>>,
    last_used: Arc<Mutex<Instant>>,
    done: Arc<AtomicBool>,
}

/// Every web page that is being pictured, keyed by address and size.
#[derive(Default)]
pub struct WebPages {
    pages: Mutex<HashMap<(String, u32, u32), Page>>,
    browser: Mutex<Option<Option<PathBuf>>>,
}

impl WebPages {
    fn browser(&self) -> Option<PathBuf> {
        self.browser.lock().get_or_insert_with(find_browser).clone()
    }

    /// The latest picture of `url`, starting to take pictures if needed.
    pub fn get(&self, url: &str, size: (u32, u32)) -> PageState {
        if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file:")) {
            return PageState::Failed("only http, https and file addresses can be shown".into());
        }
        // Round so a layer being dragged does not start a new browser each step.
        let w = size.0.clamp(64, 3840).div_ceil(16) * 16;
        let h = size.1.clamp(64, 2160).div_ceil(16) * 16;
        let key = (url.to_string(), w, h);
        let mut pages = self.pages.lock();
        pages.retain(|_, p| !p.done.load(Ordering::SeqCst));
        if let Some(p) = pages.get(&key) {
            *p.last_used.lock() = Instant::now();
            if let Some(f) = p.frame.lock().clone() {
                return PageState::Ready(f);
            }
            if let Some(e) = p.error.lock().clone() {
                return PageState::Failed(e);
            }
            return PageState::Loading;
        }
        let Some(browser) = self.browser() else {
            return PageState::Failed("Edge or Chrome was not found on this computer".into());
        };
        let page = Page {
            frame: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(None)),
            last_used: Arc::new(Mutex::new(Instant::now())),
            done: Arc::new(AtomicBool::new(false)),
        };
        let (frame, error, last_used, done) = (page.frame.clone(), page.error.clone(), page.last_used.clone(), page.done.clone());
        let url = url.to_string();
        let spawned = std::thread::Builder::new().name("web page".into()).spawn(move || {
            run_page(&browser, &url, w, h, &frame, &error, &last_used);
            done.store(true, Ordering::SeqCst);
        });
        if spawned.is_err() {
            return PageState::Failed("could not start".into());
        }
        pages.insert(key, page);
        PageState::Loading
    }
}

fn run_page(
    browser: &Path,
    url: &str,
    w: u32,
    h: u32,
    frame: &Mutex<Option<Arc<Frame>>>,
    error: &Mutex<Option<String>>,
    last_used: &Mutex<Instant>,
) {
    let dir = std::env::temp_dir().join(format!("belfry-web-{}-{:x}", std::process::id(), {
        use std::hash::{BuildHasher, Hasher};
        let mut hs = std::collections::hash_map::RandomState::new().build_hasher();
        hs.write(url.as_bytes());
        hs.write_u32(w);
        hs.write_u32(h);
        hs.finish()
    }));
    let profile = dir.join("profile");
    let out = dir.join("page.png");
    let _ = std::fs::create_dir_all(&profile);
    loop {
        if last_used.lock().elapsed() > IDLE {
            break;
        }
        let started = Instant::now();
        let _ = std::fs::remove_file(&out);
        match take_picture(browser, url, w, h, &out, &profile) {
            Ok(f) => {
                *frame.lock() = Some(Arc::new(f));
                *error.lock() = None;
            }
            Err(e) => {
                if frame.lock().is_none() {
                    *error.lock() = Some(e);
                }
            }
        }
        while started.elapsed() < REFRESH {
            if last_used.lock().elapsed() > IDLE {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn take_picture(browser: &Path, url: &str, w: u32, h: u32, out: &Path, profile: &Path) -> Result<Frame, String> {
    let mut child = crate::ffmpeg::command(browser)
        .args(screenshot_args(url, w, h, out, profile))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", browser.display()))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > SHOT_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the page took too long to load".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let img = image::open(out).map_err(|_| "the page could not be pictured".to_string())?;
    let rgba = img.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    Frame::from_rgba(iw, ih, rgba.into_raw()).ok_or_else(|| "bad picture".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_use_own_profile_and_size() {
        let a = screenshot_args("https://example.org", 640, 360, Path::new("/t/p.png"), Path::new("/t/prof"));
        assert!(a.contains(&"--headless=new".to_string()));
        assert!(a.contains(&"--window-size=640,360".to_string()));
        assert!(a.contains(&"--user-data-dir=/t/prof".to_string()));
        assert!(a.contains(&"--screenshot=/t/p.png".to_string()));
        assert_eq!(a.last().unwrap(), "https://example.org");
    }

    #[test]
    fn refuses_other_schemes() {
        let w = WebPages::default();
        assert!(matches!(w.get("javascript:alert(1)", (100, 100)), PageState::Failed(_)));
    }

    /// A stand-in "browser" that writes a picture where --screenshot says.
    #[cfg(unix)]
    #[test]
    fn pictures_a_page_with_a_browser() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("src.png");
        image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255])).save(&png).unwrap();
        let fake = dir.path().join("fake-browser");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --screenshot=*) cp '{}' \"${{a#--screenshot=}}\";; esac; done\n", png.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let w = WebPages::default();
        *w.browser.lock() = Some(Some(fake));
        assert!(matches!(w.get("https://example.org", (100, 100)), PageState::Loading));
        let start = Instant::now();
        loop {
            match w.get("https://example.org", (100, 100)) {
                PageState::Ready(f) => {
                    assert_eq!((f.width, f.height), (4, 3));
                    assert_eq!(f.pixel(0, 0), [10, 20, 30, 255]);
                    break;
                }
                PageState::Failed(e) => panic!("{e}"),
                PageState::Loading => {
                    assert!(start.elapsed() < Duration::from_secs(10));
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}
