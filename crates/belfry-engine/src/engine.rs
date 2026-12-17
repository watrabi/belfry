//! The engine thread: a steady clock that composites preview and live
//! output, mixes audio, runs transitions, and feeds the outputs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use belfry_scene::{Canvas, Layer, Project, SourceKind};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;

use crate::audio::{mix_into, Levels, CHANNELS, SAMPLE_RATE};
use crate::compositor::{composite, VideoProvider};
use crate::ffmpeg::{find_ffmpeg, InputState, LiveInput};
use crate::frame::Frame;
use crate::output::{OutputConfig, OutputSession, OutputStats};
use crate::sources::StaticSources;
use crate::Log;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transition {
    Cut,
    Fade { ms: u32 },
}

impl Default for Transition {
    fn default() -> Self {
        Transition::Fade { ms: 500 }
    }
}

enum Command {
    Take,
    StartOutput(OutputConfig),
    StopOutput,
    Screenshot(PathBuf),
    SetMonitor(Option<String>),
    StopMonitor,
    RestartInput(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MeterOwner {
    Global { id: String },
    Layer { scene_id: String, layer_id: String },
}

/// One row of the audio mixer.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterEntry {
    pub owner: MeterOwner,
    pub label: String,
    /// Post-fader levels.
    pub levels: Levels,
    pub volume: f32,
    pub muted: bool,
    /// Whether this source is heard in the live output right now.
    pub live: bool,
}

/// What the UI shows: half-size pictures of preview and live output.
#[derive(Default, Clone)]
pub struct Display {
    pub preview: Option<Arc<Frame>>,
    pub program: Option<Arc<Frame>>,
    pub generation: u64,
}

#[derive(Debug, Clone, Default)]
pub struct EngineStats {
    pub render_ms: f32,
    pub late_ticks: u64,
    pub transition_progress: Option<f32>,
}

pub struct Shared {
    pub project: Mutex<Project>,
    pub preview_scene: Mutex<String>,
    pub program_scene: Mutex<String>,
    pub transition: Mutex<Transition>,
    pub swap_on_take: AtomicBool,
    /// Start videos from the beginning when their scene goes live.
    pub restart_media_on_live: AtomicBool,
    /// Small pictures of every scene for the scene tiles.
    pub thumbs: Mutex<HashMap<String, Arc<Frame>>>,
    pub thumbs_generation: std::sync::atomic::AtomicU64,
    pub display: Mutex<Display>,
    pub meters: Mutex<Vec<MeterEntry>>,
    pub master: Mutex<Levels>,
    pub output: Mutex<Option<OutputStats>>,
    pub inputs: Mutex<HashMap<String, InputState>>,
    pub monitoring: AtomicBool,
    pub stats: Mutex<EngineStats>,
    pub ffmpeg: Mutex<PathBuf>,
    pub log: Log,
    running: AtomicBool,
}

pub struct Engine {
    pub shared: Arc<Shared>,
    tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(project: Project, ffmpeg: Option<PathBuf>) -> Engine {
        let first = project.scenes.first().map(|s| s.id.clone()).unwrap_or_default();
        let log = Log::default();
        let ffmpeg = find_ffmpeg(ffmpeg.as_deref());
        match crate::ffmpeg::ffmpeg_version(&ffmpeg) {
            Ok(v) => log.info(format!("Using {v}")),
            Err(e) => log.error(format!("ffmpeg not found ({e}). Cameras, screens, media and streaming need ffmpeg; see the README.")),
        }
        let shared = Arc::new(Shared {
            project: Mutex::new(project),
            preview_scene: Mutex::new(first.clone()),
            program_scene: Mutex::new(first),
            transition: Mutex::new(Transition::default()),
            swap_on_take: AtomicBool::new(false),
            restart_media_on_live: AtomicBool::new(true),
            thumbs: Mutex::new(HashMap::new()),
            thumbs_generation: std::sync::atomic::AtomicU64::new(0),
            display: Mutex::new(Display::default()),
            meters: Mutex::new(Vec::new()),
            master: Mutex::new(Levels::default()),
            output: Mutex::new(None),
            inputs: Mutex::new(HashMap::new()),
            monitoring: AtomicBool::new(false),
            stats: Mutex::new(EngineStats::default()),
            ffmpeg: Mutex::new(ffmpeg),
            log,
            running: AtomicBool::new(true),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        let s = shared.clone();
        let thread = std::thread::Builder::new().name("belfry engine".into()).spawn(move || run(s, rx)).ok();
        Engine { shared, tx, thread }
    }

    pub fn log(&self) -> &Log {
        &self.shared.log
    }

    /// Put the preview scene on air, using the current transition.
    pub fn take(&self) {
        let _ = self.tx.send(Command::Take);
    }

    /// Send a scene straight to the live output.
    pub fn go_live_with(&self, scene_id: &str) {
        *self.shared.preview_scene.lock() = scene_id.to_string();
        self.take();
    }

    pub fn start_output(&self, cfg: OutputConfig) {
        let _ = self.tx.send(Command::StartOutput(cfg));
    }

    pub fn stop_output(&self) {
        let _ = self.tx.send(Command::StopOutput);
    }

    pub fn screenshot(&self, path: PathBuf) {
        let _ = self.tx.send(Command::Screenshot(path));
    }

    pub fn set_monitor(&self, on: bool, device: Option<String>) {
        let _ = self.tx.send(if on { Command::SetMonitor(device) } else { Command::StopMonitor });
    }

    /// Play a video or playlist input again from the start.
    pub fn restart_input(&self, key: &str) {
        let _ = self.tx.send(Command::RestartInput(key.to_string()));
    }

    pub fn is_streaming(&self) -> bool {
        self.shared.output.lock().as_ref().map(|s| s.running).unwrap_or(false)
    }

    pub fn ffmpeg_path(&self) -> PathBuf {
        self.shared.ffmpeg.lock().clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct InputSlot {
    input: LiveInput,
    source: SourceKind,
    last_used: Instant,
}

/// True for sources that play a file from the start (not live devices).
fn is_media(src: &SourceKind) -> bool {
    matches!(src, SourceKind::MediaFile { .. } | SourceKind::Playlist { .. })
}

/// Inputs of the visible media layers in a scene (and scenes inside it).
fn media_inputs(project: &Project, scene_id: &str) -> HashMap<String, SourceKind> {
    let mut out = HashMap::new();
    for scene in project.scene_closure(scene_id) {
        for l in scene.layers.iter().filter(|l| l.visible && is_media(&l.source)) {
            if let Some(k) = l.source.input_key() {
                out.entry(k).or_insert_with(|| l.source.clone());
            }
        }
    }
    out
}

struct Provider<'a> {
    statics: &'a StaticSources,
    inputs: &'a HashMap<String, InputSlot>,
    now: f64,
}

impl VideoProvider for Provider<'_> {
    fn video(&self, layer: &Layer, size: (u32, u32), program: bool) -> Option<Arc<Frame>> {
        match layer.source.input_key() {
            Some(key) => {
                let slot = self.inputs.get(&key)?;
                if let Some(f) = slot.input.latest() {
                    return Some(f);
                }
                if program {
                    return None;
                }
                let msg = match &*slot.input.state.lock() {
                    InputState::Starting | InputState::Running { .. } => format!("{}\nstarting…", layer.name),
                    InputState::Ended => format!("{}\nfinished", layer.name),
                    InputState::Failed(e) => format!("{}\n{e}", layer.name),
                };
                Some(self.statics.placeholder(&msg, size))
            }
            None => self.statics.video(layer, size, program, self.now),
        }
    }
}

/// Inputs needed to show these scenes, plus the always-on audio devices.
fn needed_inputs(project: &Project, scenes: &[&str]) -> HashMap<String, SourceKind> {
    let mut out = HashMap::new();
    for id in scenes {
        for scene in project.scene_closure(id) {
            for l in &scene.layers {
                // Hidden videos wait until they are shown, so they start from
                // the beginning; hidden cameras keep running so showing them
                // is instant.
                if !l.visible && is_media(&l.source) {
                    continue;
                }
                if let Some(k) = l.source.input_key() {
                    out.entry(k).or_insert_with(|| l.source.clone());
                }
            }
        }
    }
    for g in &project.global_audio {
        let src = SourceKind::AudioInput { device: g.device.clone() };
        if let Some(k) = src.input_key() {
            out.entry(k).or_insert(src);
        }
    }
    out
}

/// Gain for every audio input heard in `scene_id`, plus global devices.
pub fn audio_gains(project: &Project, scene_id: Option<&str>, include_globals: bool) -> HashMap<String, f32> {
    let mut g: HashMap<String, f32> = HashMap::new();
    if let Some(id) = scene_id {
        for scene in project.scene_closure(id) {
            for l in &scene.layers {
                if !l.visible || !l.source.has_audio() {
                    continue;
                }
                if let Some(k) = l.source.input_key() {
                    let v = if l.muted { 0.0 } else { l.volume };
                    let e = g.entry(k).or_insert(0.0);
                    *e = e.max(v);
                }
            }
        }
    }
    if include_globals {
        for a in &project.global_audio {
            if let Some(k) = (SourceKind::AudioInput { device: a.device.clone() }).input_key() {
                let v = if a.muted { 0.0 } else { a.volume };
                let e = g.entry(k).or_insert(0.0);
                *e = e.max(v);
            }
        }
    }
    g
}

fn scale_levels(l: Levels, gain: f32) -> Levels {
    Levels { peak: l.peak.map(|v| v * gain), rms: l.rms.map(|v| v * gain) }
}

struct TransitionRun {
    from: String,
    started: Instant,
    duration: Duration,
}

fn run(shared: Arc<Shared>, rx: Receiver<Command>) {
    let statics = StaticSources::default();
    let mut inputs: HashMap<String, InputSlot> = HashMap::new();
    // Restarted inputs warming up; they replace the old one at their first frame.
    let mut fresh: HashMap<String, (LiveInput, Instant)> = HashMap::new();
    let mut thumb_next = 0usize;
    let mut thumb_scenes: HashMap<String, (belfry_scene::Scene, Instant)> = HashMap::new();
    let mut output: Option<OutputSession> = None;
    #[cfg(feature = "monitor")]
    let mut monitor: Option<crate::monitor::Monitor> = None;
    let mut transition: Option<TransitionRun> = None;
    let mut screenshots: Vec<PathBuf> = Vec::new();
    let mut canvas: Option<Canvas> = None;
    let mut audio_carry = 0u64;
    let mut generation = 0u64;
    let started = Instant::now();
    let mut next = Instant::now();
    let mut scratch = Vec::new();
    let mut last_render_ms = 0.0f32;

    while shared.running.load(Ordering::SeqCst) {
        let project = shared.project.lock().clone();
        let c = project.canvas;
        if canvas != Some(c) {
            if canvas.is_some() && output.is_some() {
                shared.log.warn("The canvas size changed while live; stop and start the stream to use the new size.");
            }
            canvas = Some(c);
        }
        let fps = c.fps.clamp(1, 120);
        let tick = Duration::from_secs_f64(1.0 / fps as f64);

        // Commands from the UI.
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::Take => {
                    let preview = shared.preview_scene.lock().clone();
                    let program = shared.program_scene.lock().clone();
                    if preview == program {
                        continue;
                    }
                    match *shared.transition.lock() {
                        Transition::Cut => transition = None,
                        Transition::Fade { ms } => {
                            transition = Some(TransitionRun { from: program.clone(), started: Instant::now(), duration: Duration::from_millis(ms.max(1) as u64) })
                        }
                    }
                    *shared.program_scene.lock() = preview.clone();
                    if shared.restart_media_on_live.load(Ordering::SeqCst) {
                        let already_live = media_inputs(&project, &program);
                        for (k, src) in media_inputs(&project, &preview) {
                            if already_live.contains_key(&k) || !inputs.contains_key(&k) {
                                continue;
                            }
                            let ff = shared.ffmpeg.lock().clone();
                            fresh.insert(k.clone(), (LiveInput::start(k, src, c, ff, shared.log.clone()), Instant::now()));
                        }
                    }
                    if shared.swap_on_take.load(Ordering::SeqCst) {
                        *shared.preview_scene.lock() = program;
                    }
                    let name = project.scene(&preview).map(|s| s.name.clone()).unwrap_or(preview);
                    shared.log.info(format!("Live: {name}"));
                }
                Command::StartOutput(cfg) => {
                    if let Some(o) = output.take() {
                        o.stop();
                    }
                    let ff = shared.ffmpeg.lock().clone();
                    match OutputSession::start(&cfg, c, &ff, shared.log.clone()) {
                        Ok(o) => output = Some(o),
                        Err(e) => {
                            shared.log.error(format!("Could not go live: {e}"));
                            *shared.output.lock() = Some(OutputStats { exited: Some(e), ..Default::default() });
                        }
                    }
                }
                Command::StopOutput => {
                    if let Some(o) = output.take() {
                        o.stop();
                        shared.log.info("Output stopped");
                    }
                    *shared.output.lock() = None;
                }
                Command::Screenshot(p) => screenshots.push(p),
                Command::RestartInput(k) => {
                    if let Some(slot) = inputs.get(&k) {
                        let ff = shared.ffmpeg.lock().clone();
                        let src = slot.source.clone();
                        fresh.insert(k.clone(), (LiveInput::start(k, src, c, ff, shared.log.clone()), Instant::now()));
                    }
                }
                #[cfg(feature = "monitor")]
                Command::SetMonitor(dev) => match crate::monitor::Monitor::start(dev.as_deref()) {
                    Ok(m) => {
                        monitor = Some(m);
                        shared.monitoring.store(true, Ordering::SeqCst);
                    }
                    Err(e) => {
                        shared.log.error(format!("Monitoring: {e}"));
                        shared.monitoring.store(false, Ordering::SeqCst);
                    }
                },
                #[cfg(feature = "monitor")]
                Command::StopMonitor => {
                    monitor = None;
                    shared.monitoring.store(false, Ordering::SeqCst);
                }
                #[cfg(not(feature = "monitor"))]
                Command::SetMonitor(_) | Command::StopMonitor => shared.log.warn("This build has no audio monitoring."),
            }
        }

        let preview_id = shared.preview_scene.lock().clone();
        let program_id = shared.program_scene.lock().clone();
        let t0 = Instant::now();

        // Keep the inputs we need running; stop the rest after a grace period.
        let mut wanted_scenes = vec![preview_id.as_str(), program_id.as_str()];
        if let Some(t) = &transition {
            wanted_scenes.push(t.from.as_str());
        }
        let wanted = needed_inputs(&project, &wanted_scenes);
        let now = Instant::now();
        for (key, src) in &wanted {
            match inputs.get_mut(key) {
                Some(slot) => slot.last_used = now,
                None => {
                    let ff = shared.ffmpeg.lock().clone();
                    let input = LiveInput::start(key.clone(), src.clone(), c, ff, shared.log.clone());
                    inputs.insert(key.clone(), InputSlot { input, source: src.clone(), last_used: now });
                }
            }
        }
        // Media that is no longer shown stops at once, so it starts from the
        // beginning next time; devices get a grace period.
        inputs.retain(|key, slot| {
            let grace = if is_media(&slot.source) { Duration::ZERO } else { Duration::from_secs(5) };
            wanted.contains_key(key) || now.duration_since(slot.last_used) <= grace
        });
        let ready: Vec<String> = fresh
            .iter()
            .filter(|(_, (inp, t))| inp.latest().is_some() || t.elapsed() > Duration::from_secs(3))
            .map(|(k, _)| k.clone())
            .collect();
        for k in ready {
            if let Some((inp, _)) = fresh.remove(&k) {
                if let Some(slot) = inputs.get_mut(&k) {
                    slot.input = inp;
                }
            }
        }
        fresh.retain(|k, _| inputs.contains_key(k));
        *shared.inputs.lock() = inputs.iter().map(|(k, s)| (k.clone(), s.input.state.lock().clone())).collect();

        // Pictures.
        let provider = Provider { statics: &statics, inputs: &inputs, now: started.elapsed().as_secs_f64() };
        let mut program = Frame::new(c.width, c.height);
        composite(&project, &program_id, &provider, &mut program, true);
        let mut fade_t = None;
        if let Some(t) = &transition {
            let p = t.started.elapsed().as_secs_f32() / t.duration.as_secs_f32();
            if p >= 1.0 {
                transition = None;
            } else {
                let mut from = Frame::new(c.width, c.height);
                composite(&project, &t.from, &provider, &mut from, true);
                let mut mixed = Frame::new(c.width, c.height);
                mixed.mix_of(&from, &program, p);
                program = mixed;
                fade_t = Some(p);
            }
        }
        let program = Arc::new(program);
        let mut preview = Frame::new((c.width / 2).max(1), (c.height / 2).max(1));
        composite(&project, &preview_id, &provider, &mut preview, false);

        // Sound: pull exactly one tick of samples from every input.
        audio_carry += SAMPLE_RATE as u64;
        let frames = (audio_carry / fps as u64) as usize;
        audio_carry %= fps as u64;
        let live_gains = audio_gains(&project, Some(&program_id), true);
        let from_gains = transition.as_ref().map(|t| audio_gains(&project, Some(&t.from), true));
        let mut pulled: HashMap<&str, Vec<f32>> = HashMap::new();
        for (k, slot) in &inputs {
            if slot.input.has_audio {
                slot.input.audio.pull(frames, &mut scratch);
                pulled.insert(k.as_str(), scratch.clone());
            }
        }
        let gain_for = |k: &str| -> f32 {
            let live = live_gains.get(k).copied().unwrap_or(0.0);
            match (&from_gains, fade_t) {
                (Some(fg), Some(t)) => {
                    let from = fg.get(k).copied().unwrap_or(0.0);
                    from * (1.0 - t) + live * t
                }
                _ => live,
            }
        };
        let mix_inputs: Vec<(&[f32], f32)> = pulled.iter().map(|(k, v)| (v.as_slice(), gain_for(k))).filter(|(_, g)| *g > 0.0).collect();
        let mut master = vec![0f32; frames * CHANNELS];
        mix_into(&mix_inputs, &mut master);
        *shared.master.lock() = Levels::measure(&master);

        // Meter rows: always-on devices, then live scene sources, then preview-only ones.
        let mut rows = Vec::new();
        let mut taken: HashMap<String, Levels> = inputs.iter().filter(|(_, s)| s.input.has_audio).map(|(k, s)| (k.clone(), s.input.meter.take())).collect();
        for a in &project.global_audio {
            let k = (SourceKind::AudioInput { device: a.device.clone() }).input_key().unwrap_or_default();
            let gain = if a.muted { 0.0 } else { a.volume };
            let lv = taken.get(&k).copied().unwrap_or_default();
            rows.push(MeterEntry { owner: MeterOwner::Global { id: a.id.clone() }, label: a.name.clone(), levels: scale_levels(lv, gain), volume: a.volume, muted: a.muted, live: true });
        }
        let mut seen = Vec::new();
        for (scene_id, live) in [(&program_id, true), (&preview_id, false)] {
            for scene in project.scene_closure(scene_id) {
                for l in &scene.layers {
                    if !l.source.has_audio() || seen.contains(&(scene.id.clone(), l.id.clone())) {
                        continue;
                    }
                    seen.push((scene.id.clone(), l.id.clone()));
                    let k = l.source.input_key().unwrap_or_default();
                    let gain = if l.muted || !l.visible { 0.0 } else { l.volume };
                    let lv = taken.remove(&k).unwrap_or_default();
                    rows.push(MeterEntry {
                        owner: MeterOwner::Layer { scene_id: scene.id.clone(), layer_id: l.id.clone() },
                        label: if live { l.name.clone() } else { format!("{} (preview)", l.name) },
                        levels: scale_levels(lv, gain),
                        volume: l.volume,
                        muted: l.muted,
                        live: live && l.visible,
                    });
                }
            }
        }
        *shared.meters.lock() = rows;

        // Outputs.
        if let Some(o) = &output {
            o.push(program.clone(), master.clone());
            let mut st = o.stats.lock().clone();
            if !o.is_running() {
                st.running = false;
                if st.exited.is_none() {
                    st.exited = Some(if st.last_message.is_empty() { "the encoder stopped".into() } else { st.last_message.clone() });
                }
            }
            let stopped = !st.running;
            *shared.output.lock() = Some(st.clone());
            if stopped {
                shared.log.error(format!("Output ended: {}", st.exited.clone().unwrap_or_default()));
                output = None;
            }
        }
        #[cfg(feature = "monitor")]
        if let Some(m) = monitor.as_mut() {
            m.push(&master);
        }
        for path in screenshots.drain(..) {
            let f = program.clone();
            let log = shared.log.clone();
            std::thread::spawn(move || match save_png(&f, &path) {
                Ok(()) => log.info(format!("Screenshot saved: {}", path.display())),
                Err(e) => log.error(format!("Screenshot failed: {e}")),
            });
        }

        // Publish to the UI.
        generation += 1;
        let program_small = Arc::new(program.half());
        *shared.display.lock() = Display { preview: Some(Arc::new(preview)), program: Some(program_small), generation };

        // One scene thumbnail per tick. Active scenes refresh twice a second;
        // others only when they change, so they keep the last camera picture.
        if !project.scenes.is_empty() {
            thumb_next %= project.scenes.len();
            let scene = &project.scenes[thumb_next];
            thumb_next += 1;
            let active = scene.id == preview_id || scene.id == program_id;
            let due = match thumb_scenes.get(&scene.id) {
                None => true,
                Some((old, at)) => old != scene || (active && at.elapsed() > Duration::from_millis(500)),
            };
            if due {
                let tw = 256u32;
                let th = ((tw as u64 * c.height as u64) / c.width.max(1) as u64).max(1) as u32;
                let mut thumb = Frame::new(tw, th);
                composite(&project, &scene.id, &provider, &mut thumb, true);
                shared.thumbs.lock().insert(scene.id.clone(), Arc::new(thumb));
                shared.thumbs_generation.fetch_add(1, Ordering::SeqCst);
                thumb_scenes.insert(scene.id.clone(), (scene.clone(), Instant::now()));
            }
            thumb_scenes.retain(|id, _| project.scene(id).is_some());
        }
        let ms = t0.elapsed().as_secs_f32() * 1000.0;
        last_render_ms = last_render_ms * 0.9 + ms * 0.1;
        {
            let mut st = shared.stats.lock();
            st.render_ms = last_render_ms;
            st.transition_progress = fade_t;
        }

        // Wait for the next tick on a steady schedule.
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > tick * 3 {
            shared.stats.lock().late_ticks += 1;
            next = now;
        }
    }
    if let Some(o) = output.take() {
        o.stop();
    }
}

pub fn save_png(frame: &Frame, path: &std::path::Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
    }
    image::save_buffer_with_format(path, &frame.data, frame.width, frame.height, image::ExtendedColorType::Rgba8, image::ImageFormat::Png)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use belfry_scene::*;

    #[test]
    fn gains_follow_visibility_mute_and_globals() {
        let mut p = Project::default();
        let mut a = Layer::new("a", "music", SourceKind::MediaFile { path: "m.mp3".into(), looping: true });
        a.volume = 0.5;
        let mut b = Layer::new("b", "muted", SourceKind::MediaFile { path: "x.mp3".into(), looping: false });
        b.muted = true;
        let mut hidden = Layer::new("c", "hidden", SourceKind::NetworkStream { url: "rtmp://x".into(), delay_ms: 0 });
        hidden.visible = false;
        p.scenes[0].layers = vec![a, b, hidden];
        p.global_audio.push(GlobalAudio { id: "mic".into(), name: "Pulpit".into(), device: "Mic".into(), volume: 0.8, muted: false });
        let g = audio_gains(&p, Some("scene-1"), true);
        assert_eq!(g.get("media:m.mp3:true"), Some(&0.5));
        assert_eq!(g.get("media:x.mp3:false"), Some(&0.0));
        assert!(!g.contains_key("net:rtmp://x"));
        assert_eq!(g.get("audio:Mic"), Some(&0.8));
    }

    #[test]
    fn needed_inputs_cover_nested_scenes() {
        let mut p = Project::default();
        let mut inner = Scene::new("inner", "Inner");
        inner.layers.push(Layer::new("cam", "cam", SourceKind::Camera { device: "C".into(), moniker: String::new() }));
        p.scenes.push(inner);
        p.scenes[0].layers.push(Layer::new("n", "n", SourceKind::Scene { scene_id: "inner".into() }));
        let n = needed_inputs(&p, &["scene-1"]);
        assert!(n.contains_key("camera:C"));
    }

    #[test]
    fn screenshot_png() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shots/a.png");
        save_png(&Frame::solid(4, 4, 0x112233FF), &p).unwrap();
        let img = image::open(&p).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(1, 1).0, [0x11, 0x22, 0x33, 0xFF]);
    }
}
