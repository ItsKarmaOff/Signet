//! The state machine behind isolated worlds, free of CEF types so it can be tested: it eats CDP events and results and
//! answers with CDP commands to send ([`Act::Send`]), frames to plan ([`Act::Plan`]) and messages that came from a world
//! ([`Act::Message`]). `isolated.rs` drives it with the real DevTools channel of a view.
//!
//! How a world exists: a frame commits a document (`Page.frameNavigated`), the app says which worlds it wants there
//! ([`Act::Plan`]), the machine binds `__signetIso` to each world name (`Runtime.addBinding` with `executionContextName`,
//! so the binding exists in that world only), creates the world (`Page.createIsolatedWorld`) and evaluates the setup
//! program in it. Frames in other processes are separate targets: `Target.setAutoAttach` gives a session per frame and
//! every command of such a frame carries its session id.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

/// Name of the function bound in each isolated world (and only there).
pub const BINDING: &str = "__signetIso";
const ROUTE_OPEN: &str = "/*@world:";

/// `/*@world:NAME*/code` into `(NAME, code)`.
pub fn split_route(code: &str) -> Option<(&str, &str)> {
    code.strip_prefix(ROUTE_OPEN)?.split_once("*/")
}

/// A DevTools session: `None` is the page's own, `Some(id)` a frame in another process.
pub type Session = Option<String>;

/// What to do with the result of a command.
#[derive(Debug, Clone, PartialEq)]
pub enum Tag {
    Ignore,
    Tree(Session),
    World { frame: String, world: String, source: String },
    Eval,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanFrame {
    pub frame_id: String,
    pub parent_id: Option<String>,
    pub url: String,
    pub is_main: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Send { session: Session, method: &'static str, params: Value, tag: Tag },
    /// A document committed: the app decides which worlds it wants ([`Driver::plan_done`]).
    Plan(PlanFrame),
    /// A call from a world: `payload` is what the world gave the binding.
    Message { frame_id: String, frame_url: String, is_main: bool, world: String, payload: String },
    Log(String),
}

struct Frame {
    session: Session,
    parent: Option<String>,
    url: String,
    /// Order of first sight: frames are listed in it (document order, mostly).
    seq: u64,
}

#[derive(Default)]
pub struct Driver {
    frames: HashMap<String, Frame>,
    /// `(session, context id)` to `(frame, world)`: the contexts this machine created.
    ctx: HashMap<(Session, i64), (String, String)>,
    worlds: HashMap<(String, String), (Session, i64)>,
    /// Worlds being created, with the programs waiting for them.
    creating: HashMap<(String, String), Vec<String>>,
    bound: HashSet<(Session, String)>,
    next_seq: u64,
}

fn send(session: &Session, method: &'static str, params: Value, tag: Tag) -> Act {
    Act::Send { session: session.clone(), method, params, tag }
}

fn setup(session: &Session) -> Vec<Act> {
    vec![
        send(session, "Page.enable", json!({}), Tag::Ignore),
        send(session, "Runtime.enable", json!({}), Tag::Ignore),
        // Frames in other processes: attached on their own session, no waiting for a debugger.
        send(session, "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }), Tag::Ignore),
        send(session, "Page.getFrameTree", json!({}), Tag::Tree(session.clone())),
    ]
}

fn frame_url(f: &Value) -> String {
    format!("{}{}", f["url"].as_str().unwrap_or(""), f["urlFragment"].as_str().unwrap_or(""))
}

impl Driver {
    /// The commands that start it on the page's own session.
    pub fn start(&mut self) -> Vec<Act> {
        setup(&None)
    }

    fn put(&mut self, id: &str, session: &Session, parent: Option<String>, url: String) {
        let seq = match self.frames.get(id) {
            Some(f) => f.seq,
            None => {
                self.next_seq += 1;
                self.next_seq
            }
        };
        self.frames.insert(id.to_string(), Frame { session: session.clone(), parent, url, seq });
    }

    fn drop_frame(&mut self, id: &str) {
        self.worlds.retain(|(f, _), _| f != id);
        self.creating.retain(|(f, _), _| f != id);
        self.ctx.retain(|_, (f, _)| f != id);
    }

    fn drop_session(&mut self, s: &Session) {
        let gone: Vec<String> = self.frames.iter().filter(|(_, f)| &f.session == s).map(|(id, _)| id.clone()).collect();
        for id in gone {
            self.drop_frame(&id);
            self.frames.remove(&id);
        }
        self.bound.retain(|(sess, _)| sess != s);
    }

    pub fn event(&mut self, session: &Session, method: &str, p: &Value) -> Vec<Act> {
        match method {
            "Page.frameNavigated" => {
                let f = &p["frame"];
                let Some(id) = f["id"].as_str() else { return vec![] };
                let parent = f["parentId"].as_str().map(String::from);
                let url = frame_url(f);
                self.drop_frame(id);
                self.put(id, session, parent.clone(), url.clone());
                vec![Act::Plan(PlanFrame { frame_id: id.to_string(), is_main: parent.is_none(), parent_id: parent, url })]
            }
            "Page.frameDetached" => {
                if let Some(id) = p["frameId"].as_str() {
                    self.drop_frame(id);
                    self.frames.remove(id);
                }
                vec![]
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(id) = p["executionContextId"].as_i64()
                    && let Some((frame, world)) = self.ctx.remove(&(session.clone(), id))
                    && self.worlds.get(&(frame.clone(), world.clone())).is_some_and(|(_, c)| *c == id)
                {
                    self.worlds.remove(&(frame, world));
                }
                vec![]
            }
            "Runtime.bindingCalled" => {
                if p["name"].as_str() != Some(BINDING) {
                    return vec![];
                }
                let (Some(cid), Some(payload)) = (p["executionContextId"].as_i64(), p["payload"].as_str()) else { return vec![] };
                // Only contexts this machine created count: anything else is dropped.
                let Some((frame, world)) = self.ctx.get(&(session.clone(), cid)).cloned() else { return vec![] };
                let Some(f) = self.frames.get(&frame) else { return vec![] };
                vec![Act::Message { frame_id: frame, frame_url: f.url.clone(), is_main: f.parent.is_none(), world, payload: payload.to_string() }]
            }
            "Target.attachedToTarget" => {
                let Some(sid) = p["sessionId"].as_str() else { return vec![] };
                if p["targetInfo"]["type"].as_str() == Some("iframe") {
                    setup(&Some(sid.to_string()))
                } else {
                    vec![send(session, "Target.detachFromTarget", json!({ "sessionId": sid }), Tag::Ignore)]
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = p["sessionId"].as_str() {
                    self.drop_session(&Some(sid.to_string()));
                }
                vec![]
            }
            _ => vec![],
        }
    }

    /// The answer of the app to an [`Act::Plan`]: `(world name, setup program)` for each world the frame gets.
    pub fn plan_done(&mut self, frame_id: &str, worlds: Vec<(String, String)>) -> Vec<Act> {
        worlds.into_iter().flat_map(|(name, source)| self.create(frame_id, &name, source, vec![])).collect()
    }

    fn create(&mut self, frame_id: &str, world: &str, source: String, then: Vec<String>) -> Vec<Act> {
        let Some(f) = self.frames.get(frame_id) else { return vec![] };
        let session = f.session.clone();
        let key = (frame_id.to_string(), world.to_string());
        if let Some(waiting) = self.creating.get_mut(&key) {
            waiting.extend(then);
            return vec![];
        }
        let mut out = Vec::new();
        if self.bound.insert((session.clone(), world.to_string())) {
            out.push(send(&session, "Runtime.addBinding", json!({ "name": BINDING, "executionContextName": world }), Tag::Ignore));
        }
        self.creating.insert(key, then);
        out.push(send(&session, "Page.createIsolatedWorld", json!({ "frameId": frame_id, "worldName": world }), Tag::World { frame: frame_id.to_string(), world: world.to_string(), source }));
        out
    }

    /// The result of a command that had a tag.
    pub fn result(&mut self, tag: Tag, r: Result<Value, String>) -> Vec<Act> {
        match tag {
            Tag::Ignore => vec![],
            Tag::Eval => match r {
                Ok(v) if v.get("exceptionDetails").is_some() => vec![Act::Log(format!("script failed: {}", v["exceptionDetails"]["exception"]["description"].as_str().or(v["exceptionDetails"]["text"].as_str()).unwrap_or("?")))],
                Err(e) => vec![Act::Log(format!("evaluate failed: {e}"))],
                _ => vec![],
            },
            Tag::Tree(session) => {
                let Ok(v) = r else { return vec![] };
                let mut out = Vec::new();
                let mut stack = vec![&v["frameTree"]];
                while let Some(node) = stack.pop() {
                    let f = &node["frame"];
                    if let Some(id) = f["id"].as_str()
                        && !self.frames.contains_key(id)
                    {
                        let parent = f["parentId"].as_str().map(String::from);
                        let url = frame_url(f);
                        self.put(id, &session, parent.clone(), url.clone());
                        out.push(Act::Plan(PlanFrame { frame_id: id.to_string(), is_main: parent.is_none(), parent_id: parent, url }));
                    }
                    if let Some(children) = node["childFrames"].as_array() {
                        stack.extend(children.iter());
                    }
                }
                out
            }
            Tag::World { frame, world, source } => {
                let key = (frame.clone(), world.clone());
                let then = self.creating.remove(&key).unwrap_or_default();
                let Some(session) = self.frames.get(&frame).map(|f| f.session.clone()) else { return vec![] };
                let id = match &r {
                    Ok(v) => v["executionContextId"].as_i64(),
                    Err(e) => return vec![Act::Log(format!("createIsolatedWorld failed: {e}"))],
                };
                let Some(id) = id else { return vec![] };
                self.worlds.insert(key, (session.clone(), id));
                self.ctx.insert((session.clone(), id), (frame, world));
                std::iter::once(source).chain(then).map(|code| eval(&session, id, &code)).collect()
            }
        }
    }

    /// Runs a program in a world of a frame. When the world does not exist yet it is created with `base` (the setup
    /// program), and the program waits for it. Nothing happens for a frame that is gone.
    pub fn run(&mut self, frame_id: &str, world: &str, code: &str, base: Option<String>) -> Vec<Act> {
        let key = (frame_id.to_string(), world.to_string());
        if let Some((session, id)) = self.worlds.get(&key) {
            return vec![eval(session, *id, code)];
        }
        if let Some(waiting) = self.creating.get_mut(&key) {
            waiting.push(code.to_string());
            return vec![];
        }
        match base {
            Some(source) => self.create(frame_id, world, source, vec![code.to_string()]),
            None => vec![],
        }
    }

    #[allow(dead_code)]
    pub fn has_frame(&self, id: &str) -> bool {
        self.frames.contains_key(id)
    }

    /// `(id, parent id, url, is main)` of every frame, main first.
    pub fn frames(&self) -> Vec<(String, Option<String>, String, bool)> {
        let mut v: Vec<_> = self.frames.iter().map(|(id, f)| (f.seq, id.clone(), f.parent.clone(), f.url.clone(), f.parent.is_none())).collect();
        v.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
        v.into_iter().map(|(_, id, parent, url, main)| (id, parent, url, main)).collect()
    }

    pub fn main_frame(&self) -> Option<String> {
        self.frames.iter().find(|(_, f)| f.parent.is_none() && f.session.is_none()).map(|(id, _)| id.clone())
    }
}

fn eval(session: &Session, context_id: i64, code: &str) -> Act {
    send(session, "Runtime.evaluate", json!({ "expression": code, "contextId": context_id, "silent": true }), Tag::Eval)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav(id: &str, parent: Option<&str>, url: &str) -> Value {
        let mut f = json!({ "id": id, "url": url });
        if let Some(p) = parent {
            f["parentId"] = json!(p);
        }
        json!({ "frame": f })
    }

    fn sends(acts: &[Act]) -> Vec<&'static str> {
        acts.iter().filter_map(|a| if let Act::Send { method, .. } = a { Some(*method) } else { None }).collect()
    }

    /// A page with one frame and one created world "w" (context 7).
    fn ready() -> Driver {
        let mut d = Driver::default();
        let plan = d.event(&None, "Page.frameNavigated", &nav("F", None, "https://a.test/"));
        assert!(matches!(&plan[0], Act::Plan(p) if p.frame_id == "F" && p.is_main));
        let acts = d.plan_done("F", vec![("w".into(), "setup();".into())]);
        let tag = match &acts[1] {
            Act::Send { tag, .. } => tag.clone(),
            _ => panic!("no create"),
        };
        d.result(tag, Ok(json!({ "executionContextId": 7 })));
        d
    }

    #[test]
    fn start_enables_the_domains_and_asks_for_the_frame_tree() {
        let acts = Driver::default().start();
        assert_eq!(sends(&acts), ["Page.enable", "Runtime.enable", "Target.setAutoAttach", "Page.getFrameTree"]);
        assert!(matches!(&acts[3], Act::Send { tag: Tag::Tree(None), .. }));
    }

    #[test]
    fn a_world_is_bound_by_name_created_then_given_its_program() {
        let mut d = Driver::default();
        d.event(&None, "Page.frameNavigated", &nav("F", None, "https://a.test/"));
        let acts = d.plan_done("F", vec![("w".into(), "setup();".into())]);
        assert_eq!(sends(&acts), ["Runtime.addBinding", "Page.createIsolatedWorld"]);
        match &acts[0] {
            Act::Send { params, .. } => assert_eq!((params["name"].as_str(), params["executionContextName"].as_str()), (Some(BINDING), Some("w"))),
            _ => unreachable!(),
        }
        let Act::Send { tag, .. } = &acts[1] else { unreachable!() };
        let done = d.result(tag.clone(), Ok(json!({ "executionContextId": 7 })));
        match &done[0] {
            Act::Send { method, params, .. } => assert_eq!((*method, params["expression"].as_str(), params["contextId"].as_i64()), ("Runtime.evaluate", Some("setup();"), Some(7))),
            _ => unreachable!(),
        }
        // The same world in a second frame reuses the binding (once per session and name).
        d.event(&None, "Page.frameNavigated", &nav("G", Some("F"), "https://a.test/frame"));
        assert_eq!(sends(&d.plan_done("G", vec![("w".into(), "s".into())])), ["Page.createIsolatedWorld"]);
    }

    #[test]
    fn only_messages_from_worlds_it_created_are_delivered() {
        let mut d = ready();
        let m = d.event(&None, "Runtime.bindingCalled", &json!({ "name": BINDING, "payload": "[\"signet-crx\",\"{}\"]", "executionContextId": 7 }));
        assert_eq!(m, vec![Act::Message { frame_id: "F".into(), frame_url: "https://a.test/".into(), is_main: true, world: "w".into(), payload: "[\"signet-crx\",\"{}\"]".into() }]);
        // Another context (the page's own world, a world of somebody else), another binding name, another session.
        assert!(d.event(&None, "Runtime.bindingCalled", &json!({ "name": BINDING, "payload": "x", "executionContextId": 8 })).is_empty());
        assert!(d.event(&None, "Runtime.bindingCalled", &json!({ "name": "other", "payload": "x", "executionContextId": 7 })).is_empty());
        assert!(d.event(&Some("S".into()), "Runtime.bindingCalled", &json!({ "name": BINDING, "payload": "x", "executionContextId": 7 })).is_empty());
    }

    #[test]
    fn navigating_a_frame_forgets_its_worlds_and_plans_again() {
        let mut d = ready();
        let plan = d.event(&None, "Page.frameNavigated", &nav("F", None, "https://b.test/"));
        assert!(matches!(&plan[0], Act::Plan(p) if p.url == "https://b.test/"));
        // The old context is gone: a late message from it is dropped, running code asks for a new world.
        assert!(d.event(&None, "Runtime.bindingCalled", &json!({ "name": BINDING, "payload": "x", "executionContextId": 7 })).is_empty());
        let acts = d.run("F", "w", "go();", Some("base();".into()));
        assert_eq!(sends(&acts), ["Page.createIsolatedWorld"]);
        assert!(d.run("F", "w", "later();", None).is_empty(), "queued while the world is created");
        let Act::Send { tag, .. } = &acts[0] else { unreachable!() };
        let done = d.result(tag.clone(), Ok(json!({ "executionContextId": 9 })));
        let codes: Vec<&str> = done.iter().filter_map(|a| if let Act::Send { params, .. } = a { params["expression"].as_str() } else { None }).collect();
        assert_eq!(codes, ["base();", "go();", "later();"]);
    }

    #[test]
    fn routed_code_runs_in_the_existing_world_and_a_gone_frame_is_ignored() {
        let mut d = ready();
        let acts = d.run("F", "w", "hello();", None);
        match &acts[0] {
            Act::Send { params, session, .. } => assert_eq!((params["contextId"].as_i64(), params["expression"].as_str(), session.clone()), (Some(7), Some("hello();"), None)),
            _ => unreachable!(),
        }
        assert!(d.run("nope", "w", "x", Some("b".into())).is_empty());
        d.event(&None, "Page.frameDetached", &json!({ "frameId": "F" }));
        assert!(d.run("F", "w", "x", Some("b".into())).is_empty() && !d.has_frame("F"));
    }

    #[test]
    fn a_destroyed_context_stops_being_a_world() {
        let mut d = ready();
        d.event(&None, "Runtime.executionContextDestroyed", &json!({ "executionContextId": 7 }));
        assert!(d.event(&None, "Runtime.bindingCalled", &json!({ "name": BINDING, "payload": "x", "executionContextId": 7 })).is_empty());
        assert_eq!(sends(&d.run("F", "w", "x", Some("b".into()))), ["Page.createIsolatedWorld"]);
    }

    #[test]
    fn frames_in_other_processes_get_their_own_session() {
        let mut d = Driver::default();
        let attach = d.event(&None, "Target.attachedToTarget", &json!({ "sessionId": "S1", "targetInfo": { "type": "iframe" } }));
        assert_eq!(sends(&attach), ["Page.enable", "Runtime.enable", "Target.setAutoAttach", "Page.getFrameTree"]);
        assert!(attach.iter().all(|a| matches!(a, Act::Send { session: Some(s), .. } if s == "S1")));
        // Workers and the like are detached at once.
        let w = d.event(&None, "Target.attachedToTarget", &json!({ "sessionId": "S2", "targetInfo": { "type": "worker" } }));
        assert!(matches!(&w[0], Act::Send { method: "Target.detachFromTarget", params, .. } if params["sessionId"] == "S2"));
        // The tree of the child session plans its frames once.
        let tree = json!({ "frameTree": { "frame": { "id": "C", "parentId": "P", "url": "https://x.test/" }, "childFrames": [{ "frame": { "id": "D", "parentId": "C", "url": "https://x.test/d" } }] } });
        let plans = d.result(Tag::Tree(Some("S1".into())), Ok(tree.clone()));
        assert_eq!(plans.len(), 2);
        assert!(plans.iter().all(|a| matches!(a, Act::Plan(p) if !p.is_main)));
        assert!(d.result(Tag::Tree(Some("S1".into())), Ok(tree)).is_empty(), "known frames are not planned twice");
        // Commands for that frame carry its session.
        let acts = d.plan_done("C", vec![("w".into(), "s".into())]);
        assert!(acts.iter().all(|a| matches!(a, Act::Send { session: Some(s), .. } if s == "S1")));
        // Losing the session forgets its frames.
        d.event(&None, "Target.detachedFromTarget", &json!({ "sessionId": "S1" }));
        assert!(!d.has_frame("C") && !d.has_frame("D"));
    }

    #[test]
    fn the_main_frame_and_the_frame_list() {
        let mut d = Driver::default();
        d.event(&None, "Page.frameNavigated", &nav("B", Some("A"), "https://a.test/b"));
        d.event(&None, "Page.frameNavigated", &nav("A", None, "https://a.test/"));
        assert_eq!(d.main_frame().as_deref(), Some("A"));
        let f = d.frames();
        assert_eq!((f[0].0.as_str(), f[0].3, f[1].0.as_str()), ("A", true, "B"));
    }

    #[test]
    fn script_errors_are_reported_as_log_lines() {
        let mut d = Driver::default();
        let r = d.result(Tag::Eval, Ok(json!({ "exceptionDetails": { "text": "Uncaught", "exception": { "description": "Error: boom" } } })));
        assert_eq!(r, vec![Act::Log("script failed: Error: boom".into())]);
        assert!(d.result(Tag::Eval, Ok(json!({ "result": {} }))).is_empty());
    }

    #[test]
    fn routes_split_into_world_and_code() {
        assert_eq!(split_route("/*@world:signet:cs:abc*/go();"), Some(("signet:cs:abc", "go();")));
        assert_eq!(split_route("go();"), None);
        assert_eq!(split_route("/*@world:unterminated"), None);
    }
}
