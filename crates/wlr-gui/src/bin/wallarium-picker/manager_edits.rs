//! Machine-wide settings changed on the settings page and not yet in a status.
//!
//! Each edit goes out at once as its own keys, so none of them waits for
//! another or repeats what somebody else has changed. Until the status has it,
//! the page shows the edit over the status.

use wlr_config::service_keys;
use wlr_control::protocol::{
    DesktopMode, ManagerPower, ManagerSettings, RecentWallpapers, Reply, SettingsChange,
};
use wlr_gui::{
    change::news,
    link::{Failure, FailureKind, Ticket},
};

use crate::view;

/// One setting changed on the page.
#[derive(Debug, Clone, PartialEq)]
pub enum ManagerEdit {
    Power(ManagerPower),
    SharedProcesses(bool),
    Pointer(bool),
    /// `manager.recent.keep`.
    Recent(u32),
}

impl ManagerEdit {
    fn apply(&self, settings: &mut ManagerSettings) {
        match self {
            Self::Power(power) => settings.power = Some(power.clone()),
            Self::SharedProcesses(on) => {
                settings.shared_processes = (!*on).then_some(false);
            }
            Self::Pointer(on) => {
                settings.pointer = (!*on).then_some(false);
            }
            Self::Recent(keep) => {
                let recent = RecentWallpapers {
                    keep: (*keep != RecentWallpapers::DEFAULT_KEEP).then_some(*keep),
                    ..settings.recent.unwrap_or_default()
                };
                settings.recent = (recent != RecentWallpapers::default()).then_some(recent);
            }
        }
    }

    /// The keys it changes in what the page `shown` says; none: it is there.
    pub fn change(&self, shown: &ManagerSettings) -> SettingsChange {
        let mut before = shown.clone();
        if matches!(self, Self::Power(_)) {
            // As the page would write them, so that a default is no news.
            let power = before.power.unwrap_or_default();
            before.power = Some(view::global_power_from(&view::global_fields_of(&power)));
        }
        let mut after = before.clone();
        self.apply(&mut after);
        let keys = |settings| service_keys(settings, DesktopMode::Auto);
        let (before, after) = (keys(&before), keys(&after));
        SettingsChange {
            power: news(before.power, after.power),
            sound: news(before.sound, after.sound),
            input: news(before.input, after.input),
            performance: news(before.performance, after.performance),
            ..SettingsChange::default()
        }
    }
}

/// How many recent wallpapers `settings` keep ready.
pub fn recent_keep(settings: &ManagerSettings) -> u32 {
    settings.recent.unwrap_or_default().keep_or_default()
}

/// Edits on their way, in the order they were made.
#[derive(Default)]
pub struct ManagerEdits(Vec<Sent>);

struct Sent {
    ticket: Ticket,
    edit: ManagerEdit,
    /// Saved at this revision, says a reply that was lost otherwise.
    saved: Option<u64>,
}

impl ManagerEdits {
    /// What the page shows over the `current` settings of the status.
    pub fn over(&self, current: &ManagerSettings) -> ManagerSettings {
        let mut settings = current.clone();
        for sent in &self.0 {
            sent.edit.apply(&mut settings);
        }
        settings
    }

    pub fn sent(&mut self, ticket: Ticket, edit: ManagerEdit) {
        self.0.push(Sent {
            ticket,
            edit,
            saved: None,
        });
    }

    pub fn contains(&self, ticket: Ticket) -> bool {
        self.0.iter().any(|sent| sent.ticket == ticket)
    }

    /// The reply to `ticket`; whether it was one of these edits. The status of a
    /// good reply has the edit already.
    pub fn done(&mut self, ticket: Ticket, result: &Result<Reply, Failure>) -> bool {
        let Some(at) = self.0.iter().position(|sent| sent.ticket == ticket) else {
            return false;
        };
        match result {
            Err(Failure {
                kind: FailureKind::Pending { revision },
                ..
            }) => self.0[at].saved = Some(*revision),
            _ => {
                self.0.remove(at);
            }
        }
        true
    }

    /// A status of `revision` has every edit saved up to it.
    pub fn seen(&mut self, revision: u64) {
        let is_there = |sent: &Sent| sent.saved.is_some_and(|saved| saved <= revision);
        self.0.retain(|sent| !is_there(sent));
    }

    /// The connection is gone. Whether an edit is left without an answer.
    pub fn disconnected(&mut self) -> bool {
        !std::mem::take(&mut self.0).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wlr_control::{client::ClientError, protocol::PowerPolicy};

    use super::*;

    fn asked(edit: &ManagerEdit, shown: &ManagerSettings) -> serde_json::Value {
        serde_json::to_value(edit.change(shown)).unwrap()
    }

    #[test]
    fn an_edit_asks_for_its_own_keys_only() {
        let mut shown = ManagerSettings {
            pointer: Some(false),
            ..ManagerSettings::default()
        };
        let edit = ManagerEdit::SharedProcesses(false);
        let share = json!({"performance": {"share_identical": false}});
        assert_eq!(asked(&edit, &shown), share);
        let edit = ManagerEdit::Pointer(true);
        assert_eq!(asked(&edit, &shown), json!({"input": {"mouse": null}}));
        shown.pointer = None;
        assert_eq!(asked(&edit, &shown), json!({}), "it is so already");
        let edit = ManagerEdit::Recent(12);
        let keep = json!({"performance": {"keep_recent": 12}});
        assert_eq!(asked(&edit, &shown), keep);
        let edit = ManagerEdit::Recent(RecentWallpapers::DEFAULT_KEEP);
        assert_eq!(asked(&edit, &shown), json!({}));
    }

    #[test]
    fn one_power_rule_leaves_the_others_alone() {
        let shown = ManagerSettings {
            power: Some(ManagerPower {
                battery: Some(PowerPolicy::reduce(20)),
                ..ManagerPower::default()
            }),
            ..ManagerSettings::default()
        };
        let mut fields = view::global_fields_of(shown.power.as_ref().unwrap());
        let same = ManagerEdit::Power(view::global_power_from(&fields));
        assert_eq!(asked(&same, &shown), json!({}));
        fields.idle_after = 900;
        let edit = ManagerEdit::Power(view::global_power_from(&fields));
        let later = json!({"power": {"idle_after": "15 min"}});
        assert_eq!(asked(&edit, &shown), later);
    }

    #[test]
    fn the_page_shows_an_edit_until_the_status_has_it() {
        let current = ManagerSettings::default();
        let mut edits = ManagerEdits::default();
        edits.sent(Ticket(1), ManagerEdit::SharedProcesses(false));
        edits.sent(Ticket(2), ManagerEdit::Pointer(false));
        let shown = edits.over(&current);
        assert_eq!(
            (shown.shared_processes, shown.pointer),
            (Some(false), Some(false))
        );

        // The reply was lost after the save: the status will tell.
        let lost = Err(Failure::from(ClientError::AcceptedPending {
            revision: 7,
            cause: Box::new(ClientError::ClosedBeforeReply),
        }));
        assert!(edits.done(Ticket(1), &lost));
        edits.seen(6);
        assert_eq!(edits.over(&current).shared_processes, Some(false));
        edits.seen(7);
        assert_eq!(edits.over(&current).shared_processes, None);

        // A refusal shows the old value again.
        let refused = Err(Failure::from(ClientError::ClosedBeforeReply));
        assert!(edits.done(Ticket(2), &refused));
        assert_eq!(edits.over(&current), current);
        assert!(!edits.done(Ticket(2), &refused));
        assert!(!edits.disconnected());
        edits.sent(Ticket(3), ManagerEdit::Pointer(false));
        assert!(edits.disconnected());
        assert!(!edits.contains(Ticket(3)));
    }
}
