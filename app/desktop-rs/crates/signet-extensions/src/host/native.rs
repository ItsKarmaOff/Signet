//! Native messaging in the host: finds the host manifest, opens a port whose peer is the native process, and relays.
//!
//! The app runs the process (`native_messaging::process::Session`) when it receives [`NativeOp`]s and reports what the
//! process does with [`ExtensionHost::native_event`]. The port lives in `Messaging` like any other; its peer is the
//! pseudo context `native:<port>`.

use super::rtstate::RtOp;
use super::{Effect, ExtensionHost};
use crate::common::CrxResult;
use crate::native_messaging::manifest::{self, HostManifest};
use crate::native_messaging::process::NativeEvent;
use serde_json::{json, Value};
use std::collections::HashMap;

/// What the app must do with a native host process.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeOp {
    Start { port: u64, host: HostManifest, origin: String },
    Send { port: u64, message: Value },
    /// The port closed: close stdin, kill later.
    Stop { port: u64 },
}

pub(crate) use crate::messaging::NATIVE_PREFIX as PREFIX;

pub fn peer_of(port: u64) -> String {
    format!("{PREFIX}{port}")
}

struct NativePort {
    /// Context that opened the port (it gets the messages and the disconnect).
    opener: String,
    /// `sendNativeMessage`: the call to answer with the first message, and the message to send at start.
    one_shot: Option<u64>,
}

#[derive(Default)]
pub struct NativeState {
    ports: HashMap<u64, NativePort>,
}

impl ExtensionHost {
    /// `connectNative` (`one_shot` None) and `sendNativeMessage` (`one_shot` is the call id, `message` what to send).
    /// Returns the port id, or Chrome's error text.
    pub(crate) fn native_connect(&mut self, ext: &str, opener: &str, application: &str, one_shot: Option<(u64, Value)>, fx: &mut Vec<Effect>) -> Result<u64, String> {
        let host = manifest::find(application, ext, &self.native_locations).map_err(String::from)?;
        let port = self.messaging.open_native_port(opener, application);
        let origin = manifest::origin_of(ext);
        fx.push(Effect::Rt(RtOp::Native(NativeOp::Start { port, host, origin })));
        let call = one_shot.map(|(call, message)| {
            fx.push(Effect::Rt(RtOp::Native(NativeOp::Send { port, message })));
            call
        });
        self.rt.native.ports.insert(port, NativePort { opener: opener.to_string(), one_shot: call });
        Ok(port)
    }

    /// The messaging layer addressed the native peer: a message to send, or the port closed.
    pub(crate) fn native_delivery(&mut self, peer: &str, name: &str, args: Vec<Value>, fx: &mut Vec<Effect>) {
        let Some(port) = peer.strip_prefix(PREFIX).and_then(|p| p.parse::<u64>().ok()) else { return };
        if name.starts_with("port.onMessage:") {
            if let Some(message) = args.into_iter().next() {
                fx.push(Effect::Rt(RtOp::Native(NativeOp::Send { port, message })));
            }
        } else if name.starts_with("port.onDisconnect:") && self.rt.native.ports.remove(&port).is_some() {
            fx.push(Effect::Rt(RtOp::Native(NativeOp::Stop { port })));
        }
    }

    /// What the host process did: a message, or it is gone.
    pub fn native_event(&mut self, port: u64, event: NativeEvent) -> Vec<Effect> {
        let mut fx = Vec::new();
        let Some(p) = self.rt.native.ports.get(&port) else { return fx };
        let (opener, one_shot) = (p.opener.clone(), p.one_shot);
        let me = peer_of(port);
        match (event, one_shot) {
            (NativeEvent::Message(m), Some(call)) => {
                self.rt.native.ports.remove(&port);
                self.messaging.close_port(port, &me);
                fx.push(Effect::Rt(RtOp::Native(NativeOp::Stop { port })));
                fx.push(Effect::Reply { call_id: call, result: if m.is_null() { CrxResult::Ok(None) } else { CrxResult::ok(m) } });
            }
            (NativeEvent::Message(m), None) => {
                let d = self.messaging.post(&me, port, m);
                self.deliveries(d, &mut fx);
            }
            (NativeEvent::Exited(why), one_shot) => {
                self.rt.native.ports.remove(&port);
                self.messaging.close_port(port, &me);
                match one_shot {
                    Some(call) => fx.push(Effect::Reply { call_id: call, result: CrxResult::err(why) }),
                    None => fx.push(Effect::ToContext { context_id: opener, name: format!("port.onDisconnect:{port}"), args: vec![json!({ "message": why })] }),
                }
            }
        }
        self.pump(&mut fx);
        fx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::messaging::{Kind, MsgContext};
    use crate::native_messaging::manifest::origin_of;
    use crate::native_messaging::{FORBIDDEN, HOST_EXITED, NOT_FOUND};

    const E: &str = "abcdefghijklmnopabcdefghijklmnop";

    fn host_with_manifest() -> (tempfile::TempDir, ExtensionHost) {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let dir = d.path().join("hosts");
        std::fs::create_dir_all(&dir).expect("dir");
        let abs = if cfg!(windows) { "C:\\bin\\h.exe" } else { "/bin/h" };
        let body = |origin: &str| format!(r#"{{ "name": "com.t.h", "path": {abs:?}, "type": "stdio", "allowed_origins": ["{origin}"] }}"#);
        std::fs::write(dir.join("com.t.h.json"), body(&origin_of(E))).expect("manifest");
        std::fs::write(dir.join("com.t.forbidden.json"), body("chrome-extension://zzz/").replace("com.t.h", "com.t.forbidden")).expect("manifest");
        h.native_locations.dirs = vec![dir];
        h.messaging.open_context(MsgContext { id: "w".into(), kind: Kind::Worker, extension_id: E.into(), tab_id: None, frame_id: 0, url: format!("chrome-extension://{E}/sw.js") });
        (d, h)
    }

    fn natives(fx: &[Effect]) -> Vec<NativeOp> {
        fx.iter().filter_map(|e| if let Effect::Rt(RtOp::Native(n)) = e { Some(n.clone()) } else { None }).collect()
    }

    #[test]
    fn connect_starts_the_host_with_the_extension_origin() {
        let (_d, mut h) = host_with_manifest();
        let mut fx = vec![];
        let port = h.native_connect(E, "w", "com.t.h", None, &mut fx).unwrap();
        let ops = natives(&fx);
        assert!(matches!(&ops[0], NativeOp::Start { port: p, origin, .. } if *p == port && origin == &origin_of(E)));
    }

    #[test]
    fn errors_are_chromes_texts() {
        let (_d, mut h) = host_with_manifest();
        let mut fx = vec![];
        assert_eq!(h.native_connect(E, "w", "com.t.missing", None, &mut fx), Err(NOT_FOUND.into()));
        assert_eq!(h.native_connect(E, "w", "com.t.forbidden", None, &mut fx), Err(FORBIDDEN.into()));
        assert!(h.native_connect(E, "w", "Bad Name", None, &mut fx).unwrap_err().contains("Invalid"));
        assert!(fx.is_empty());
    }

    #[test]
    fn port_messages_flow_both_ways_and_closing_stops_the_host() {
        let (_d, mut h) = host_with_manifest();
        let mut fx = vec![];
        let port = h.native_connect(E, "w", "com.t.h", None, &mut fx).unwrap();
        // The page posts: the host gets it.
        let d = h.messaging.post("w", port, json!({ "a": 1 }));
        let mut out = vec![];
        h.deliveries(d, &mut out);
        assert_eq!(natives(&out), vec![NativeOp::Send { port, message: json!({ "a": 1 }) }]);
        // The host answers: the opener gets it.
        let out = h.native_event(port, NativeEvent::Message(json!("pong")));
        assert!(out.contains(&Effect::ToContext { context_id: "w".into(), name: format!("port.onMessage:{port}"), args: vec![json!("pong")] }));
        // The page disconnects: the host stops.
        let d = h.messaging.close_port(port, "w");
        let mut out = vec![];
        h.deliveries(d, &mut out);
        assert_eq!(natives(&out), vec![NativeOp::Stop { port }]);
        assert!(h.native_event(port, NativeEvent::Message(json!(1))).is_empty(), "late events are dropped");
    }

    #[test]
    fn a_host_that_exits_disconnects_the_port_with_last_error() {
        let (_d, mut h) = host_with_manifest();
        let mut fx = vec![];
        let port = h.native_connect(E, "w", "com.t.h", None, &mut fx).unwrap();
        let out = h.native_event(port, NativeEvent::Exited(HOST_EXITED));
        assert!(out.contains(&Effect::ToContext { context_id: "w".into(), name: format!("port.onDisconnect:{port}"), args: vec![json!({ "message": HOST_EXITED })] }));
        assert!(h.messaging.port_name(port).is_none());
    }

    #[test]
    fn send_native_message_sends_once_and_answers_with_the_first_reply() {
        let (_d, mut h) = host_with_manifest();
        let mut fx = vec![];
        let port = h.native_connect(E, "w", "com.t.h", Some((77, json!({ "q": 1 }))), &mut fx).unwrap();
        assert_eq!(natives(&fx).len(), 2);
        assert!(matches!(natives(&fx)[1], NativeOp::Send { .. }));
        let out = h.native_event(port, NativeEvent::Message(json!({ "r": 2 })));
        assert!(out.contains(&Effect::Reply { call_id: 77, result: CrxResult::ok(json!({ "r": 2 })) }));
        assert_eq!(natives(&out), vec![NativeOp::Stop { port }]);
        // A host that leaves without answering is an error for the callback.
        let mut fx = vec![];
        let p2 = h.native_connect(E, "w", "com.t.h", Some((78, json!(1))), &mut fx).unwrap();
        let out = h.native_event(p2, NativeEvent::Exited(HOST_EXITED));
        assert!(out.contains(&Effect::Reply { call_id: 78, result: CrxResult::err(HOST_EXITED) }));
    }
}
