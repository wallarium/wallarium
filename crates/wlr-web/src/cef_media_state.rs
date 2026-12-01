//! Latest browser snapshot and document-local listener state.
use std::sync::Arc;

use crate::{
    cef_media::{Kind, Snapshot},
    cef_media_wire::Encoded,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub context: i32,
    pub process: i32,
    pub revision: u64,
}

type Document = (i32, i32, u64);

#[derive(Debug, Default)]
pub(crate) struct Browser {
    latest: Option<Arc<Encoded>>,
    document: Option<Document>,
    sent: u64,
    inflight: Option<Ticket>,
}

impl Browser {
    pub fn accept(&mut self, update: Encoded) {
        if self
            .latest
            .as_ref()
            .is_none_or(|old| old.revision < update.revision)
            && Snapshot::decode(&update.bytes, update.revision).is_ok()
        {
            self.latest = Some(Arc::new(update));
        }
    }

    pub fn next(&mut self, document: Document) -> Option<(Ticket, Arc<Encoded>)> {
        if self.document != Some(document) {
            self.document = Some(document);
            self.sent = 0;
            self.inflight = None;
        }
        let latest = self.latest.as_ref()?;
        if self.inflight.is_some() || latest.revision <= self.sent {
            return None;
        }
        let ticket = Ticket {
            context: document.0,
            process: document.1,
            revision: latest.revision,
        };
        self.inflight = Some(ticket);
        Some((ticket, Arc::clone(latest)))
    }

    pub fn acknowledge(&mut self, ticket: Ticket) {
        if self.inflight == Some(ticket) {
            self.sent = ticket.revision;
            self.inflight = None;
        }
    }

    pub fn send_failed(&mut self, ticket: Ticket) {
        if self.inflight == Some(ticket) {
            self.inflight = None;
        }
    }
}

struct Listener<T> {
    callback: T,
    delivered: u64,
}

pub(crate) struct Listeners<T> {
    latest: Option<Arc<Snapshot>>,
    listeners: [Option<Listener<T>>; 5],
}

impl<T> Default for Listeners<T> {
    fn default() -> Self {
        Self {
            latest: None,
            listeners: std::array::from_fn(|_| None),
        }
    }
}

impl<T> Listeners<T> {
    pub fn register(&mut self, kind: Kind, callback: T) -> Option<Arc<Snapshot>> {
        let delivered = self.latest.as_ref().map_or(0, |state| state.revision);
        self.listeners[kind as usize] = Some(Listener {
            callback,
            delivered,
        });
        self.latest.clone()
    }

    /// Compare with what this document actually received. The worker samples
    /// timeline values using Delivery's cadence. Coalesced snapshots need no
    /// per-event history or change mask from the worker.
    pub fn accept(&mut self, snapshot: Snapshot) -> Option<[bool; 5]> {
        if self
            .latest
            .as_ref()
            .is_some_and(|old| old.revision >= snapshot.revision)
        {
            return None;
        }
        let changed = Kind::ALL.map(|kind| {
            self.latest
                .as_ref()
                .is_none_or(|old| old.part(kind) != snapshot.part(kind))
        });
        self.latest = Some(Arc::new(snapshot));
        Some(changed)
    }

    /// Called immediately before invocation. If authored code registered a new
    /// listener during this batch, the immediate delivery already satisfied it.
    pub fn next(&mut self, kind: Kind, revision: u64) -> Option<(&T, Arc<Snapshot>)> {
        let snapshot = self
            .latest
            .as_ref()
            .filter(|state| state.revision == revision)?;
        let listener = self.listeners[kind as usize].as_mut()?;
        if listener.delivered >= revision {
            return None;
        }
        listener.delivered = revision;
        Some((&listener.callback, Arc::clone(snapshot)))
    }
}

#[cfg(test)]
#[path = "cef_media_state_tests.rs"]
mod tests;
