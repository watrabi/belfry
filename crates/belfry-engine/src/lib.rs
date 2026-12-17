//! The Belfry engine: compositing, audio mixing, live inputs and outputs.
//!
//! Capture, decoding and encoding run in separate ffmpeg processes; this
//! crate composites their frames, mixes their audio on a steady clock, and
//! feeds one encoder that sends to every destination at once.

pub mod audio;
pub mod compositor;
pub mod engine;
pub mod ffmpeg;
pub mod frame;
#[cfg(feature = "monitor")]
pub mod monitor;
pub mod output;
pub mod sources;
pub mod text;
pub mod webpage;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::SystemTime;

use parking_lot::Mutex;

pub use engine::{Engine, MeterEntry, MeterOwner, Transition};
pub use frame::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub at: SystemTime,
    pub level: LogLevel,
    pub text: String,
}

/// A small in-memory log the UI can show, also forwarded to the `log` crate.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<VecDeque<LogLine>>>);

impl Log {
    fn push(&self, level: LogLevel, text: String) {
        match level {
            LogLevel::Info => log::info!("{text}"),
            LogLevel::Warn => log::warn!("{text}"),
            LogLevel::Error => log::error!("{text}"),
        }
        let mut g = self.0.lock();
        // Collapse exact repeats (a source failing every few seconds).
        if g.back().map(|l| l.text == text && l.level == level).unwrap_or(false) {
            if let Some(b) = g.back_mut() {
                b.at = SystemTime::now();
            }
            return;
        }
        g.push_back(LogLine { at: SystemTime::now(), level, text });
        while g.len() > 500 {
            g.pop_front();
        }
    }
    pub fn info(&self, t: impl Into<String>) {
        self.push(LogLevel::Info, t.into());
    }
    pub fn warn(&self, t: impl Into<String>) {
        self.push(LogLevel::Warn, t.into());
    }
    pub fn error(&self, t: impl Into<String>) {
        self.push(LogLevel::Error, t.into());
    }
    pub fn lines(&self) -> Vec<LogLine> {
        self.0.lock().iter().cloned().collect()
    }
}
