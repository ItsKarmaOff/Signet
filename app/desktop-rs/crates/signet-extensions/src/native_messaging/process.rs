//! The native host process: spawned with the extension's origin as its argument, talking framed JSON on stdio. It lives
//! as long as the port: closing the port closes its stdin and, if it does not leave, kills it.

use super::frame::{encode, Decoder};
use super::manifest::HostManifest;
use super::{COMMUNICATION, HOST_EXITED, START_FAILED};
use serde_json::Value;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What a running host reports. `Exited` carries the text of the port's `lastError`; it is never sent after [`Session::close`].
#[derive(Debug, Clone, PartialEq)]
pub enum NativeEvent {
    Message(Value),
    Exited(&'static str),
}

/// How long a host gets to leave after its stdin closed before it is killed (Chrome: 2 seconds).
const GRACE: Duration = Duration::from_secs(2);

pub struct Session {
    stdin: Mutex<Option<ChildStdin>>,
    child: Arc<Mutex<Child>>,
    closed: Arc<AtomicBool>,
}

impl Session {
    /// Starts the host. `sink` runs on a reader thread for every message and once when the host is gone.
    pub fn spawn(host: &HostManifest, origin: &str, sink: Arc<dyn Fn(NativeEvent) + Send + Sync>) -> Result<Session, &'static str> {
        let mut cmd = Command::new(&host.path);
        cmd.arg(origin).current_dir(&host.dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        if cfg!(windows) {
            cmd.arg("--parent-window=0");
        }
        let mut child = cmd.spawn().map_err(|_| START_FAILED)?;
        let (Some(stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err(START_FAILED);
        };
        let child = Arc::new(Mutex::new(child));
        let closed = Arc::new(AtomicBool::new(false));
        let (c, flag) = (child.clone(), closed.clone());
        std::thread::spawn(move || {
            let mut dec = Decoder::new();
            let mut buf = [0u8; 16 * 1024];
            let why = loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break HOST_EXITED,
                    Ok(n) => match dec.feed(&buf[..n]) {
                        Ok(msgs) => {
                            for m in msgs {
                                if !flag.load(Ordering::SeqCst) {
                                    sink(NativeEvent::Message(m));
                                }
                            }
                        }
                        Err(_) => {
                            if let Ok(mut c) = c.lock() {
                                let _ = c.kill();
                            }
                            break COMMUNICATION;
                        }
                    },
                }
            };
            if let Ok(mut c) = c.lock() {
                let _ = c.wait();
            }
            if !flag.swap(true, Ordering::SeqCst) {
                sink(NativeEvent::Exited(why));
            }
        });
        Ok(Session { stdin: Mutex::new(Some(stdin)), child, closed })
    }

    /// Writes one message. An error means the host is gone or the message cannot be framed.
    pub fn send(&self, message: &Value) -> Result<(), &'static str> {
        let bytes = encode(message).map_err(|_| COMMUNICATION)?;
        let mut guard = self.stdin.lock().map_err(|_| HOST_EXITED)?;
        let stdin = guard.as_mut().ok_or(HOST_EXITED)?;
        stdin.write_all(&bytes).and_then(|_| stdin.flush()).map_err(|_| HOST_EXITED)
    }

    /// The port closed: closes stdin, then kills the host if it is still there after the grace period.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.stdin.lock() {
            g.take();
        }
        let child = self.child.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < GRACE {
                match child.lock() {
                    Ok(mut c) => {
                        if !matches!(c.try_wait(), Ok(None)) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;

    fn host() -> HostManifest {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        HostManifest { name: "com.test.echo".into(), description: String::new(), path: dir.join("native_host.py"), dir }
    }

    fn start() -> (Session, mpsc::Receiver<NativeEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Arc<dyn Fn(NativeEvent) + Send + Sync> = Arc::new(move |e| {
            if let Ok(t) = tx.lock() {
                let _ = t.send(e);
            }
        });
        (Session::spawn(&host(), "chrome-extension://abc/", sink).expect("spawn"), rx)
    }

    fn next(rx: &mpsc::Receiver<NativeEvent>) -> NativeEvent {
        rx.recv_timeout(Duration::from_secs(10)).expect("event")
    }

    #[test]
    fn the_host_gets_the_origin_and_echoes_framed_messages() {
        let (s, rx) = start();
        s.send(&json!({ "hello": "world" })).unwrap();
        assert_eq!(next(&rx), NativeEvent::Message(json!({ "args": ["chrome-extension://abc/"] })));
        assert_eq!(next(&rx), NativeEvent::Message(json!({ "echo": { "hello": "world" } })));
        s.send(&json!([1, 2])).unwrap();
        assert_eq!(next(&rx), NativeEvent::Message(json!({ "echo": [1, 2] })));
    }

    #[test]
    fn a_host_that_exits_reports_it_once() {
        let (s, rx) = start();
        assert!(matches!(next(&rx), NativeEvent::Message(_)));
        s.send(&json!({ "quit": true })).unwrap();
        assert_eq!(next(&rx), NativeEvent::Exited(HOST_EXITED));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_message_over_the_limit_kills_the_host() {
        let (s, rx) = start();
        assert!(matches!(next(&rx), NativeEvent::Message(_)));
        s.send(&json!({ "toobig": true })).unwrap();
        assert_eq!(next(&rx), NativeEvent::Exited(COMMUNICATION));
    }

    #[test]
    fn closing_the_port_ends_the_process_without_an_event() {
        let (s, rx) = start();
        assert!(matches!(next(&rx), NativeEvent::Message(_)));
        s.close();
        assert!(rx.recv_timeout(Duration::from_millis(1500)).is_err(), "no exit event after an explicit close");
        let mut gone = false;
        for _ in 0..100 {
            if matches!(s.child.lock().map(|mut c| c.try_wait()), Ok(Ok(Some(_)))) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(gone, "the host left when its stdin closed");
        assert_eq!(s.send(&json!(1)), Err(HOST_EXITED));
    }

    #[test]
    fn a_missing_program_fails_to_start() {
        let mut h = host();
        h.path = "/nonexistent/host".into();
        let sink: Arc<dyn Fn(NativeEvent) + Send + Sync> = Arc::new(|_| {});
        assert!(matches!(Session::spawn(&h, "chrome-extension://abc/", sink), Err(START_FAILED)));
    }
}
