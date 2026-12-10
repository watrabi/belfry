//! Encoding the live output once and sending it to several places at once
//! (YouTube, Facebook, any RTMP/RTMPS server, and a local recording), using
//! one ffmpeg process with the `tee` muxer.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use belfry_scene::Canvas;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::audio::{CHANNELS, SAMPLE_RATE};
use crate::frame::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    YouTube,
    Facebook,
    CustomRtmp,
}

impl Platform {
    pub fn label(&self) -> &'static str {
        match self {
            Platform::YouTube => "YouTube",
            Platform::Facebook => "Facebook Live",
            Platform::CustomRtmp => "Custom RTMP/RTMPS",
        }
    }

    /// The ingest server to use unless the user types another.
    pub fn default_server(&self) -> &'static str {
        match self {
            // YouTube's secure ingest; rtmp://a.rtmp.youtube.com/live2 also works.
            Platform::YouTube => "rtmps://a.rtmps.youtube.com/live2",
            // Facebook only accepts RTMPS.
            Platform::Facebook => "rtmps://live-api-s.facebook.com:443/rtmp/",
            Platform::CustomRtmp => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    pub name: String,
    pub platform: Platform,
    pub server: String,
    /// Stream key. Stored in the settings file on this computer only.
    pub key: String,
    pub enabled: bool,
}

impl Destination {
    pub fn preset(platform: Platform) -> Self {
        Destination { name: platform.label().to_string(), platform, server: platform.default_server().to_string(), key: String::new(), enabled: true }
    }

    pub fn url(&self) -> String {
        let server = self.server.trim();
        let key = self.key.trim();
        if key.is_empty() {
            server.to_string()
        } else {
            format!("{}/{}", server.trim_end_matches('/'), key.trim_start_matches('/'))
        }
    }

    pub fn problem(&self) -> Option<String> {
        let server = self.server.trim();
        if server.is_empty() {
            return Some(format!("{}: no server address", self.name));
        }
        if !(server.starts_with("rtmp://") || server.starts_with("rtmps://") || server.starts_with("srt://")) {
            return Some(format!("{}: the server address should start with rtmp:// or rtmps://", self.name));
        }
        if self.platform == Platform::Facebook && !server.starts_with("rtmps://") {
            return Some(format!("{}: Facebook only accepts rtmps:// addresses", self.name));
        }
        if self.platform != Platform::CustomRtmp && self.key.trim().is_empty() {
            return Some(format!("{}: no stream key", self.name));
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoEncoder {
    /// CPU (libx264). Works everywhere.
    X264,
    /// NVIDIA GPU.
    Nvenc,
    /// Intel Quick Sync.
    QuickSync,
    /// AMD GPU (Windows).
    Amf,
}

impl VideoEncoder {
    pub const ALL: [VideoEncoder; 4] = [VideoEncoder::X264, VideoEncoder::Nvenc, VideoEncoder::QuickSync, VideoEncoder::Amf];

    pub fn label(&self) -> &'static str {
        match self {
            VideoEncoder::X264 => "x264 (CPU)",
            VideoEncoder::Nvenc => "NVIDIA NVENC",
            VideoEncoder::QuickSync => "Intel Quick Sync",
            VideoEncoder::Amf => "AMD AMF",
        }
    }

    fn args(&self) -> Vec<String> {
        let v: &[&str] = match self {
            VideoEncoder::X264 => &["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-profile:v", "high"],
            VideoEncoder::Nvenc => &["-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ll", "-rc", "cbr", "-profile:v", "high"],
            VideoEncoder::QuickSync => &["-c:v", "h264_qsv", "-preset", "faster", "-profile:v", "high"],
            VideoEncoder::Amf => &["-c:v", "h264_amf", "-quality", "speed", "-rc", "cbr", "-profile:v", "high"],
        };
        v.iter().map(|s| s.to_string()).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncoderSettings {
    pub encoder: VideoEncoder,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    /// Seconds between keyframes. YouTube and Facebook want 2.
    pub keyframe_seconds: u32,
    /// Output size; the canvas is scaled to this. None = canvas size.
    pub output_size: Option<(u32, u32)>,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        EncoderSettings { encoder: VideoEncoder::X264, video_kbps: 4500, audio_kbps: 160, keyframe_seconds: 2, output_size: None }
    }
}

/// Where and how to send the live output.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputConfig {
    pub destinations: Vec<Destination>,
    /// Also record to this file (.mkv recommended; survives crashes).
    pub record_to: Option<PathBuf>,
    pub encoder: EncoderSettings,
}

/// Escape a value for a tee slave entry: `\`, `|`, `[`, `]` and `'` are special.
fn tee_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '|' | '[' | ']' | '\'') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn record_format(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("mp4") | Some("mov") => "mp4",
        Some("flv") => "flv",
        Some("ts") => "mpegts",
        _ => "matroska",
    }
}

/// Build the tee target: one entry per enabled destination plus recording.
/// Returns the tee string and the names in the same order (for error
/// messages, which ffmpeg reports by slave number).
pub fn tee_target(cfg: &OutputConfig) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut names = Vec::new();
    for d in cfg.destinations.iter().filter(|d| d.enabled) {
        parts.push(format!("[f=flv:onfail=ignore:flvflags=no_duration_filesize]{}", tee_escape(&d.url())));
        names.push(d.name.clone());
    }
    if let Some(p) = &cfg.record_to {
        let path = p.to_string_lossy().replace('\\', "/");
        let fmt = record_format(p);
        let extra = if fmt == "mp4" { ":movflags=+frag_keyframe+empty_moov" } else { "" };
        parts.push(format!("[f={fmt}{extra}:onfail=ignore]{}", tee_escape(&path)));
        names.push("Recording".to_string());
    }
    (parts.join("|"), names)
}

/// The full ffmpeg argument list for an output session. Video arrives as raw
/// RGBA on stdin, audio as f32le from `audio_url`.
pub fn output_args(cfg: &OutputConfig, canvas: &Canvas, audio_url: &str) -> Vec<String> {
    let s = |v: &str| v.to_string();
    let e = &cfg.encoder;
    let fps = canvas.fps.max(1);
    let gop = (fps * e.keyframe_seconds.max(1)).to_string();
    let mut a = vec![
        s("-hide_banner"),
        s("-loglevel"),
        s("warning"),
        s("-stats"),
        s("-stats_period"),
        s("1"),
        // Video from us.
        s("-thread_queue_size"),
        s("64"),
        s("-f"),
        s("rawvideo"),
        s("-pix_fmt"),
        s("rgba"),
        s("-s"),
        format!("{}x{}", canvas.width, canvas.height),
        s("-r"),
        fps.to_string(),
        s("-i"),
        s("pipe:0"),
        // Audio from us.
        s("-thread_queue_size"),
        s("256"),
        s("-f"),
        s("f32le"),
        s("-ar"),
        SAMPLE_RATE.to_string(),
        s("-ac"),
        CHANNELS.to_string(),
        s("-i"),
        audio_url.to_string(),
        s("-map"),
        s("0:v"),
        s("-map"),
        s("1:a"),
    ];
    if let Some((w, h)) = e.output_size.filter(|&(w, h)| (w, h) != (canvas.width, canvas.height)) {
        a.extend([s("-vf"), format!("scale={w}:{h}:flags=bicubic")]);
    }
    a.extend(e.encoder.args());
    a.extend([
        s("-b:v"),
        format!("{}k", e.video_kbps),
        s("-maxrate"),
        format!("{}k", e.video_kbps),
        s("-bufsize"),
        format!("{}k", e.video_kbps * 2),
        s("-g"),
        gop.clone(),
        s("-keyint_min"),
        gop,
        s("-pix_fmt"),
        s("yuv420p"),
        s("-c:a"),
        s("aac"),
        s("-b:a"),
        format!("{}k", e.audio_kbps),
        s("-ar"),
        s("48000"),
        s("-flags"),
        s("+global_header"),
        s("-f"),
        s("tee"),
    ]);
    a.push(tee_target(cfg).0);
    a
}

/// Hide stream keys in text that may contain URLs.
pub fn redact(text: &str, cfg: &OutputConfig) -> String {
    let mut t = text.to_string();
    for d in &cfg.destinations {
        let k = d.key.trim();
        if k.len() >= 4 {
            t = t.replace(k, "****");
        }
    }
    t
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutputStats {
    pub running: bool,
    pub started: Option<Instant>,
    pub fps: f32,
    pub kbps: f32,
    pub speed: f32,
    pub dropped_ticks: u64,
    pub failed: Vec<String>,
    pub last_message: String,
    pub exited: Option<String>,
}

/// Parse an ffmpeg `-stats` line ("frame=  120 fps= 30 ... bitrate=4500.1kbits/s speed=1.0x").
pub fn parse_stats(line: &str, stats: &mut OutputStats) -> bool {
    if !line.contains("frame=") {
        return false;
    }
    let field = |key: &str| -> Option<String> {
        let i = line.find(key)? + key.len();
        let rest = line[i..].trim_start();
        Some(rest.split_whitespace().next()?.to_string())
    };
    if let Some(v) = field("fps=").and_then(|v| v.parse().ok()) {
        stats.fps = v;
    }
    if let Some(v) = field("bitrate=") {
        if let Some(n) = v.strip_suffix("kbits/s").and_then(|n| n.parse().ok()) {
            stats.kbps = n;
        }
    }
    if let Some(v) = field("speed=") {
        if let Some(n) = v.strip_suffix('x').and_then(|n| n.parse().ok()) {
            stats.speed = n;
        }
    }
    true
}

/// A running output: ffmpeg plus the two writer threads that feed it.
pub struct OutputSession {
    video_tx: Option<Sender<Arc<Frame>>>,
    audio_tx: Option<Sender<Vec<f32>>>,
    pub stats: Arc<Mutex<OutputStats>>,
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    canvas: Canvas,
}

impl OutputSession {
    pub fn start(cfg: &OutputConfig, canvas: Canvas, ffmpeg: &std::path::Path, log: crate::Log) -> Result<OutputSession, String> {
        if cfg.destinations.iter().all(|d| !d.enabled) && cfg.record_to.is_none() {
            return Err("nothing to send to: turn on a destination or recording".into());
        }
        for d in cfg.destinations.iter().filter(|d| d.enabled) {
            if let Some(p) = d.problem() {
                return Err(p);
            }
        }
        if let Some(dir) = cfg.record_to.as_ref().and_then(|p| p.parent()) {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| format!("cannot create the recording folder: {e}"))?;
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot open a local audio port: {e}"))?;
        let audio_url = format!("tcp://{}", listener.local_addr().map_err(|e| e.to_string())?);
        let args = output_args(cfg, &canvas, &audio_url);
        let mut cmd = crate::ffmpeg::command(ffmpeg);
        cmd.args(&args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("cannot start ffmpeg ({}): {e}", ffmpeg.display()))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(Some(child)));
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(OutputStats { running: true, started: Some(Instant::now()), ..Default::default() }));
        let (_, names) = tee_target(cfg);
        let mut threads = Vec::new();

        // ~2 seconds of slack before we start dropping.
        let cap = (canvas.fps as usize * 2).max(8);
        let (video_tx, video_rx) = crossbeam_channel::bounded::<Arc<Frame>>(cap);
        let (audio_tx, audio_rx) = crossbeam_channel::bounded::<Vec<f32>>(cap * 2);

        threads.push(spawn_video_writer(stdin, video_rx, stats.clone()));
        threads.push(spawn_audio_writer(listener, audio_rx, stop.clone(), stats.clone()));
        if let Some(err) = stderr {
            let stats = stats.clone();
            let cfg = cfg.clone();
            let log = log.clone();
            threads.push(std::thread::spawn(move || read_stderr(err, stats, &cfg, &names, &log)));
        }
        log.info(format!(
            "Output started: {}",
            cfg.destinations.iter().filter(|d| d.enabled).map(|d| d.name.as_str()).chain(cfg.record_to.as_ref().map(|_| "recording")).collect::<Vec<_>>().join(", ")
        ));
        Ok(OutputSession { video_tx: Some(video_tx), audio_tx: Some(audio_tx), stats, child, stop, threads, canvas })
    }

    /// Queue one clock tick of output. Drops the tick (and counts it) if the
    /// encoder has fallen behind.
    pub fn push(&self, frame: Arc<Frame>, audio: Vec<f32>) {
        if frame.width != self.canvas.width || frame.height != self.canvas.height {
            return;
        }
        let (Some(v), Some(a)) = (&self.video_tx, &self.audio_tx) else { return };
        // Keep audio and video in step: both or neither.
        if v.is_full() || a.is_full() {
            self.stats.lock().dropped_ticks += 1;
            return;
        }
        match v.try_send(frame) {
            Ok(()) => {
                let _ = a.try_send(audio);
            }
            Err(TrySendError::Full(_)) => self.stats.lock().dropped_ticks += 1,
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub fn is_running(&self) -> bool {
        let mut g = self.child.lock();
        match g.as_mut() {
            Some(c) => !matches!(c.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    /// Finish cleanly: close the inputs so ffmpeg flushes and closes files.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.video_tx = None;
        self.audio_tx = None;
        self.stop.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = match self.child.lock().as_mut() {
                Some(c) => matches!(c.try_wait(), Ok(Some(_))),
                None => true,
            };
            if done || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.stats.lock().running = false;
    }
}

impl Drop for OutputSession {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.shutdown();
        }
    }
}

fn spawn_video_writer(mut stdin: std::process::ChildStdin, rx: Receiver<Arc<Frame>>, stats: Arc<Mutex<OutputStats>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        for f in rx.iter() {
            if stdin.write_all(&f.data).is_err() {
                stats.lock().exited.get_or_insert_with(|| "the encoder stopped accepting video".into());
                break;
            }
        }
        // Dropping stdin closes it, which tells ffmpeg the video has ended.
    })
}

fn spawn_audio_writer(listener: TcpListener, rx: Receiver<Vec<f32>>, stop: Arc<AtomicBool>, stats: Arc<Mutex<OutputStats>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(_) if stop.load(Ordering::SeqCst) || Instant::now() > deadline => {
                    stats.lock().exited.get_or_insert_with(|| "the encoder never connected for audio".into());
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let mut bytes = Vec::new();
        for chunk in rx.iter() {
            bytes.clear();
            for s in chunk {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            if stream.write_all(&bytes).is_err() {
                break;
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
    })
}

fn read_stderr(mut err: std::process::ChildStderr, stats: Arc<Mutex<OutputStats>>, cfg: &OutputConfig, names: &[String], log: &crate::Log) {
    // ffmpeg separates stats updates with '\r', other messages with '\n'.
    let mut buf = [0u8; 4096];
    let mut line = Vec::new();
    let handle = |raw: &[u8]| {
        let text = redact(String::from_utf8_lossy(raw).trim(), cfg);
        if text.is_empty() {
            return;
        }
        let mut st = stats.lock();
        if parse_stats(&text, &mut st) {
            return;
        }
        // tee reports failures as "Slave muxer #N failed" / "Slave '...': error".
        if text.contains("Slave") && (text.contains("fail") || text.contains("rror")) {
            let idx = text.split('#').nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse::<usize>().ok());
            let who = idx.and_then(|i| names.get(i)).cloned().unwrap_or_else(|| "a destination".into());
            if !st.failed.contains(&who) {
                st.failed.push(who.clone());
                log.warn(format!("{who} stopped receiving the stream: {text}"));
            }
        } else {
            log.info(format!("encoder: {text}"));
        }
        st.last_message = text;
    };
    loop {
        match err.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        handle(&line);
                        line.clear();
                    } else {
                        line.push(b);
                    }
                }
            }
        }
    }
    handle(&line);
    stats.lock().running = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> OutputConfig {
        let mut yt = Destination::preset(Platform::YouTube);
        yt.key = "abcd-1234".into();
        let mut fb = Destination::preset(Platform::Facebook);
        fb.key = "FB-KEY?s_bl=1|x".into();
        let mut off = Destination::preset(Platform::CustomRtmp);
        off.enabled = false;
        OutputConfig { destinations: vec![yt, fb, off], record_to: Some(PathBuf::from(r"C:\Videos\service.mkv")), encoder: EncoderSettings::default() }
    }

    #[test]
    fn urls_and_presets() {
        let c = cfg();
        assert_eq!(c.destinations[0].url(), "rtmps://a.rtmps.youtube.com/live2/abcd-1234");
        assert_eq!(c.destinations[1].url(), "rtmps://live-api-s.facebook.com:443/rtmp/FB-KEY?s_bl=1|x");
        assert!(c.destinations[0].problem().is_none());
        let mut bad = Destination::preset(Platform::Facebook);
        bad.server = "rtmp://live-api-s.facebook.com/rtmp/".into();
        bad.key = "k".into();
        assert!(bad.problem().unwrap().contains("rtmps"));
        assert!(Destination::preset(Platform::YouTube).problem().unwrap().contains("key"));
    }

    #[test]
    fn tee_string_escapes_and_skips_disabled() {
        let (t, names) = tee_target(&cfg());
        assert_eq!(
            t,
            "[f=flv:onfail=ignore:flvflags=no_duration_filesize]rtmps://a.rtmps.youtube.com/live2/abcd-1234|\
             [f=flv:onfail=ignore:flvflags=no_duration_filesize]rtmps://live-api-s.facebook.com:443/rtmp/FB-KEY?s_bl=1\\|x|\
             [f=matroska:onfail=ignore]C:/Videos/service.mkv"
        );
        assert_eq!(names, ["YouTube", "Facebook Live", "Recording"]);
    }

    #[test]
    fn args_have_inputs_and_encoder() {
        let a = output_args(&cfg(), &Canvas::default(), "tcp://127.0.0.1:9");
        let j = a.join(" ");
        assert!(j.contains("-f rawvideo -pix_fmt rgba -s 1920x1080 -r 30 -i pipe:0"));
        assert!(j.contains("-i tcp://127.0.0.1:9"));
        assert!(j.contains("-c:v libx264"));
        assert!(j.contains("-g 60"));
        assert_eq!(a[a.len() - 2], "tee");
    }

    #[test]
    fn stats_parsing() {
        let mut s = OutputStats::default();
        assert!(parse_stats("frame=  300 fps= 29.9 q=21.0 size=    1024kB time=00:00:10.00 bitrate=4489.2kbits/s speed=1.01x", &mut s));
        assert_eq!(s.fps, 29.9);
        assert_eq!(s.kbps, 4489.2);
        assert_eq!(s.speed, 1.01);
        assert!(!parse_stats("random line", &mut s));
    }

    #[test]
    fn keys_are_redacted() {
        assert_eq!(redact("connecting to rtmps://x/live2/abcd-1234", &cfg()), "connecting to rtmps://x/live2/****");
    }
}
