//! What the status tells of the page of a web wallpaper: its first problem, the closed
//! network and a browser on its way back. Only kinds, names of project files and origins
//! go there; the words of the page stay in the journal.

use anyhow::Result;
use wlr_control::protocol::{PageProblem, PageProblemCode, PageStatus};
use wlr_web::{CefPagePlace, CefPageProblemKind as Kind};

/// Origins told of one browser: a page may call on any number of them.
const MAX_ORIGINS: usize = 8;

/// Gathers the state of one browser and tells the manager each change once.
#[derive(Debug, Default)]
pub(super) struct PageReport {
    status: PageStatus,
    told: PageStatus,
}

impl PageReport {
    /// The page has the trouble `kind` at `place`.
    pub fn saw(&mut self, kind: Kind, place: Option<&CefPagePlace>) {
        let code = match (kind, place) {
            (Kind::Exception, _) => PageProblemCode::ScriptError,
            (Kind::Media, _) => PageProblemCode::MediaUnsupported,
            (Kind::Network, place) => {
                // The call is a fact even when its address may not be named.
                let origins = self.status.network_blocked.get_or_insert_default();
                if let Some(CefPagePlace::Origin(origin)) = place
                    && origins.len() < MAX_ORIGINS
                    && !origins.contains(origin)
                {
                    origins.push(origin.clone());
                }
                return;
            }
            // A missing file or an error line of the console breaks nothing by itself.
            (
                Kind::Policy
                | Kind::MissingFile
                | Kind::UnknownFile
                | Kind::CutFile
                | Kind::Console
                | Kind::Omitted
                | Kind::WordsStopped,
                _,
            ) => return,
        };
        self.status.problem.get_or_insert_with(|| PageProblem {
            code,
            file: match place {
                Some(CefPagePlace::File(name)) => Some(name.clone()),
                _ => None,
            },
        });
    }

    /// Another browser shows the page. It tells of its troubles anew.
    pub fn new_browser(&mut self) {
        self.status = PageStatus::default();
    }

    /// Passes the state to `send` when it differs from the one told last. What was not
    /// sent goes with the next call.
    pub fn tell(
        &mut self,
        restarting: bool,
        send: impl FnOnce(&PageStatus) -> Result<()>,
    ) -> Result<()> {
        self.status.restarting = restarting;
        if self.status != self.told {
            send(&self.status)?;
            self.told = self.status.clone();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(report: &mut PageReport, restarting: bool) -> Option<PageStatus> {
        let mut told = None;
        report
            .tell(restarting, |status| {
                told = Some(status.clone());
                Ok(())
            })
            .unwrap();
        told
    }
    fn file(name: &str) -> CefPagePlace {
        CefPagePlace::File(name.into())
    }

    #[test]
    fn the_first_problem_of_a_browser_stays_until_the_next_browser() {
        let mut report = PageReport::default();
        assert_eq!(told(&mut report, false), None, "a sound page is not told");
        report.saw(Kind::Media, Some(&file("film.mp4")));
        report.saw(Kind::Exception, Some(&file("main.js")));
        let first = PageStatus {
            problem: Some(PageProblem {
                code: PageProblemCode::MediaUnsupported,
                file: Some("film.mp4".into()),
            }),
            ..PageStatus::default()
        };
        assert_eq!(told(&mut report, false), Some(first.clone()));
        assert_eq!(told(&mut report, false), None, "told once");
        // The browser is on its way back: what is on screen is still the broken page.
        let restarting = PageStatus {
            restarting: true,
            ..first
        };
        assert_eq!(told(&mut report, true), Some(restarting));
        report.new_browser();
        assert_eq!(told(&mut report, false), Some(PageStatus::default()));
        report.saw(Kind::Exception, None);
        assert_eq!(
            told(&mut report, false).unwrap().problem,
            Some(PageProblem {
                code: PageProblemCode::ScriptError,
                file: None
            })
        );
    }

    #[test]
    fn the_closed_network_is_no_problem_and_names_each_origin_once() {
        let mut report = PageReport::default();
        report.saw(Kind::Network, None);
        let unnamed = told(&mut report, false).unwrap();
        assert_eq!(unnamed.network_blocked, Some(Vec::new()));
        for number in [1, 1, 2, 3, 4, 5, 6, 7, 8, 9] {
            let origin = CefPagePlace::Origin(format!("https://{number}.example"));
            report.saw(Kind::Network, Some(&origin));
        }
        let status = told(&mut report, false).unwrap();
        assert_eq!(status.problem, None);
        let expected: Vec<_> = (1..=8).map(|n| format!("https://{n}.example")).collect();
        assert_eq!(status.network_blocked, Some(expected));
    }

    #[test]
    fn what_breaks_nothing_by_itself_is_not_told() {
        let mut report = PageReport::default();
        for kind in [
            Kind::Policy,
            Kind::MissingFile,
            Kind::UnknownFile,
            Kind::CutFile,
            Kind::Console,
            Kind::Omitted,
            Kind::WordsStopped,
        ] {
            report.saw(kind, Some(&file("a.png")));
        }
        assert_eq!(told(&mut report, false), None);
    }

    #[test]
    fn a_state_that_was_not_sent_is_sent_later() {
        let mut report = PageReport::default();
        assert!(report.tell(true, |_| anyhow::bail!("full")).is_err());
        assert!(told(&mut report, true).is_some());
    }
}
