//! The scene model: a project holds scenes, a scene holds layers stacked
//! bottom to top, and every layer shows one source.

use serde::{Deserialize, Serialize};

/// Output canvas settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Default for Canvas {
    fn default() -> Self {
        Self { width: 1920, height: 1080, fps: 30 }
    }
}

/// A rectangle in normalized canvas coordinates: (0,0) is the top left of the
/// canvas and (1,1) the bottom right. Values outside 0..1 are allowed so a
/// layer can hang off the edge.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const FULL: Rect = Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };

    pub fn from_edges(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Rect { x: left, y: top, w: right - left, h: bottom - top }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }
}

impl Default for Rect {
    fn default() -> Self {
        Rect::FULL
    }
}

/// How much to cut off each edge of a source, as a fraction of its size.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Crop {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Crop {
    pub fn is_none(&self) -> bool {
        self.left == 0.0 && self.top == 0.0 && self.right == 0.0 && self.bottom == 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextStyle {
    pub text: String,
    /// Font family or a path to a .ttf/.otf file. Empty means the default font.
    pub font: String,
    /// Font size in canvas pixels (at the project's canvas height).
    pub size: f32,
    /// 0xRRGGBBAA
    pub color: u32,
    pub outline_color: u32,
    /// Outline thickness in canvas pixels, 0 for none.
    pub outline: f32,
    /// Background fill behind the text, 0xRRGGBBAA. Alpha 0 means none.
    pub background: u32,
    pub align: TextAlign,
    #[serde(default)]
    pub bold: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            text: String::new(),
            font: String::new(),
            size: 64.0,
            color: 0xFFFF_FFFF,
            outline_color: 0x0000_00FF,
            outline: 0.0,
            background: 0,
            align: TextAlign::Left,
            bold: false,
        }
    }
}

/// What a layer shows. Device names are the names the capture backend uses
/// (DirectShow friendly names on Windows, /dev/video* or PulseAudio source
/// names on Linux).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceKind {
    Camera {
        device: String,
        /// The device's Windows moniker as XSplit saved it
        /// (`@device:pnp:\\?\...`). Picks one input of a multi-input card
        /// such as a DeckLink Quad, whose inputs share one friendly name.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        moniker: String,
    },
    AudioInput { device: String },
    Screen { display: String, show_cursor: bool },
    Window { title: String, executable: String },
    MediaFile { path: String, looping: bool },
    Playlist { paths: Vec<String>, looping: bool },
    /// A network stream read by ffmpeg (rtmp://, rtsp://, srt://, http://...).
    /// `delay_ms` holds the picture and sound back, like XSplit's stream
    /// delay, so a camera can be lined up with a slower one.
    NetworkStream {
        url: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        delay_ms: u32,
    },
    Image { path: String },
    Slideshow { paths: Vec<String>, seconds_per_image: f32, random: bool },
    Text(TextStyle),
    Color { rgba: u32 },
    /// Another scene of the same project, drawn as a layer.
    Scene { scene_id: String },
    /// A web page, drawn as a picture refreshed every few seconds.
    Browser { url: String },
    /// An NDI source. Not supported yet; kept so the scene round-trips.
    Ndi { name: String },
    /// Something we could not map. `raw` keeps the original description.
    Unsupported { origin: String, raw: String },
}

impl SourceKind {
    /// A stable key that identifies the live input behind this source, so two
    /// layers that show the same camera share one capture.
    pub fn input_key(&self) -> Option<String> {
        Some(match self {
            SourceKind::Camera { device, moniker } => {
                if moniker.is_empty() {
                    format!("camera:{device}")
                } else {
                    format!("camera:{moniker}")
                }
            }
            SourceKind::AudioInput { device } => format!("audio:{device}"),
            SourceKind::Screen { display, show_cursor } => format!("screen:{display}:{show_cursor}"),
            SourceKind::Window { title, executable } => format!("window:{title}:{executable}"),
            SourceKind::MediaFile { path, looping } => format!("media:{path}:{looping}"),
            SourceKind::Playlist { paths, looping } => format!("playlist:{}:{looping}", paths.join("|")),
            SourceKind::NetworkStream { url, delay_ms: 0 } => format!("net:{url}"),
            SourceKind::NetworkStream { url, delay_ms } => format!("net:{url}:delay{delay_ms}"),
            _ => return None,
        })
    }

    /// True if the source may carry sound.
    pub fn has_audio(&self) -> bool {
        matches!(
            self,
            SourceKind::AudioInput { .. }
                | SourceKind::MediaFile { .. }
                | SourceKind::Playlist { .. }
                | SourceKind::NetworkStream { .. }
        )
    }

    /// True if the source draws pixels.
    pub fn has_video(&self) -> bool {
        !matches!(self, SourceKind::AudioInput { .. })
    }

    pub fn type_label(&self) -> &'static str {
        match self {
            SourceKind::Camera { .. } => "Camera",
            SourceKind::AudioInput { .. } => "Audio input",
            SourceKind::Screen { .. } => "Screen capture",
            SourceKind::Window { .. } => "Window capture",
            SourceKind::MediaFile { .. } => "Media file",
            SourceKind::Playlist { .. } => "Video playlist",
            SourceKind::NetworkStream { .. } => "Network stream",
            SourceKind::Image { .. } => "Image",
            SourceKind::Slideshow { .. } => "Slideshow",
            SourceKind::Text(_) => "Text",
            SourceKind::Color { .. } => "Color",
            SourceKind::Scene { .. } => "Scene",
            SourceKind::Browser { .. } => "Web page",
            SourceKind::Ndi { .. } => "NDI (not supported yet)",
            SourceKind::Unsupported { .. } => "Unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: String,
    pub name: String,
    pub source: SourceKind,
    #[serde(default)]
    pub rect: Rect,
    #[serde(default)]
    pub crop: Crop,
    #[serde(default = "one")]
    pub opacity: f32,
    #[serde(default = "yes")]
    pub visible: bool,
    /// Fit the source inside `rect` without stretching it.
    #[serde(default)]
    pub keep_aspect: bool,
    /// Rotation in degrees. Stored for round-tripping; only 0 is drawn today.
    #[serde(default)]
    pub rotation: f32,
    /// Linear gain, 1.0 = unchanged.
    #[serde(default = "one")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub locked: bool,
}

fn one() -> f32 {
    1.0
}
fn yes() -> bool {
    true
}

impl Layer {
    pub fn new(id: impl Into<String>, name: impl Into<String>, source: SourceKind) -> Self {
        Layer {
            id: id.into(),
            name: name.into(),
            source,
            rect: Rect::FULL,
            crop: Crop::default(),
            opacity: 1.0,
            visible: true,
            keep_aspect: false,
            rotation: 0.0,
            volume: 1.0,
            muted: false,
            locked: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: String,
    pub name: String,
    /// Bottom layer first, top layer last.
    pub layers: Vec<Layer>,
}

impl Scene {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Scene { id: id.into(), name: name.into(), layers: Vec::new() }
    }

    pub fn layer(&self, id: &str) -> Option<&Layer> {
        self.layers.iter().find(|l| l.id == id)
    }

    pub fn layer_mut(&mut self, id: &str) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|l| l.id == id)
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.layers.iter().position(|l| l.id == id)
    }

    /// Move a layer one step up (towards the viewer).
    pub fn raise(&mut self, id: &str) {
        if let Some(i) = self.index_of(id) {
            if i + 1 < self.layers.len() {
                self.layers.swap(i, i + 1);
            }
        }
    }

    /// Move a layer one step down (away from the viewer).
    pub fn lower(&mut self, id: &str) {
        if let Some(i) = self.index_of(id) {
            if i > 0 {
                self.layers.swap(i, i - 1);
            }
        }
    }

    pub fn bring_to_front(&mut self, id: &str) {
        if let Some(i) = self.index_of(id) {
            let l = self.layers.remove(i);
            self.layers.push(l);
        }
    }

    pub fn send_to_back(&mut self, id: &str) {
        if let Some(i) = self.index_of(id) {
            let l = self.layers.remove(i);
            self.layers.insert(0, l);
        }
    }

    pub fn remove_layer(&mut self, id: &str) -> Option<Layer> {
        self.index_of(id).map(|i| self.layers.remove(i))
    }

    /// The topmost visible, unlocked layer under a canvas point.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&Layer> {
        self.layers
            .iter()
            .rev()
            .find(|l| l.visible && !l.locked && l.source.has_video() && l.rect.contains(x, y))
    }
}

/// An audio device that is always in the live mix, whatever scene is live
/// (for example the pulpit microphone).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalAudio {
    pub id: String,
    pub name: String,
    pub device: String,
    #[serde(default = "one")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    #[serde(default)]
    pub canvas: Canvas,
    pub scenes: Vec<Scene>,
    #[serde(default)]
    pub global_audio: Vec<GlobalAudio>,
}

impl Default for Project {
    fn default() -> Self {
        Project {
            name: "Untitled".into(),
            canvas: Canvas::default(),
            scenes: vec![Scene::new("scene-1", "Scene 1")],
            global_audio: Vec::new(),
        }
    }
}

impl Project {
    pub fn scene(&self, id: &str) -> Option<&Scene> {
        self.scenes.iter().find(|s| s.id == id)
    }

    pub fn scene_mut(&mut self, id: &str) -> Option<&mut Scene> {
        self.scenes.iter_mut().find(|s| s.id == id)
    }

    /// A fresh id that no scene, layer or global audio device uses yet.
    pub fn new_id(&self, prefix: &str) -> String {
        let used = |c: &str| {
            self.scenes.iter().any(|s| s.id == c || s.layers.iter().any(|l| l.id == c))
                || self.global_audio.iter().any(|g| g.id == c)
        };
        (1u64..)
            .map(|n| format!("{prefix}-{n}"))
            .find(|c| !used(c))
            .expect("ran out of ids")
    }

    /// Every scene reachable from `scene_id` through nested scene layers,
    /// including itself, without looping forever on cycles.
    pub fn scene_closure(&self, scene_id: &str) -> Vec<&Scene> {
        let mut out: Vec<&Scene> = Vec::new();
        let mut stack = vec![scene_id.to_string()];
        while let Some(id) = stack.pop() {
            if out.iter().any(|s| s.id == id) {
                continue;
            }
            if let Some(s) = self.scene(&id) {
                for l in &s.layers {
                    if let SourceKind::Scene { scene_id } = &l.source {
                        stack.push(scene_id.clone());
                    }
                }
                out.push(s);
            }
        }
        out
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("project serializes")
    }

    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene_with(ids: &[&str]) -> Scene {
        let mut s = Scene::new("s", "S");
        for id in ids {
            s.layers.push(Layer::new(*id, *id, SourceKind::Color { rgba: 0xFF }));
        }
        s
    }

    fn order(s: &Scene) -> Vec<&str> {
        s.layers.iter().map(|l| l.id.as_str()).collect()
    }

    #[test]
    fn layer_ordering() {
        let mut s = scene_with(&["a", "b", "c"]);
        s.raise("a");
        assert_eq!(order(&s), ["b", "a", "c"]);
        s.bring_to_front("b");
        assert_eq!(order(&s), ["a", "c", "b"]);
        s.send_to_back("b");
        assert_eq!(order(&s), ["b", "a", "c"]);
        s.lower("b");
        assert_eq!(order(&s), ["b", "a", "c"]);
        s.raise("c");
        assert_eq!(order(&s), ["b", "a", "c"]);
    }

    #[test]
    fn hit_test_picks_topmost() {
        let mut s = scene_with(&["bottom", "top"]);
        s.layers[1].rect = Rect { x: 0.5, y: 0.5, w: 0.5, h: 0.5 };
        assert_eq!(s.hit_test(0.75, 0.75).unwrap().id, "top");
        assert_eq!(s.hit_test(0.1, 0.1).unwrap().id, "bottom");
        s.layers[1].visible = false;
        assert_eq!(s.hit_test(0.75, 0.75).unwrap().id, "bottom");
    }

    #[test]
    fn closure_handles_cycles() {
        let mut p = Project::default();
        p.scenes = vec![Scene::new("a", "A"), Scene::new("b", "B")];
        p.scenes[0].layers.push(Layer::new("l1", "b", SourceKind::Scene { scene_id: "b".into() }));
        p.scenes[1].layers.push(Layer::new("l2", "a", SourceKind::Scene { scene_id: "a".into() }));
        let ids: Vec<_> = p.scene_closure("a").iter().map(|s| s.id.clone()).collect();
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn json_round_trip() {
        let mut p = Project::default();
        p.scenes[0].layers.push(Layer::new("t", "Title", SourceKind::Text(TextStyle { text: "Welcome".into(), ..Default::default() })));
        let back = Project::from_json(&p.to_json()).unwrap();
        assert_eq!(p, back);
    }

    #[test]
    fn new_id_is_unique() {
        let p = Project::default();
        assert_eq!(p.new_id("scene"), "scene-2");
    }
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}
