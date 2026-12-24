//! Session-local browser activity tickets, independent of presentation and FFT state.
use crate::{CefViewId, WebError};
use std::time::{Duration, Instant};

/// How long a page may owe an answer or a picture: to its settings and sound, for a
/// change of the picture, to become ready for a pause, to finish a pause or a resume. The
/// browser itself may be silent for as long.
/// Work of its own or a busy machine is no reason to give the page up sooner than a
/// new browser would show its first picture.
pub(crate) const PAGE_BUDGET: Duration = crate::CEF_FIRST_PAINT_BUDGET;
/// The host waits for the helper's own verdict, and for its way there and back. A silent
/// helper is given up before this.
pub(crate) const ACK_BUDGET: Duration = PAGE_BUDGET.saturating_add(Duration::from_secs(5));

/// Requested lifecycle of one isolated CEF browser, never a global engine switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefBrowserActivity {
    /// Authored browser work may execute and fresh output may be delivered.
    Active,
    /// Suspend authored browser work through the native page lifecycle boundary.
    Paused,
}
/// Observed asynchronous transition. A successful request is not an applied ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefBrowserActivityStatus {
    /// The latest requested active state has crossed the browser/renderer fence.
    Active,
    /// Pause is requested but its matching applied fence has not arrived.
    Pausing,
    /// The matching native pause and renderer fence have completed.
    Paused,
    /// Active is requested but its fresh-output fence has not completed.
    Resuming,
}
/// `WLBA`: signature, view, version, serial, paused flag.
pub(crate) const CONTROL_BYTES: usize = 28;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub serial: u64,
    pub paused: bool,
    pub paint_floor: u64,
    pub pcm_epoch: u64,
}
#[derive(Debug)]
pub(crate) struct Host {
    desired: CefBrowserActivity,
    applied: CefBrowserActivity,
    next: u64,
    inflight: Option<(u64, CefBrowserActivity, Instant)>,
    pub paint_floor: u64,
    pub pcm_epoch: u64,
    spectrum_floor: Option<Instant>,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            desired: CefBrowserActivity::Active,
            applied: CefBrowserActivity::Active,
            next: 0,
            inflight: None,
            paint_floor: 0,
            pcm_epoch: 0,
            spectrum_floor: None,
        }
    }
}
impl Host {
    pub fn request(&mut self, activity: CefBrowserActivity) {
        if self.desired != activity {
            self.request_at(activity, Instant::now());
        }
    }
    fn request_at(&mut self, activity: CefBrowserActivity, now: Instant) {
        if self.desired != activity {
            self.spectrum_floor = Some(now);
            self.desired = activity;
        }
    }
    pub fn accepts_spectrum_capture(&self, captured_at: Instant) -> bool {
        self.active() && self.spectrum_floor.is_none_or(|floor| captured_at > floor)
    }
    pub fn status(&self) -> CefBrowserActivityStatus {
        match (
            self.desired,
            self.applied == self.desired && self.inflight.is_none(),
        ) {
            (CefBrowserActivity::Active, true) => CefBrowserActivityStatus::Active,
            (CefBrowserActivity::Active, false) => CefBrowserActivityStatus::Resuming,
            (CefBrowserActivity::Paused, true) => CefBrowserActivityStatus::Paused,
            (CefBrowserActivity::Paused, false) => CefBrowserActivityStatus::Pausing,
        }
    }
    pub fn active(&self) -> bool {
        self.status() == CefBrowserActivityStatus::Active
    }
    pub fn pending_control(
        &mut self,
        view: CefViewId,
        now: Instant,
    ) -> Result<Option<[u8; CONTROL_BYTES]>, WebError> {
        if self
            .inflight
            .is_some_and(|(_, _, sent)| now.saturating_duration_since(sent) >= ACK_BUDGET)
        {
            return Err(WebError::Limit(
                "browser activity applied acknowledgement timeout",
            ));
        }
        if self.inflight.is_some() || self.desired == self.applied {
            return Ok(None);
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or(WebError::Limit("browser activity serial exhausted"))?;
        self.inflight = Some((self.next, self.desired, now));
        let mut bytes = [0; CONTROL_BYTES];
        bytes[..4].copy_from_slice(b"WLBA");
        crate::cef_ipc::put_view(&mut bytes, view);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        bytes[12..20].copy_from_slice(&self.next.to_le_bytes());
        bytes[20..28]
            .copy_from_slice(&u64::from(self.desired == CefBrowserActivity::Paused).to_le_bytes());
        Ok(Some(bytes))
    }
    pub fn acknowledge(&mut self, reply: Reply) -> Result<(), WebError> {
        let Some((serial, target, _)) = self.inflight else {
            return Err(WebError::Limit(
                "unsolicited browser activity acknowledgement",
            ));
        };
        if serial != reply.serial || (target == CefBrowserActivity::Paused) != reply.paused {
            return Err(WebError::Limit(
                "mismatched browser activity acknowledgement",
            ));
        }
        self.applied = target;
        self.inflight = None;
        self.paint_floor = reply.paint_floor;
        self.pcm_epoch = reply.pcm_epoch;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_pause_never_revives_pre_edge_monitor_capture_within_ttl() {
        let now = Instant::now();
        let mut host = Host::default();
        assert!(host.accepts_spectrum_capture(now));
        host.request_at(CefBrowserActivity::Paused, now + Duration::from_millis(1));
        host.pending_control(CefViewId::FIRST, now).unwrap();
        host.acknowledge(Reply {
            serial: 1,
            paused: true,
            paint_floor: 1,
            pcm_epoch: 1,
        })
        .unwrap();
        host.request_at(CefBrowserActivity::Active, now + Duration::from_millis(2));
        host.pending_control(CefViewId::FIRST, now).unwrap();
        host.acknowledge(Reply {
            serial: 2,
            paused: false,
            paint_floor: 2,
            pcm_epoch: 2,
        })
        .unwrap();
        assert!(host.active());
        assert!(!host.accepts_spectrum_capture(now));
        assert!(!host.accepts_spectrum_capture(now + Duration::from_millis(2)));
        let fresh = now + Duration::from_millis(3);
        assert!(host.accepts_spectrum_capture(fresh));
        host.request_at(CefBrowserActivity::Active, now + Duration::from_millis(4));
        assert!(
            host.accepts_spectrum_capture(fresh),
            "duplicate policy is not another edge"
        );
    }
    #[test]
    fn coalesced_opposite_request_must_finish_old_native_target_before_latest_active() {
        let now = Instant::now();
        let mut state = Host::default();
        state.request(CefBrowserActivity::Paused);
        assert!(!state.active());
        assert!(
            state
                .pending_control(CefViewId::FIRST, now)
                .unwrap()
                .is_some()
        );
        state.request(CefBrowserActivity::Active);
        assert_eq!(state.status(), CefBrowserActivityStatus::Resuming);
        assert!(
            state
                .pending_control(CefViewId::FIRST, now)
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .acknowledge(Reply {
                    serial: 2,
                    paused: true,
                    paint_floor: 8,
                    pcm_epoch: 3
                })
                .is_err()
        );
        state
            .acknowledge(Reply {
                serial: 1,
                paused: true,
                paint_floor: 8,
                pcm_epoch: 3,
            })
            .unwrap();
        assert!(!state.active());
        assert!(
            state
                .pending_control(CefViewId::FIRST, now)
                .unwrap()
                .is_some()
        );
        let mut timeout = Host::default();
        timeout.request(CefBrowserActivity::Paused);
        timeout.pending_control(CefViewId::FIRST, now).unwrap();
        assert!(
            timeout
                .pending_control(CefViewId::FIRST, now + ACK_BUDGET)
                .is_err()
        );
        assert_eq!(timeout.status(), CefBrowserActivityStatus::Pausing);
        state
            .acknowledge(Reply {
                serial: 2,
                paused: false,
                paint_floor: 12,
                pcm_epoch: 4,
            })
            .unwrap();
        assert!(state.active());
        assert_eq!((state.paint_floor, state.pcm_epoch), (12, 4));
    }
}
