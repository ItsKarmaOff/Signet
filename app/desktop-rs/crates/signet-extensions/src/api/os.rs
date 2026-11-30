//! The operating system behind `idle`, `power`, `system.*` and `tts`.
//!
//! The crate knows no platform: the app hands the host an [`OsBackend`] (`ExtensionHost::set_os_backend`) and the API
//! modules only talk to that trait, so their behaviour is tested with a fake. Without a backend ([`NullOs`]) every call
//! answers like a machine with nothing to report: `idle` is always active, `system.*` is empty, `tts` has no voices.
//!
//! [`OsHub`] is the host's state for these APIs: the per-extension requests (keep awake, idle interval, speech queue)
//! and the last values it saw, to turn changes into events on [`ExtensionHost::tick`](crate::host::ExtensionHost::tick).

use super::font_settings::FontSettings;
use super::idle::IdleState;
use super::power::PowerState;
use super::system::SystemWatch;
use super::tts::TtsState;
use crate::common::Emitter;
use std::sync::Arc;

/// `power.Level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeepAwake {
    System,
    Display,
}

impl KeepAwake {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "system" => Some(KeepAwake::System),
            "display" => Some(KeepAwake::Display),
            _ => None,
        }
    }
}

/// Cumulative CPU time of one logical processor, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpuTimes {
    pub user: f64,
    pub kernel: f64,
    pub idle: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuInfo {
    pub arch_name: String,
    pub model_name: String,
    pub features: Vec<String>,
    pub processors: Vec<CpuTimes>,
    pub temperatures: Vec<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MemoryInfo {
    pub capacity: f64,
    pub available: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i64,
    pub top: i64,
    pub width: i64,
    pub height: i64,
}

/// One monitor, in the global desktop coordinates Chrome uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub primary: bool,
    pub internal: bool,
    pub bounds: Rect,
    pub work_area: Rect,
    pub dpi_x: f64,
    pub dpi_y: f64,
    pub rotation: i64,
    pub touch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Fixed,
    Removable,
    Unknown,
}

impl StorageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageKind::Fixed => "fixed",
            StorageKind::Removable => "removable",
            StorageKind::Unknown => "unknown",
        }
    }
}

/// A mounted volume.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageUnit {
    pub id: String,
    pub name: String,
    pub kind: StorageKind,
    pub capacity: f64,
}

/// `system.storage.EjectDeviceResultCode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EjectResult {
    Success,
    InUse,
    NoSuchDevice,
    Failure,
}

impl EjectResult {
    pub fn as_str(self) -> &'static str {
        match self {
            EjectResult::Success => "success",
            EjectResult::InUse => "in_use",
            EjectResult::NoSuchDevice => "no_such_device",
            EjectResult::Failure => "failure",
        }
    }
}

/// An installed font: `id` is what `fontSettings` stores (the family name), `display_name` what a person reads.
#[derive(Debug, Clone, PartialEq)]
pub struct FontEntry {
    pub id: String,
    pub display_name: String,
}

/// A voice of the OS speech engine.
#[derive(Debug, Clone, PartialEq)]
pub struct Voice {
    pub name: String,
    pub lang: String,
    pub event_types: Vec<String>,
}

/// What the engine needs to speak one utterance. `rate`, `pitch` and `volume` are Chrome's (1.0 is normal).
#[derive(Debug, Clone, PartialEq)]
pub struct SpeakParams {
    pub voice: Option<String>,
    pub lang: Option<String>,
    pub rate: f64,
    pub pitch: f64,
    pub volume: f64,
}

/// `tts.EventType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsKind {
    Start,
    End,
    Word,
    Sentence,
    Marker,
    Interrupted,
    Cancelled,
    Error,
    Pause,
    Resume,
}

impl TtsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TtsKind::Start => "start",
            TtsKind::End => "end",
            TtsKind::Word => "word",
            TtsKind::Sentence => "sentence",
            TtsKind::Marker => "marker",
            TtsKind::Interrupted => "interrupted",
            TtsKind::Cancelled => "cancelled",
            TtsKind::Error => "error",
            TtsKind::Pause => "pause",
            TtsKind::Resume => "resume",
        }
    }
    /// The utterance is over after this event.
    pub fn is_final(self) -> bool {
        matches!(self, TtsKind::End | TtsKind::Interrupted | TtsKind::Cancelled | TtsKind::Error)
    }
}

/// Something the engine reports on its own.
#[derive(Debug, Clone, PartialEq)]
pub enum OsEvent {
    Tts { id: u64, kind: TtsKind, char_index: Option<i64>, length: Option<i64>, error: Option<String> },
}

/// What the platform offers. Every method may be called from the main thread at any time and must not block for long.
pub trait OsBackend: Send + Sync {
    /// Seconds since the last keyboard or mouse input; `None` when the platform cannot tell.
    fn idle_seconds(&self) -> Option<u64> {
        None
    }
    /// The session is locked (or the screen saver is on a locked screen).
    fn screen_locked(&self) -> bool {
        false
    }
    /// Starts (or changes) the inhibition; the backend holds at most one at a time. `false` when it failed.
    fn keep_awake(&self, _level: KeepAwake) -> bool {
        false
    }
    fn release_keep_awake(&self) {}
    fn cpu_info(&self) -> CpuInfo {
        CpuInfo::default()
    }
    fn memory_info(&self) -> Option<MemoryInfo> {
        None
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }
    fn storage_units(&self) -> Vec<StorageUnit> {
        Vec::new()
    }
    fn eject(&self, _id: &str) -> EjectResult {
        EjectResult::Failure
    }
    fn voices(&self) -> Vec<Voice> {
        Vec::new()
    }
    /// Installed font families, sorted by display name.
    fn fonts(&self) -> Vec<FontEntry> {
        Vec::new()
    }
    /// Starts speaking; the engine reports progress through [`OsBackend::poll_events`] with the same `id`.
    fn speak(&self, _id: u64, _text: &str, _params: &SpeakParams) -> Result<(), String> {
        Err("Speech is not available on this system.".into())
    }
    fn stop_speaking(&self) {}
    fn pause_speaking(&self) {}
    fn resume_speaking(&self) {}
    /// Events since the last call.
    fn poll_events(&self) -> Vec<OsEvent> {
        Vec::new()
    }
}

/// The backend of a host without a platform layer.
pub struct NullOs;

impl OsBackend for NullOs {}

/// State of the OS APIs inside the host.
pub struct OsHub {
    pub(crate) backend: Arc<dyn OsBackend>,
    pub(crate) emitter: Arc<dyn Emitter>,
    pub(crate) idle: IdleState,
    pub(crate) power: PowerState,
    pub(crate) tts: TtsState,
    pub(crate) watch: SystemWatch,
    pub(crate) fonts: FontSettings,
    last_tick: u64,
}

impl OsHub {
    pub fn new(emitter: Arc<dyn Emitter>, data_dir: &std::path::Path) -> Self {
        let fonts = FontSettings::new(data_dir.join("extension-fonts.json"), emitter.clone());
        OsHub {
            backend: Arc::new(NullOs),
            emitter,
            idle: IdleState::default(),
            power: PowerState::default(),
            tts: TtsState::default(),
            watch: SystemWatch::default(),
            fonts,
            last_tick: 0,
        }
    }

    pub fn set_backend(&mut self, backend: Arc<dyn OsBackend>) {
        self.backend = backend;
    }

    /// An extension is gone: its keep-awake request, idle interval and speech go with it.
    pub fn forget_extension(&mut self, ext: &str) {
        self.idle.forget(ext);
        self.power.release(ext, self.backend.as_ref());
        self.tts.forget(ext, self.backend.as_ref(), self.emitter.as_ref());
    }

    /// Time passed: idle transitions, display and volume changes, speech progress. Looks at most once a second, except for
    /// speech progress, which is cheap and wanted at once.
    pub fn tick(&mut self, now_ms: u64) {
        self.tts.poll(self.backend.as_ref(), self.emitter.as_ref());
        if now_ms.saturating_sub(self.last_tick) < 1000 {
            return;
        }
        self.last_tick = now_ms;
        self.idle.tick(self.backend.as_ref(), self.emitter.as_ref());
        self.watch.tick(self.backend.as_ref(), self.emitter.as_ref());
        self.tts.voices_tick(self.backend.as_ref(), self.emitter.as_ref());
    }
}
