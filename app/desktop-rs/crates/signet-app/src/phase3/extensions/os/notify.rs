//! Native notifications for `chrome.notifications` through `notify-rust`: the macOS notification center, Windows toasts and
//! the freedesktop notification service (D-Bus) on Linux, all with click, button and close reports.
//!
//! One thread per notification waits for what the user does and queues a [`Report`]; `take_reports` hands them to the main
//! thread, which tells the host. When the platform refuses to show one, the old best effort mechanism (`dialogs::notify`)
//! still shows it and the app reports the permission as denied.

use signet_extensions::notifications::{NotificationSpec, Urgency};
use std::path::PathBuf;
use std::sync::Mutex;

/// What happened to a notification, by the host's handle.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    Clicked(u64),
    Button(u64, usize),
    Closed(u64),
    /// The platform lets (or no longer lets) the app show notifications.
    Permission(bool),
}

static REPORTS: Mutex<Vec<Report>> = Mutex::new(Vec::new());
/// Notification ids of the freedesktop service by handle, to close one on request.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
static SERVER_IDS: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());
static LAST_PERMISSION: Mutex<Option<bool>> = Mutex::new(None);

fn report(r: Report) {
    if let Ok(mut q) = REPORTS.lock() {
        q.push(r);
    }
}

/// A permission report only when the answer changed.
fn permission(granted: bool) {
    if let Ok(mut last) = LAST_PERMISSION.lock() {
        if *last != Some(granted) {
            let first = last.is_none();
            *last = Some(granted);
            // The first successful notification is not news: extensions start with `granted`.
            if !(first && granted) {
                report(Report::Permission(granted));
            }
        }
    }
}

pub fn take_reports() -> Vec<Report> {
    REPORTS.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

/// Shows a notification; the answer of the user arrives through [`take_reports`].
pub fn show(handle: u64, spec: NotificationSpec) {
    let _ = std::thread::Builder::new().name("signet-notification".into()).spawn(move || run(handle, spec));
}

/// Takes a notification down. The macOS and Windows services give no handle for that once shown.
pub fn close(handle: u64) {
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let id = SERVER_IDS.lock().ok().and_then(|mut v| v.iter().position(|(h, _)| *h == handle).map(|i| v.remove(i).1));
        if let Some(id) = id {
            let _ = super::proc::run_ok("gdbus", &["call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path", "/org/freedesktop/Notifications", "--method", "org.freedesktop.Notifications.CloseNotification", &id.to_string()]);
        }
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let _ = handle;
}

/// A path for the picture: files stay where they are, data URLs are written to the temp folder.
fn picture_path(handle: u64, tag: &str, src: &str) -> Option<String> {
    use base64::Engine;
    let Some(rest) = src.strip_prefix("data:") else { return Some(src.to_string()) };
    let (meta, data) = rest.split_once(',')?;
    if !meta.ends_with(";base64") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
    let ext = match meta.split(';').next().unwrap_or("") {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        _ => "png",
    };
    let path: PathBuf = std::env::temp_dir().join(format!("signet-notification-{}-{handle}-{tag}.{ext}", std::process::id()));
    std::fs::write(&path, bytes).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// A button index from what the service sent back: our `btn-N` id, or (macOS) the label.
pub fn button_of(action: &str, labels: &[String]) -> Option<usize> {
    action.strip_prefix("btn-").and_then(|n| n.parse().ok()).filter(|i| *i < labels.len()).or_else(|| labels.iter().position(|l| l == action))
}

/// The text shown: the context message (when it is not just the app name) above the body.
fn body_of(spec: &NotificationSpec) -> String {
    if spec.subtitle.is_empty() || spec.subtitle == "Signet" { spec.body.clone() } else { format!("{}\n{}", spec.subtitle, spec.body) }
}

fn run(handle: u64, spec: NotificationSpec) {
    let mut n = notify_rust::Notification::new();
    n.appname("Signet").summary(&spec.title).body(&body_of(&spec));
    if let Some(p) = spec.icon.as_deref().and_then(|i| picture_path(handle, "icon", i)) {
        n.icon(&p);
    }
    if let Some(p) = spec.image.as_deref().and_then(|i| picture_path(handle, "image", i)) {
        n.image_path(&p);
    }
    for (i, label) in spec.actions.iter().enumerate() {
        n.action(&format!("btn-{i}"), label);
    }
    if spec.never_timeout {
        n.timeout(notify_rust::Timeout::Never);
    }
    #[cfg(not(target_os = "macos"))]
    n.urgency(match spec.urgency {
        Urgency::Low => notify_rust::Urgency::Low,
        Urgency::Normal => notify_rust::Urgency::Normal,
        Urgency::Critical => notify_rust::Urgency::Critical,
    });
    #[cfg(target_os = "macos")]
    let _ = Urgency::Normal;
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if spec.silent == Some(true) {
            n.hint(notify_rust::Hint::SuppressSound(true));
        }
    }
    match n.show() {
        Ok(shown) => {
            permission(true);
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            {
                if let Ok(mut ids) = SERVER_IDS.lock() {
                    ids.push((handle, shown.id()));
                }
            }
            shown.wait_for_action(|action| match action {
                "__closed" => report(Report::Closed(handle)),
                "default" => {
                    report(Report::Clicked(handle));
                    report(Report::Closed(handle));
                }
                other => {
                    if let Some(i) = button_of(other, &spec.actions) {
                        report(Report::Button(handle, i));
                    }
                    report(Report::Closed(handle));
                }
            });
        }
        Err(_) => {
            permission(false);
            super::super::dialogs::notify(&spec.title, &body_of(&spec));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_button_is_found_by_id_or_label() {
        let labels = vec!["Yes".to_string(), "No".to_string()];
        assert_eq!(button_of("btn-1", &labels), Some(1));
        assert_eq!(button_of("btn-5", &labels), None);
        assert_eq!(button_of("No", &labels), Some(1));
        assert_eq!(button_of("other", &labels), None);
    }

    #[test]
    fn data_urls_are_written_out_and_paths_pass_through() {
        assert_eq!(picture_path(1, "i", "/a/b.png").as_deref(), Some("/a/b.png"));
        let p = picture_path(9_999_001, "t", "data:image/png;base64,iVBORw0KGgo=").expect("written");
        assert!(std::fs::metadata(&p).is_ok_and(|m| m.len() == 8));
        let _ = std::fs::remove_file(p);
        assert_eq!(picture_path(1, "i", "data:text/plain,hi"), None);
    }
}
