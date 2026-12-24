//! Tracks monitor actions until the manager replies.

use wlr_control::protocol::{OutputSet, Request};

/// What happened when an action tried to send a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start<T> {
    Ignored,
    NotSent,
    Sent(T),
}

#[derive(Debug)]
enum Outputs {
    All,
    Named(Vec<String>),
}

/// Keeps at most one outstanding destructive command per monitor.
#[derive(Debug)]
pub struct Gate<T> {
    tickets: Vec<(T, Outputs)>,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Self {
            tickets: Vec::new(),
        }
    }
}

impl<T> Gate<T> {
    /// Sends a destructive command only if its outputs are free. Other
    /// commands do not reserve any outputs.
    pub fn start(&mut self, request: Request, send: impl FnOnce(Request) -> Option<T>) -> Start<T>
    where
        T: Copy,
    {
        let reservation = match &request {
            Request::ForgetOutput { outputs } => Some(Outputs::Named(outputs.as_slice().to_vec())),
            Request::Start { outputs } | Request::Stop { outputs } => {
                let named = |set: &OutputSet| Outputs::Named(set.as_slice().to_vec());
                Some(outputs.as_ref().map_or(Outputs::All, named))
            }
            // Taking the wallpaper off.
            Request::Change(change) => {
                let outputs: Vec<_> = change.wallpaper_chosen_for().map(str::to_owned).collect();
                (!outputs.is_empty()).then_some(Outputs::Named(outputs))
            }
            _ => None,
        };
        if let Some(reservation) = &reservation {
            let taken = match reservation {
                Outputs::All => self.busy(None),
                Outputs::Named(outputs) => self.busy(Some(outputs)),
            };
            if taken {
                return Start::Ignored;
            }
        }
        let Some(ticket) = send(request) else {
            return Start::NotSent;
        };
        if let Some(reservation) = reservation {
            self.tickets.push((ticket, reservation));
        }
        Start::Sent(ticket)
    }

    /// Releases only the reservation for this ticket.
    pub fn finish(&mut self, ticket: &T) -> bool
    where
        T: PartialEq,
    {
        let Some(index) = self
            .tickets
            .iter()
            .position(|(tracked, _)| tracked == ticket)
        else {
            return false;
        };
        self.tickets.swap_remove(index);
        true
    }

    /// Whether the named monitors conflict with a reservation. `None` means all.
    pub fn busy(&self, outputs: Option<&[String]>) -> bool {
        match outputs {
            None => !self.tickets.is_empty(),
            Some([]) => false,
            Some(outputs) => self.tickets.iter().any(|(_, tracked)| match tracked {
                Outputs::All => true,
                Outputs::Named(tracked) => outputs.iter().any(|name| tracked.contains(name)),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_commands_conflict_by_outputs_across_buttons() {
        let mut gate = Gate::default();
        let first = OutputSet::one("DP-1").unwrap();
        let second = OutputSet::one("DP-2").unwrap();
        let stop = |outputs| Request::Stop { outputs };
        let remove = || {
            crate::multi_edit::command(crate::multi_edit::Action::Remove, first.as_slice())
                .expect("a command")
        };

        assert_eq!(
            gate.start(stop(Some(first.clone())), |_| Some(1)),
            Start::Sent(1)
        );
        assert_eq!(
            gate.start(stop(None), |_| panic!("all overlaps DP-1")),
            Start::Ignored
        );
        assert_eq!(
            gate.start(remove(), |_| panic!("remove overlaps Stop")),
            Start::Ignored
        );
        assert_eq!(
            gate.start(stop(Some(second.clone())), |_| Some(2)),
            Start::Sent(2)
        );

        assert!(gate.finish(&1));
        assert!(!gate.busy(Some(first.as_slice())));
        assert!(gate.busy(Some(second.as_slice())));
        assert_eq!(gate.start(remove(), |_| Some(3)), Start::Sent(3));
        assert!(!gate.finish(&1));
        assert!(gate.busy(Some(first.as_slice())));
        assert!(gate.finish(&2));
        assert!(gate.finish(&3));

        assert_eq!(gate.start(stop(None), |_| Some(4)), Start::Sent(4));
        assert_eq!(
            gate.start(stop(Some(second)), |_| panic!("DP-2 overlaps all")),
            Start::Ignored
        );
        assert!(!gate.busy(Some(&[])));
        assert!(gate.finish(&4));
        assert!(!gate.busy(None));
    }

    #[test]
    fn unsent_and_nondestructive_commands_do_not_reserve_outputs() {
        let mut gate = Gate::default();
        assert_eq!(
            gate.start(Request::Stop { outputs: None }, |_| None),
            Start::NotSent
        );
        assert_eq!(
            gate.start(Request::Recover { outputs: None }, |_| Some(1)),
            Start::Sent(1)
        );
        assert!(!gate.busy(None));
        assert!(!gate.finish(&1));
    }
}
