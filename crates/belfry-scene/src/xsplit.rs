//! Importer for XSplit Broadcaster presentation files (`.bpres`).
//!
//! XSplit does not publish this format. What we know comes from public
//! sources (mainly the XSplit importer in OBS Studio, and the property names
//! in XSplit's own JavaScript plugin framework):
//!
//! * The file is XML with a `<configuration>` root element.
//! * Every scene is a `<placement name=".." id="..">` child of the root.
//! * Every child element of a placement is one item (layer). The first item
//!   is treated as the bottom layer.
//! * Item attributes we read: `type`, `item`, `itemaudio`, `name`, `cname`,
//!   `srcid`, `visible`, `volume`, `mute`, `pos_left`, `pos_top`,
//!   `pos_right`, `pos_bottom` (normalized 0..1), `FilePlaylist`,
//!   `OpWhenFinished`, `ScrCapShowMouse`, plus best-effort guesses for crop,
//!   aspect ratio, rotation and opacity (see [`read_extras`]).
//!
//! Anything we cannot map is kept as [`SourceKind::Unsupported`] and listed
//! in the import notes, so nothing disappears silently.

use std::collections::HashMap;
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde_json::Value;

use crate::model::*;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("could not read the file: {0}")]
    Io(#[from] std::io::Error),
    #[error("the file is not valid XML: {0}")]
    Xml(String),
    #[error("this does not look like an XSplit presentation (root element is <{0}>)")]
    NotXSplit(String),
}

/// One thing worth telling the user about the import.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportNote {
    pub scene: String,
    pub layer: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub project: Project,
    pub notes: Vec<ImportNote>,
}

/// Read and import a `.bpres` file. Handles UTF-8 and UTF-16 files.
pub fn import_xsplit_file(path: &Path) -> Result<ImportReport, ImportError> {
    let bytes = std::fs::read(path)?;
    let text = decode_text(&bytes);
    let mut report = import_xsplit(&text)?;
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        report.project.name = stem.to_string();
    }
    Ok(report)
}

fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |le: bool, b: &[u8]| {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(true, rest),
        [0xFE, 0xFF, rest @ ..] => utf16(false, rest),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        // UTF-16 LE without a BOM: "<\0?\0"
        [b'<', 0, ..] => utf16(true, bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Quick check used by file pickers: is this text an XSplit presentation?
pub fn looks_like_xsplit(text: &str) -> bool {
    let t = text.trim_start_matches('\u{feff}');
    let mut reader = Reader::from_str(t);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                return e.name().as_ref().eq_ignore_ascii_case(b"configuration");
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

struct RawScene {
    id: String,
    name: String,
    items: Vec<HashMap<String, String>>,
}

fn attrs_of(e: &BytesStart) -> Result<HashMap<String, String>, ImportError> {
    let mut map = HashMap::new();
    for a in e.attributes().with_checks(false) {
        let a = a.map_err(|err| ImportError::Xml(err.to_string()))?;
        let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let value = match a.unescape_value() {
            Ok(v) => v.into_owned(),
            // Keep going on a bad entity; use the raw text.
            Err(_) => String::from_utf8_lossy(&a.value).into_owned(),
        };
        map.insert(key, value);
    }
    Ok(map)
}

fn read_raw(xml: &str) -> Result<Vec<RawScene>, ImportError> {
    let mut reader = Reader::from_str(xml.trim_start_matches('\u{feff}'));
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut root_checked = false;
    let mut scenes: Vec<RawScene> = Vec::new();
    let mut in_placement = false;

    loop {
        let event = reader.read_event().map_err(|e| ImportError::Xml(e.to_string()))?;
        let (start, empty) = match &event {
            Event::Start(e) => (Some(e.clone()), false),
            Event::Empty(e) => (Some(e.clone()), true),
            _ => (None, false),
        };
        if let Some(e) = start {
            let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
            if !root_checked {
                root_checked = true;
                if !name.eq_ignore_ascii_case("configuration") {
                    return Err(ImportError::NotXSplit(name));
                }
            } else if depth == 1 && name.eq_ignore_ascii_case("placement") {
                let a = attrs_of(&e)?;
                scenes.push(RawScene {
                    id: a.get("id").cloned().unwrap_or_default(),
                    name: a.get("name").cloned().unwrap_or_default(),
                    items: Vec::new(),
                });
                in_placement = !empty;
            } else if depth == 2 && in_placement {
                let a = attrs_of(&e)?;
                if let Some(s) = scenes.last_mut() {
                    s.items.push(a);
                }
            }
            if !empty {
                depth += 1;
            }
            continue;
        }
        match event {
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 1 {
                    in_placement = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !root_checked {
        return Err(ImportError::Xml("the file is empty".into()));
    }
    Ok(scenes)
}

/// Import XSplit presentation XML.
pub fn import_xsplit(xml: &str) -> Result<ImportReport, ImportError> {
    let raw = read_raw(xml)?;
    let mut notes = Vec::new();
    let mut project = Project { name: "XSplit import".into(), scenes: Vec::new(), ..Default::default() };

    // Scene ids first, so nested-scene items can point at them.
    let mut scene_ids: Vec<String> = Vec::new();
    for (i, s) in raw.iter().enumerate() {
        let mut id = if s.id.trim().is_empty() { format!("scene-{}", i + 1) } else { s.id.trim().to_string() };
        if scene_ids.contains(&id) {
            id = format!("{id}-{}", i + 1);
        }
        scene_ids.push(id);
    }

    for (si, s) in raw.iter().enumerate() {
        let scene_name = if s.name.trim().is_empty() { format!("Scene {}", si + 1) } else { s.name.split_whitespace().collect::<Vec<_>>().join(" ") };
        let mut scene = Scene::new(scene_ids[si].clone(), scene_name.clone());
        for (ii, a) in s.items.iter().enumerate() {
            let get = |k: &str| a.get(k).map(String::as_str).unwrap_or("");
            let xs_type: i64 = get("type").trim().parse().unwrap_or(-1);
            let mut layer_notes: Vec<String> = Vec::new();
            let source = map_source(xs_type, a, &mut layer_notes);
            let mut name = get("cname").trim().to_string();
            if name.is_empty() {
                name = get("name").trim().to_string();
            }
            name = clean_layer_name(&name);
            if name.is_empty() {
                name = source.type_label().to_string();
            }
            let mut layer = Layer::new(format!("{}-item-{}", scene.id, ii + 1), name.clone(), source);
            layer.rect = read_rect(a);
            layer.visible = a.get("visible").map(|v| v.trim() == "1" || v.eq_ignore_ascii_case("true")).unwrap_or(true);
            if let Some(v) = parse_f32(get("volume")) {
                layer.volume = if v > 1.0 { (v / 100.0).clamp(0.0, 2.0) } else { v.max(0.0) };
            }
            layer.muted = get("mute").trim() == "1";
            read_extras(a, &mut layer, &mut layer_notes);
            for m in layer_notes {
                notes.push(ImportNote { scene: scene_name.clone(), layer: name.clone(), message: m });
            }
            scene.layers.push(layer);
        }
        project.scenes.push(scene);
    }

    // Check nested scene references.
    let known: Vec<String> = project.scenes.iter().map(|s| s.id.clone()).collect();
    for scene in &mut project.scenes {
        for layer in &mut scene.layers {
            if let SourceKind::Scene { scene_id } = &layer.source {
                if !known.contains(scene_id) {
                    notes.push(ImportNote {
                        scene: scene.name.clone(),
                        layer: layer.name.clone(),
                        message: format!("points at a scene that is not in this file ({scene_id})"),
                    });
                    layer.source = SourceKind::Unsupported { origin: "XSplit scene reference".into(), raw: scene_id.clone() };
                }
            }
        }
    }

    if project.scenes.is_empty() {
        notes.push(ImportNote { scene: String::new(), layer: String::new(), message: "the file has no scenes".into() });
        project.scenes.push(Scene::new("scene-1", "Scene 1"));
    }
    Ok(ImportReport { project, notes })
}

fn parse_f32(s: &str) -> Option<f32> {
    let v: f32 = s.trim().parse().ok()?;
    v.is_finite().then_some(v)
}

fn read_rect(a: &HashMap<String, String>) -> Rect {
    let g = |k: &str, d: f32| a.get(k).and_then(|v| parse_f32(v)).unwrap_or(d);
    let (l, t, r, b) = (g("pos_left", 0.0), g("pos_top", 0.0), g("pos_right", 1.0), g("pos_bottom", 1.0));
    let mut rect = Rect::from_edges(l, t, r, b);
    // Some files store flipped edges; normalize so width/height are positive.
    if rect.w < 0.0 {
        rect.x += rect.w;
        rect.w = -rect.w;
    }
    if rect.h < 0.0 {
        rect.y += rect.h;
        rect.h = -rect.h;
    }
    rect
}

/// Crop, aspect ratio, rotation and opacity. XSplit's plugin API exposes
/// these as `prop:crop` ("left,top,right,bottom"), `prop:keep_ar` and
/// `prop:rotate_z`, but the attribute names inside `.bpres` files are not
/// confirmed by any public sample, so we accept the likely spellings.
fn read_extras(a: &HashMap<String, String>, layer: &mut Layer, notes: &mut Vec<String>) {
    let frac = |v: f32| if v > 1.0 { v / 100.0 } else { v };
    let get = |k: &str| a.get(k).and_then(|v| parse_f32(v));
    if let Some(c) = a.get("crop") {
        let parts: Vec<f32> = c.split(',').filter_map(parse_f32).collect();
        if parts.len() == 4 {
            layer.crop = Crop { left: frac(parts[0]), top: frac(parts[1]), right: frac(parts[2]), bottom: frac(parts[3]) };
        }
    }
    for (sep, prefix) in [(":", "crop"), ("_", "crop")] {
        let k = |side: &str| format!("{prefix}{sep}{side}");
        if let Some(v) = get(&k("left")) {
            layer.crop.left = frac(v);
        }
        if let Some(v) = get(&k("top")) {
            layer.crop.top = frac(v);
        }
        if let Some(v) = get(&k("right")) {
            layer.crop.right = frac(v);
        }
        if let Some(v) = get(&k("bottom")) {
            layer.crop.bottom = frac(v);
        }
    }
    for side in [&mut layer.crop.left, &mut layer.crop.top, &mut layer.crop.right, &mut layer.crop.bottom] {
        *side = side.clamp(0.0, 0.99);
    }
    if let Some(v) = a.get("keep_ar").or_else(|| a.get("keepaspectratio")) {
        layer.keep_aspect = v.trim() == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Some(r) = get("rotate_z") {
        layer.rotation = r;
        if r.rem_euclid(360.0) != 0.0 {
            notes.push(format!("is rotated {r}°; rotation is kept in the file but not drawn yet"));
        }
    }
    if let Some(v) = get("alpha") {
        layer.opacity = (if v > 1.0 { v / 255.0 } else { v }).clamp(0.0, 1.0);
    } else if let Some(v) = get("opacity") {
        layer.opacity = (if v > 1.0 { v / 100.0 } else { v }).clamp(0.0, 1.0);
    }
}

fn map_source(xs_type: i64, a: &HashMap<String, String>, notes: &mut Vec<String>) -> SourceKind {
    let get = |k: &str| a.get(k).map(String::as_str).unwrap_or("");
    let item = get("item");
    let looping = get("OpWhenFinished").trim() == "2";
    match xs_type {
        // Media: file, playlist, network stream or NDI.
        1 => {
            let playlist = get("FilePlaylist");
            if !playlist.trim().is_empty() {
                let paths: Vec<String> = playlist
                    .split('|')
                    .map(|entry| entry.split('*').next().unwrap_or("").trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                return SourceKind::Playlist { paths, looping };
            }
            if let Some(sep) = item.find("://") {
                let scheme = &item[..sep];
                if scheme.eq_ignore_ascii_case("smlndi") {
                    notes.push("is an NDI source; NDI is not supported yet".into());
                    return SourceKind::Ndi { name: item[sep + 3..].to_string() };
                }
                // XSplit appends extra settings after a backslash.
                let url = item.split('\\').next().unwrap_or(item).to_string();
                return SourceKind::NetworkStream { url, delay_ms: stream_delay_ms(item) };
            }
            // XSplit may append "*in*out" trim points to the path.
            let path = strip_trim_suffix(item);
            if is_image_path(&path) {
                return SourceKind::Image { path };
            }
            SourceKind::MediaFile { path, looping }
        }
        // DirectShow video device, or an audio device.
        2 => {
            let audio = get("itemaudio");
            let device = {
                let n = get("name").trim();
                if n.is_empty() { item.to_string() } else { n.to_string() }
            };
            let item_is_audio = item.is_empty() || item.to_ascii_lowercase().contains("wave:");
            if !audio.trim().is_empty() && item_is_audio {
                SourceKind::AudioInput { device }
            } else {
                if !audio.trim().is_empty() {
                    notes.push("also captured sound from an audio device; add it as an audio input if you need it".into());
                }
                let moniker = if item.starts_with("@device") { item.to_string() } else { String::new() };
                SourceKind::Camera { device, moniker }
            }
        }
        4 => SourceKind::Image { path: strip_trim_suffix(item) },
        5 => map_capture(item, get("ScrCapShowMouse").trim() == "1", notes),
        7 => {
            let inner = unescape_twice(item);
            match first_element_attrs(&inner) {
                Some(o) => {
                    notes.push("was a game capture; it is imported as a window capture".into());
                    SourceKind::Window {
                        title: o.get("wndname").cloned().unwrap_or_default(),
                        executable: o.get("imagename").cloned().unwrap_or_default(),
                    }
                }
                None => unsupported("XSplit game capture", item, notes),
            }
        }
        8 => map_html(item, notes),
        11 => SourceKind::Scene { scene_id: item.trim().to_string() },
        t => unsupported(&format!("XSplit item type {t}"), item, notes),
    }
}

const IMAGE_EXTS: [&str; 8] = ["png", "jpg", "jpeg", "bmp", "gif", "webp", "tga", "tif"];

fn is_image_path(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    path.contains('.') && IMAGE_EXTS.contains(&ext.as_str())
}

/// "C:\clip.mp4*0*0" -> "C:\clip.mp4". Only strips a tail of `*` and digits.
fn strip_trim_suffix(item: &str) -> String {
    let t = item.trim();
    if let Some(i) = t.find('*') {
        let tail = &t[i..];
        if tail.chars().all(|c| c == '*' || c.is_ascii_digit() || c == '.' || c == '-') {
            return t[..i].to_string();
        }
    }
    t.to_string()
}

/// The `delay_ms:N` setting XSplit appends to a network stream, if any.
fn stream_delay_ms(item: &str) -> u32 {
    let Some(i) = item.find("delay_ms:") else { return 0 };
    let digits: String = item[i + "delay_ms:".len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().unwrap_or(0).min(60_000)
}

/// XSplit stores the full source string, with its settings, as the name of
/// network streams: `rtmp://host/app\\demux:...\filter:delay_ms:0 CAM 4`.
/// Keep the URL and anything typed after the settings.
fn clean_layer_name(name: &str) -> String {
    let n = name.trim();
    let mut out = n.to_string();
    if n.contains("://") {
        if let Some(i) = n.find('\\') {
            let url = &n[..i];
            let rest = &n[i..];
            let tail = match rest.rfind("delay_ms:") {
                Some(j) => rest[j + "delay_ms:".len()..].trim_start_matches(|c: char| c.is_ascii_digit()),
                None => "",
            };
            out = format!("{url} {tail}");
        }
    } else if (n.contains(":\\") || n.starts_with("\\\\") || n.starts_with('/')) && !n.contains('\n') {
        out = basename(n);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unsupported(origin: &str, raw: &str, notes: &mut Vec<String>) -> SourceKind {
    notes.push(format!("could not be imported ({origin})"));
    SourceKind::Unsupported { origin: origin.to_string(), raw: raw.to_string() }
}

fn unescape_twice(s: &str) -> String {
    if s.contains("&lt;") {
        s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
    } else {
        s.to_string()
    }
}

fn first_element_attrs(xml: &str) -> Option<HashMap<String, String>> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => return attrs_of(&e).ok(),
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

fn map_capture(item: &str, cursor: bool, notes: &mut Vec<String>) -> SourceKind {
    let inner = unescape_twice(item);
    let Some(o) = first_element_attrs(&inner) else {
        return unsupported("XSplit screen capture", item, notes);
    };
    if let Some(display) = o.get("desktop").filter(|d| !d.is_empty()) {
        SourceKind::Screen { display: display.clone(), show_cursor: cursor }
    } else {
        SourceKind::Window {
            title: o.get("window").cloned().unwrap_or_default(),
            executable: basename(o.get("module").map(String::as_str).unwrap_or("")),
        }
    }
}

fn hex_color(s: &str, alpha: u8) -> Option<u32> {
    let h = s.trim().trim_start_matches('#');
    match h.len() {
        6 => u32::from_str_radix(h, 16).ok().map(|rgb| (rgb << 8) | alpha as u32),
        8 => u32::from_str_radix(h, 16).ok(),
        _ => None,
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn parse_plugin_json(s: &str) -> Option<Value> {
    serde_json::from_str(s).ok().or_else(|| serde_json::from_str(&s.replace('\\', "/")).ok())
}

fn map_html(item: &str, notes: &mut Vec<String>) -> SourceKind {
    if item.starts_with("html:plugin:imageslideshowplg") {
        let json = item.find('*').map(|i| &item[i + 1..]).unwrap_or("");
        let Some(v) = parse_plugin_json(json) else {
            return unsupported("XSplit image slideshow", item, notes);
        };
        let paths = v["images"]
            .as_array()
            .map(|a| a.iter().filter_map(|p| p.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let seconds = v["delay"].as_f64().or_else(|| v["delay"].as_str().and_then(|s| s.parse().ok())).unwrap_or(5.0);
        let random = v["random"].as_bool().unwrap_or(false);
        return SourceKind::Slideshow { paths, seconds_per_image: seconds as f32, random };
    }
    if item.starts_with("html:plugin:titleplg") {
        let json = item.find("*{").map(|i| &item[i + 1..]).unwrap_or("");
        let Some(v) = parse_plugin_json(json) else {
            return unsupported("XSplit text", item, notes);
        };
        let opacity = v["opacity"].as_f64().map(|o| if o > 1.0 { o / 100.0 } else { o }).unwrap_or(1.0);
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let outline = match v["outline"].as_str().unwrap_or("") {
            "thinner" => 1.0,
            "thin" => 2.0,
            "thick" => 4.0,
            "thicker" => 8.0,
            // Newer XSplit text sources store a width in pixels instead.
            _ => num(&v["outlineWidth"]).unwrap_or(0.0) as f32,
        };
        let align_key = v["hAlign"].as_str().or(v["textAlign"].as_str()).unwrap_or("");
        let align = match align_key {
            "center" => TextAlign::Center,
            "right" => TextAlign::Right,
            _ => TextAlign::Left,
        };
        let color_key = v["fontColor"].as_str().or(v["color"].as_str()).unwrap_or("");
        let background = match v["backgroundColor"].as_str() {
            Some(c) if c != "transparent" => hex_color(c, 255).unwrap_or(0),
            _ => 0,
        };
        let style = TextStyle {
            text: v["text"].as_str().unwrap_or("").trim_end_matches('\n').to_string(),
            font: v["fontStyle"].as_str().or(v["fontFamily"].as_str()).unwrap_or("").to_string(),
            size: num(&v["fontSize"]).unwrap_or(64.0) as f32,
            color: hex_color(color_key, alpha).unwrap_or(0xFFFF_FF00 | alpha as u32),
            outline_color: hex_color(v["outlineColor"].as_str().unwrap_or(""), 255).unwrap_or(0x0000_00FF),
            outline,
            background,
            align,
            bold: v["bold"].as_bool().unwrap_or(false),
        };
        return SourceKind::Text(style);
    }
    if item.starts_with("html:plugin:backgroundSourceplg") {
        notes.push("is an XSplit background; it is imported as a black fill".into());
        return SourceKind::Color { rgba: 0x0000_00FF };
    }
    if item.starts_with("http://") || item.starts_with("https://") {
        let url = item.split('*').next().unwrap_or(item).to_string();
        notes.push("is a web page; it is drawn as a still picture of the page, taken again every 5 seconds with Edge or Chrome".into());
        return SourceKind::Browser { url };
    }
    unsupported("XSplit plugin", item, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_xsplit_layer_names() {
        assert_eq!(clean_layer_name(r"rtmp://192.168.0.50/live/cam\\demux:rtmp_live:live\filter:delay_ms:0  CAM 4"), "rtmp://192.168.0.50/live/cam CAM 4");
        assert_eq!(clean_layer_name(r"rtmp://h/live/av0\\demux:rtmp_live:live\filter:delay_ms:1000"), "rtmp://h/live/av0");
        assert_eq!(stream_delay_ms(r"rtmp://h/live/av0\\demux:rtmp_live:live\filter:delay_ms:1000"), 1000);
        assert_eq!(stream_delay_ms(r"rtmp://h/live/cam\\demux:rtmp_live:live\filter:delay_ms:0  CAM 4"), 0);
        assert_eq!(stream_delay_ms("rtmp://h/live/cam"), 0);
        assert_eq!(clean_layer_name(r"D:\B  P VEDIOS\EXIT USE THIS.mp4"), "EXIT USE THIS.mp4");
        assert_eq!(clean_layer_name("     CLOSE UP CAM        Cam 3"), "CLOSE UP CAM Cam 3");
        assert_eq!(clean_layer_name("Overhead"), "Overhead");
        assert_eq!(strip_trim_suffix(r"D:\a\clip (1080p).mp4*0*0"), r"D:\a\clip (1080p).mp4");
        assert_eq!(strip_trim_suffix(r"D:\a\b*c.mp4"), r"D:\a\b*c.mp4");
        assert!(is_image_path(r"C:\x\5478.png"));
        assert!(!is_image_path(r"C:\x\clip.mp4"));
    }

    #[test]
    fn rejects_other_xml() {
        assert!(matches!(import_xsplit("<foo/>"), Err(ImportError::NotXSplit(_))));
        assert!(!looks_like_xsplit("<foo/>"));
        assert!(looks_like_xsplit("<?xml version=\"1.0\"?>\n<configuration></configuration>"));
    }

    #[test]
    fn empty_configuration_gets_a_scene() {
        let r = import_xsplit("<configuration/>").unwrap();
        assert_eq!(r.project.scenes.len(), 1);
        assert_eq!(r.notes.len(), 1);
    }

    #[test]
    fn utf16_decoding() {
        let s = "<configuration><placement name=\"A\" id=\"1\"/></configuration>";
        let mut bytes = vec![0xFF, 0xFE];
        for u in s.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let r = import_xsplit(&decode_text(&bytes)).unwrap();
        assert_eq!(r.project.scenes[0].name, "A");
    }

    #[test]
    fn hex_colors() {
        assert_eq!(hex_color("#FF8000", 255), Some(0xFF80_00FF));
        assert_eq!(hex_color("zz", 255), None);
    }
}
