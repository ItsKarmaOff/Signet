//! `chrome.tts`: speech through the OS engine. `ttsEngine` (extensions that are engines) stays unsupported.
//!
//! Chrome's controller semantics: one utterance speaks at a time; `speak` without `enqueue` interrupts the current one
//! (`interrupted`) and drops the queue (`cancelled`); `enqueue: true` waits its turn; `stop` does both. Events go to the
//! extension that spoke, filtered by `desiredEventTypes` except the final ones (`end`, `interrupted`, `cancelled`,
//! `error`), which always arrive. The page script keeps the `onEvent` callback of `speak` and routes `tts.onEvent` to it
//! by `srcId` (see `assets/api-os-bindings.js`).

use super::os::{OsBackend, OsEvent, OsHub, SpeakParams, TtsKind, Voice};
use super::{ApiNamespace, CallCx, Reply};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;

pub const EVENT: &str = "tts.onEvent";
pub const VOICES_EVENT: &str = "tts.onVoicesChanged";
/// Chrome refuses longer utterances.
pub const MAX_UTTERANCE: usize = 32768;

struct Utterance {
    id: u64,
    ext: String,
    text: String,
    params: SpeakParams,
    src_id: Option<f64>,
    /// `desiredEventTypes`: `None` sends every type.
    desired: Option<Vec<String>>,
}

#[derive(Default)]
pub struct TtsState {
    next_id: u64,
    current: Option<Utterance>,
    queue: VecDeque<Utterance>,
    paused: bool,
    /// Voice names at the last look; `None` until a listener makes the first one.
    voices: Option<Vec<String>>,
}

pub fn voice_json(v: &Voice) -> Value {
    json!({ "voiceName": v.name, "lang": v.lang, "remote": false, "eventTypes": v.event_types })
}

fn event_json(u: &Utterance, kind: TtsKind, char_index: Option<i64>, length: Option<i64>, error: Option<&str>) -> Value {
    let mut e = Map::new();
    e.insert("type".into(), json!(kind.as_str()));
    if let Some(c) = char_index {
        e.insert("charIndex".into(), json!(c));
    }
    if let Some(l) = length {
        e.insert("length".into(), json!(l));
    }
    if let Some(m) = error {
        e.insert("errorMessage".into(), json!(m));
    }
    if let Some(s) = u.src_id {
        e.insert("srcId".into(), json!(s));
    }
    e.insert("isFinalEvent".into(), json!(kind.is_final()));
    Value::Object(e)
}

fn str_list(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
}

impl TtsState {
    pub fn is_speaking(&self) -> bool {
        self.current.is_some()
    }

    fn send(&self, u: &Utterance, emitter: &dyn Emitter, kind: TtsKind, char_index: Option<i64>, length: Option<i64>, error: Option<&str>) {
        if !kind.is_final() && u.desired.as_ref().is_some_and(|d| !d.iter().any(|t| t == kind.as_str())) {
            return;
        }
        emitter.emit(&u.ext, EVENT, vec![event_json(u, kind, char_index, length, error)], false, false);
    }

    /// Starts `u` or, when the engine refuses, tells its owner and moves on to the next one.
    fn start(&mut self, mut u: Utterance, os: &dyn OsBackend, emitter: &dyn Emitter) {
        loop {
            match os.speak(u.id, &u.text, &u.params) {
                Ok(()) => {
                    self.current = Some(u);
                    return;
                }
                Err(e) => {
                    self.send(&u, emitter, TtsKind::Error, None, None, Some(&e));
                    match self.queue.pop_front() {
                        Some(next) => u = next,
                        None => return,
                    }
                }
            }
        }
    }

    fn next(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        if let Some(u) = self.queue.pop_front() {
            self.start(u, os, emitter);
        }
    }

    /// Interrupts what speaks and cancels what waits.
    fn clear(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        if let Some(u) = self.current.take() {
            os.stop_speaking();
            self.send(&u, emitter, TtsKind::Interrupted, None, None, None);
        }
        self.paused = false;
        while let Some(u) = self.queue.pop_front() {
            self.send(&u, emitter, TtsKind::Cancelled, None, None, None);
        }
    }

    pub fn speak(&mut self, ext: &str, text: &str, options: &Value, os: &dyn OsBackend, emitter: &dyn Emitter) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("Invalid utterance: the text is empty.".into());
        }
        if text.chars().count() > MAX_UTTERANCE {
            return Err("Utterance length is too long.".into());
        }
        let num = |k: &str, default: f64| options.get(k).and_then(|v| v.as_f64()).unwrap_or(default);
        let s = |k: &str| options.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(String::from);
        let required = str_list(options.get("requiredEventTypes")).unwrap_or_default();
        let voices = os.voices();
        // A voice that cannot send a required event is no candidate; with none left the call fails like in Chrome.
        if !required.is_empty() && !voices.is_empty() {
            let supports = |v: &Voice| required.iter().all(|r| v.event_types.contains(r));
            let wanted = s("voiceName");
            let ok = match &wanted {
                Some(n) => voices.iter().filter(|v| &v.name == n).any(supports) || !voices.iter().any(|v| &v.name == n) && voices.iter().any(supports),
                None => voices.iter().any(supports),
            };
            if !ok {
                return Err("No voice supports the required event types.".into());
            }
        }
        let mut desired = str_list(options.get("desiredEventTypes"));
        if let (Some(d), false) = (desired.as_mut(), required.is_empty()) {
            for r in &required {
                if !d.contains(r) {
                    d.push(r.clone());
                }
            }
        }
        self.next_id += 1;
        let u = Utterance {
            id: self.next_id,
            ext: ext.to_string(),
            text: text.to_string(),
            params: SpeakParams { voice: s("voiceName"), lang: s("lang"), rate: num("rate", 1.0), pitch: num("pitch", 1.0), volume: num("volume", 1.0) },
            src_id: options.get("srcId").and_then(|v| v.as_f64()),
            desired,
        };
        if options.get("enqueue").and_then(|v| v.as_bool()) == Some(true) && self.current.is_some() {
            self.queue.push_back(u);
            return Ok(());
        }
        self.clear(os, emitter);
        self.start(u, os, emitter);
        Ok(())
    }

    pub fn stop(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        self.clear(os, emitter);
    }

    pub fn pause(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        if self.paused {
            return;
        }
        if let Some(u) = &self.current {
            os.pause_speaking();
            self.send(u, emitter, TtsKind::Pause, None, None, None);
            self.paused = true;
        }
    }

    pub fn resume(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        if !self.paused {
            return;
        }
        if let Some(u) = &self.current {
            os.resume_speaking();
            self.send(u, emitter, TtsKind::Resume, None, None, None);
        }
        self.paused = false;
    }

    /// The extension is gone: what it said or queued stops, silently.
    pub fn forget(&mut self, ext: &str, os: &dyn OsBackend, emitter: &dyn Emitter) {
        self.queue.retain(|u| u.ext != ext);
        if self.current.as_ref().is_some_and(|u| u.ext == ext) {
            self.current = None;
            self.paused = false;
            os.stop_speaking();
            self.next(os, emitter);
        }
    }

    /// One engine report. Reports of an utterance that is no longer the current one are stale and dropped.
    pub fn engine_event(&mut self, id: u64, kind: TtsKind, char_index: Option<i64>, length: Option<i64>, error: Option<&str>, os: &dyn OsBackend, emitter: &dyn Emitter) {
        let Some(u) = self.current.as_ref().filter(|u| u.id == id) else { return };
        self.send(u, emitter, kind, char_index, length, error);
        if kind.is_final() {
            self.current = None;
            self.paused = false;
            self.next(os, emitter);
        }
    }

    /// Takes what the engine reported since the last call.
    pub fn poll(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        for e in os.poll_events() {
            let OsEvent::Tts { id, kind, char_index, length, error } = e;
            self.engine_event(id, kind, char_index, length, error.as_deref(), os, emitter);
        }
    }

    /// `onVoicesChanged`: the list of voices differs from the last look.
    pub fn voices_tick(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        let holders = emitter.extensions_with("tts");
        if holders.is_empty() {
            self.voices = None;
            return;
        }
        let names: Vec<String> = os.voices().into_iter().map(|v| format!("{}/{}", v.name, v.lang)).collect();
        if self.voices.as_ref().is_some_and(|before| *before != names) {
            for id in &holders {
                emitter.emit(id, VOICES_EVENT, vec![], false, false);
            }
        }
        self.voices = Some(names);
    }
}

pub struct Tts;

impl ApiNamespace for Tts {
    fn name(&self) -> &'static str {
        "tts"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["speak", "stop", "pause", "resume", "isSpeaking", "getVoices"].iter().map(|m| format!("tts.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let os: &mut OsHub = &mut host.os;
        let (backend, emitter) = (os.backend.clone(), os.emitter.clone());
        match method {
            "tts.speak" => {
                let text = args.first().and_then(|v| v.as_str()).unwrap_or("");
                let options = args.get(1).cloned().unwrap_or(Value::Null);
                match os.tts.speak(cx.ext, text, &options, backend.as_ref(), emitter.as_ref()) {
                    Ok(()) => Reply::ok(),
                    Err(e) => Reply::err(e),
                }
            }
            "tts.stop" => {
                os.tts.stop(backend.as_ref(), emitter.as_ref());
                Reply::ok()
            }
            "tts.pause" => {
                os.tts.pause(backend.as_ref(), emitter.as_ref());
                Reply::ok()
            }
            "tts.resume" => {
                os.tts.resume(backend.as_ref(), emitter.as_ref());
                Reply::ok()
            }
            "tts.isSpeaking" => Reply::json(json!(os.tts.is_speaking())),
            _ => Reply::json(Value::Array(backend.voices().iter().map(voice_json).collect())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        spoken: Mutex<Vec<(u64, String, SpeakParams)>>,
        calls: Mutex<Vec<&'static str>>,
        refuse: bool,
    }
    impl OsBackend for Fake {
        fn voices(&self) -> Vec<Voice> {
            vec![
                Voice { name: "Alex".into(), lang: "en-US".into(), event_types: vec!["start".into(), "end".into(), "word".into()] },
                Voice { name: "Plain".into(), lang: "fr-FR".into(), event_types: vec!["start".into(), "end".into()] },
            ]
        }
        fn speak(&self, id: u64, text: &str, p: &SpeakParams) -> Result<(), String> {
            if self.refuse {
                return Err("engine down".into());
            }
            if let Ok(mut s) = self.spoken.lock() {
                s.push((id, text.into(), p.clone()));
            }
            Ok(())
        }
        fn stop_speaking(&self) {
            if let Ok(mut c) = self.calls.lock() {
                c.push("stop");
            }
        }
        fn pause_speaking(&self) {
            if let Ok(mut c) = self.calls.lock() {
                c.push("pause");
            }
        }
    }

    fn setup() -> (Fake, Outbox, TtsState) {
        (Fake::default(), Outbox::new(), TtsState::default())
    }
    fn kinds(out: &Outbox) -> Vec<(String, String)> {
        out.drain().into_iter().map(|e| (e.extension_id, e.args[0]["type"].as_str().unwrap_or("").to_string())).collect()
    }
    fn speak(s: &mut TtsState, os: &Fake, out: &Outbox, text: &str, opts: Value) -> Result<(), String> {
        s.speak("ext", text, &opts, os, out)
    }

    #[test]
    fn speak_passes_text_and_parameters_to_the_engine() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "hello", json!({ "rate": 2.0, "voiceName": "Alex", "srcId": 4 })).unwrap();
        let spoken = os.spoken.lock().unwrap();
        assert_eq!((spoken[0].1.as_str(), spoken[0].2.rate, spoken[0].2.pitch, spoken[0].2.voice.as_deref()), ("hello", 2.0, 1.0, Some("Alex")));
        assert!(s.is_speaking());
    }

    #[test]
    fn empty_and_too_long_utterances_are_refused() {
        let (os, out, mut s) = setup();
        assert!(speak(&mut s, &os, &out, "  ", json!({})).is_err());
        assert!(speak(&mut s, &os, &out, &"a".repeat(MAX_UTTERANCE + 1), json!({})).unwrap_err().contains("too long"));
        assert!(!s.is_speaking());
    }

    #[test]
    fn a_new_utterance_interrupts_and_cancels_the_queue_unless_it_is_enqueued() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "one", json!({})).unwrap();
        speak(&mut s, &os, &out, "two", json!({ "enqueue": true })).unwrap();
        assert_eq!(os.spoken.lock().unwrap().len(), 1);
        speak(&mut s, &os, &out, "three", json!({})).unwrap();
        assert_eq!(kinds(&out), [("ext".to_string(), "interrupted".to_string()), ("ext".to_string(), "cancelled".to_string())]);
        assert_eq!(os.spoken.lock().unwrap().last().map(|u| u.1.clone()), Some("three".into()));
    }

    #[test]
    fn the_queue_advances_when_the_engine_reports_the_end() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "one", json!({})).unwrap();
        speak(&mut s, &os, &out, "two", json!({ "enqueue": true })).unwrap();
        s.engine_event(1, TtsKind::End, None, None, None, &os, &out);
        assert_eq!(os.spoken.lock().unwrap().len(), 2);
        // A late report of the first utterance is stale.
        s.engine_event(1, TtsKind::Word, Some(0), None, None, &os, &out);
        assert_eq!(kinds(&out), [("ext".to_string(), "end".to_string())]);
        s.engine_event(2, TtsKind::End, None, None, None, &os, &out);
        assert!(!s.is_speaking());
    }

    #[test]
    fn desired_event_types_filter_everything_but_final_events() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "one", json!({ "desiredEventTypes": ["word"], "srcId": 9 })).unwrap();
        s.engine_event(1, TtsKind::Start, None, None, None, &os, &out);
        s.engine_event(1, TtsKind::Word, Some(3), Some(2), None, &os, &out);
        s.engine_event(1, TtsKind::End, None, None, None, &os, &out);
        let ev = out.drain();
        assert_eq!(ev.len(), 2);
        assert_eq!((ev[0].args[0]["charIndex"].clone(), ev[0].args[0]["length"].clone(), ev[0].args[0]["srcId"].clone()), (json!(3), json!(2), json!(9.0)));
        assert_eq!(ev[1].args[0]["isFinalEvent"], true);
    }

    #[test]
    fn pause_and_resume_report_events_and_stop_clears_everything() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "one", json!({})).unwrap();
        s.pause(&os, &out);
        s.pause(&os, &out);
        s.resume(&os, &out);
        s.stop(&os, &out);
        let k: Vec<String> = kinds(&out).into_iter().map(|(_, k)| k).collect();
        assert_eq!(k, ["pause", "resume", "interrupted"]);
        assert!(!s.is_speaking());
        assert_eq!(os.calls.lock().unwrap().clone(), ["pause", "stop"]);
    }

    #[test]
    fn an_engine_that_refuses_gives_an_error_event_and_the_next_one_a_chance() {
        let (mut os, out, mut s) = setup();
        os.refuse = true;
        speak(&mut s, &os, &out, "one", json!({})).unwrap();
        let ev = out.drain();
        assert_eq!((ev[0].args[0]["type"].clone(), ev[0].args[0]["errorMessage"].clone()), (json!("error"), json!("engine down")));
        assert!(!s.is_speaking());
    }

    #[test]
    fn required_event_types_exclude_voices_that_cannot_send_them() {
        let (os, out, mut s) = setup();
        assert!(speak(&mut s, &os, &out, "x", json!({ "voiceName": "Plain", "requiredEventTypes": ["word"] })).is_err());
        assert!(speak(&mut s, &os, &out, "x", json!({ "requiredEventTypes": ["word"] })).is_ok());
        assert!(speak(&mut s, &os, &out, "x", json!({ "voiceName": "Alex", "requiredEventTypes": ["marker"] })).is_err());
    }

    #[test]
    fn a_gone_extension_stops_its_speech_and_hands_over_to_the_next() {
        let (os, out, mut s) = setup();
        speak(&mut s, &os, &out, "one", json!({})).unwrap();
        s.speak("other", "two", &json!({ "enqueue": true }), &os, &out).unwrap();
        s.forget("ext", &os, &out);
        assert_eq!(os.spoken.lock().unwrap().last().map(|u| u.1.clone()), Some("two".into()));
        assert!(out.drain().is_empty());
    }

    #[test]
    fn voices_changed_fires_after_the_first_look() {
        let out = Arc::new(Outbox::new());
        out.set_holders("tts", vec!["e".into()]);
        struct Changing(Mutex<usize>);
        impl OsBackend for Changing {
            fn voices(&self) -> Vec<Voice> {
                (0..self.0.lock().map(|n| *n).unwrap_or(0)).map(|i| Voice { name: format!("v{i}"), lang: "en".into(), event_types: vec![] }).collect()
            }
        }
        let (os, mut s) = (Changing(Mutex::new(1)), TtsState::default());
        s.voices_tick(&os, out.as_ref());
        assert!(out.drain().is_empty());
        if let Ok(mut n) = os.0.lock() {
            *n = 2;
        }
        s.voices_tick(&os, out.as_ref());
        assert_eq!(out.drain()[0].name, VOICES_EVENT);
    }
}
