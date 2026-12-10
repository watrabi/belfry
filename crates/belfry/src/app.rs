//! The Belfry window: preview on the left, live on the right, scenes,
//! layers, properties and the audio mixer underneath.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use belfry_engine::ffmpeg::{list_devices, DeviceList};
use belfry_engine::output::{Destination, OutputConfig, Platform, VideoEncoder};
use belfry_engine::{Engine, LogLevel, MeterOwner};
use belfry_scene::{GlobalAudio, ImportNote, Layer, Project, Rect as NRect, Scene, SourceKind, TextAlign, TextStyle};
use eframe::egui::{self, Color32, Key, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2};
use parking_lot::Mutex;

use crate::settings::{AppSettings, TransitionKind};
use crate::ui_util::{color_edit, db_label, fit_rect, format_duration, meter};

const PROJECT_EXT: &str = "belfry.json";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Handle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

const HANDLES: [Handle; 8] = [Handle::TopLeft, Handle::Top, Handle::TopRight, Handle::Right, Handle::BottomRight, Handle::Bottom, Handle::BottomLeft, Handle::Left];

impl Handle {
    /// Position on a normalized rect, as fractions of its width and height.
    fn at(self) -> (f32, f32) {
        match self {
            Handle::TopLeft => (0.0, 0.0),
            Handle::Top => (0.5, 0.0),
            Handle::TopRight => (1.0, 0.0),
            Handle::Right => (1.0, 0.5),
            Handle::BottomRight => (1.0, 1.0),
            Handle::Bottom => (0.5, 1.0),
            Handle::BottomLeft => (0.0, 1.0),
            Handle::Left => (0.0, 0.5),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DragMode {
    Move,
    Resize(Handle),
}

struct Drag {
    layer: String,
    mode: DragMode,
    start_rect: NRect,
    start_pos: Pos2,
}

enum Pending {
    None,
    /// Ask before stopping the stream.
    StopStream,
    /// Ask about unsaved changes before doing this.
    Discard(AfterDiscard),
    /// Ask before deleting a scene.
    DeleteScene(String),
}

#[derive(Clone)]
enum AfterDiscard {
    New,
    Open,
    Quit,
}

pub struct BelfryApp {
    engine: Engine,
    project: Project,
    project_path: Option<PathBuf>,
    dirty: bool,
    changed: bool,
    preview_scene: String,
    selected_layer: Option<String>,
    settings: AppSettings,
    settings_changed: bool,
    preview_tex: Option<TextureHandle>,
    program_tex: Option<TextureHandle>,
    last_generation: u64,
    devices: Arc<Mutex<Option<DeviceList>>>,
    monitor_devices: Vec<String>,
    monitoring: bool,
    show_settings: bool,
    show_log: bool,
    show_about: bool,
    import_notes: Option<(String, Vec<ImportNote>)>,
    pending: Pending,
    drag: Option<Drag>,
    renaming: Option<(String, String)>,
    toast: Option<(String, Instant)>,
    error: Option<String>,
    reveal_keys: bool,
    allow_close: bool,
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string()
}

impl BelfryApp {
    pub fn new(cc: &eframe::CreationContext<'_>, open: Option<PathBuf>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.selection.bg_fill = Color32::from_rgb(52, 98, 160);
        cc.egui_ctx.set_visuals(visuals);

        let settings = AppSettings::load();
        let ffmpeg = (!settings.ffmpeg_path.trim().is_empty()).then(|| PathBuf::from(settings.ffmpeg_path.trim()));
        let engine = Engine::start(Project::default(), ffmpeg);
        let mut app = BelfryApp {
            preview_scene: String::new(),
            project: Project::default(),
            engine,
            project_path: None,
            dirty: false,
            changed: true,
            selected_layer: None,
            settings,
            settings_changed: false,
            preview_tex: None,
            program_tex: None,
            last_generation: 0,
            devices: Arc::new(Mutex::new(None)),
            monitor_devices: Vec::new(),
            monitoring: false,
            show_settings: false,
            show_log: false,
            show_about: false,
            import_notes: None,
            pending: Pending::None,
            drag: None,
            renaming: None,
            toast: None,
            error: None,
            reveal_keys: false,
            allow_close: false,
        };
        app.apply_engine_settings();
        app.set_project(Project::default(), None);
        let to_open = open.or_else(|| app.settings.last_project.clone().filter(|p| p.exists()));
        if let Some(p) = to_open {
            app.open_path(&p);
        }
        app.refresh_devices();
        app
    }

    fn apply_engine_settings(&mut self) {
        *self.engine.shared.transition.lock() = self.settings.transition();
        self.engine.shared.swap_on_take.store(self.settings.swap_on_take, std::sync::atomic::Ordering::Relaxed);
    }

    fn refresh_devices(&mut self) {
        let slot = self.devices.clone();
        let ffmpeg = self.engine.ffmpeg_path();
        std::thread::spawn(move || {
            let list = list_devices(&ffmpeg);
            *slot.lock() = Some(list);
        });
        #[cfg(feature = "monitor")]
        {
            self.monitor_devices = belfry_engine::monitor::output_devices();
        }
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    // ---------------------------------------------------------------- project

    fn set_project(&mut self, project: Project, path: Option<PathBuf>) {
        let first = project.scenes.first().map(|s| s.id.clone()).unwrap_or_default();
        let canvas_changed = project.canvas != self.engine.shared.project.lock().canvas;
        self.project = project;
        self.project_path = path;
        self.preview_scene = first.clone();
        self.selected_layer = None;
        self.dirty = false;
        if canvas_changed && !self.engine.is_streaming() {
            self.restart_engine();
        } else {
            *self.engine.shared.project.lock() = self.project.clone();
            *self.engine.shared.preview_scene.lock() = first.clone();
            *self.engine.shared.program_scene.lock() = first;
        }
        self.changed = false;
    }

    /// Start a fresh engine, e.g. after the canvas size or ffmpeg changes.
    fn restart_engine(&mut self) {
        if self.engine.is_streaming() {
            self.error = Some("Stop the stream before changing this.".into());
            return;
        }
        let ffmpeg = (!self.settings.ffmpeg_path.trim().is_empty()).then(|| PathBuf::from(self.settings.ffmpeg_path.trim()));
        let program = self.engine.shared.program_scene.lock().clone();
        self.engine = Engine::start(self.project.clone(), ffmpeg);
        *self.engine.shared.preview_scene.lock() = self.preview_scene.clone();
        *self.engine.shared.program_scene.lock() = if self.project.scene(&program).is_some() { program } else { self.preview_scene.clone() };
        self.apply_engine_settings();
        if self.monitoring {
            self.engine.set_monitor(true, Some(self.settings.monitor_device.clone()));
        }
        self.preview_tex = None;
        self.program_tex = None;
        self.last_generation = 0;
    }

    fn mark_changed(&mut self) {
        self.changed = true;
        self.dirty = true;
    }

    fn sync_engine(&mut self) {
        if self.changed {
            *self.engine.shared.project.lock() = self.project.clone();
            *self.engine.shared.preview_scene.lock() = self.preview_scene.clone();
            self.changed = false;
        }
    }

    fn open_path(&mut self, path: &Path) {
        let text = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.error = Some(format!("Couldn't open {}: {e}", path.display()));
                return;
            }
        };
        let as_text = String::from_utf8_lossy(&text);
        let is_xsplit = path.extension().map(|e| e.eq_ignore_ascii_case("bpres") || e.eq_ignore_ascii_case("xml")).unwrap_or(false)
            || belfry_scene::looks_like_xsplit(&as_text)
            || text.starts_with(&[0xFF, 0xFE])
            || text.starts_with(&[0xFE, 0xFF]);
        if is_xsplit {
            self.import_xsplit(path);
            return;
        }
        match Project::from_json(&as_text) {
            Ok(p) => {
                self.set_project(p, Some(path.to_path_buf()));
                self.settings.last_project = Some(path.to_path_buf());
                self.settings_changed = true;
            }
            Err(e) => self.error = Some(format!("{} isn't a Belfry project or XSplit file ({e}).", path.display())),
        }
    }

    fn import_xsplit(&mut self, path: &Path) {
        match belfry_scene::import_xsplit_file(path) {
            Ok(report) => {
                let name = report.project.name.clone();
                let n = report.project.scenes.len();
                self.set_project(report.project, None);
                // Imported, not yet saved as a Belfry project.
                self.dirty = true;
                self.import_notes = Some((name, report.notes));
                self.notify(format!("Imported {n} scene(s) from {}", path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()));
            }
            Err(e) => self.error = Some(format!("Couldn't import {}: {e}", path.display())),
        }
    }

    fn save(&mut self, save_as: bool) -> bool {
        let path = match (&self.project_path, save_as) {
            (Some(p), false) => p.clone(),
            _ => {
                let name = format!("{}.{PROJECT_EXT}", self.project.name);
                match rfd::FileDialog::new().set_file_name(name).add_filter("Belfry project", &["json"]).save_file() {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        if let Some(stem) = path.file_name().and_then(|f| f.to_str()) {
            let stem = stem.trim_end_matches(".json").trim_end_matches(".belfry");
            if !stem.is_empty() {
                self.project.name = stem.to_string();
            }
        }
        let tmp = path.with_extension("tmp");
        let res = std::fs::write(&tmp, self.project.to_json()).and_then(|_| std::fs::rename(&tmp, &path));
        match res {
            Ok(()) => {
                self.project_path = Some(path.clone());
                self.dirty = false;
                self.settings.last_project = Some(path);
                self.settings_changed = true;
                self.notify("Saved");
                true
            }
            Err(e) => {
                self.error = Some(format!("Couldn't save: {e}"));
                false
            }
        }
    }

    fn do_after_discard(&mut self, ctx: &egui::Context, what: AfterDiscard) {
        match what {
            AfterDiscard::New => self.set_project(Project::default(), None),
            AfterDiscard::Open => self.open_dialog(),
            AfterDiscard::Quit => {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn guarded(&mut self, ctx: &egui::Context, what: AfterDiscard) {
        if self.dirty {
            self.pending = Pending::Discard(what);
        } else {
            self.do_after_discard(ctx, what);
        }
    }

    fn open_dialog(&mut self) {
        let mut d = rfd::FileDialog::new().add_filter("Belfry project or XSplit file", &["json", "bpres", "xml"]).add_filter("All files", &["*"]);
        if let Some(dir) = default_xsplit_dir() {
            d = d.set_directory(dir);
        }
        if let Some(p) = d.pick_file() {
            self.open_path(&p);
        }
    }

    fn import_dialog(&mut self) {
        let mut d = rfd::FileDialog::new().add_filter("XSplit presentation", &["bpres", "xml"]).add_filter("All files", &["*"]);
        if let Some(dir) = default_xsplit_dir() {
            d = d.set_directory(dir);
        }
        if let Some(p) = d.pick_file() {
            self.import_xsplit(&p);
        }
    }

    fn scene(&self) -> Option<&Scene> {
        self.project.scene(&self.preview_scene)
    }

    fn scene_mut(&mut self) -> Option<&mut Scene> {
        let id = self.preview_scene.clone();
        self.project.scene_mut(&id)
    }

    fn program_scene(&self) -> String {
        self.engine.shared.program_scene.lock().clone()
    }

    // ---------------------------------------------------------------- streaming

    fn start_stream(&mut self) {
        let dests: Vec<Destination> = self.settings.destinations.iter().filter(|d| d.enabled).cloned().collect();
        let problems: Vec<String> = dests.iter().filter_map(|d| d.problem()).collect();
        if !problems.is_empty() {
            self.error = Some(format!("Fix these in Settings first:\n{}", problems.join("\n")));
            return;
        }
        let record_to = if self.settings.record_when_live {
            if let Err(e) = std::fs::create_dir_all(&self.settings.record_dir) {
                self.error = Some(format!("Couldn't make the recordings folder: {e}"));
                return;
            }
            Some(self.settings.record_dir.join(format!("Belfry {}.mkv", now_stamp())))
        } else {
            None
        };
        if dests.is_empty() && record_to.is_none() {
            self.error = Some("Turn on at least one destination in Settings, or turn on recording.".into());
            return;
        }
        self.engine.start_output(OutputConfig { destinations: dests, record_to, encoder: self.settings.encoder.clone() });
    }

    fn screenshot(&mut self) {
        if let Err(e) = std::fs::create_dir_all(&self.settings.screenshot_dir) {
            self.error = Some(format!("Couldn't make the screenshots folder: {e}"));
            return;
        }
        let path = self.settings.screenshot_dir.join(format!("Belfry {}.png", now_stamp()));
        self.engine.screenshot(path.clone());
        self.notify(format!("Screenshot saved to {}", path.display()));
    }

    // ---------------------------------------------------------------- top bar

    fn menu_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("New project").clicked() {
                    ui.close();
                    self.guarded(&ctx, AfterDiscard::New);
                }
                if ui.button("Open…").clicked() {
                    ui.close();
                    self.guarded(&ctx, AfterDiscard::Open);
                }
                if ui.button("Import XSplit scenes…").clicked() {
                    ui.close();
                    self.import_dialog();
                }
                ui.separator();
                if ui.button("Save").clicked() {
                    ui.close();
                    self.save(false);
                }
                if ui.button("Save as…").clicked() {
                    ui.close();
                    self.save(true);
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    ui.close();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("View", |ui| {
                if ui.button("Settings…").clicked() {
                    ui.close();
                    self.show_settings = true;
                }
                if ui.button("Log").clicked() {
                    ui.close();
                    self.show_log = true;
                }
                if ui.button("Refresh devices").clicked() {
                    ui.close();
                    self.refresh_devices();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("About Belfry").clicked() {
                    ui.close();
                    self.show_about = true;
                }
            });
            ui.separator();
            let title = match &self.project_path {
                Some(p) => p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                None => format!("{} (not saved)", self.project.name),
            };
            ui.label(RichText::new(format!("{title}{}", if self.dirty { " •" } else { "" })).weak());
        });
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let stats = self.engine.shared.output.lock().clone();
        let streaming = stats.as_ref().map(|s| s.running).unwrap_or(false);
        ui.horizontal(|ui| {
            if streaming {
                if ui.add(egui::Button::new(RichText::new("■ Stop streaming").strong()).fill(Color32::from_rgb(150, 30, 30))).clicked() {
                    self.pending = Pending::StopStream;
                }
            } else if ui.add(egui::Button::new(RichText::new("● Start streaming").strong()).fill(Color32::from_rgb(30, 110, 50))).clicked() {
                self.start_stream();
            }
            if ui.button("📷 Screenshot").on_hover_text("Save a picture of the live output").clicked() {
                self.screenshot();
            }
            ui.separator();
            let enabled: Vec<&str> = self.settings.destinations.iter().filter(|d| d.enabled).map(|d| d.name.as_str()).collect();
            ui.label(if enabled.is_empty() { "No destinations on".to_string() } else { format!("To: {}", enabled.join(", ")) });
            if self.settings.record_when_live {
                ui.label("+ recording");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let es = self.engine.shared.stats.lock().clone();
                ui.label(RichText::new(format!("render {:.1} ms", es.render_ms)).weak());
                if let Some(s) = &stats {
                    if s.running {
                        let secs = s.started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                        let rate = if s.kbps > 0.0 { format!("{:.0} kb/s  ", s.kbps) } else { String::new() };
                        ui.label(RichText::new(format!("{rate}{:.0} fps", s.fps)).monospace());
                        if s.dropped_ticks > 0 {
                            ui.label(RichText::new(format!("{} frames dropped", s.dropped_ticks)).color(Color32::YELLOW));
                        }
                        ui.label(RichText::new(format!("● LIVE {}", format_duration(secs))).color(Color32::from_rgb(240, 70, 60)).strong());
                    }
                    for f in &s.failed {
                        ui.label(RichText::new(format!("⚠ {f} disconnected")).color(Color32::YELLOW));
                    }
                    if !s.running {
                        if let Some(x) = &s.exited {
                            ui.label(RichText::new(format!("Stream ended: {x}")).color(Color32::YELLOW)).on_hover_text("See View > Log for details");
                        }
                    }
                }
            });
        });
    }

    // ---------------------------------------------------------------- video

    fn update_textures(&mut self, ctx: &egui::Context) {
        let display = self.engine.shared.display.lock().clone();
        if display.generation == self.last_generation {
            return;
        }
        self.last_generation = display.generation;
        let to_image = |f: &belfry_engine::Frame| egui::ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.data);
        if let Some(f) = &display.preview {
            let img = to_image(f);
            match &mut self.preview_tex {
                Some(t) => t.set(img, TextureOptions::LINEAR),
                None => self.preview_tex = Some(ctx.load_texture("preview", img, TextureOptions::LINEAR)),
            }
        }
        if let Some(f) = &display.program {
            let img = to_image(f);
            match &mut self.program_tex {
                Some(t) => t.set(img, TextureOptions::LINEAR),
                None => self.program_tex = Some(ctx.load_texture("program", img, TextureOptions::LINEAR)),
            }
        }
    }

    fn video_area(&mut self, ui: &mut Ui) {
        let avail = ui.available_rect_before_wrap();
        let gap = 16.0;
        let controls_h = 40.0;
        let half_w = (avail.width() - gap) / 2.0;
        let cw = self.project.canvas.width as f32;
        let ch = self.project.canvas.height as f32;
        let left_area = Rect::from_min_size(avail.min + Vec2::new(0.0, 22.0), Vec2::new(half_w, avail.height() - controls_h - 22.0));
        let right_area = Rect::from_min_size(avail.min + Vec2::new(half_w + gap, 22.0), Vec2::new(half_w, avail.height() - controls_h - 22.0));
        let lrect = fit_rect(left_area, cw, ch);
        let rrect = fit_rect(right_area, cw, ch);

        let program_id = self.program_scene();
        let preview_name = self.scene().map(|s| s.name.clone()).unwrap_or_default();
        let program_name = self.project.scene(&program_id).map(|s| s.name.clone()).unwrap_or_default();
        let painter = ui.painter().clone();
        painter.text(Pos2::new(lrect.min.x, left_area.min.y - 4.0), egui::Align2::LEFT_BOTTOM, format!("PREVIEW  {preview_name}"), egui::FontId::proportional(14.0), Color32::from_rgb(120, 210, 130));
        painter.text(Pos2::new(rrect.min.x, right_area.min.y - 4.0), egui::Align2::LEFT_BOTTOM, format!("LIVE  {program_name}"), egui::FontId::proportional(14.0), Color32::from_rgb(240, 90, 80));

        for (rect, tex, border) in [(lrect, &self.preview_tex, Color32::from_rgb(60, 140, 70)), (rrect, &self.program_tex, Color32::from_rgb(170, 50, 45))] {
            painter.rect_filled(rect, 0.0, Color32::BLACK);
            if let Some(t) = tex {
                painter.image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
            painter.rect_stroke(rect, 0.0, Stroke::new(2.0, border), egui::StrokeKind::Outside);
        }
        if let Some(p) = self.engine.shared.stats.lock().transition_progress {
            let bar = Rect::from_min_size(Pos2::new(rrect.min.x, rrect.max.y + 2.0), Vec2::new(rrect.width() * p, 3.0));
            painter.rect_filled(bar, 0.0, Color32::from_rgb(240, 90, 80));
        }

        self.preview_interaction(ui, lrect);

        // Controls under the displays.
        let y = left_area.max.y + 8.0;
        let ctrl = Rect::from_min_max(Pos2::new(avail.min.x, y), Pos2::new(avail.max.x, avail.max.y));
        let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(ctrl).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let go = cui.add(egui::Button::new(RichText::new("Go live ▶").strong().size(16.0)).min_size(Vec2::new(130.0, 30.0))).on_hover_text("Put the preview on air (Ctrl+Enter)");
        let take_key = cui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter));
        if go.clicked() || take_key {
            self.sync_engine();
            self.engine.take();
        }
        cui.label("Transition:");
        let mut changed = false;
        egui::ComboBox::from_id_salt("transition").selected_text(match self.settings.transition {
            TransitionKind::Cut => "Cut",
            TransitionKind::Fade => "Fade",
        }).show_ui(&mut cui, |ui| {
            changed |= ui.selectable_value(&mut self.settings.transition, TransitionKind::Cut, "Cut").changed();
            changed |= ui.selectable_value(&mut self.settings.transition, TransitionKind::Fade, "Fade").changed();
        });
        if self.settings.transition == TransitionKind::Fade {
            changed |= cui.add(egui::DragValue::new(&mut self.settings.fade_ms).range(100..=5000).speed(10).suffix(" ms")).changed();
        }
        changed |= cui.checkbox(&mut self.settings.swap_on_take, "Swap").on_hover_text("After going live, put the old live scene in the preview").changed();
        if changed {
            self.apply_engine_settings();
            self.settings_changed = true;
        }
    }

    fn preview_interaction(&mut self, ui: &mut Ui, rect: Rect) {
        let resp = ui.interact(rect, ui.scope_id().with("preview"), Sense::click_and_drag());
        let to_norm = |p: Pos2| Pos2::new((p.x - rect.min.x) / rect.width(), (p.y - rect.min.y) / rect.height());
        let to_screen = |x: f32, y: f32| Pos2::new(rect.min.x + x * rect.width(), rect.min.y + y * rect.height());
        let handle_hit = |r: &NRect, p: Pos2| -> Option<Handle> {
            HANDLES.iter().copied().find(|h| {
                let (fx, fy) = h.at();
                to_screen(r.x + r.w * fx, r.y + r.h * fy).distance(p) <= 7.0
            })
        };

        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let n = to_norm(pos);
                let selected = self.selected_layer.as_ref().and_then(|id| self.scene().and_then(|s| s.layer(id))).filter(|l| !l.locked).cloned();
                if let Some(h) = selected.as_ref().and_then(|l| handle_hit(&l.rect, pos)) {
                    let l = selected.unwrap();
                    self.drag = Some(Drag { layer: l.id, mode: DragMode::Resize(h), start_rect: l.rect, start_pos: n });
                } else if let Some(l) = self.scene().and_then(|s| s.hit_test(n.x, n.y)).cloned() {
                    self.selected_layer = Some(l.id.clone());
                    self.drag = Some(Drag { layer: l.id, mode: DragMode::Move, start_rect: l.rect, start_pos: n });
                }
            }
        }
        if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let n = to_norm(pos);
                self.selected_layer = self.scene().and_then(|s| s.hit_test(n.x, n.y)).map(|l| l.id.clone());
            }
        }
        if resp.dragged() {
            if let (Some(d), Some(pos)) = (&self.drag, resp.interact_pointer_pos()) {
                let n = to_norm(pos);
                let snap = !ui.input(|i| i.modifiers.shift);
                let tol = 8.0 / rect.width();
                let new_rect = drag_rect(d.mode, d.start_rect, n.x - d.start_pos.x, n.y - d.start_pos.y, snap, tol);
                let id = d.layer.clone();
                if let Some(l) = self.scene_mut().and_then(|s| s.layer_mut(&id)) {
                    l.rect = new_rect;
                }
                self.mark_changed();
            }
        }
        if resp.drag_stopped() {
            self.drag = None;
        }

        // Keyboard nudge and delete, when nothing else has focus.
        let no_focus = ui.memory(|m| m.focused().is_none());
        if no_focus {
            if let Some(id) = self.selected_layer.clone() {
                let (cw, ch) = (self.project.canvas.width as f32, self.project.canvas.height as f32);
                let (dx, dy, del) = ui.input(|i| {
                    let step = if i.modifiers.shift { 10.0 } else { 1.0 };
                    let mut dx = 0.0;
                    let mut dy = 0.0;
                    if i.key_pressed(Key::ArrowLeft) {
                        dx -= step;
                    }
                    if i.key_pressed(Key::ArrowRight) {
                        dx += step;
                    }
                    if i.key_pressed(Key::ArrowUp) {
                        dy -= step;
                    }
                    if i.key_pressed(Key::ArrowDown) {
                        dy += step;
                    }
                    (dx, dy, i.key_pressed(Key::Delete))
                });
                if dx != 0.0 || dy != 0.0 {
                    if let Some(l) = self.scene_mut().and_then(|s| s.layer_mut(&id)).filter(|l| !l.locked) {
                        l.rect.x += dx / cw;
                        l.rect.y += dy / ch;
                    }
                    self.mark_changed();
                }
                if del && resp.hovered() {
                    self.remove_selected_layer();
                }
            }
        }

        // Selection outline and handles.
        if let Some(l) = self.selected_layer.as_ref().and_then(|id| self.scene().and_then(|s| s.layer(id))) {
            let r = Rect::from_min_max(to_screen(l.rect.x, l.rect.y), to_screen(l.rect.right(), l.rect.bottom()));
            let painter = ui.painter_at(rect);
            let col = if l.locked { Color32::from_gray(150) } else { Color32::from_rgb(255, 200, 40) };
            painter.rect_stroke(r, 0.0, Stroke::new(1.5, col), egui::StrokeKind::Middle);
            if !l.locked {
                for h in HANDLES {
                    let (fx, fy) = h.at();
                    let c = to_screen(l.rect.x + l.rect.w * fx, l.rect.y + l.rect.h * fy);
                    painter.rect_filled(Rect::from_center_size(c, Vec2::splat(7.0)), 1.0, col);
                }
            }
            if let Some(hp) = resp.hover_pos() {
                if !l.locked {
                    if let Some(h) = handle_hit(&l.rect, hp) {
                        ui.ctx().set_cursor_icon(match h {
                            Handle::TopLeft | Handle::BottomRight => egui::CursorIcon::ResizeNwSe,
                            Handle::TopRight | Handle::BottomLeft => egui::CursorIcon::ResizeNeSw,
                            Handle::Left | Handle::Right => egui::CursorIcon::ResizeHorizontal,
                            _ => egui::CursorIcon::ResizeVertical,
                        });
                    } else if l.rect.contains((hp.x - rect.min.x) / rect.width(), (hp.y - rect.min.y) / rect.height()) {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- scenes

    fn scenes_panel(&mut self, ui: &mut Ui) {
        ui.heading("Scenes");
        let program = self.program_scene();
        let mut go_live: Option<String> = None;
        let mut set_preview: Option<String> = None;
        egui::ScrollArea::vertical().id_salt("scenes").max_height(ui.available_height() - 34.0).show(ui, |ui| {
            for s in &self.project.scenes {
                let mut text = RichText::new(&s.name);
                if s.id == program {
                    text = text.color(Color32::from_rgb(240, 90, 80));
                }
                ui.horizontal(|ui| {
                    let dot = if s.id == program { "●" } else { " " };
                    ui.label(RichText::new(dot).color(Color32::from_rgb(240, 90, 80)));
                    if let Some((id, name)) = &mut self.renaming {
                        if *id == s.id {
                            let r = ui.text_edit_singleline(name);
                            r.request_focus();
                            return;
                        }
                    }
                    let r = ui.selectable_label(s.id == self.preview_scene, text).on_hover_text("Click to preview, double-click to go live");
                    if r.double_clicked() {
                        go_live = Some(s.id.clone());
                    } else if r.clicked() {
                        set_preview = Some(s.id.clone());
                    }
                });
            }
        });
        // Finish renaming on Enter or click away.
        if let Some((id, name)) = self.renaming.clone() {
            let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
            if enter {
                if let Some(s) = self.project.scene_mut(&id) {
                    if !name.trim().is_empty() {
                        s.name = name.trim().to_string();
                    }
                }
                self.renaming = None;
                self.mark_changed();
            } else if esc {
                self.renaming = None;
            }
        }
        if let Some(id) = set_preview {
            self.preview_scene = id;
            self.selected_layer = None;
            self.changed = true;
        }
        if let Some(id) = go_live {
            self.preview_scene = id.clone();
            self.changed = true;
            self.sync_engine();
            self.engine.go_live_with(&id);
        }
        ui.horizontal(|ui| {
            if ui.button("➕").on_hover_text("New scene").clicked() {
                let id = self.project.new_id("scene");
                let n = self.project.scenes.len() + 1;
                self.project.scenes.push(Scene::new(id.clone(), format!("Scene {n}")));
                self.preview_scene = id;
                self.mark_changed();
            }
            if ui.button("⧉").on_hover_text("Duplicate scene").clicked() {
                if let Some(s) = self.scene().cloned() {
                    let mut copy = s.clone();
                    copy.id = self.project.new_id("scene");
                    copy.name = format!("{} copy", s.name);
                    copy.layers.clear();
                    let idx = self.project.scenes.iter().position(|x| x.id == s.id).unwrap_or(0);
                    self.project.scenes.insert(idx + 1, copy.clone());
                    for mut l in s.layers {
                        l.id = self.project.new_id("layer");
                        if let Some(c) = self.project.scene_mut(&copy.id) {
                            c.layers.push(l);
                        }
                    }
                    self.preview_scene = copy.id;
                    self.mark_changed();
                }
            }
            if ui.button("✏").on_hover_text("Rename scene").clicked() {
                if let Some(s) = self.scene() {
                    self.renaming = Some((s.id.clone(), s.name.clone()));
                }
            }
            let idx = self.project.scenes.iter().position(|x| x.id == self.preview_scene);
            if ui.add_enabled(idx.map(|i| i > 0).unwrap_or(false), egui::Button::new("⏶")).on_hover_text("Move up").clicked() {
                let i = idx.unwrap();
                self.project.scenes.swap(i, i - 1);
                self.mark_changed();
            }
            if ui.add_enabled(idx.map(|i| i + 1 < self.project.scenes.len()).unwrap_or(false), egui::Button::new("⏷")).on_hover_text("Move down").clicked() {
                let i = idx.unwrap();
                self.project.scenes.swap(i, i + 1);
                self.mark_changed();
            }
            let can_delete = self.project.scenes.len() > 1 && self.preview_scene != program;
            if ui.add_enabled(can_delete, egui::Button::new("🗑")).on_hover_text("Delete scene").on_disabled_hover_text("You can't delete the live scene or the last scene").clicked() {
                self.pending = Pending::DeleteScene(self.preview_scene.clone());
            }
        });
    }

    // ---------------------------------------------------------------- layers

    fn add_layer(&mut self, name: &str, source: SourceKind) {
        let id = self.project.new_id("layer");
        let mut layer = Layer::new(id.clone(), name, source);
        match &layer.source {
            SourceKind::AudioInput { .. } => layer.rect = NRect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 },
            SourceKind::Text(_) => layer.rect = NRect { x: 0.05, y: 0.75, w: 0.9, h: 0.15 },
            SourceKind::Camera { .. } | SourceKind::MediaFile { .. } | SourceKind::Image { .. } | SourceKind::Screen { .. } | SourceKind::Window { .. } => layer.keep_aspect = true,
            _ => {}
        }
        if let Some(s) = self.scene_mut() {
            s.layers.push(layer);
        }
        self.selected_layer = Some(id);
        self.mark_changed();
    }

    fn remove_selected_layer(&mut self) {
        if let Some(id) = self.selected_layer.take() {
            if let Some(s) = self.scene_mut() {
                s.remove_layer(&id);
            }
            self.mark_changed();
        }
    }

    fn add_source_menu(&mut self, ui: &mut Ui) {
        let devices = self.devices.lock().clone().unwrap_or_default();
        ui.menu_button("Camera", |ui| {
            if devices.video.is_empty() {
                ui.label("No cameras found");
            }
            for d in &devices.video {
                if ui.button(d).clicked() {
                    ui.close();
                    self.add_layer(d, SourceKind::Camera { device: d.clone() });
                }
            }
        });
        ui.menu_button("Microphone / audio input", |ui| {
            if devices.audio.is_empty() {
                ui.label("No audio inputs found");
            }
            for d in &devices.audio {
                if ui.button(d).clicked() {
                    ui.close();
                    self.add_layer(d, SourceKind::AudioInput { device: d.clone() });
                }
            }
        });
        if ui.button("Screen").clicked() {
            ui.close();
            let display = if cfg!(windows) { "1" } else { ":0.0" };
            self.add_layer("Screen", SourceKind::Screen { display: display.into(), show_cursor: true });
        }
        if ui.add_enabled(cfg!(windows), egui::Button::new("Window")).on_disabled_hover_text("Window capture works on Windows only").clicked() {
            ui.close();
            self.add_layer("Window", SourceKind::Window { title: String::new(), executable: String::new() });
        }
        if ui.button("Video or audio file…").clicked() {
            ui.close();
            if let Some(p) = rfd::FileDialog::new().add_filter("Media", &["mp4", "mov", "mkv", "avi", "wmv", "webm", "flv", "mp3", "wav", "m4a", "aac", "flac", "ogg"]).pick_file() {
                let name = file_label(&p);
                self.add_layer(&name, SourceKind::MediaFile { path: p.to_string_lossy().into_owned(), looping: false });
            }
        }
        if ui.button("Image…").clicked() {
            ui.close();
            if let Some(p) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "webp"]).pick_file() {
                let name = file_label(&p);
                self.add_layer(&name, SourceKind::Image { path: p.to_string_lossy().into_owned() });
            }
        }
        if ui.button("Slideshow…").clicked() {
            ui.close();
            if let Some(ps) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "webp"]).pick_files() {
                let paths = ps.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                self.add_layer("Slideshow", SourceKind::Slideshow { paths, seconds_per_image: 5.0, random: false });
            }
        }
        if ui.button("Text").clicked() {
            ui.close();
            self.add_layer("Text", SourceKind::Text(TextStyle { text: "Welcome".into(), outline: 3.0, ..TextStyle::default() }));
        }
        if ui.button("Colour").clicked() {
            ui.close();
            self.add_layer("Colour", SourceKind::Color { rgba: 0x1E3A5FFF });
        }
        if ui.button("Network stream (RTMP, HLS, …)").clicked() {
            ui.close();
            self.add_layer("Stream", SourceKind::NetworkStream { url: String::new() });
        }
        let others: Vec<(String, String)> = self.project.scenes.iter().filter(|s| s.id != self.preview_scene).map(|s| (s.id.clone(), s.name.clone())).collect();
        ui.menu_button("Another scene", |ui| {
            if others.is_empty() {
                ui.label("No other scenes");
            }
            for (id, name) in &others {
                if ui.button(name).clicked() {
                    ui.close();
                    self.add_layer(name, SourceKind::Scene { scene_id: id.clone() });
                }
            }
        });
    }

    fn layers_panel(&mut self, ui: &mut Ui) {
        ui.heading("Layers");
        let Some(scene) = self.scene().cloned() else {
            ui.label("No scene");
            return;
        };
        let mut select: Option<String> = None;
        let mut changed = false;
        egui::ScrollArea::vertical().id_salt("layers").max_height(ui.available_height() - 34.0).show(ui, |ui| {
            if scene.layers.is_empty() {
                ui.label(RichText::new("This scene is empty. Add a source below.").weak());
            }
            // Top layer first, like the stack you see.
            for l in scene.layers.iter().rev() {
                ui.horizontal(|ui| {
                    let mut vis = l.visible;
                    if { let lbl = if vis { "👁" } else { "–" }; ui.toggle_value(&mut vis, lbl) }.on_hover_text("Show or hide").changed() {
                        if let Some(x) = self.scene_mut().and_then(|s| s.layer_mut(&l.id)) {
                            x.visible = vis;
                        }
                        changed = true;
                    }
                    let mut lock = l.locked;
                    if { let lbl = if lock { "🔒" } else { "🔓" }; ui.toggle_value(&mut lock, lbl) }.on_hover_text("Lock position").changed() {
                        if let Some(x) = self.scene_mut().and_then(|s| s.layer_mut(&l.id)) {
                            x.locked = lock;
                        }
                        changed = true;
                    }
                    let warn = matches!(l.source, SourceKind::Unsupported { .. } | SourceKind::Browser { .. } | SourceKind::Ndi { .. });
                    let mut t = RichText::new(format!("{}  ", l.name));
                    if !l.visible {
                        t = t.weak();
                    }
                    let r = ui.selectable_label(self.selected_layer.as_deref() == Some(&l.id), t);
                    ui.label(RichText::new(l.source.type_label()).small().weak());
                    if warn {
                        ui.label(RichText::new("⚠").color(Color32::YELLOW)).on_hover_text("Not shown by Belfry yet; see its properties");
                    }
                    if r.clicked() {
                        select = Some(l.id.clone());
                    }
                });
            }
        });
        if let Some(s) = select {
            self.selected_layer = Some(s);
        }
        if changed {
            self.mark_changed();
        }
        ui.horizontal(|ui| {
            ui.menu_button("➕ Add", |ui| self.add_source_menu(ui));
            let sel = self.selected_layer.clone().filter(|id| scene.layer(id).is_some());
            let has = sel.is_some();
            let act = |ui: &mut Ui, label: &str, tip: &str| ui.add_enabled(has, egui::Button::new(label)).on_hover_text(tip).clicked();
            let up = act(ui, "⏶", "Move up");
            let down = act(ui, "⏷", "Move down");
            let front = act(ui, "⏫", "Bring to front");
            let back = act(ui, "⏬", "Send to back");
            let dup = act(ui, "⧉", "Duplicate");
            let del = act(ui, "🗑", "Remove");
            if let Some(id) = sel {
                if dup {
                    let new_id = self.project.new_id("layer");
                    if let Some(s) = self.scene_mut() {
                        if let Some(i) = s.layers.iter().position(|l| l.id == id) {
                            let mut c = s.layers[i].clone();
                            c.id = new_id.clone();
                            c.name = format!("{} copy", c.name);
                            c.rect.x += 0.02;
                            c.rect.y += 0.02;
                            s.layers.insert(i + 1, c);
                        }
                    }
                    self.selected_layer = Some(new_id);
                    self.mark_changed();
                }
                if let Some(s) = self.scene_mut() {
                    if up {
                        s.raise(&id);
                    }
                    if down {
                        s.lower(&id);
                    }
                    if front {
                        s.bring_to_front(&id);
                    }
                    if back {
                        s.send_to_back(&id);
                    }
                }
                if up || down || front || back {
                    self.mark_changed();
                }
                if del {
                    self.remove_selected_layer();
                }
            }
        });
    }

    // ---------------------------------------------------------------- properties

    fn properties_panel(&mut self, ui: &mut Ui) {
        ui.heading("Properties");
        let Some(id) = self.selected_layer.clone() else {
            ui.label(RichText::new("Pick a layer to change it. Drag it in the preview to move it; drag the corners to resize. Hold Shift to turn off snapping.").weak());
            return;
        };
        let devices = self.devices.lock().clone().unwrap_or_default();
        let scenes: Vec<(String, String)> = self.project.scenes.iter().filter(|s| s.id != self.preview_scene).map(|s| (s.id.clone(), s.name.clone())).collect();
        let (cw, ch) = (self.project.canvas.width as f32, self.project.canvas.height as f32);
        let preview = self.preview_scene.clone();
        let Some(layer) = self.project.scene_mut(&preview).and_then(|s| s.layer_mut(&id)) else {
            self.selected_layer = None;
            return;
        };
        let before = layer.clone();
        egui::ScrollArea::vertical().id_salt("props").show(ui, |ui| {
            egui::Grid::new("props_common").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                ui.label("Name");
                ui.text_edit_singleline(&mut layer.name);
                ui.end_row();
                ui.label("Type");
                ui.label(layer.source.type_label());
                ui.end_row();
                source_editor(ui, &mut layer.source, &devices, &scenes);
                if layer.source.has_video() {
                    ui.label("Position (px)");
                    ui.horizontal(|ui| {
                        px_drag(ui, &mut layer.rect.x, cw, "x ");
                        px_drag(ui, &mut layer.rect.y, ch, "y ");
                    });
                    ui.end_row();
                    ui.label("Size (px)");
                    ui.horizontal(|ui| {
                        px_drag(ui, &mut layer.rect.w, cw, "w ");
                        px_drag(ui, &mut layer.rect.h, ch, "h ");
                        if ui.small_button("Fill").on_hover_text("Fill the whole canvas").clicked() {
                            layer.rect = NRect::FULL;
                        }
                    });
                    ui.end_row();
                }
                if layer.source.has_video() && !matches!(layer.source, SourceKind::Scene { .. }) {
                    ui.label("Crop (%)");
                    ui.horizontal(|ui| {
                        pct_drag(ui, &mut layer.crop.left, "L ");
                        pct_drag(ui, &mut layer.crop.top, "T ");
                        pct_drag(ui, &mut layer.crop.right, "R ");
                        pct_drag(ui, &mut layer.crop.bottom, "B ");
                    });
                    ui.end_row();
                    ui.label("");
                    ui.checkbox(&mut layer.keep_aspect, "Keep aspect ratio");
                    ui.end_row();
                }
                if layer.source.has_video() {
                    ui.label("Opacity");
                    ui.add(egui::Slider::new(&mut layer.opacity, 0.0..=1.0).show_value(true));
                    ui.end_row();
                    if layer.rotation != 0.0 {
                        ui.label("Rotation");
                        ui.label(RichText::new(format!("{:.0}° in the XSplit file (not drawn yet)", layer.rotation)).color(Color32::YELLOW));
                        ui.end_row();
                    }
                }
                if layer.source.has_audio() {
                    ui.label("Volume");
                    ui.horizontal(|ui| {
                        ui.add(egui::Slider::new(&mut layer.volume, 0.0..=2.0).custom_formatter(|v, _| db_label(v as f32)));
                        ui.checkbox(&mut layer.muted, "Mute");
                    });
                    ui.end_row();
                }
            });
        });
        if *layer != before {
            self.mark_changed();
        }
    }

    // ---------------------------------------------------------------- audio

    fn mixer_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Audio");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.toggle_value(&mut self.monitoring, "🎧 Monitor").on_hover_text("Listen to the live mix on this computer").changed() {
                    let dev = (!self.settings.monitor_device.is_empty()).then(|| self.settings.monitor_device.clone());
                    self.engine.set_monitor(self.monitoring, dev);
                }
            });
        });
        let master = *self.engine.shared.master.lock();
        ui.horizontal(|ui| {
            ui.add_sized([90.0, 16.0], egui::Label::new(RichText::new("Live mix").strong()));
            meter(ui, &master, (ui.available_width() - 4.0).max(60.0), false);
        });
        ui.separator();
        let meters = self.engine.shared.meters.lock().clone();
        let mut changed = false;
        egui::ScrollArea::vertical().id_salt("mixer").max_height(ui.available_height() - 30.0).show(ui, |ui| {
            if meters.is_empty() {
                ui.label(RichText::new("No audio in the preview or live scenes.").weak());
            }
            for m in &meters {
                ui.horizontal(|ui| {
                    let mut name = RichText::new(&m.label);
                    if m.live {
                        name = name.color(Color32::from_rgb(240, 140, 130));
                    }
                    ui.add_sized([90.0, 16.0], egui::Label::new(name).truncate()).on_hover_text(if m.live { format!("{}: heard in the live output", m.label) } else { format!("{}: preview only, not heard live", m.label) });
                    let (mut vol, mut muted) = (m.volume, m.muted);
                    let r1 = ui.add(egui::Slider::new(&mut vol, 0.0..=2.0).show_value(false)).on_hover_text(db_label(vol));
                    let r2 = { let lbl = if muted { "🔇" } else { "🔊" }; ui.toggle_value(&mut muted, lbl) };
                    meter(ui, &m.levels, (ui.available_width() - 4.0).max(40.0), !m.live);
                    if r1.changed() || r2.changed() {
                        match &m.owner {
                            MeterOwner::Global { id } => {
                                if let Some(g) = self.project.global_audio.iter_mut().find(|g| &g.id == id) {
                                    g.volume = vol;
                                    g.muted = muted;
                                }
                            }
                            MeterOwner::Layer { scene_id, layer_id } => {
                                if let Some(l) = self.project.scene_mut(scene_id).and_then(|s| s.layer_mut(layer_id)) {
                                    l.volume = vol;
                                    l.muted = muted;
                                }
                            }
                        }
                        changed = true;
                    }
                });
            }
        });
        if changed {
            self.mark_changed();
        }
        let devices = self.devices.lock().clone().unwrap_or_default();
        ui.horizontal(|ui| {
            ui.menu_button("➕ Always-on mic", |ui| {
                ui.label(RichText::new("Heard in every scene").weak());
                for d in &devices.audio {
                    if ui.button(d).clicked() {
                        ui.close();
                        let id = self.project.new_id("audio");
                        self.project.global_audio.push(GlobalAudio { id, name: d.clone(), device: d.clone(), volume: 1.0, muted: false });
                        self.mark_changed();
                    }
                }
            });
            if !self.project.global_audio.is_empty() {
                ui.menu_button("Remove…", |ui| {
                    let mut remove = None;
                    for g in &self.project.global_audio {
                        if ui.button(&g.name).clicked() {
                            remove = Some(g.id.clone());
                        }
                    }
                    if let Some(id) = remove {
                        ui.close();
                        self.project.global_audio.retain(|g| g.id != id);
                        self.mark_changed();
                    }
                });
            }
        });
    }

    // ---------------------------------------------------------------- windows

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut restart = false;
        let mut changed = false;
        egui::Window::new("Settings").open(&mut open).default_width(560.0).vscroll(true).show(ctx, |ui| {
            ui.heading("Where to stream");
            ui.label(RichText::new("Stream keys are saved only in Belfry's settings file on this computer.").weak());
            let mut remove = None;
            for (i, d) in self.settings.destinations.iter_mut().enumerate() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(&mut d.enabled, "").on_hover_text("Send to this destination when streaming").changed();
                        changed |= ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(140.0)).changed();
                        let before = d.platform;
                        egui::ComboBox::from_id_salt(("platform", i)).selected_text(d.platform.label()).show_ui(ui, |ui| {
                            for p in [Platform::YouTube, Platform::Facebook, Platform::CustomRtmp] {
                                ui.selectable_value(&mut d.platform, p, p.label());
                            }
                        });
                        if d.platform != before {
                            d.server = d.platform.default_server().to_string();
                            changed = true;
                        }
                        if ui.small_button("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                    egui::Grid::new(("dest", i)).num_columns(2).show(ui, |ui| {
                        ui.label("Server");
                        changed |= ui.add(egui::TextEdit::singleline(&mut d.server).desired_width(360.0)).changed();
                        ui.end_row();
                        ui.label("Stream key");
                        ui.horizontal(|ui| {
                            changed |= ui.add(egui::TextEdit::singleline(&mut d.key).password(!self.reveal_keys).desired_width(300.0)).changed();
                        });
                        ui.end_row();
                    });
                    if d.enabled {
                        if let Some(p) = d.problem() {
                            ui.label(RichText::new(p).color(Color32::YELLOW));
                        }
                    }
                });
            }
            if let Some(i) = remove {
                self.settings.destinations.remove(i);
                changed = true;
            }
            ui.horizontal(|ui| {
                for p in [Platform::YouTube, Platform::Facebook, Platform::CustomRtmp] {
                    if ui.button(format!("Add {}", p.label())).clicked() {
                        self.settings.destinations.push(Destination::preset(p));
                        changed = true;
                    }
                }
                ui.checkbox(&mut self.reveal_keys, "Show keys");
            });
            ui.label(RichText::new("YouTube: Studio > Go live > Stream > Stream key. Facebook: Live Producer > Streaming software > Stream key.").small().weak());

            ui.separator();
            ui.heading("Video");
            egui::Grid::new("enc").num_columns(2).show(ui, |ui| {
                let e = &mut self.settings.encoder;
                ui.label("Encoder");
                egui::ComboBox::from_id_salt("encoder").selected_text(e.encoder.label()).show_ui(ui, |ui| {
                    for v in VideoEncoder::ALL {
                        changed |= ui.selectable_value(&mut e.encoder, v, v.label()).changed();
                    }
                });
                ui.end_row();
                ui.label("Video bitrate");
                changed |= ui.add(egui::DragValue::new(&mut e.video_kbps).range(300..=20000).speed(50).suffix(" kb/s")).changed();
                ui.end_row();
                ui.label("Audio bitrate");
                changed |= ui.add(egui::DragValue::new(&mut e.audio_kbps).range(64..=320).speed(8).suffix(" kb/s")).changed();
                ui.end_row();
                ui.label("Keyframe every");
                changed |= ui.add(egui::DragValue::new(&mut e.keyframe_seconds).range(1..=10).suffix(" s")).changed();
                ui.end_row();
                ui.label("Stream size");
                let label = match e.output_size {
                    None => "Same as canvas".to_string(),
                    Some((w, h)) => format!("{w}×{h}"),
                };
                egui::ComboBox::from_id_salt("outsize").selected_text(label).show_ui(ui, |ui| {
                    changed |= ui.selectable_value(&mut e.output_size, None, "Same as canvas").changed();
                    for s in [(1920, 1080), (1280, 720), (854, 480)] {
                        changed |= ui.selectable_value(&mut e.output_size, Some(s), format!("{}×{}", s.0, s.1)).changed();
                    }
                });
                ui.end_row();
                ui.label("Canvas");
                let mut canvas = self.project.canvas;
                let label = format!("{}×{} at {} fps", canvas.width, canvas.height, canvas.fps);
                egui::ComboBox::from_id_salt("canvas").selected_text(label).show_ui(ui, |ui| {
                    for (w, h) in [(1920, 1080), (1280, 720)] {
                        for fps in [30, 60] {
                            ui.selectable_value(&mut canvas, belfry_scene::Canvas { width: w, height: h, fps }, format!("{w}×{h} at {fps} fps"));
                        }
                    }
                });
                if canvas != self.project.canvas {
                    if self.engine.is_streaming() {
                        self.error = Some("Stop the stream before changing the canvas.".into());
                    } else {
                        self.project.canvas = canvas;
                        self.dirty = true;
                        restart = true;
                    }
                }
                ui.end_row();
            });

            ui.separator();
            ui.heading("Recording and screenshots");
            changed |= ui.checkbox(&mut self.settings.record_when_live, "Record to a file while streaming").changed();
            for (label, dir) in [("Recordings folder", &mut self.settings.record_dir), ("Screenshots folder", &mut self.settings.screenshot_dir)] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.label(RichText::new(dir.display().to_string()).monospace());
                    if ui.small_button("Change…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_directory(&*dir).pick_folder() {
                            *dir = p;
                            changed = true;
                        }
                    }
                });
            }

            ui.separator();
            ui.heading("Audio monitoring");
            ui.horizontal(|ui| {
                ui.label("Play the live mix on");
                let label = if self.settings.monitor_device.is_empty() { "Default output".to_string() } else { self.settings.monitor_device.clone() };
                egui::ComboBox::from_id_salt("monitor_dev").selected_text(label).show_ui(ui, |ui| {
                    changed |= ui.selectable_value(&mut self.settings.monitor_device, String::new(), "Default output").changed();
                    for d in &self.monitor_devices {
                        changed |= ui.selectable_value(&mut self.settings.monitor_device, d.clone(), d).changed();
                    }
                });
            });

            ui.separator();
            ui.heading("ffmpeg");
            ui.label(format!("In use: {}", self.engine.ffmpeg_path().display()));
            ui.horizontal(|ui| {
                ui.label("Use this ffmpeg instead");
                changed |= ui.add(egui::TextEdit::singleline(&mut self.settings.ffmpeg_path).hint_text("blank = next to Belfry, then PATH").desired_width(260.0)).changed();
                if ui.button("Apply").on_hover_text("Restart the engine with this ffmpeg").clicked() {
                    restart = true;
                }
            });
        });
        self.show_settings = open;
        if changed {
            self.settings_changed = true;
            if self.monitoring {
                self.engine.set_monitor(true, (!self.settings.monitor_device.is_empty()).then(|| self.settings.monitor_device.clone()));
            }
        }
        if restart {
            self.restart_engine();
            self.refresh_devices();
        }
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_log;
        egui::Window::new("Log").open(&mut open).default_size([700.0, 360.0]).show(ctx, |ui| {
            egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                for l in self.engine.log().lines() {
                    let when = chrono::DateTime::<chrono::Local>::from(l.at).format("%H:%M:%S");
                    let col = match l.level {
                        LogLevel::Info => ui.visuals().text_color(),
                        LogLevel::Warn => Color32::YELLOW,
                        LogLevel::Error => Color32::from_rgb(255, 110, 100),
                    };
                    ui.label(RichText::new(format!("{when}  {}", l.text)).color(col).monospace());
                }
            });
        });
        self.show_log = open;
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some((name, notes)) = &self.import_notes {
            let mut close = false;
            egui::Window::new("XSplit import").collapsible(false).default_width(560.0).show(ctx, |ui| {
                ui.label(format!("Imported \"{name}\". Save it as a Belfry project to keep your changes."));
                if notes.is_empty() {
                    ui.label("Everything in the file was understood.");
                } else {
                    ui.label(format!("{} thing(s) to check:", notes.len()));
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for n in notes {
                            ui.label(format!("• {} / {}: {}", n.scene, n.layer, n.message));
                        }
                    });
                }
                if ui.button("OK").clicked() {
                    close = true;
                }
            });
            if close {
                self.import_notes = None;
            }
        }
        if let Some(e) = self.error.clone() {
            let r = egui::Modal::new(egui::Id::unique("error")).show(ctx, |ui| {
                ui.set_max_width(460.0);
                ui.heading("Something needs attention");
                ui.label(e);
                ui.button("OK").clicked()
            });
            if r.inner || r.should_close() {
                self.error = None;
            }
        }
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::None => {}
            Pending::StopStream => {
                let r = egui::Modal::new(egui::Id::unique("stop")).show(ctx, |ui| {
                    ui.heading("Stop the stream?");
                    ui.label("Viewers on every destination will see the stream end.");
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("Stop streaming").fill(Color32::from_rgb(150, 30, 30))).clicked() {
                            return Some(true);
                        }
                        if ui.button("Keep streaming").clicked() {
                            return Some(false);
                        }
                        None
                    })
                    .inner
                });
                match r.inner {
                    Some(true) => self.engine.stop_output(),
                    Some(false) => {}
                    None if r.should_close() => {}
                    None => self.pending = Pending::StopStream,
                }
            }
            Pending::DeleteScene(id) => {
                let name = self.project.scene(&id).map(|s| s.name.clone()).unwrap_or_default();
                let r = egui::Modal::new(egui::Id::unique("delscene")).show(ctx, |ui| {
                    ui.heading(format!("Delete \"{name}\"?"));
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() {
                            return Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            return Some(false);
                        }
                        None
                    })
                    .inner
                });
                match r.inner {
                    Some(true) => {
                        self.project.scenes.retain(|s| s.id != id);
                        let program = self.program_scene();
                        self.preview_scene = self.project.scenes.iter().find(|s| s.id == program).or(self.project.scenes.first()).map(|s| s.id.clone()).unwrap_or_default();
                        self.selected_layer = None;
                        self.mark_changed();
                    }
                    Some(false) => {}
                    None if r.should_close() => {}
                    None => self.pending = Pending::DeleteScene(id),
                }
            }
            Pending::Discard(what) => {
                let quitting = matches!(what, AfterDiscard::Quit);
                let streaming = self.engine.is_streaming();
                let r = egui::Modal::new(egui::Id::unique("discard")).show(ctx, |ui| {
                    ui.heading(if self.dirty { "Save changes to this project?" } else { "Quit Belfry?" });
                    if quitting && streaming {
                        ui.label(RichText::new("You're still streaming. Quitting ends the stream.").color(Color32::YELLOW));
                    }
                    ui.horizontal(|ui| {
                        let mut out = None;
                        if self.dirty && ui.button("Save").clicked() {
                            out = Some(1);
                        }
                        if ui.button(if self.dirty { "Don't save" } else { "Quit" }).clicked() {
                            out = Some(2);
                        }
                        if ui.button("Cancel").clicked() {
                            out = Some(0);
                        }
                        out
                    })
                    .inner
                });
                match r.inner {
                    Some(1) => {
                        if self.save(false) {
                            self.do_after_discard(ctx, what);
                        }
                    }
                    Some(2) => {
                        self.dirty = false;
                        self.do_after_discard(ctx, what);
                    }
                    Some(_) => {}
                    None if r.should_close() => {}
                    None => self.pending = Pending::Discard(what),
                }
            }
        }
        if self.show_about {
            let mut open = self.show_about;
            egui::Window::new("About Belfry").open(&mut open).collapsible(false).show(ctx, |ui| {
                ui.heading(format!("Belfry {}", env!("CARGO_PKG_VERSION")));
                ui.label("Live video mixing and multistreaming for churches and small studios.");
                ui.label("Opens XSplit Broadcaster scene files. Not affiliated with XSplit or SplitmediaLabs.");
                ui.label(format!("ffmpeg: {}", self.engine.ffmpeg_path().display()));
                ui.label(format!("Settings: {}", AppSettings::path().display()));
            });
            self.show_about = open;
        }
        if let Some((msg, at)) = &self.toast {
            if at.elapsed() < Duration::from_secs(4) {
                egui::Area::new(egui::Id::unique("toast")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, -24.0]).show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(msg));
                });
            } else {
                self.toast = None;
            }
        }
    }
}

impl eframe::App for BelfryApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.dirty || self.engine.is_streaming() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.pending = Pending::Discard(AfterDiscard::Quit);
            }
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::S)) {
            self.save(false);
        }
        self.update_textures(&ctx);

        egui::Panel::top("menu").show(ui, |ui| {
            self.menu_bar(ui);
            self.toolbar(ui);
        });
        egui::Panel::bottom("lower").resizable(true).default_size(300.0).min_size(180.0).show(ui, |ui| {
            egui::Panel::left("scenes_panel").resizable(true).default_size(210.0).show(ui, |ui| self.scenes_panel(ui));
            egui::Panel::left("layers_panel").resizable(true).default_size(300.0).show(ui, |ui| self.layers_panel(ui));
            egui::Panel::right("mixer_panel").resizable(true).default_size(420.0).show(ui, |ui| self.mixer_panel(ui));
            egui::CentralPanel::default().show(ui, |ui| self.properties_panel(ui));
        });
        egui::CentralPanel::default().show(ui, |ui| self.video_area(ui));

        self.settings_window(&ctx);
        self.log_window(&ctx);
        self.dialogs(&ctx);

        self.sync_engine();
        if self.settings_changed {
            self.settings_changed = false;
            if let Err(e) = self.settings.save() {
                self.engine.log().warn(format!("Couldn't save settings: {e}"));
            }
        }
        ctx.request_repaint_after(Duration::from_millis(30));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.settings.save();
        self.engine.stop_output();
    }
}

// -------------------------------------------------------------------- helpers

fn file_label(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "File".into())
}

/// Where XSplit keeps its scenes on Windows, if it exists.
fn default_xsplit_dir() -> Option<PathBuf> {
    let base = std::env::var_os("ProgramData")?;
    let p = PathBuf::from(base).join("SplitMediaLabs").join("XSplit").join("Presentation2.0");
    p.exists().then_some(p)
}

fn px_drag(ui: &mut Ui, v: &mut f32, scale: f32, prefix: &str) {
    let mut px = *v * scale;
    if ui.add(egui::DragValue::new(&mut px).speed(1.0).prefix(prefix).max_decimals(0)).changed() {
        *v = px / scale;
    }
}

fn pct_drag(ui: &mut Ui, v: &mut f32, prefix: &str) {
    let mut p = *v * 100.0;
    if ui.add(egui::DragValue::new(&mut p).speed(0.2).range(0.0..=95.0).prefix(prefix).max_decimals(1)).changed() {
        *v = p / 100.0;
    }
}

fn path_row(ui: &mut Ui, path: &mut String, filters: &[&str]) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(path).desired_width(220.0));
        if ui.small_button("Browse…").clicked() {
            if let Some(p) = rfd::FileDialog::new().add_filter("Files", filters).pick_file() {
                *path = p.to_string_lossy().into_owned();
            }
        }
    });
}

fn device_combo(ui: &mut Ui, id: &str, value: &mut String, options: &[String]) {
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt(id).selected_text(if value.is_empty() { "Pick a device" } else { value.as_str() }).width(220.0).show_ui(ui, |ui| {
            for o in options {
                ui.selectable_value(value, o.clone(), o);
            }
        });
        if !value.is_empty() && !options.contains(value) && !options.is_empty() {
            ui.label(RichText::new("⚠ not found on this computer").color(Color32::YELLOW));
        }
    });
}

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp"];
const MEDIA_EXT: &[&str] = &["mp4", "mov", "mkv", "avi", "wmv", "webm", "flv", "mp3", "wav", "m4a", "aac", "flac", "ogg"];

/// Grid rows for the fields of one source kind.
fn source_editor(ui: &mut Ui, src: &mut SourceKind, devices: &DeviceList, scenes: &[(String, String)]) {
    match src {
        SourceKind::Camera { device } => {
            ui.label("Camera");
            device_combo(ui, "cam", device, &devices.video);
            ui.end_row();
        }
        SourceKind::AudioInput { device } => {
            ui.label("Input");
            device_combo(ui, "mic", device, &devices.audio);
            ui.end_row();
        }
        SourceKind::Screen { display, show_cursor } => {
            ui.label("Screen");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(display).desired_width(80.0));
                ui.label(RichText::new(if cfg!(windows) { "1, 2, … (monitor number)" } else { "X display, e.g. :0.0" }).weak());
            });
            ui.end_row();
            ui.label("");
            ui.checkbox(show_cursor, "Show mouse pointer");
            ui.end_row();
        }
        SourceKind::Window { title, executable } => {
            ui.label("Window title");
            ui.text_edit_singleline(title);
            ui.end_row();
            ui.label("Program");
            ui.label(if executable.is_empty() { "-".to_string() } else { executable.clone() });
            ui.end_row();
        }
        SourceKind::MediaFile { path, looping } => {
            ui.label("File");
            path_row(ui, path, MEDIA_EXT);
            ui.end_row();
            ui.label("");
            ui.checkbox(looping, "Loop");
            ui.end_row();
        }
        SourceKind::Playlist { paths, looping } => {
            ui.label("Files");
            list_editor(ui, paths, MEDIA_EXT);
            ui.end_row();
            ui.label("");
            ui.checkbox(looping, "Loop");
            ui.end_row();
        }
        SourceKind::NetworkStream { url } => {
            ui.label("Address");
            ui.add(egui::TextEdit::singleline(url).hint_text("rtmp://, rtsp://, https://…m3u8").desired_width(260.0));
            ui.end_row();
        }
        SourceKind::Image { path } => {
            ui.label("Image");
            path_row(ui, path, IMAGE_EXT);
            ui.end_row();
        }
        SourceKind::Slideshow { paths, seconds_per_image, random } => {
            ui.label("Images");
            list_editor(ui, paths, IMAGE_EXT);
            ui.end_row();
            ui.label("Each for");
            ui.add(egui::DragValue::new(seconds_per_image).range(0.5..=600.0).speed(0.1).suffix(" s"));
            ui.end_row();
            ui.label("");
            ui.checkbox(random, "Random order");
            ui.end_row();
        }
        SourceKind::Text(t) => {
            ui.label("Text");
            ui.add(egui::TextEdit::multiline(&mut t.text).desired_rows(2).desired_width(260.0));
            ui.end_row();
            ui.label("Font");
            ui.add(egui::TextEdit::singleline(&mut t.font).hint_text("e.g. Arial, Segoe UI").desired_width(160.0));
            ui.end_row();
            ui.label("Size");
            ui.add(egui::DragValue::new(&mut t.size).range(6.0..=600.0).suffix(" px"));
            ui.end_row();
            ui.label("Colour");
            ui.horizontal(|ui| {
                color_edit(ui, &mut t.color);
                ui.label("Outline");
                color_edit(ui, &mut t.outline_color);
                ui.add(egui::DragValue::new(&mut t.outline).range(0.0..=40.0).speed(0.2).suffix(" px"));
                ui.label("Background");
                color_edit(ui, &mut t.background);
            });
            ui.end_row();
            ui.label("Align");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut t.align, TextAlign::Left, "Left");
                ui.selectable_value(&mut t.align, TextAlign::Center, "Centre");
                ui.selectable_value(&mut t.align, TextAlign::Right, "Right");
            });
            ui.end_row();
        }
        SourceKind::Color { rgba } => {
            ui.label("Colour");
            color_edit(ui, rgba);
            ui.end_row();
        }
        SourceKind::Scene { scene_id } => {
            ui.label("Shows scene");
            let current = scenes.iter().find(|(id, _)| id == scene_id).map(|(_, n)| n.clone()).unwrap_or_else(|| "(missing)".into());
            egui::ComboBox::from_id_salt("nested").selected_text(current).show_ui(ui, |ui| {
                for (id, name) in scenes {
                    ui.selectable_value(scene_id, id.clone(), name);
                }
            });
            ui.end_row();
        }
        SourceKind::Browser { url } => {
            ui.label("Web page");
            ui.text_edit_singleline(url);
            ui.end_row();
            ui.label("");
            ui.label(RichText::new("Web page layers aren't drawn yet. Use a screen or window capture of a browser instead.").color(Color32::YELLOW));
            ui.end_row();
        }
        SourceKind::Ndi { name } => {
            ui.label("NDI source");
            ui.label(name.as_str());
            ui.end_row();
            ui.label("");
            ui.label(RichText::new("NDI isn't supported yet.").color(Color32::YELLOW));
            ui.end_row();
        }
        SourceKind::Unsupported { origin, .. } => {
            ui.label("From XSplit");
            ui.label(origin.as_str());
            ui.end_row();
            ui.label("");
            ui.label(RichText::new("Belfry doesn't understand this XSplit source yet, so it isn't drawn.").color(Color32::YELLOW));
            ui.end_row();
        }
    }
}

fn list_editor(ui: &mut Ui, paths: &mut Vec<String>, filters: &[&str]) {
    ui.vertical(|ui| {
        let mut remove = None;
        for (i, p) in paths.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone())).on_hover_text(p.as_str());
                if ui.small_button("✖").clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            paths.remove(i);
        }
        if ui.small_button("Add files…").clicked() {
            if let Some(ps) = rfd::FileDialog::new().add_filter("Files", filters).pick_files() {
                paths.extend(ps.into_iter().map(|p| p.to_string_lossy().into_owned()));
            }
        }
    });
}

/// New rect after dragging by (dx, dy) in normalized units.
fn drag_rect(mode: DragMode, r: NRect, dx: f32, dy: f32, snap: bool, tol: f32) -> NRect {
    const MIN: f32 = 0.01;
    let snap1 = |v: f32| -> f32 {
        if !snap {
            return v;
        }
        for t in [0.0, 0.5, 1.0] {
            if (v - t).abs() < tol {
                return t;
            }
        }
        v
    };
    match mode {
        DragMode::Move => {
            let mut x = r.x + dx;
            let mut y = r.y + dy;
            if snap {
                // Snap whichever edge or the centre is closest to a guide.
                let best = |pos: f32, size: f32| -> f32 {
                    let mut out = pos;
                    let mut dist = tol;
                    for (off, guide) in [(0.0, 0.0), (0.0, 0.5), (0.0, 1.0), (size, 0.0), (size, 0.5), (size, 1.0), (size / 2.0, 0.5)] {
                        let d = (pos + off - guide).abs();
                        if d < dist {
                            dist = d;
                            out = guide - off;
                        }
                    }
                    out
                };
                x = best(x, r.w);
                y = best(y, r.h);
            }
            NRect { x, y, ..r }
        }
        DragMode::Resize(h) => {
            let (mut l, mut t, mut rt, mut b) = (r.x, r.y, r.x + r.w, r.y + r.h);
            let (fx, fy) = h.at();
            if fx == 0.0 {
                l = snap1(l + dx).min(rt - MIN);
            } else if fx == 1.0 {
                rt = snap1(rt + dx).max(l + MIN);
            }
            if fy == 0.0 {
                t = snap1(t + dy).min(b - MIN);
            } else if fy == 1.0 {
                b = snap1(b + dy).max(t + MIN);
            }
            NRect::from_edges(l, t, rt, b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_snaps_to_edges_and_centre() {
        let r = NRect { x: 0.2, y: 0.2, w: 0.3, h: 0.3 };
        let m = drag_rect(DragMode::Move, r, -0.195, 0.0, true, 0.01);
        assert_eq!(m.x, 0.0);
        let m = drag_rect(DragMode::Move, r, 0.152, 0.0, true, 0.01);
        assert!((m.x + m.w / 2.0 - 0.5).abs() < 1e-6, "{m:?}");
        let m = drag_rect(DragMode::Move, r, -0.195, 0.0, false, 0.01);
        assert!((m.x - 0.005).abs() < 1e-6);
    }

    #[test]
    fn resize_keeps_minimum_size() {
        let r = NRect { x: 0.2, y: 0.2, w: 0.3, h: 0.3 };
        let m = drag_rect(DragMode::Resize(Handle::BottomRight), r, 0.1, 0.1, false, 0.01);
        assert!((m.w - 0.4).abs() < 1e-6 && (m.h - 0.4).abs() < 1e-6);
        let m = drag_rect(DragMode::Resize(Handle::Left), r, 0.9, 0.0, false, 0.01);
        assert!(m.w >= 0.01 - 1e-6);
        assert!((m.x + m.w - 0.5).abs() < 1e-6);
    }
}
