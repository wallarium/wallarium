//! Tracks monitor actions until the manager replies.

use std::collections::{BTreeMap, btree_map::Entry};

/// One monitor control, including both directions of a Stop/Start button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Forget,
    Remove,
    RunChecked,
    RunAll,
}

/// What happened when an action tried to send a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Ignored,
    NotSent,
    Sent,
}

/// Keeps at most one outstanding ticket per control.
#[derive(Debug)]
pub struct Gate<T> {
    tickets: BTreeMap<Key, T>,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Self {
            tickets: BTreeMap::new(),
        }
    }
}

impl<T> Gate<T> {
    /// Calls `send` only for a free key. Each sent request must have its own ticket.
    pub fn start(&mut self, key: Key, send: impl FnOnce() -> Option<T>) -> Start {
        let Entry::Vacant(entry) = self.tickets.entry(key) else {
            return Start::Ignored;
        };
        let Some(ticket) = send() else {
            return Start::NotSent;
        };
        entry.insert(ticket);
        Start::Sent
    }

    /// Frees the key when this ticket's command completes.
    pub fn finish(&mut self, ticket: &T) -> Option<Key>
    where
        T: PartialEq,
    {
        let key = self
            .tickets
            .iter()
            .find_map(|(&key, tracked)| (tracked == ticket).then_some(key))?;
        self.tickets.remove(&key);
        Some(key)
    }

    pub fn busy(&self, key: Key) -> bool {
        self.tickets.contains_key(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_destructive_control_sends_once_until_its_reply() {
        for key in [Key::Remove, Key::RunChecked, Key::RunAll] {
            let mut gate = Gate::default();
            let mut sends = 0;
            let mut send = || {
                sends += 1;
                Some(sends)
            };
            assert_eq!(gate.start(key, &mut send), Start::Sent);
            assert!(gate.busy(key));
            assert_eq!(gate.start(key, &mut send), Start::Ignored);
            assert_eq!(gate.finish(&1), Some(key));
            assert!(!gate.busy(key));
            assert_eq!(gate.start(key, &mut send), Start::Sent);
            assert_eq!(sends, 2);
            assert_eq!(gate.finish(&2), Some(key));
        }
    }

    #[test]
    fn keys_are_independent_and_old_tickets_cannot_free_a_restarted_key() {
        let mut gate = Gate::default();
        assert_eq!(gate.start(Key::Remove, || Some(1)), Start::Sent);
        assert_eq!(gate.start(Key::RunAll, || Some(2)), Start::Sent);
        assert_eq!(gate.start(Key::RunChecked, || None), Start::NotSent);
        assert!(!gate.busy(Key::RunChecked));
        assert_eq!(gate.finish(&99), None);
        assert!(gate.busy(Key::Remove));
        assert_eq!(gate.finish(&2), Some(Key::RunAll));
        assert!(gate.busy(Key::Remove));
        assert_eq!(gate.start(Key::RunAll, || Some(3)), Start::Sent);
        assert_eq!(gate.start(Key::RunChecked, || Some(4)), Start::Sent);
        assert_eq!(gate.start(Key::Forget, || Some(5)), Start::Sent);

        assert_eq!(gate.finish(&1), Some(Key::Remove));
        assert!(gate.busy(Key::RunAll));
        assert!(gate.busy(Key::RunChecked));
        assert!(gate.busy(Key::Forget));
        assert_eq!(gate.start(Key::Remove, || Some(6)), Start::Sent);
        assert_eq!(gate.finish(&1), None);
        assert!(gate.busy(Key::Remove));
    }
}
