//! Speech through the platform's own engine, driven as a process: `say` (macOS), System.Speech through PowerShell
//! (Windows, SAPI) and `spd-say` (Linux, speech-dispatcher). Each reports `start` when the engine began and `end` or `error`
//! when it finished; no engine of these three gives word or sentence boundaries to a process.

use super::proc::{command, run_text, Cache};
use signet_extensions::api::os::{OsEvent, SpeakParams, TtsKind, Voice};
use signet_extensions::api::os_parse as parse;
use std::io::Write;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Running {
    child: Arc<Mutex<Child>>,
    /// Set when the host asked to stop: the waiting thread then stays silent (the host sent `interrupted` itself).
    stopped: Arc<AtomicBool>,
}

pub struct Speech {
    running: Mutex<Option<Running>>,
    events: Arc<Mutex<Vec<OsEvent>>>,
    voices: Cache<Vec<Voice>>,
}

impl Default for Speech {
    fn default() -> Self {
        // Listing voices through PowerShell takes a second: keep it long there.
        let ttl = if cfg!(target_os = "windows") { Duration::from_secs(600) } else { Duration::from_secs(30) };
        Speech { running: Mutex::new(None), events: Arc::new(Mutex::new(Vec::new())), voices: Cache::new(ttl) }
    }
}

fn push(events: &Mutex<Vec<OsEvent>>, id: u64, kind: TtsKind, error: Option<String>) {
    if let Ok(mut e) = events.lock() {
        e.push(OsEvent::Tts { id, kind, char_index: None, length: None, error });
    }
}

impl Speech {
    pub fn voices(&self) -> Vec<Voice> {
        self.voices.get(list_voices)
    }

    pub fn poll_events(&self) -> Vec<OsEvent> {
        self.events.lock().map(|mut e| std::mem::take(&mut *e)).unwrap_or_default()
    }

    pub fn speak(&self, id: u64, text: &str, params: &SpeakParams) -> Result<(), String> {
        self.stop();
        let voice = parse::pick_voice(&self.voices(), params.voice.as_deref(), params.lang.as_deref());
        let mut cmd = build(voice.as_deref(), params);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("Speech engine unavailable: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&text_for_engine(text, params)).map_err(|e| format!("Speech engine failed: {e}"))?;
        }
        let child = Arc::new(Mutex::new(child));
        let stopped = Arc::new(AtomicBool::new(false));
        if let Ok(mut slot) = self.running.lock() {
            *slot = Some(Running { child: child.clone(), stopped: stopped.clone() });
        }
        push(&self.events, id, TtsKind::Start, None);
        let events = self.events.clone();
        std::thread::spawn(move || {
            let status = loop {
                let polled = child.lock().map(|mut c| c.try_wait());
                match polled {
                    Ok(Ok(Some(s))) => break Some(s),
                    Ok(Ok(None)) => std::thread::sleep(Duration::from_millis(60)),
                    _ => break None,
                }
            };
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            match status {
                Some(s) if s.success() => push(&events, id, TtsKind::End, None),
                _ => push(&events, id, TtsKind::Error, Some("The speech engine failed.".into())),
            }
        });
        Ok(())
    }

    pub fn stop(&self) {
        let Some(run) = self.running.lock().ok().and_then(|mut s| s.take()) else { return };
        run.stopped.store(true, Ordering::SeqCst);
        // A suspended process must run to die on every platform: resume first.
        resume_process(&run.child);
        if let Ok(mut c) = run.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        let _ = command("spd-say").arg("-S").status();
    }

    pub fn pause(&self) {
        let Some(child) = self.running.lock().ok().and_then(|s| s.as_ref().map(|r| r.child.clone())) else { return };
        suspend_process(&child);
    }

    pub fn resume(&self) {
        let Some(child) = self.running.lock().ok().and_then(|s| s.as_ref().map(|r| r.child.clone())) else { return };
        resume_process(&child);
    }
}

/// The command for one utterance; the text goes in through stdin so its length and first characters do not matter.
fn build(voice: Option<&str>, p: &SpeakParams) -> std::process::Command {
    #[cfg(target_os = "macos")]
    {
        let mut c = command("say");
        if let Some(v) = voice {
            c.args(["-v", v]);
        }
        // 175 words per minute is `say`'s default and Chrome's 1.0.
        c.args(["-r", &((175.0 * p.rate).round().clamp(40.0, 900.0) as u32).to_string(), "-f", "-"]);
        c
    }
    #[cfg(target_os = "windows")]
    {
        let rate = if p.rate >= 1.0 { (p.rate - 1.0) / 9.0 * 10.0 } else { (p.rate - 1.0) / 0.9 * 10.0 };
        let select = voice.map(|v| format!("try {{ $s.SelectVoice('{}') }} catch {{}}; ", v.replace('\'', "''"))).unwrap_or_default();
        let script = format!(
            "[Console]::InputEncoding = [Text.Encoding]::UTF8; Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; {select}$s.Rate = {}; $s.Volume = {}; $s.Speak([Console]::In.ReadToEnd())",
            rate.round().clamp(-10.0, 10.0) as i32,
            (p.volume * 100.0).round().clamp(0.0, 100.0) as i32
        );
        let mut c = command("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        c
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let scale = |v: f64, lo: f64, hi: f64| (((v - lo) / (hi - lo)) * 200.0 - 100.0).round().clamp(-100.0, 100.0) as i32;
        let rate = if p.rate >= 1.0 { ((p.rate - 1.0) / 9.0 * 100.0).round() as i32 } else { ((p.rate - 1.0) / 0.9 * 100.0).round() as i32 };
        let mut c = command("spd-say");
        c.args(["-e", "-w", "-r", &rate.to_string(), "-p", &scale(p.pitch, 0.0, 2.0).to_string(), "-i", &scale(p.volume, 0.0, 1.0).to_string()]);
        match (voice, p.lang.as_deref()) {
            (Some(v), _) => c.args(["-y", v]),
            (None, Some(l)) => c.args(["-l", l]),
            _ => &mut c,
        };
        c
    }
}

/// `say` reads `[[volm 0.5]]` style commands; volume and pitch ride on them. Other engines get the text as it is.
#[allow(unused_variables)]
fn text_for_engine(text: &str, p: &SpeakParams) -> Vec<u8> {
    #[cfg(target_os = "macos")]
    {
        // The extension's own `[[` would be taken for a command.
        let clean = text.replace("[[", "[ [");
        let mut prefix = String::new();
        if (p.volume - 1.0).abs() > f64::EPSILON {
            prefix.push_str(&format!("[[volm {:.2}]]", p.volume.clamp(0.0, 1.0)));
        }
        if (p.pitch - 1.0).abs() > f64::EPSILON {
            prefix.push_str(&format!("[[pbas {}]]", (p.pitch * 50.0).round().clamp(0.0, 100.0) as i32));
        }
        format!("{prefix}{clean}").into_bytes()
    }
    #[cfg(not(target_os = "macos"))]
    {
        text.as_bytes().to_vec()
    }
}

fn list_voices() -> Vec<Voice> {
    #[cfg(target_os = "macos")]
    {
        run_text("say", &["-v", "?"]).map(|t| parse::say_voices(&t)).unwrap_or_default()
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).GetInstalledVoices() | ForEach-Object { $_.VoiceInfo.Name + '|' + $_.VoiceInfo.Culture.Name }";
        run_text("powershell", &["-NoProfile", "-NonInteractive", "-Command", script]).map(|t| parse::windows_voices(&t)).unwrap_or_default()
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        run_text("spd-say", &["-L"]).map(|t| parse::spd_voices(&t)).unwrap_or_default()
    }
}

#[cfg(unix)]
fn signal(child: &Mutex<Child>, name: &str) {
    // Linux pauses through speech-dispatcher itself (below); stopping the client would not silence the daemon.
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = (child, name);
        let _ = command("spd-say").arg(if name == "STOP" { "-P" } else { "-R" }).status();
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(c) = child.lock() {
            let _ = command("kill").args([&format!("-{name}"), &c.id().to_string()]).status();
        }
    }
}

#[cfg(unix)]
fn suspend_process(child: &Mutex<Child>) {
    signal(child, "STOP");
}

#[cfg(unix)]
fn resume_process(child: &Mutex<Child>) {
    signal(child, "CONT");
}

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: isize) -> i32;
    fn NtResumeProcess(process: isize) -> i32;
}

#[cfg(windows)]
fn suspend_process(child: &Mutex<Child>) {
    use std::os::windows::io::AsRawHandle;
    if let Ok(c) = child.lock() {
        // SAFETY: the handle belongs to a live child we own.
        unsafe { NtSuspendProcess(c.as_raw_handle() as isize) };
    }
}

#[cfg(windows)]
fn resume_process(child: &Mutex<Child>) {
    use std::os::windows::io::AsRawHandle;
    if let Ok(c) = child.lock() {
        // SAFETY: as above.
        unsafe { NtResumeProcess(c.as_raw_handle() as isize) };
    }
}
