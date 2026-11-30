//! The operating system behind `idle`, `power`, `system.*`, `tts`, `fontSettings` and `notifications`.
//!
//! `signet-extensions` defines what the APIs need (`OsBackend`); this module answers it for the platform the app runs on:
//! macOS, Windows or Linux, each behind its own `cfg`. Slow or rarely changing answers are cached; everything that spawns a
//! tool has a time limit. The notification side is in `notify`.

mod fonts;
mod idle;
mod machine;
pub mod notify;
mod power;
mod proc;
mod speech;

use signet_extensions::api::os::{CpuInfo, DisplayInfo, EjectResult, FontEntry, KeepAwake, MemoryInfo, OsBackend, OsEvent, SpeakParams, StorageUnit, Voice};
use std::sync::Arc;
use std::time::Duration;

struct AppOs {
    power: power::Holder,
    speech: speech::Speech,
    fonts: proc::Cache<Vec<FontEntry>>,
}

/// The backend for this platform.
pub fn backend() -> Arc<dyn OsBackend> {
    Arc::new(AppOs { power: Default::default(), speech: Default::default(), fonts: proc::Cache::new(Duration::from_secs(300)) })
}

impl OsBackend for AppOs {
    fn idle_seconds(&self) -> Option<u64> {
        idle::seconds()
    }
    fn screen_locked(&self) -> bool {
        idle::locked()
    }
    fn keep_awake(&self, level: KeepAwake) -> bool {
        self.power.hold(level)
    }
    fn release_keep_awake(&self) {
        self.power.release();
    }
    fn cpu_info(&self) -> CpuInfo {
        machine::cpu_info()
    }
    fn memory_info(&self) -> Option<MemoryInfo> {
        machine::memory_info()
    }
    fn displays(&self) -> Vec<DisplayInfo> {
        machine::displays()
    }
    fn storage_units(&self) -> Vec<StorageUnit> {
        machine::storage_units()
    }
    fn eject(&self, id: &str) -> EjectResult {
        machine::eject(id)
    }
    fn voices(&self) -> Vec<Voice> {
        self.speech.voices()
    }
    fn fonts(&self) -> Vec<FontEntry> {
        self.fonts.get(fonts::installed)
    }
    fn speak(&self, id: u64, text: &str, params: &SpeakParams) -> Result<(), String> {
        self.speech.speak(id, text, params)
    }
    fn stop_speaking(&self) {
        self.speech.stop();
    }
    fn pause_speaking(&self) {
        self.speech.pause();
    }
    fn resume_speaking(&self) {
        self.speech.resume();
    }
    fn poll_events(&self) -> Vec<OsEvent> {
        self.speech.poll_events()
    }
}
