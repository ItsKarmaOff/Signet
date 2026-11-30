//! Keeping the machine awake: one inhibition at a time, replaced when the level changes.

use signet_extensions::api::os::KeepAwake;
use std::sync::Mutex;

#[derive(Default)]
pub struct Holder {
    held: Mutex<Option<Inhibit>>,
}

impl Holder {
    pub fn hold(&self, level: KeepAwake) -> bool {
        let Ok(mut slot) = self.held.lock() else { return false };
        // The old one goes first so the two never overlap.
        *slot = None;
        *slot = Inhibit::new(level);
        slot.is_some()
    }

    pub fn release(&self) {
        if let Ok(mut slot) = self.held.lock() {
            *slot = None;
        }
    }
}

/// `caffeinate` (macOS) and `systemd-inhibit` (Linux) run for as long as the inhibition lasts.
#[cfg(not(target_os = "windows"))]
struct Inhibit(std::process::Child);

#[cfg(not(target_os = "windows"))]
impl Inhibit {
    fn new(level: KeepAwake) -> Option<Inhibit> {
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = super::proc::command("caffeinate");
            // -d: no display sleep, -i: no idle sleep; -w: stop when the browser exits.
            c.arg(if level == KeepAwake::Display { "-di" } else { "-i" }).arg("-w").arg(std::process::id().to_string());
            c
        };
        #[cfg(not(target_os = "macos"))]
        let mut cmd = {
            let mut c = super::proc::command("systemd-inhibit");
            c.args([if level == KeepAwake::Display { "--what=idle:sleep" } else { "--what=sleep" }, "--who=Signet", "--why=An extension asked to keep the system awake", "--mode=block", "sleep", "infinity"]);
            c
        };
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().ok().map(Inhibit)
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for Inhibit {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The execution state belongs to a thread, so a thread holds it until told to stop.
#[cfg(target_os = "windows")]
struct Inhibit(std::sync::mpsc::Sender<()>);

#[cfg(target_os = "windows")]
impl Inhibit {
    fn new(level: KeepAwake) -> Option<Inhibit> {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
        let flags = ES_CONTINUOUS | ES_SYSTEM_REQUIRED | if level == KeepAwake::Display { ES_DISPLAY_REQUIRED } else { 0 };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("signet-keep-awake".into())
            .spawn(move || {
                // SAFETY: plain flag call on this thread.
                unsafe { SetThreadExecutionState(flags) };
                // Wakes when the sender is dropped.
                let _ = rx.recv();
                // SAFETY: gives the state back.
                unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            })
            .ok()?;
        Some(Inhibit(tx))
    }
}
