//! How long a page may keep the engine waiting. The steps themselves know what the page
//! owes now and how often it has answered; only here is it known since when.
use std::time::Duration;

use crate::cef_activity::PAGE_BUDGET;

/// What a page may owe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Debt {
    /// Its first picture, after everything that leads to it.
    Start,
    /// An answer to its properties.
    Properties,
    /// An answer to the general settings.
    General,
    /// The first picture of a new document, size or setting.
    Picture,
    /// An answer to a block of the spectrum.
    Spectrum,
    /// The end of a pause or a return, with all that precedes it.
    Change,
}

/// What the page owes, by the steps themselves. Each debt comes with the number of
/// answers of its kind so far: another request before the answer is the same silence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Owed {
    pub properties: Option<u64>,
    pub general: Option<u64>,
    pub picture: Option<u64>,
    pub spectrum: Option<u64>,
    pub change: Option<u64>,
}

/// Where the page is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    /// Nobody has seen it yet: one deadline for all of it.
    Starting,
    /// It stands still and owes nothing. What it has to draw it owes from its return.
    Paused,
    Shown(Owed),
}

/// The clocks of one page.
#[derive(Debug)]
pub(super) struct PageDuty {
    /// Until the page is shown; `None` when only the host can judge that.
    start: Option<Duration>,
    /// The answers when each clock started, and when that was.
    clocks: [Option<(u64, Duration)>; KINDS.len()],
}

const KINDS: [Debt; 5] = [
    Debt::Properties,
    Debt::General,
    Debt::Picture,
    Debt::Spectrum,
    Debt::Change,
];

impl PageDuty {
    /// A page that must be shown by `start`.
    pub(super) fn new(start: Option<Duration>) -> Self {
        Self {
            start,
            clocks: [None; KINDS.len()],
        }
    }

    /// Takes what the page owes at `now` and returns what it has owed for too long.
    pub(super) fn overdue(&mut self, page: Page, now: Duration) -> Option<Debt> {
        let owed = match page {
            Page::Starting => Owed::default(),
            Page::Paused => {
                self.start = None;
                Owed::default()
            }
            Page::Shown(owed) => {
                self.start = None;
                owed
            }
        };
        let answers = [
            owed.properties,
            owed.general,
            owed.picture,
            owed.spectrum,
            owed.change,
        ];
        for (clock, answers) in self.clocks.iter_mut().zip(answers) {
            *clock = answers.map(|answers| match *clock {
                Some((before, since)) if before == answers => (before, since),
                _ => (answers, now),
            });
        }
        self.next()
            .filter(|(_, deadline)| now >= *deadline)
            .map(|(debt, _)| debt)
    }

    /// The deadline that comes first, if nothing changes before it.
    pub(super) fn next(&self) -> Option<(Debt, Duration)> {
        KINDS
            .into_iter()
            .zip(self.clocks)
            .filter_map(|(debt, clock)| Some((debt, clock?.1.saturating_add(PAGE_BUDGET))))
            .chain(self.start.map(|deadline| (Debt::Start, deadline)))
            .min_by_key(|(_, deadline)| *deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }
    fn shown(owed: Owed) -> Page {
        Page::Shown(owed)
    }
    fn running() -> PageDuty {
        let mut duty = PageDuty::new(Some(at(30)));
        assert_eq!(duty.overdue(shown(Owed::default()), at(1)), None);
        assert_eq!(
            duty.next(),
            None,
            "a page that owes nothing has no deadline"
        );
        duty
    }

    #[test]
    fn the_start_has_one_deadline_whatever_happens_in_it() {
        let mut duty = PageDuty::new(Some(at(30)));
        for second in 0..30 {
            assert_eq!(duty.overdue(Page::Starting, at(second)), None);
            assert_eq!(duty.next(), Some((Debt::Start, at(30))));
        }
        assert_eq!(duty.overdue(Page::Starting, at(30)), Some(Debt::Start));

        let mut judged_by_host = PageDuty::new(None);
        assert_eq!(judged_by_host.overdue(Page::Starting, at(1000)), None);
        assert_eq!(judged_by_host.next(), None);
    }

    #[test]
    fn every_kind_of_debt_ends_at_thirty_seconds() {
        let one = Some(7);
        for (owed, debt) in [
            (
                Owed {
                    properties: one,
                    ..Owed::default()
                },
                Debt::Properties,
            ),
            (
                Owed {
                    general: one,
                    ..Owed::default()
                },
                Debt::General,
            ),
            (
                Owed {
                    picture: one,
                    ..Owed::default()
                },
                Debt::Picture,
            ),
            (
                Owed {
                    spectrum: one,
                    ..Owed::default()
                },
                Debt::Spectrum,
            ),
            (
                Owed {
                    change: one,
                    ..Owed::default()
                },
                Debt::Change,
            ),
        ] {
            let mut duty = running();
            assert_eq!(duty.overdue(shown(owed), at(10)), None);
            assert_eq!(duty.next(), Some((debt, at(40))));
            let before = at(40) - Duration::from_nanos(1);
            assert_eq!(duty.overdue(shown(owed), before), None);
            assert_eq!(duty.overdue(shown(owed), at(40)), Some(debt));

            let mut duty = running();
            duty.overdue(shown(owed), at(10));
            assert_eq!(duty.overdue(shown(Owed::default()), at(39)), None);
            assert_eq!(duty.overdue(shown(owed), at(40)), None, "a new debt");
            assert_eq!(duty.next(), Some((debt, at(70))));
        }
    }

    #[test]
    fn a_late_page_that_goes_on_answering_lives() {
        let mut duty = running();
        for answers in 0..10 {
            let owed = Owed {
                properties: Some(answers),
                ..Owed::default()
            };
            let asked = at(10 + answers * 29);
            assert_eq!(duty.overdue(shown(owed), asked), None);
            assert_eq!(duty.overdue(shown(owed), asked + at(28)), None);
        }
    }

    #[test]
    fn a_lively_spectrum_does_not_hide_silent_properties() {
        let mut duty = running();
        for block in 0..(30 * 30) {
            let owed = Owed {
                properties: Some(0),
                spectrum: Some(block),
                ..Owed::default()
            };
            let now = at(10) + Duration::from_millis(block * 1000 / 30);
            assert_eq!(duty.overdue(shown(owed), now), None, "{now:?}");
        }
        let owed = Owed {
            properties: Some(0),
            spectrum: Some(900),
            ..Owed::default()
        };
        assert_eq!(duty.overdue(shown(owed), at(40)), Some(Debt::Properties));
    }

    #[test]
    fn a_pause_stops_every_clock_and_the_return_starts_them() {
        let picture = shown(Owed {
            picture: Some(3),
            ..Owed::default()
        });
        let mut duty = running();
        assert_eq!(duty.overdue(picture, at(10)), None);
        for second in 20..500 {
            assert_eq!(duty.overdue(Page::Paused, at(second)), None);
            assert_eq!(duty.next(), None);
        }
        assert_eq!(duty.overdue(picture, at(500)), None);
        assert_eq!(duty.overdue(picture, at(530)), Some(Debt::Picture));
    }
}
