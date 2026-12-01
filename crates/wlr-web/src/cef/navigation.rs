//! Browser UI navigation intent, distinct from unversioned OnPaint delivery.
use crate::WebError;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BrowseDecision {
    Allow,
    Cancel,
    CheckIntent,
}

/// Decides navigations seen by CEF's NavigationThrottle. Same-document anchor,
/// History API, and same-document back/forward changes skip this callback.
pub(super) fn browse_decision(
    main_frame: bool,
    user_gesture: bool,
    is_redirect: bool,
) -> BrowseDecision {
    // CEF can repeat the original gesture flag on a redirect.
    if user_gesture && !is_redirect {
        BrowseDecision::Cancel
    } else if main_frame {
        BrowseDecision::CheckIntent
    } else {
        BrowseDecision::Allow
    }
}

#[derive(Debug)]
pub(super) struct Navigation {
    initial: String,
    origin: Option<String>,
    current: String,
    committed: bool,
    revision: u64,
}
impl Navigation {
    pub fn new(initial: &str, rooted_project: bool) -> Self {
        // Only the trusted isolated AssetServer constructs this loopback URL.
        // Retain its complete authority, including the unpredictable bound port.
        let origin = rooted_project.then(|| {
            let authority = initial
                .strip_prefix("http://127.0.0.1:")
                .unwrap_or_else(|| std::process::abort());
            let port_end = authority.find('/').unwrap_or_else(|| std::process::abort());
            if !authority[..port_end]
                .bytes()
                .all(|byte| byte.is_ascii_digit())
            {
                std::process::abort();
            }
            initial[..initial.len() - authority.len() + port_end + 1].to_owned()
        });
        Self {
            initial: initial.to_owned(),
            origin,
            current: initial.to_owned(),
            committed: false,
            revision: 1,
        }
    }
    fn allowed(&self, url: &str) -> bool {
        !url.is_empty()
            && url.len() <= 8192
            && !url.bytes().any(|byte| byte.is_ascii_control())
            && match &self.origin {
                Some(origin) => url.starts_with(origin),
                None => url == self.initial,
            }
    }
    pub fn intent(&mut self, url: &str) -> Result<(), WebError> {
        if !self.allowed(url) {
            return Err(WebError::Limit(
                "CEF main navigation leaves isolated project origin",
            ));
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(WebError::Limit("CEF navigation intent revision exhausted"))?;
        self.current = url.to_owned();
        self.revision = revision;
        self.committed = false;
        Ok(())
    }
    pub fn commit(&mut self, url: &str) -> bool {
        if url == self.current {
            self.committed = true;
            true
        } else {
            false
        }
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn url(&self) -> &str {
        &self.current
    }
    pub fn current(&self, url: &str) -> bool {
        url == self.current
    }
    pub fn completed(&self, url: &str, status: i32) -> Result<bool, WebError> {
        if !self.committed || !self.current(url) {
            return Ok(false);
        }
        if self.origin.is_some() && !(200..300).contains(&status) {
            return Err(WebError::Limit(
                "CEF main document returned unsuccessful HTTP status",
            ));
        }
        Ok(true)
    }
    pub fn failed(&self, failed_url: &str, error: i32) -> bool {
        // ERR_ABORTED commonly arrives late for a superseded navigation. CEF
        // gives no loader identity for a same-URL abort: leave readiness closed
        // and let the existing deadline diagnose a genuinely abandoned intent.
        error != -3 && self.current(failed_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browse_decision_cancels_gesture_links_regardless_of_destination() {
        for main_frame in [true, false] {
            assert_eq!(
                browse_decision(main_frame, true, false),
                BrowseDecision::Cancel,
                "gesture link in frame with main_frame={main_frame}"
            );
        }
    }

    #[test]
    fn browse_decision_checks_intent_for_main_frame_without_gesture() {
        let user_gesture = false;
        let is_redirect = false;
        assert_eq!(
            browse_decision(true, user_gesture, is_redirect),
            BrowseDecision::CheckIntent
        );
        assert_eq!(
            browse_decision(false, user_gesture, is_redirect),
            BrowseDecision::Allow
        );
    }

    #[test]
    fn browse_decision_ignores_gesture_flag_on_redirects() {
        let is_redirect = true;
        for user_gesture in [true, false] {
            assert_eq!(
                browse_decision(true, user_gesture, is_redirect),
                BrowseDecision::CheckIntent,
                "main-frame redirect with user_gesture={user_gesture}"
            );
            assert_eq!(
                browse_decision(false, user_gesture, is_redirect),
                BrowseDecision::Allow,
                "subframe redirect with user_gesture={user_gesture}"
            );
        }
    }

    #[test]
    fn exact_authority_keeps_new_local_documents_and_rejects_external_aliases() {
        let mut n = Navigation::new("http://127.0.0.1:17831/a.html", true);
        for url in [
            "https://127.0.0.1:17831/b.html",
            "http://127.0.0.1:17832/b.html",
            "http://127.0.0.1:17831.evil/b.html",
            "http://127.0.0.1:17831@evil/b.html",
            "file:///a.html",
            "data:text/html,hello",
            "blob:http://127.0.0.1:17831/12345678-1234-1234-1234-123456789abc",
            "http://localhost:17831/b.html",
        ] {
            assert!(n.intent(url).is_err(), "main navigation boundary {url}");
        }
        n.intent("http://127.0.0.1:17831/b.html")
            .expect("same isolated authority");
        assert!(!n.commit("http://127.0.0.1:17831/a.html"));
        assert!(n.commit("http://127.0.0.1:17831/b.html"));
        assert!(n.completed("http://127.0.0.1:17831/b.html", 200).unwrap());
    }
    #[test]
    fn current_precommit_failure_http_404_and_old_abort_are_distinct() {
        let mut n = Navigation::new("http://127.0.0.1:17831/a.html", true);
        n.intent("http://127.0.0.1:17831/missing.html").unwrap();
        assert!(n.failed("http://127.0.0.1:17831/missing.html", -105));
        assert!(!n.failed("http://127.0.0.1:17831/a.html", -105));
        assert!(!n.failed("http://127.0.0.1:17831/missing.html", -3));
        assert!(
            !n.completed("http://127.0.0.1:17831/missing.html", 200)
                .unwrap()
        );
        assert!(n.commit("http://127.0.0.1:17831/missing.html"));
        assert!(
            n.completed("http://127.0.0.1:17831/missing.html", 404)
                .is_err()
        );
        n.intent("http://127.0.0.1:17831/b.html").unwrap();
        assert!(
            !n.completed("http://127.0.0.1:17831/missing.html", 404)
                .unwrap()
        );
        assert!(!n.failed("http://127.0.0.1:17831/missing.html", -3));
    }
    #[test]
    fn intent_revision_is_checked_and_does_not_advance_on_load_callbacks() {
        let mut n = Navigation::new("http://127.0.0.1:17831/a.html", true);
        assert_eq!(n.revision(), 1);
        n.intent("http://127.0.0.1:17831/b.html").unwrap();
        assert_eq!(n.revision(), 2);
        n.commit("http://127.0.0.1:17831/b.html");
        n.completed("http://127.0.0.1:17831/b.html", 200).unwrap();
        assert_eq!(n.revision(), 2);
        n.revision = u64::MAX;
        assert!(n.intent("http://127.0.0.1:17831/c.html").is_err());
        assert!(n.current("http://127.0.0.1:17831/b.html"));
        assert_eq!(n.revision(), u64::MAX);
    }
    #[test]
    fn capture_resize_cannot_retag_the_http_navigation_intent() {
        let mut n = Navigation::new("http://127.0.0.1:17831/a.html", true);
        n.intent("http://127.0.0.1:17831/b.html").unwrap();
        let intent = n.revision();
        let mut capture =
            super::super::readiness::Readiness::new(1, crate::CEF_FIRST_PAINT_BUDGET, false);
        capture.navigate(std::time::Duration::ZERO);
        capture.resize(2, std::time::Duration::from_millis(1), false);
        capture.resize(3, std::time::Duration::from_millis(2), false);
        assert_eq!(n.revision(), intent);
        assert_eq!(capture.revision(), 3);
    }
    #[test]
    fn builtin_data_fixture_does_not_open_arbitrary_data_navigation() {
        let mut n = Navigation::new("data:text/html,first-party", false);
        assert!(n.intent("data:text/html,first-party").is_ok());
        assert!(n.intent("data:text/html,other").is_err());
    }
}
