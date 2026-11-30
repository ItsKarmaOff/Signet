//! Running the platform's own tools: short commands with a time limit, and a small cache for slow answers.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A command that opens no console window on Windows.
pub fn command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Stdout of `program args` as text; `None` when it is missing, fails or runs past the limit.
pub fn run_text(program: &str, args: &[&str]) -> Option<String> {
    run_text_within(program, args, Duration::from_secs(4))
}

pub fn run_text_within(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let mut child = command(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        bytes
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().ok()?;
    status.filter(|s| s.success())?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The exit status of a command run to the end (output ignored).
pub fn run_ok(program: &str, args: &[&str]) -> bool {
    command(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// A value that is slow to compute and changes rarely.
pub struct Cache<T> {
    slot: Mutex<Option<(Instant, T)>>,
    ttl: Duration,
}

impl<T: Clone> Cache<T> {
    pub fn new(ttl: Duration) -> Self {
        Cache { slot: Mutex::new(None), ttl }
    }

    /// The cached value, or the result of `fill` when there is none or it is older than the time to live.
    pub fn get(&self, fill: impl FnOnce() -> T) -> T {
        if let Ok(slot) = self.slot.lock() {
            if let Some((at, v)) = slot.as_ref() {
                if at.elapsed() < self.ttl {
                    return v.clone();
                }
            }
        }
        let v = fill();
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Some((Instant::now(), v.clone()));
        }
        v
    }
}
