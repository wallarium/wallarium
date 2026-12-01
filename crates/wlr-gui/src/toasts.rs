//! Ordering and dismissal of the bottom-anchored notification stack.

use std::collections::VecDeque;

use crate::errors::ErrorKey;

// Allow two rows above the visible limit for hover spacers and collapse
// animations. Every row still counts toward the hard cap.
const EXTRA_ROWS: usize = 2;
// Bound the backlog without losing queued errors to a flood of ordinary notices.
const MAX_PENDING: usize = 16;

/// Content of a toast before it reaches the UI. The caller supplies the extra
/// rejection data independently of the stack's ordering and lifetime logic.
#[derive(Debug, PartialEq)]
pub struct Notification<T> {
    /// UI severity.
    pub kind: i32,
    /// UI message code.
    pub code: i32,
    /// Error explanation to display.
    pub error: ErrorKey,
    /// Argument for the translated headline.
    pub arg: String,
    /// Full diagnostic, so equality applies before any display truncation.
    pub detail: String,
    /// Additional data supplied by the caller.
    pub rejected: T,
}

impl<T> Notification<T> {
    /// Error toasts have priority in the pending queue and stay visible longer.
    pub fn is_error(&self) -> bool {
        self.kind == 2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Open,
    Pinned,
    Expired,
    Placeholder,
    Collapsing { placeholder: bool },
}

/// A row keeps its identity and position until its collapse finishes.
#[derive(Debug)]
pub struct Row<T> {
    id: i32,
    phase: Phase,
    notification: Notification<T>,
}

impl<T> Row<T> {
    /// Original content of this slot.
    pub fn notification(&self) -> &Notification<T> {
        &self.notification
    }

    /// Stable identifier used by the UI and its lifetime timer.
    pub fn id(&self) -> i32 {
        self.id
    }

    /// The user has already dismissed the content in this row.
    pub fn is_placeholder(&self) -> bool {
        matches!(
            self.phase,
            Phase::Placeholder | Phase::Collapsing { placeholder: true }
        )
    }

    /// The row should animate its height to zero before removal.
    pub fn is_collapsing(&self) -> bool {
        matches!(self.phase, Phase::Collapsing { .. })
    }
}

/// New rows go above the existing rows. A pointer inside the stack defers
/// automatic dismissal and keeps manually closed rows at their full height.
#[derive(Debug)]
pub struct Stack<T> {
    rows: Vec<Row<T>>,
    pending: VecDeque<Notification<T>>,
    next_id: i32,
    limit: usize,
    row_cap: usize,
    hovered: bool,
}

impl<T: PartialEq> Stack<T> {
    /// The visible limit includes pinned rows, which have priority over open rows.
    pub fn new(limit: usize) -> Self {
        Self {
            rows: Vec::new(),
            pending: VecDeque::new(),
            next_id: 1,
            limit,
            row_cap: limit.saturating_add(EXTRA_ROWS),
            hovered: false,
        }
    }

    /// Visual order from top to bottom, including rows that still take space.
    pub fn rows(&self) -> &[Row<T>] {
        &self.rows
    }

    /// Prepend a notification when there is room, or queue it for later.
    pub fn push(&mut self, notification: Notification<T>) {
        let has_slot = if self.hovered {
            self.rows
                .iter()
                .filter(|row| matches!(row.phase, Phase::Open | Phase::Pinned | Phase::Expired))
                .count()
                < self.limit
        } else {
            self.open_capacity() > 0
        };
        if self.rows.len() < self.row_cap && self.pending.is_empty() && has_slot {
            self.prepend(notification);
            self.close_pending();
        } else {
            self.enqueue(notification);
            self.flush_pending();
        }
    }

    fn prepend(&mut self, notification: Notification<T>) {
        let id = self.next_id;
        self.next_id += 1;
        self.rows.insert(
            0,
            Row {
                id,
                phase: Phase::Open,
                notification,
            },
        );
    }

    fn enqueue(&mut self, notification: Notification<T>) {
        if self.pending.contains(&notification) {
            return;
        }
        if self.pending.len() == MAX_PENDING {
            if let Some(oldest_ordinary) = self.pending.iter().position(|item| !item.is_error()) {
                self.pending.remove(oldest_ordinary);
            } else if notification.is_error() {
                self.pending.pop_front();
            } else {
                return;
            }
        }
        self.pending.push_back(notification);
    }

    fn flush_pending(&mut self) {
        if self.hovered {
            return;
        }
        // A batch only admits as many toasts as can survive the open limit.
        // If pinned rows use all open slots, wait for a release or dismissal.
        let slots = (self.row_cap - self.rows.len()).min(self.open_capacity());
        for _ in 0..slots {
            let Some(notification) = self.pending.pop_front() else {
                break;
            };
            self.prepend(notification);
        }
        self.close_pending();
    }

    /// Defer new collapses while a pointer is inside the stack.
    pub fn pointer_entered(&mut self) {
        self.hovered = true;
    }

    /// Start deferred collapses and resume delivery of queued notifications.
    pub fn pointer_left(&mut self) {
        self.hovered = false;
        self.flush_pending();
    }

    /// Close a toast by user action, reserving its slot while hovered.
    pub fn dismiss(&mut self, id: i32) {
        let phase = if self.hovered {
            Phase::Placeholder
        } else {
            Phase::Collapsing { placeholder: false }
        };
        if let Some(row) = self.open_row(id) {
            self.rows[row].phase = phase;
            self.flush_pending();
        }
    }

    /// Mark a lifetime as elapsed, leaving the contents interactive if hovered.
    pub fn expire(&mut self, id: i32) {
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.id == id && row.phase == Phase::Open)
        {
            row.phase = Phase::Expired;
            self.close_pending();
        }
    }

    /// Pin a row while its details are open, rescinding any pending expiry.
    /// Return its index. The caller stops the lifetime timer.
    pub fn keep_open(&mut self, id: i32) -> Option<usize> {
        let row = self.open_row(id)?;
        self.rows[row].phase = Phase::Pinned;
        Some(row)
    }

    /// Release a pinned row when its details close. The caller restarts its lifetime timer.
    /// Rebalance queued and visible rows once the pointer is outside the stack.
    /// An unknown or unpinned row has no effect.
    pub fn release(&mut self, id: i32) {
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.id == id && row.phase == Phase::Pinned)
        {
            row.phase = Phase::Open;
            self.flush_pending();
        }
    }

    /// Remove a fully collapsed row and return its former position.
    pub fn finish_collapse(&mut self, id: i32) -> Option<usize> {
        let row = self
            .rows
            .iter()
            .position(|row| row.id == id && row.is_collapsing())?;
        self.rows.remove(row);
        self.flush_pending();
        Some(row)
    }

    fn open_row(&self, id: i32) -> Option<usize> {
        self.rows.iter().position(|row| {
            row.id == id && matches!(row.phase, Phase::Open | Phase::Pinned | Phase::Expired)
        })
    }

    fn open_capacity(&self) -> usize {
        let pinned = self
            .rows
            .iter()
            .filter(|row| row.phase == Phase::Pinned)
            .count();
        self.limit.saturating_sub(pinned)
    }

    fn close_pending(&mut self) {
        if self.hovered {
            return;
        }
        let mut open_slots = self.open_capacity();
        for row in &mut self.rows {
            match row.phase {
                Phase::Open if open_slots > 0 => open_slots -= 1,
                Phase::Open | Phase::Expired => {
                    row.phase = Phase::Collapsing { placeholder: false }
                }
                Phase::Placeholder => row.phase = Phase::Collapsing { placeholder: true },
                Phase::Pinned | Phase::Collapsing { .. } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(code: i32) -> Notification<()> {
        Notification {
            kind: 1,
            code,
            error: ErrorKey::None,
            arg: String::new(),
            detail: String::new(),
            rejected: (),
        }
    }

    fn push(stack: &mut Stack<()>) -> i32 {
        stack.push(notice(0));
        stack.rows()[0].id()
    }

    #[test]
    fn newer_toasts_are_above_older_ones() {
        let mut stack = Stack::new(4);
        let first = push(&mut stack);
        let second = push(&mut stack);
        let third = push(&mut stack);
        assert!(stack.rows().iter().map(Row::id).eq([third, second, first]));
    }

    #[test]
    fn inserting_above_leaves_each_existing_suffix_in_place() {
        let mut stack = Stack::new(3);
        stack.pointer_entered();
        push(&mut stack);
        push(&mut stack);
        let before: Vec<_> = stack.rows().iter().map(|row| (row.id, row.phase)).collect();
        push(&mut stack);
        assert!(
            stack.rows()[1..]
                .iter()
                .map(|row| (row.id, row.phase))
                .eq(before)
        );
    }

    #[test]
    fn dismissing_under_pointer_retains_an_empty_slot() {
        let mut stack = Stack::new(4);
        let id = push(&mut stack);
        let other = push(&mut stack);
        stack.pointer_entered();
        stack.dismiss(id);
        assert_eq!(stack.rows()[0].id(), other);
        assert_eq!(stack.rows()[1].id(), id);
        assert!(stack.rows()[1].is_placeholder());
        assert!(!stack.rows()[1].is_collapsing());
        assert_eq!(stack.finish_collapse(id), None);
    }

    #[test]
    fn empty_slot_starts_collapsing_on_leave_and_is_then_removed() {
        let mut stack = Stack::new(4);
        let id = push(&mut stack);
        stack.pointer_entered();
        stack.dismiss(id);
        stack.pointer_left();
        assert!(stack.rows()[0].is_placeholder());
        assert!(stack.rows()[0].is_collapsing());
        assert_eq!(stack.finish_collapse(id), Some(0));
        assert!(stack.rows().is_empty());
    }

    #[test]
    fn expiry_under_pointer_defers_collapse_and_keeps_the_content() {
        let mut stack = Stack::new(4);
        let id = push(&mut stack);
        stack.pointer_entered();
        stack.expire(id);
        assert!(!stack.rows()[0].is_placeholder());
        assert!(!stack.rows()[0].is_collapsing());
        stack.pointer_left();
        assert!(stack.rows()[0].is_collapsing());
        assert_eq!(stack.finish_collapse(id), Some(0));
    }

    #[test]
    fn opening_details_cancels_a_deferred_expiry() {
        let mut stack = Stack::new(4);
        let id = push(&mut stack);
        stack.pointer_entered();
        stack.expire(id);
        assert_eq!(stack.keep_open(id), Some(0));
        stack.pointer_left();
        stack.expire(id);
        assert!(!stack.rows()[0].is_collapsing());
    }

    #[test]
    fn closing_details_on_four_errors_leaves_room_for_a_new_toast() {
        let mut stack = Stack::new(4);
        for code in 1..=4 {
            stack.push(Notification {
                kind: 2,
                error: ErrorKey::Other,
                ..notice(code)
            });
            let id = stack.rows()[0].id();
            assert_eq!(stack.keep_open(id), Some(0));
            stack.release(id);
        }

        stack.push(notice(5));

        assert_eq!(stack.rows()[0].notification().code, 5);
        assert!(!stack.rows()[0].is_collapsing());
        assert!(stack.pending.is_empty());
    }

    #[test]
    fn released_row_can_expire_again() {
        let mut stack = Stack::new(1);
        let id = push(&mut stack);
        assert_eq!(stack.keep_open(id), Some(0));
        stack.release(id);

        stack.expire(id);

        assert!(stack.rows()[0].is_collapsing());
    }

    #[test]
    fn release_under_pointer_defers_pending_delivery_and_collapse() {
        let mut stack = Stack::new(1);
        let id = push(&mut stack);
        assert_eq!(stack.keep_open(id), Some(0));
        stack.pointer_entered();
        stack.push(notice(42));

        stack.release(id);

        assert_eq!(stack.pending.len(), 1);
        assert_eq!(stack.rows().len(), 1);
        assert_eq!(stack.rows()[0].phase, Phase::Open);

        stack.pointer_left();

        assert!(stack.pending.is_empty());
        assert_eq!(stack.rows()[0].notification().code, 42);
        assert_eq!(stack.rows()[1].id(), id);
        assert!(stack.rows()[1].is_collapsing());
    }

    #[test]
    fn eviction_waits_for_pointer_exit_and_starts_with_oldest_open_rows() {
        let mut stack = Stack::new(2);
        stack.pointer_entered();
        let oldest = push(&mut stack);
        let expired = push(&mut stack);
        stack.expire(expired);
        stack.push(notice(1));
        stack.push(notice(2));
        assert_eq!(stack.pending.len(), 2);
        assert!(stack.rows().iter().map(Row::id).eq([expired, oldest]));
        assert!(stack.rows().iter().all(|row| !row.is_collapsing()));

        stack.pointer_left();
        assert!(
            stack
                .rows()
                .iter()
                .filter(|row| !row.is_collapsing())
                .map(|row| row.notification().code)
                .eq([2, 1])
        );
        assert_eq!(stack.finish_collapse(oldest), Some(3));
        assert_eq!(stack.finish_collapse(expired), Some(2));
    }

    #[test]
    fn evicting_without_hover_preserves_the_row_until_collapse_finishes() {
        let mut stack = Stack::new(1);
        let oldest = push(&mut stack);
        let newest = push(&mut stack);
        assert_eq!(stack.rows()[0].id(), newest);
        assert!(stack.rows()[1].is_collapsing());
        assert_eq!(stack.finish_collapse(oldest), Some(1));
    }

    #[test]
    fn hover_allows_an_in_progress_collapse_to_finish_without_flushing_pending() {
        let mut stack = Stack::new(1);
        let oldest = push(&mut stack);
        let newest = push(&mut stack);
        stack.pointer_entered();
        stack.push(notice(42));

        assert_eq!(stack.finish_collapse(oldest), Some(1));
        assert_eq!(stack.rows().len(), 1);
        assert_eq!(stack.rows()[0].id(), newest);
        assert_eq!(stack.pending.len(), 1);

        stack.pointer_left();
        assert_eq!(stack.rows()[0].notification().code, 42);
        assert!(stack.rows()[1].is_collapsing());
    }

    #[test]
    fn hover_burst_bounds_rows_and_queue_and_keeps_pinned_error_in_place() {
        let mut stack = Stack::new(4);
        stack.push(Notification {
            kind: 2,
            error: ErrorKey::Other,
            ..notice(-1)
        });
        let pinned = stack.rows()[0].id();
        assert_eq!(stack.keep_open(pinned), Some(0));
        let other = push(&mut stack);
        stack.pointer_entered();

        for code in 1..=1000 {
            stack.push(notice(code));
            assert!(stack.rows().len() <= 4 + EXTRA_ROWS);
            assert!(stack.pending.len() <= MAX_PENDING);
            assert!(
                stack
                    .rows()
                    .iter()
                    .rev()
                    .take(2)
                    .map(Row::id)
                    .eq([pinned, other])
            );
        }
        assert_eq!(stack.rows().len(), 4);
        assert_eq!(stack.pending.len(), MAX_PENDING);

        stack.pointer_left();
        loop {
            let active: Vec<_> = stack
                .rows()
                .iter()
                .filter(|row| !row.is_collapsing())
                .collect();
            assert!(active.len() <= 4);
            assert!(
                active
                    .iter()
                    .any(|row| row.id() == pinned && row.phase == Phase::Pinned)
            );
            let Some(id) = stack
                .rows()
                .iter()
                .find(|row| row.is_collapsing())
                .map(Row::id)
            else {
                break;
            };
            assert!(stack.finish_collapse(id).is_some());
        }
        assert!(stack.pending.is_empty());
        assert!(
            stack
                .rows()
                .iter()
                .map(|row| row.notification().code)
                .eq([1000, 999, 998, -1])
        );
    }

    #[test]
    fn hover_spacers_count_toward_the_hard_row_cap() {
        let mut stack = Stack::new(1);
        stack.pointer_entered();
        for _ in 0..=EXTRA_ROWS {
            let id = push(&mut stack);
            stack.dismiss(id);
        }
        assert_eq!(stack.rows().len(), 1 + EXTRA_ROWS);
        assert!(stack.rows().iter().all(Row::is_placeholder));
        stack.push(notice(42));
        assert_eq!(stack.pending.len(), 1);
        assert_eq!(stack.rows().len(), 1 + EXTRA_ROWS);

        stack.pointer_left();
        let first = stack.rows()[0].id();
        assert_eq!(stack.finish_collapse(first), Some(0));
        assert!(stack.pending.is_empty());
        assert_eq!(stack.rows()[0].notification().code, 42);
    }

    #[test]
    fn pending_duplicates_stay_queued_when_a_hover_slot_becomes_free() {
        let mut stack = Stack::new(1);
        let open = push(&mut stack);
        stack.pointer_entered();
        stack.push(notice(42));
        stack.dismiss(open);
        stack.push(notice(42));
        assert_eq!(stack.pending.len(), 1);
        assert_eq!(stack.rows().len(), 1);

        stack.pointer_left();
        assert_eq!(stack.rows()[0].notification().code, 42);
        assert!(stack.rows()[1].is_placeholder());
    }

    #[test]
    fn queue_coalesces_exact_duplicates_without_conflating_changed_fields() {
        let mut stack = Stack::new(1);
        stack.pointer_entered();
        stack.push(notice(0));
        stack.push(notice(10));
        stack.push(notice(10));
        stack.push(Notification {
            kind: 2,
            ..notice(10)
        });
        stack.push(notice(11));
        stack.push(Notification {
            error: ErrorKey::Busy,
            ..notice(10)
        });
        stack.push(Notification {
            arg: "monitor".into(),
            ..notice(10)
        });
        let detail = "a".repeat(600);
        stack.push(Notification {
            detail: format!("{detail}1"),
            ..notice(10)
        });
        stack.push(Notification {
            detail: format!("{detail}2"),
            ..notice(10)
        });
        stack.push(Notification {
            detail: format!("{detail}2"),
            ..notice(10)
        });
        assert_eq!(stack.pending.len(), 7);
    }

    #[test]
    fn a_full_queue_evicts_its_oldest_ordinary_notification_first() {
        let mut stack = Stack::new(1);
        stack.pointer_entered();
        stack.push(notice(0));
        stack.push(Notification {
            kind: 2,
            ..notice(-1)
        });
        for code in 3..=(MAX_PENDING as i32 + 2) {
            stack.push(notice(code));
        }
        assert_eq!(stack.pending.len(), MAX_PENDING);
        assert!(
            stack
                .pending
                .iter()
                .take(2)
                .map(|item| item.code)
                .eq([-1, 4])
        );
    }

    #[test]
    fn pending_waits_until_a_pinned_row_is_dismissed_when_it_uses_the_only_open_slot() {
        let mut stack = Stack::new(1);
        let pinned = push(&mut stack);
        assert_eq!(stack.keep_open(pinned), Some(0));
        stack.push(notice(42));
        assert_eq!(stack.pending.len(), 1);
        assert_eq!(stack.rows().len(), 1);

        stack.dismiss(pinned);
        assert!(stack.pending.is_empty());
        assert_eq!(stack.rows()[0].notification().code, 42);
        assert!(stack.rows()[1].is_collapsing());
    }
}
