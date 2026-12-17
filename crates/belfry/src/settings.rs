//! App settings saved on this computer (not in project files): stream
//! destinations and keys, encoder, folders.

use std::path::PathBuf;

use belfry_engine::output::{Destination, EncoderSettings, Platform};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionKind {
    Cut,
    Fade,
}

/// XSplit's two workspace modes: a preview stage beside the live stage, or
/// one stage where every change is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Workspace {
    #[default]
    Split,
    Classic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub destinations: Vec<Destination>,
    pub encoder: EncoderSettings,
    pub record_when_live: bool,
    pub record_dir: PathBuf,
    pub screenshot_dir: PathBuf,
    pub ffmpeg_path: String,
    pub transition: TransitionKind,
    pub fade_ms: u32,
    pub swap_on_take: bool,
    pub monitor_device: String,
    pub last_project: Option<PathBuf>,
    pub workspace: Workspace,
    /// Start videos from the beginning when their scene goes live.
    pub restart_media_on_live: bool,
}

fn user_dir(kind: fn(&directories::UserDirs) -> Option<&std::path::Path>, fallback: &str) -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| kind(&u).map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from(fallback))
        .join("Belfry")
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            destinations: vec![Destination { enabled: false, ..Destination::preset(Platform::YouTube) }, Destination { enabled: false, ..Destination::preset(Platform::Facebook) }],
            encoder: EncoderSettings::default(),
            record_when_live: true,
            record_dir: user_dir(|u| u.video_dir(), "."),
            screenshot_dir: user_dir(|u| u.picture_dir(), "."),
            ffmpeg_path: String::new(),
            transition: TransitionKind::Fade,
            fade_ms: 500,
            swap_on_take: false,
            monitor_device: String::new(),
            last_project: None,
            workspace: Workspace::Split,
            restart_media_on_live: true,
        }
    }
}

impl AppSettings {
    pub fn config_dir() -> PathBuf {
        directories::ProjectDirs::from("org", "Belfry", "Belfry").map(|d| d.config_dir().to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn path() -> PathBuf {
        Self::config_dir().join("settings.json")
    }

    pub fn load() -> AppSettings {
        std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Write then rename so a crash never leaves a half-written file.
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
    }

    pub fn transition(&self) -> belfry_engine::Transition {
        match self.transition {
            TransitionKind::Cut => belfry_engine::Transition::Cut,
            TransitionKind::Fade => belfry_engine::Transition::Fade { ms: self.fade_ms },
        }
    }
}
