//! `chrome.scripting` and `chrome.userScripts` jobs: runs the injection in the frames of a tab and collects what each
//! frame reports. CEF's `ExecuteJavaScript` returns nothing, so every frame posts its result on
//! `signet-crx-script` (see `signet_extensions::scripting::build_js`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;
use signet_core::ids::now_ms;
use signet_extensions::host::Effect;
use signet_extensions::isolation::{self as iso, WorldKind};
use signet_extensions::scripting::{build_js, plan_frames, ExecWorld, FrameDesc, FrameResult, FrameSelect, ScriptJob, ScriptOp};
use signet_web::{FrameTarget, ViewId, WebView};

use super::bridge::frame_number;
use super::shared::Shared;
use super::tabhost::snapshot;
use crate::browser::Core;

/// How long a frame may take to report (an `async` function can run long, a navigation can drop the frame).
const REPORT_TIMEOUT_MS: i64 = 60_000;

struct Job {
    call_id: u64,
    view: ViewId,
    /// Frames that were given the program and have not reported yet.
    waiting: HashSet<String>,
    got: Vec<FrameResult>,
    documents: Option<Vec<String>>,
    deadline: i64,
    /// Frame numbers the extension knows, by the frame id the reports come with (isolated worlds use DevTools ids).
    numbers: HashMap<String, i64>,
}

#[derive(Default)]
pub struct Pending {
    jobs: HashMap<String, Job>,
}

/// What a frame posts.
#[derive(Debug, PartialEq)]
pub struct Report {
    pub token: String,
    pub skip: bool,
    pub document_id: String,
    pub result: Option<Value>,
    pub error: Option<String>,
}

pub fn parse_report(payload: &str) -> Option<Report> {
    let v: Value = serde_json::from_str(payload).ok()?;
    Some(Report {
        token: v.get("token")?.as_str()?.to_string(),
        skip: v.get("skip").and_then(|s| s.as_bool()) == Some(true),
        document_id: v.get("documentId").and_then(|d| d.as_str()).unwrap_or("").to_string(),
        result: v.get("result").cloned(),
        error: v.get("error").and_then(|e| e.get("message")).and_then(|m| m.as_str()).map(String::from),
    })
}

impl Core {
    /// Starts a job. Returns the effects of an immediate answer (an error, or CSS done), none when frames will report.
    pub(super) fn ext_scripting(&mut self, shared: &Arc<Shared>, call_id: u64, job: ScriptJob) -> Vec<Effect> {
        let fail = |e: String| shared.host().script_finished(call_id, Err(e));
        let dirs = shared.loaded.read().map(|m| m.iter().map(|(k, v)| (k.clone(), v.dir.clone())).collect()).unwrap_or_default();
        let snap = snapshot(self, dirs);
        let Some(view) = snap.views.get(&job.tab_id).and_then(|v| WebView::from_id(*v)) else { return fail("The tab is not loaded.".into()) };
        // Programs for an isolated world are sent to frames by their DevTools id; the numbers the extension sees stay the
        // engine's (matched by URL and order, see `iso::match_frames`).
        let iso_exec = matches!(&job.op, ScriptOp::Execute { spec, .. } if spec.world != ExecWorld::Main);
        let cef_frames = view.frames();
        let (frames, numbers) = if iso_exec {
            let iso_frames = view.isolated_frames();
            if iso_frames.is_empty() {
                return fail("Cannot access contents of the page: this tab does not run extension scripts.".into());
            }
            let key = |f: &signet_web::FrameDescription| (f.url.clone(), f.is_main);
            let pairs = iso::match_frames(&cef_frames.iter().map(key).collect::<Vec<_>>(), &iso_frames.iter().map(key).collect::<Vec<_>>());
            let numbers: HashMap<String, i64> = iso_frames
                .iter()
                .zip(pairs)
                .map(|(f, m)| (f.id.clone(), m.map(|j| frame_number(&cef_frames[j].id, cef_frames[j].is_main)).unwrap_or_else(|| frame_number(&f.id, f.is_main))))
                .collect();
            (iso_frames, numbers)
        } else {
            (cef_frames, HashMap::new())
        };
        let descs: Vec<FrameDesc> = frames.iter().map(|f| FrameDesc { number: numbers.get(&f.id).copied().unwrap_or_else(|| frame_number(&f.id, f.is_main)), url: f.url.clone(), is_main: f.is_main }).collect();
        let ext = job.extension_id.clone();
        let picked = match plan_frames(&job.frames, job.tab_id, &ext, &job.access, &descs) {
            Ok(p) => p,
            Err(e) => return fail(e),
        };
        match job.op {
            ScriptOp::InsertCss { css, key } => {
                for i in &picked {
                    view.insert_css(&FrameTarget::Id(frames[*i].id.clone()), &key, &css);
                }
                shared.host().script_finished(call_id, Ok(vec![]))
            }
            ScriptOp::RemoveCss { key } => {
                for i in &picked {
                    view.remove_css(&FrameTarget::Id(frames[*i].id.clone()), &key);
                }
                shared.host().script_finished(call_id, Ok(vec![]))
            }
            ScriptOp::Execute { spec, token } => {
                let program = build_js(&spec, &ext, &token);
                // ISOLATED and USER_SCRIPT programs go to their own world (created on demand); MAIN ones to the page's.
                let world = match spec.world {
                    ExecWorld::Isolated => Some(iso::world_name(&ext, &WorldKind::ContentScript)),
                    ExecWorld::UserScript => Some(iso::world_name(&ext, &WorldKind::UserScript(None))),
                    ExecWorld::Main => None,
                };
                let documents = match &job.frames {
                    FrameSelect::Documents(d) => Some(d.clone()),
                    _ => None,
                };
                let mut waiting = HashSet::new();
                for i in &picked {
                    let f = &frames[*i];
                    let code = match &world {
                        Some(w) => iso::route(w, &program),
                        None => program.clone(),
                    };
                    if view.execute_js_in(&FrameTarget::Id(f.id.clone()), &code) > 0 {
                        waiting.insert(f.id.clone());
                    }
                }
                if waiting.is_empty() {
                    return fail("The frame was removed.".into());
                }
                if let Some(rt) = self.phase3.extensions.rt.as_mut() {
                    rt.scripts.jobs.insert(token, Job { call_id, view: view.id(), waiting, got: vec![], documents, deadline: now_ms() + REPORT_TIMEOUT_MS, numbers });
                }
                vec![]
            }
        }
    }

    /// A frame reported (`signet-crx-script`).
    pub(super) fn ext_script_result(&mut self, shared: &Arc<Shared>, view: ViewId, frame_id: &str, is_main: bool, payload: &str) {
        let Some(report) = parse_report(payload) else { return };
        let Some(rt) = self.phase3.extensions.rt.as_mut() else { return };
        let Some(job) = rt.scripts.jobs.get_mut(&report.token) else { return };
        // The token alone is not trusted: the report must come from a frame that was given the program.
        if job.view != view || !job.waiting.remove(frame_id) {
            return;
        }
        if !report.skip {
            let number = job.numbers.get(frame_id).copied().unwrap_or_else(|| frame_number(frame_id, is_main));
            job.got.push(FrameResult { frame_id: number, document_id: report.document_id, result: report.result, error: report.error });
        }
        if job.waiting.is_empty() {
            self.ext_script_finish(shared, &report.token, None);
        }
    }

    /// Answers the job: what was collected, or `reason` when nothing was.
    fn ext_script_finish(&mut self, shared: &Arc<Shared>, token: &str, reason: Option<&str>) {
        let Some(job) = self.phase3.extensions.rt.as_mut().and_then(|r| r.scripts.jobs.remove(token)) else { return };
        let mut got = job.got;
        got.sort_by_key(|r| r.frame_id);
        let outcome = if got.is_empty() {
            Err(match (&job.documents, reason) {
                (Some(d), None) => format!("No document with id '{}' in the tab.", d.first().cloned().unwrap_or_default()),
                (_, Some(r)) => r.to_string(),
                _ => "The frame did not run the script.".to_string(),
            })
        } else {
            Ok(got)
        };
        let fx = shared.host().script_finished(job.call_id, outcome);
        self.ext_apply(fx);
    }

    /// Jobs whose frames never reported (a navigation, a script that never ends).
    pub(super) fn ext_script_timeouts(&mut self, shared: &Arc<Shared>) {
        let now = now_ms();
        let late: Vec<String> = self.phase3.extensions.rt.as_ref().map(|r| r.scripts.jobs.iter().filter(|(_, j)| j.deadline <= now).map(|(t, _)| t.clone()).collect()).unwrap_or_default();
        for t in late {
            self.ext_script_finish(shared, &t, Some("The frame did not answer: it was removed or navigated away."));
        }
    }

    /// The tab's view was closed.
    pub(super) fn ext_script_view_closed(&mut self, shared: &Arc<Shared>, view: ViewId) {
        let gone: Vec<String> = self.phase3.extensions.rt.as_ref().map(|r| r.scripts.jobs.iter().filter(|(_, j)| j.view == view).map(|(t, _)| t.clone()).collect()).unwrap_or_default();
        for t in gone {
            self.ext_script_finish(shared, &t, Some("The tab was closed."));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_parse_with_and_without_results() {
        let r = parse_report(r#"{"token":"t","documentId":"D","result":{"a":1}}"#).unwrap();
        assert_eq!((r.token.as_str(), r.document_id.as_str(), r.skip), ("t", "D", false));
        assert_eq!(r.result, Some(serde_json::json!({ "a": 1 })));
        assert!(parse_report(r#"{"token":"t","skip":true}"#).unwrap().skip);
        assert_eq!(parse_report(r#"{"token":"t","documentId":"D","error":{"message":"x"}}"#).unwrap().error.as_deref(), Some("x"));
        assert!(parse_report("nope").is_none() && parse_report(r#"{"documentId":"D"}"#).is_none());
    }
}
