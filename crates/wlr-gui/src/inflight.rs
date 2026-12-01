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
    Named(OutputSet),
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
        let outputs = match &request {
            Request::ForgetOutput { outputs } | Request::RemoveAssignment { outputs } => {
                Some(Some(outputs))
            }
            Request::Start { outputs } | Request::Stop { outputs } => Some(outputs.as_ref()),
            _ => None,
        };
        let reservation = match outputs {
            Some(outputs) => {
                if self.busy(outputs.map(OutputSet::as_slice)) {
                    return Start::Ignored;
                }
                Some(outputs.cloned().map_or(Outputs::All, Outputs::Named))
            }
            None => None,
        };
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
        let remove = || Request::RemoveAssignment {
            outputs: first.clone(),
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
