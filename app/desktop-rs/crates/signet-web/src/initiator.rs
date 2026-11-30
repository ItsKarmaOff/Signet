//! Who asked for a `chrome-extension://` file, from what the engine tells the scheme handler. Pure (no CEF types).
//!
//! The referrer cannot answer: a page can send `referrerPolicy: "no-referrer"`. The frame that makes the request can:
//! for a sub resource it is the document that asked, for a frame navigation the embedder, for a top level navigation
//! the browser itself unless a page started it.

/// The party that asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Initiator {
    /// The app (address bar, a view it opened, one of its own pages).
    Browser,
    /// A document at this URL (`chrome-extension://` for extension pages: the alias scheme is already undone).
    Frame(String),
    /// Nothing is known. Never trusted.
    Unknown,
}

/// What the scheme handler knows about a request.
pub struct Facts<'a> {
    /// The request loads a top level document.
    pub main_frame_nav: bool,
    /// The request loads an iframe document.
    pub sub_frame_nav: bool,
    /// A page started the navigation (a link, a form, a script), not the browser.
    pub renderer_initiated: bool,
    /// URL of the frame the request belongs to, then of its parents up to the top. Empty when the request has no frame.
    pub chain: &'a [String],
    /// The `Origin` request header.
    pub origin: &'a str,
}

fn is_blank(u: &str) -> bool {
    u.is_empty() || u == "about:blank" || u == "about:srcdoc"
}

/// Pages of the app itself.
fn is_app_page(u: &str) -> bool {
    ["signet://", "signetui://"].iter().any(|p| u.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)))
}

fn from_origin(o: &str) -> Initiator {
    if o.is_empty() || o == "null" {
        Initiator::Unknown
    } else {
        Initiator::Frame(o.to_string())
    }
}

pub fn decide(f: &Facts) -> Initiator {
    let Some(current) = f.chain.first() else { return from_origin(f.origin) };
    if f.main_frame_nav && (!f.renderer_initiated || is_blank(current)) {
        return Initiator::Browser;
    }
    // An iframe is loaded on behalf of its embedder; a blank frame inherits the origin of the first document above it.
    let start = if f.sub_frame_nav { 1 } else { 0 };
    for u in f.chain.iter().skip(start) {
        if is_app_page(u) {
            return Initiator::Browser;
        }
        if !is_blank(u) {
            return Initiator::Frame(u.clone());
        }
    }
    from_origin(f.origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn facts<'a>(chain: &'a [String], main: bool, sub: bool, renderer: bool, origin: &'a str) -> Facts<'a> {
        Facts { main_frame_nav: main, sub_frame_nav: sub, renderer_initiated: renderer, chain, origin }
    }

    #[test]
    fn sub_resources_belong_to_the_frame_that_asked() {
        let c = s(&["https://evil.test/page"]);
        assert_eq!(decide(&facts(&c, false, false, false, "")), Initiator::Frame("https://evil.test/page".into()));
        // The referrer is not an input: a page that hides it is still seen as itself.
        let ext = s(&["chrome-extension://abc/popup.html", "https://top.test/"]);
        assert_eq!(decide(&facts(&ext, false, false, false, "")), Initiator::Frame("chrome-extension://abc/popup.html".into()));
    }

    #[test]
    fn blank_frames_inherit_from_the_first_document_above() {
        let c = s(&["about:blank", "about:srcdoc", "https://site.test/"]);
        assert_eq!(decide(&facts(&c, false, false, false, "")), Initiator::Frame("https://site.test/".into()));
        let lone = s(&["about:blank"]);
        assert_eq!(decide(&facts(&lone, false, false, false, "")), Initiator::Unknown);
        assert_eq!(decide(&facts(&lone, false, false, false, "https://o.test")), Initiator::Frame("https://o.test".into()));
        assert_eq!(decide(&facts(&lone, false, false, false, "null")), Initiator::Unknown);
    }

    #[test]
    fn requests_without_a_frame_fall_back_to_the_origin_header() {
        assert_eq!(decide(&facts(&[], false, false, false, "")), Initiator::Unknown);
        assert_eq!(decide(&facts(&[], false, false, false, "chrome-extension://abc")), Initiator::Frame("chrome-extension://abc".into()));
    }

    #[test]
    fn iframes_are_loaded_on_behalf_of_their_embedder() {
        // The frame being navigated is the iframe itself (still at its old URL); the embedder is next.
        let c = s(&["about:blank", "https://site.test/"]);
        assert_eq!(decide(&facts(&c, false, true, true, "")), Initiator::Frame("https://site.test/".into()));
        let c = s(&["https://old.test/", "chrome-extension://abc/page.html"]);
        assert_eq!(decide(&facts(&c, false, true, true, "")), Initiator::Frame("chrome-extension://abc/page.html".into()));
    }

    #[test]
    fn top_level_navigations_are_the_browsers_unless_a_page_started_them() {
        let c = s(&["https://site.test/"]);
        assert_eq!(decide(&facts(&c, true, false, false, "")), Initiator::Browser, "address bar");
        assert_eq!(decide(&facts(&c, true, false, true, "")), Initiator::Frame("https://site.test/".into()), "a link or a script");
        let fresh = s(&["about:blank"]);
        assert_eq!(decide(&facts(&fresh, true, false, true, "")), Initiator::Browser, "a view the app just opened");
        let empty = s(&[""]);
        assert_eq!(decide(&facts(&empty, true, false, true, "")), Initiator::Browser);
    }

    #[test]
    fn the_apps_own_pages_are_trusted() {
        let c = s(&["signet://settings/extensions"]);
        assert_eq!(decide(&facts(&c, false, false, false, "")), Initiator::Browser);
        let c = s(&["SIGNETUI://x/"]);
        assert_eq!(decide(&facts(&c, false, false, false, "")), Initiator::Browser);
    }
}
