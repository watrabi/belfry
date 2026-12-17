//! Running ffmpeg: finding it, building the input arguments for every source
//! type on every platform, listing capture devices, and reading live inputs.

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use belfry_scene::{Canvas, SourceKind};
use parking_lot::Mutex;

use crate::audio::{AudioRing, Meter, CHANNELS, SAMPLE_RATE};
use crate::frame::Frame;

/// Which ffmpeg binary to run. Looks next to our own executable first (so a
/// Windows zip can ship ffmpeg.exe beside belfry.exe), then on PATH.
pub fn find_ffmpeg(configured: Option<&Path>) -> PathBuf {
    if let Some(p) = configured.filter(|p| !p.as_os_str().is_empty()) {
        return p.to_path_buf();
    }
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            for cand in [dir.join(exe), dir.join("ffmpeg").join("bin").join(exe), dir.join("ffmpeg").join(exe)] {
                if cand.is_file() {
                    return cand;
                }
            }
        }
    }
    PathBuf::from(exe)
}

/// A `Command` that does not flash a console window on Windows.
pub fn command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// `ffmpeg -version` first line, or an error if it cannot run.
pub fn ffmpeg_version(ffmpeg: &Path) -> Result<String, String> {
    let out = command(ffmpeg).arg("-hide_banner").arg("-version").output().map_err(|e| format!("cannot run {}: {e}", ffmpeg.display()))?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }
}

/// How ffmpeg should open a source: the arguments that come before and
/// including `-i`, and whether to expect video and/or audio.
#[derive(Debug, Clone, PartialEq)]
pub struct InputSpec {
    pub args: Vec<String>,
    pub video: bool,
    pub audio: bool,
    /// Files play once per loop at real speed; live devices do not need `-re`.
    pub live: bool,
    /// Temporary concat list to delete when done.
    pub temp_file: Option<PathBuf>,
}

fn s(v: &str) -> String {
    v.to_string()
}

/// XSplit saves a DirectShow device as its moniker, "@device:pnp:\\?\..." or
/// "@device:sw:{..}\{..}". ffmpeg lists the same device under the
/// "alternative name" "@device_pnp_\\?\..." / "@device_sw_{..}\{..}" and
/// accepts that in place of the friendly name. This is the only way to pick
/// one input of a card like the DeckLink Quad, whose inputs share a name.
pub fn dshow_alternative_name(moniker: &str) -> Option<String> {
    let m = moniker.trim();
    for (from, to) in [("@device:pnp:", "@device_pnp_"), ("@device:sw:", "@device_sw_"), ("@device:cm:", "@device_cm_")] {
        if let Some(rest) = m.strip_prefix(from) {
            return Some(format!("{to}{rest}"));
        }
    }
    m.starts_with("@device_").then(|| m.to_string())
}

/// Parse "\\.\DISPLAY2" or "2" into a zero-based monitor index.
pub fn display_index(display: &str) -> Option<u32> {
    let digits: String = display.chars().rev().take_while(|c| c.is_ascii_digit()).collect::<Vec<_>>().into_iter().rev().collect();
    let n: u32 = digits.parse().ok()?;
    n.checked_sub(1)
}

/// Build ffmpeg input arguments for a source. `use_ddagrab` picks the
/// Desktop Duplication grabber for single-monitor capture on Windows (fast);
/// when it fails we retry with gdigrab.
pub fn input_spec(source: &SourceKind, canvas: &Canvas, os: Os, use_ddagrab: bool) -> Result<InputSpec, String> {
    let fps = canvas.fps.to_string();
    let mut spec = InputSpec { args: Vec::new(), video: true, audio: false, live: true, temp_file: None };
    match (source, os) {
        (SourceKind::Camera { device, moniker }, Os::Windows) => {
            let name = dshow_alternative_name(moniker).unwrap_or_else(|| device.clone());
            spec.args = vec![s("-f"), s("dshow"), s("-rtbufsize"), s("256M"), s("-i"), format!("video={name}")];
        }
        (SourceKind::Camera { device, .. }, Os::Linux) => {
            spec.args = vec![s("-f"), s("v4l2"), s("-i"), if device.is_empty() { s("/dev/video0") } else { device.clone() }];
        }
        (SourceKind::Camera { device, .. }, Os::MacOs) => {
            spec.args = vec![s("-f"), s("avfoundation"), s("-framerate"), fps.clone(), s("-i"), format!("{device}:none")];
        }
        (SourceKind::AudioInput { device }, Os::Windows) => {
            spec.video = false;
            spec.audio = true;
            spec.args = vec![s("-f"), s("dshow"), s("-audio_buffer_size"), s("50"), s("-i"), format!("audio={device}")];
        }
        (SourceKind::AudioInput { device }, Os::Linux) => {
            spec.video = false;
            spec.audio = true;
            let dev = if device.is_empty() { s("default") } else { device.clone() };
            spec.args = vec![s("-f"), s("pulse"), s("-fragment_size"), s("1920"), s("-i"), dev];
        }
        (SourceKind::AudioInput { device }, Os::MacOs) => {
            spec.video = false;
            spec.audio = true;
            spec.args = vec![s("-f"), s("avfoundation"), s("-i"), format!(":{device}")];
        }
        (SourceKind::Screen { display, show_cursor }, Os::Windows) => {
            let mouse = if *show_cursor { "1" } else { "0" };
            match display_index(display) {
                Some(idx) if use_ddagrab => {
                    spec.args = vec![
                        s("-f"),
                        s("lavfi"),
                        s("-i"),
                        format!("ddagrab=output_idx={idx}:framerate={fps}:draw_mouse={mouse},hwdownload,format=bgra"),
                    ];
                }
                _ => {
                    spec.args = vec![s("-f"), s("gdigrab"), s("-framerate"), fps.clone(), s("-draw_mouse"), s(mouse), s("-i"), s("desktop")];
                }
            }
        }
        (SourceKind::Screen { display, show_cursor }, Os::Linux) => {
            let x_display = if display.starts_with(':') { display.clone() } else { std::env::var("DISPLAY").unwrap_or_else(|_| s(":0")) };
            spec.args = vec![
                s("-f"),
                s("x11grab"),
                s("-framerate"),
                fps.clone(),
                s("-draw_mouse"),
                s(if *show_cursor { "1" } else { "0" }),
                s("-i"),
                x_display,
            ];
        }
        (SourceKind::Screen { display, .. }, Os::MacOs) => {
            let idx = display_index(display).unwrap_or(0);
            spec.args = vec![s("-f"), s("avfoundation"), s("-framerate"), fps.clone(), s("-capture_cursor"), s("1"), s("-i"), format!("Capture screen {idx}:none")];
        }
        (SourceKind::Window { title, .. }, Os::Windows) => {
            if title.is_empty() {
                return Err(s("no window title set"));
            }
            spec.args = vec![s("-f"), s("gdigrab"), s("-framerate"), fps.clone(), s("-i"), format!("title={title}")];
        }
        (SourceKind::Window { .. }, _) => {
            return Err(s("window capture is only available on Windows for now; use screen capture"));
        }
        (SourceKind::MediaFile { path, looping }, _) => {
            if path.is_empty() {
                return Err(s("no file chosen"));
            }
            spec.live = false;
            spec.audio = true;
            if *looping {
                spec.args.extend([s("-stream_loop"), s("-1")]);
            }
            spec.args.extend([s("-re"), s("-i"), path.clone()]);
        }
        (SourceKind::Playlist { paths, looping }, _) => {
            if paths.is_empty() {
                return Err(s("the playlist is empty"));
            }
            spec.live = false;
            spec.audio = true;
            let mut list = String::new();
            for p in paths {
                let p = p.replace('\\', "/").replace('\'', "'\\''");
                list.push_str(&format!("file '{p}'\n"));
            }
            let tmp = std::env::temp_dir().join(format!("belfry-playlist-{}-{}.txt", std::process::id(), fastrand_u64()));
            std::fs::write(&tmp, list).map_err(|e| format!("cannot write playlist: {e}"))?;
            if *looping {
                spec.args.extend([s("-stream_loop"), s("-1")]);
            }
            spec.args.extend([s("-re"), s("-f"), s("concat"), s("-safe"), s("0"), s("-i"), tmp.to_string_lossy().into_owned()]);
            spec.temp_file = Some(tmp);
        }
        (SourceKind::NetworkStream { url, .. }, _) => {
            if url.is_empty() {
                return Err(s("no stream address set"));
            }
            spec.audio = true;
            spec.args = vec![s("-fflags"), s("nobuffer"), s("-i"), url.clone()];
        }
        (other, _) => return Err(format!("{} is not a live input", other.type_label())),
    }
    Ok(spec)
}

/// How long a source's picture and sound are held back.
fn stream_delay_ms(source: &SourceKind) -> u32 {
    match source {
        SourceKind::NetworkStream { delay_ms, .. } => *delay_ms,
        _ => 0,
    }
}

/// Most memory a frame delay may hold; older frames are dropped past it.
const MAX_DELAY_BYTES: usize = 1536 * 1024 * 1024;

/// Holds video frames back by a fixed time, for XSplit's stream delay.
pub struct FrameDelay {
    delay: Duration,
    queue: std::collections::VecDeque<(Instant, Arc<Frame>)>,
    bytes: usize,
}

impl FrameDelay {
    pub fn new(delay_ms: u32) -> FrameDelay {
        FrameDelay { delay: Duration::from_millis(delay_ms as u64), queue: Default::default(), bytes: 0 }
    }

    pub fn is_active(&self) -> bool {
        !self.delay.is_zero()
    }

    /// Adds a frame that arrived at `now`, and returns the newest frame that
    /// has waited long enough to be shown, if any.
    pub fn push(&mut self, now: Instant, frame: Arc<Frame>) -> Option<Arc<Frame>> {
        self.bytes += frame_bytes(&frame);
        self.queue.push_back((now, frame));
        let mut due = None;
        while let Some((t, _)) = self.queue.front() {
            if now.duration_since(*t) < self.delay && self.bytes <= MAX_DELAY_BYTES {
                break;
            }
            let (_, f) = self.queue.pop_front().unwrap();
            self.bytes -= frame_bytes(&f);
            due = Some(f);
        }
        due
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

fn frame_bytes(f: &Frame) -> usize {
    f.width as usize * f.height as usize * 4
}

/// Holds sound back by a fixed time, counted in samples so it stays exact.
pub struct SampleDelay {
    fifo: std::collections::VecDeque<f32>,
    len: usize,
}

impl SampleDelay {
    pub fn new(delay_ms: u32) -> SampleDelay {
        let len = (crate::audio::SAMPLE_RATE as u64 * delay_ms as u64 / 1000) as usize * CHANNELS;
        SampleDelay { fifo: Default::default(), len }
    }

    pub fn is_active(&self) -> bool {
        self.len > 0
    }

    /// Adds samples and moves the ones that have waited long enough to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.fifo.extend(input.iter().copied());
        while self.fifo.len() > self.len {
            out.push(self.fifo.pop_front().unwrap());
        }
    }
}

fn fastrand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(Instant::now().elapsed().as_nanos() as u64);
    h.finish()
}

/// Full argument list for reading an input: video as raw RGBA on stdout,
/// audio as f32le to `audio_url` (a TCP address we listen on).
pub fn input_command_args(spec: &InputSpec, canvas: &Canvas, audio_url: Option<&str>) -> Vec<String> {
    let mut a = vec![s("-hide_banner"), s("-nostdin"), s("-loglevel"), s("info"), s("-nostats")];
    a.extend(spec.args.iter().cloned());
    if spec.video {
        a.extend([
            s("-map"),
            s("0:v:0"),
            s("-vf"),
            format!(
                "fps={fps},scale=w=min(iw\\,{w}):h=min(ih\\,{h}):force_original_aspect_ratio=decrease,format=rgba",
                fps = canvas.fps,
                w = canvas.width,
                h = canvas.height
            ),
            s("-f"),
            s("rawvideo"),
            s("pipe:1"),
        ]);
    }
    if let (true, Some(url)) = (spec.audio, audio_url) {
        a.extend([
            s("-map"),
            s("0:a:0"),
            s("-ac"),
            CHANNELS.to_string(),
            s("-ar"),
            SAMPLE_RATE.to_string(),
            s("-f"),
            s("f32le"),
            url.to_string(),
        ]);
    }
    a
}

/// Find "1280x720" in an ffmpeg stream description line.
pub fn parse_frame_size(line: &str) -> Option<(u32, u32)> {
    for tok in line.split(|c: char| c == ' ' || c == ',' || c == '[') {
        if let Some((w, h)) = tok.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                if w >= 2 && h >= 2 && w <= 16384 && h <= 16384 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputState {
    Starting,
    Running { width: u32, height: u32 },
    Ended,
    Failed(String),
}

/// A live source read through ffmpeg. Restarts itself after errors while it
/// is alive; dropped or stopped, it kills ffmpeg.
pub struct LiveInput {
    pub key: String,
    pub frame: Arc<Mutex<Option<Arc<Frame>>>>,
    pub audio: Arc<AudioRing>,
    pub meter: Arc<Meter>,
    pub state: Arc<Mutex<InputState>>,
    pub has_audio: bool,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<JoinHandle<()>>,
}

impl LiveInput {
    pub fn start(key: String, source: SourceKind, canvas: Canvas, ffmpeg: PathBuf, log: crate::Log) -> LiveInput {
        let frame = Arc::new(Mutex::new(None));
        let audio = Arc::new(AudioRing::new(0.5));
        let meter = Arc::new(Meter::default());
        let state = Arc::new(Mutex::new(InputState::Starting));
        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        let has_audio = source.has_audio();
        let ctx = RunCtx {
            key: key.clone(),
            source,
            canvas,
            ffmpeg,
            log,
            frame: frame.clone(),
            audio: audio.clone(),
            meter: meter.clone(),
            state: state.clone(),
            stop: stop.clone(),
            child: child.clone(),
        };
        let thread = std::thread::Builder::new().name(format!("input {key}")).spawn(move || ctx.run()).ok();
        LiveInput { key, frame, audio, meter, state, has_audio, stop, child, thread }
    }

    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.frame.lock().clone()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for LiveInput {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunCtx {
    key: String,
    source: SourceKind,
    canvas: Canvas,
    ffmpeg: PathBuf,
    log: crate::Log,
    frame: Arc<Mutex<Option<Arc<Frame>>>>,
    audio: Arc<AudioRing>,
    meter: Arc<Meter>,
    state: Arc<Mutex<InputState>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

enum Outcome {
    Stopped,
    Ended,
    NoAudioStream,
    Failed(String),
}

impl RunCtx {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn run(self) {
        let mut want_audio = true;
        let mut use_ddagrab = true;
        let mut backoff = Duration::from_secs(1);
        while !self.stopped() {
            let started = Instant::now();
            let outcome = self.run_once(want_audio, use_ddagrab);
            match outcome {
                Outcome::Stopped => break,
                Outcome::Ended => {
                    *self.state.lock() = InputState::Ended;
                    break;
                }
                Outcome::NoAudioStream => {
                    want_audio = false;
                    continue;
                }
                Outcome::Failed(msg) => {
                    if use_ddagrab && matches!(self.source, SourceKind::Screen { .. }) && cfg!(windows) {
                        use_ddagrab = false;
                        self.log.warn(format!("{}: fast screen capture failed, falling back to GDI capture", self.key));
                        continue;
                    }
                    self.log.warn(format!("{}: {msg}", self.key));
                    *self.state.lock() = InputState::Failed(msg);
                    if started.elapsed() > Duration::from_secs(10) {
                        backoff = Duration::from_secs(1);
                    }
                    let until = Instant::now() + backoff;
                    while Instant::now() < until && !self.stopped() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                }
            }
        }
    }

    fn run_once(&self, want_audio: bool, use_ddagrab: bool) -> Outcome {
        let mut spec = match input_spec(&self.source, &self.canvas, Os::current(), use_ddagrab) {
            Ok(s) => s,
            Err(e) => {
                *self.state.lock() = InputState::Failed(e.clone());
                // Configuration errors will not fix themselves; idle until stopped.
                while !self.stopped() {
                    std::thread::sleep(Duration::from_millis(200));
                }
                return Outcome::Stopped;
            }
        };
        spec.audio &= want_audio;
        let listener = if spec.audio { TcpListener::bind("127.0.0.1:0").ok() } else { None };
        let audio_url = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| format!("tcp://{a}"));
        if spec.audio && audio_url.is_none() {
            spec.audio = false;
        }
        let args = input_command_args(&spec, &self.canvas, audio_url.as_deref());
        let mut cmd = command(&self.ffmpeg);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Outcome::Failed(format!("cannot start ffmpeg ({}): {e}", self.ffmpeg.display())),
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self.child.lock() = Some(child);

        // stderr: find the output frame size and remember the last error line.
        let (size_tx, size_rx) = crossbeam_channel::bounded::<(u32, u32)>(1);
        let last_err = Arc::new(Mutex::new(String::new()));
        let no_audio = Arc::new(AtomicBool::new(false));
        let err_thread = stderr.map(|e| {
            let last_err = last_err.clone();
            let no_audio = no_audio.clone();
            std::thread::spawn(move || {
                let mut in_output0 = false;
                let mut sent = false;
                for line in BufReader::new(e).lines().map_while(Result::ok) {
                    let t = line.trim();
                    if t.starts_with("Output #0") {
                        in_output0 = true;
                    } else if t.starts_with("Output #1") {
                        in_output0 = false;
                    }
                    if in_output0 && !sent && t.contains("Video: rawvideo") {
                        if let Some(sz) = parse_frame_size(t) {
                            let _ = size_tx.send(sz);
                            sent = true;
                        }
                    }
                    if t.contains("matches no streams") || t.contains("does not contain any stream") {
                        no_audio.store(true, Ordering::SeqCst);
                    }
                    let lower = t.to_ascii_lowercase();
                    if lower.contains("error") || lower.contains("could not") || lower.contains("cannot") || lower.contains("no such") || lower.contains("invalid") {
                        *last_err.lock() = t.to_string();
                    }
                }
            })
        });

        // Audio: ffmpeg connects to our listener and streams f32le.
        let delay_ms = stream_delay_ms(&self.source);
        let audio_thread = listener.map(|l| {
            let mut delay = SampleDelay::new(delay_ms);
            let mut delayed = Vec::new();
            let ring = self.audio.clone();
            let meter = self.meter.clone();
            let stop = self.stop.clone();
            std::thread::spawn(move || {
                let _ = l.set_nonblocking(true);
                let deadline = Instant::now() + Duration::from_secs(30);
                let stream: Option<TcpStream> = loop {
                    match l.accept() {
                        Ok((s, _)) => break Some(s),
                        Err(_) if stop.load(Ordering::SeqCst) || Instant::now() > deadline => break None,
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                };
                let Some(mut stream) = stream else { return };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = vec![0u8; 4 * CHANNELS * 480];
                let mut carry: Vec<u8> = Vec::new();
                let mut samples = Vec::new();
                loop {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            carry.extend_from_slice(&buf[..n]);
                            let whole = carry.len() - carry.len() % (4 * CHANNELS);
                            samples.clear();
                            samples.extend(carry[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                            carry.drain(..whole);
                            let samples = if delay.is_active() {
                                delayed.clear();
                                delay.push(&samples, &mut delayed);
                                &delayed
                            } else {
                                &samples
                            };
                            ring.push(samples);
                            meter.update(samples);
                        }
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                        Err(_) => break,
                    }
                }
            })
        });

        // Video: fixed-size RGBA frames on stdout.
        let mut got_frame = false;
        if let (true, Some(mut out)) = (spec.video, stdout) {
            let size = loop {
                match size_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(sz) => break Some(sz),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        if self.stopped() || self.child_exited() {
                            break None;
                        }
                    }
                    Err(_) => break None,
                }
            };
            if let Some((w, h)) = size {
                *self.state.lock() = InputState::Running { width: w, height: h };
                let n = w as usize * h as usize * 4;
                let mut delay = FrameDelay::new(delay_ms);
                loop {
                    let mut buf = vec![0u8; n];
                    if out.read_exact(&mut buf).is_err() {
                        break;
                    }
                    got_frame = true;
                    let frame = Frame::from_rgba(w, h, buf).map(Arc::new);
                    if delay.is_active() {
                        if let Some(f) = frame {
                            if let Some(due) = delay.push(Instant::now(), f) {
                                *self.frame.lock() = Some(due);
                            }
                        }
                    } else {
                        *self.frame.lock() = frame;
                    }
                    if self.stopped() {
                        break;
                    }
                }
            }
        } else {
            *self.state.lock() = InputState::Running { width: 0, height: 0 };
        }

        // Wait for ffmpeg to finish (audio-only inputs block here).
        loop {
            if self.stopped() {
                if let Some(mut c) = self.child.lock().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                break;
            }
            if self.child_exited() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let status = self.child.lock().take().and_then(|mut c| c.wait().ok());
        if let Some(t) = err_thread {
            let _ = t.join();
        }
        if let Some(t) = audio_thread {
            let _ = t.join();
        }
        if let Some(tmp) = spec.temp_file {
            let _ = std::fs::remove_file(tmp);
        }
        if self.stopped() {
            return Outcome::Stopped;
        }
        if spec.audio && no_audio.load(Ordering::SeqCst) {
            return Outcome::NoAudioStream;
        }
        let ok = status.map(|s| s.success()).unwrap_or(false);
        if ok && !spec.live {
            return Outcome::Ended;
        }
        let err = last_err.lock().clone();
        if ok && got_frame {
            Outcome::Failed(s("the source stopped sending"))
        } else {
            Outcome::Failed(if err.is_empty() { s("ffmpeg could not open this source") } else { err })
        }
    }

    fn child_exited(&self) -> bool {
        match self.child.lock().as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(Some(_))),
            None => true,
        }
    }
}

/// Capture devices ffmpeg can open.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceList {
    pub video: Vec<String>,
    pub audio: Vec<String>,
}

/// Parse `ffmpeg -list_devices true -f dshow -i dummy` output (both the old
/// sectioned layout and the newer "(video)"/"(audio)" suffix layout).
pub fn parse_dshow_devices(text: &str) -> DeviceList {
    let mut list = DeviceList::default();
    let mut section: Option<bool> = None; // Some(true) = video
    for line in text.lines() {
        if line.contains("DirectShow video devices") {
            section = Some(true);
            continue;
        }
        if line.contains("DirectShow audio devices") {
            section = Some(false);
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let Some(start) = line.find('"') else { continue };
        let Some(len) = line[start + 1..].find('"') else { continue };
        let name = line[start + 1..start + 1 + len].to_string();
        let rest = &line[start + 1 + len + 1..];
        let is_video = if rest.contains("(video)") {
            Some(true)
        } else if rest.contains("(audio)") {
            Some(false)
        } else if rest.contains("(none)") {
            None
        } else {
            section
        };
        match is_video {
            Some(true) if !list.video.contains(&name) => list.video.push(name),
            Some(false) if !list.audio.contains(&name) => list.audio.push(name),
            _ => {}
        }
    }
    list
}

/// List cameras and audio inputs on this computer.
pub fn list_devices(ffmpeg: &Path) -> DeviceList {
    match Os::current() {
        Os::Windows => {
            let out = command(ffmpeg).args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]).output();
            out.map(|o| parse_dshow_devices(&String::from_utf8_lossy(&o.stderr))).unwrap_or_default()
        }
        Os::Linux => {
            let mut list = DeviceList::default();
            if let Ok(rd) = std::fs::read_dir("/dev") {
                let mut v: Vec<String> = rd
                    .flatten()
                    .map(|e| e.path().to_string_lossy().into_owned())
                    .filter(|p| p.starts_with("/dev/video"))
                    .collect();
                v.sort();
                list.video = v;
            }
            list.audio.push(s("default"));
            if let Ok(o) = Command::new("pactl").args(["list", "short", "sources"]).output() {
                for line in String::from_utf8_lossy(&o.stdout).lines() {
                    if let Some(name) = line.split('\t').nth(1) {
                        list.audio.push(name.to_string());
                    }
                }
            }
            list
        }
        Os::MacOs => {
            let out = command(ffmpeg).args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""]).output();
            let mut list = DeviceList::default();
            if let Ok(o) = out {
                let text = String::from_utf8_lossy(&o.stderr);
                let mut video = true;
                for line in text.lines() {
                    if line.contains("video devices") {
                        video = true;
                    } else if line.contains("audio devices") {
                        video = false;
                    } else if let Some(i) = line.rfind("] [") {
                        if let Some(close) = line[i + 3..].find(']') {
                            let name = line[i + 3 + close + 1..].trim().to_string();
                            if video {
                                list.video.push(name);
                            } else {
                                list.audio.push(name);
                            }
                        }
                    }
                }
            }
            list
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn frame_delay_holds_frames_back() {
        let mut d = FrameDelay::new(1000);
        let t0 = Instant::now();
        let f = |v: u8| Arc::new(Frame::from_rgba(1, 1, vec![v; 4]).unwrap());
        assert!(d.push(t0, f(1)).is_none());
        assert!(d.push(t0 + Duration::from_millis(500), f(2)).is_none());
        let out = d.push(t0 + Duration::from_millis(1100), f(3)).unwrap();
        assert_eq!(out.data[0], 1);
        let out = d.push(t0 + Duration::from_millis(1600), f(4)).unwrap();
        assert_eq!(out.data[0], 2);
        assert_eq!(d.len(), 2);
        assert!(!FrameDelay::new(0).is_active());
    }

    #[test]
    fn sample_delay_is_exact() {
        let mut d = SampleDelay::new(10); // 480 frames of stereo
        let mut out = Vec::new();
        d.push(&vec![1.0; 960], &mut out);
        assert!(out.is_empty());
        d.push(&vec![2.0; 100], &mut out);
        assert_eq!(out, vec![1.0; 100]);
        assert!(!SampleDelay::new(0).is_active());
    }
    use super::*;

    #[test]
    fn display_indexes() {
        assert_eq!(display_index(r"\\.\DISPLAY2"), Some(1));
        assert_eq!(display_index("1"), Some(0));
        assert_eq!(display_index("desktop"), None);
    }

    #[test]
    fn frame_size_from_stream_line() {
        let l = "Stream #0:0: Video: rawvideo (RGBA / 0x41424752), rgba(pc, gbr/unknown/unknown, progressive), 1280x720 [SAR 1:1 DAR 16:9], q=2-31, 884736 kb/s, 30 fps";
        assert_eq!(parse_frame_size(l), Some((1280, 720)));
        assert_eq!(parse_frame_size("Stream #0:0: Video: rawvideo (RGBA / 0x41424752)"), None);
    }

    #[test]
    fn dshow_devices_both_layouts() {
        let new = r#"[dshow @ 0000] "HD Pro Webcam C920" (video)
[dshow @ 0000]   Alternative name "@device_pnp_\\?\usb#vid_046d"
[dshow @ 0000] "Microphone (USB Audio CODEC )" (audio)
[dshow @ 0000] "OBS Virtual Camera" (none)"#;
        let l = parse_dshow_devices(new);
        assert_eq!(l.video, ["HD Pro Webcam C920"]);
        assert_eq!(l.audio, ["Microphone (USB Audio CODEC )"]);
        let old = "[dshow @ 01] DirectShow video devices\n[dshow @ 01]  \"Cam A\"\n[dshow @ 01] DirectShow audio devices\n[dshow @ 01]  \"Mic B\"";
        let l = parse_dshow_devices(old);
        assert_eq!(l.video, ["Cam A"]);
        assert_eq!(l.audio, ["Mic B"]);
    }

    #[test]
    fn windows_inputs() {
        let c = Canvas::default();
        let deck = input_spec(
            &SourceKind::Camera { device: "Blackmagic DeckLink Quad HDMI Recorder".into(), moniker: r"@device:pnp:\\?\decklink#avstream#6&211cb08&0&0#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\decklinkcapture3".into() },
            &c,
            Os::Windows,
            true,
        )
        .unwrap();
        assert!(deck.args.contains(&r"video=@device_pnp_\\?\decklink#avstream#6&211cb08&0&0#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\decklinkcapture3".to_string()));
        let cam = input_spec(&SourceKind::Camera { device: "Cam".into(), moniker: String::new() }, &c, Os::Windows, true).unwrap();
        assert_eq!(cam.args.last().unwrap(), "video=Cam");
        let scr = input_spec(&SourceKind::Screen { display: r"\\.\DISPLAY2".into(), show_cursor: true }, &c, Os::Windows, true).unwrap();
        assert!(scr.args.iter().any(|a| a.starts_with("ddagrab=output_idx=1")));
        let scr = input_spec(&SourceKind::Screen { display: r"\\.\DISPLAY2".into(), show_cursor: false }, &c, Os::Windows, false).unwrap();
        assert!(scr.args.contains(&"gdigrab".to_string()) && scr.args.contains(&"desktop".to_string()));
        let mic = input_spec(&SourceKind::AudioInput { device: "Mic".into() }, &c, Os::Windows, true).unwrap();
        assert!(!mic.video && mic.audio);
        let win = input_spec(&SourceKind::Window { title: "Lyrics".into(), executable: String::new() }, &c, Os::Windows, true).unwrap();
        assert_eq!(win.args.last().unwrap(), "title=Lyrics");
    }

    #[test]
    fn linux_inputs_and_files() {
        let c = Canvas::default();
        let cam = input_spec(&SourceKind::Camera { device: String::new(), moniker: String::new() }, &c, Os::Linux, true).unwrap();
        assert_eq!(cam.args, ["-f", "v4l2", "-i", "/dev/video0"]);
        assert!(input_spec(&SourceKind::Window { title: "x".into(), executable: String::new() }, &c, Os::Linux, true).is_err());
        let f = input_spec(&SourceKind::MediaFile { path: "a.mp4".into(), looping: true }, &c, Os::Linux, true).unwrap();
        assert_eq!(f.args, ["-stream_loop", "-1", "-re", "-i", "a.mp4"]);
        assert!(!f.live);
        let args = input_command_args(&f, &c, Some("tcp://127.0.0.1:5000"));
        assert!(args.contains(&"pipe:1".to_string()) && args.last().unwrap() == "tcp://127.0.0.1:5000");
    }

    #[test]
    fn playlist_writes_concat_file() {
        let c = Canvas::default();
        let spec = input_spec(&SourceKind::Playlist { paths: vec![r"C:\a.mp4".into(), "b's.mp4".into()], looping: false }, &c, Os::Windows, true).unwrap();
        let tmp = spec.temp_file.clone().unwrap();
        let text = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(text, "file 'C:/a.mp4'\nfile 'b'\\''s.mp4'\n");
        std::fs::remove_file(tmp).unwrap();
    }
}
