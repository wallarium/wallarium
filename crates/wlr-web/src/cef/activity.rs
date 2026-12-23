//! One bounded per-browser inspector transaction. Never runs codec/authored callbacks
//! under its lock; result payloads have a fixed4096-byte ingress cap in helper.rs.
use super::activity_ipc::{Proof, Ticket};
use crate::WebError;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
const BUDGET: Duration = crate::cef_activity::PAGE_BUDGET;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Handles,
    Prototype,
    Objects,
    Snapshot,
    AudioPrototype,
    AudioObjects,
    Prequiesce,
    Hide,
    WaitingHidden,
    Freeze,
    Active,
    Restore,
    Release,
    Barrier,
    WaitingBarrier,
    Paused,
    Done,
}
#[derive(Debug)]
pub(super) struct Activity {
    phase: Phase,
    ticket: Option<Ticket>,
    since: Option<Instant>,
    waiting: Option<i32>,
    handles: String,
    prototype: String,
    objects: String,
    snapshot: String,
    audio_prototype: String,
    audio_objects: String,
    group: String,
    visible: Option<bool>,
    fault: Option<&'static str>,
    retry_at: Option<Instant>,
    last_witness: Option<u32>,
}
impl Default for Activity {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            ticket: None,
            since: None,
            waiting: None,
            handles: String::new(),
            prototype: String::new(),
            objects: String::new(),
            snapshot: String::new(),
            audio_prototype: String::new(),
            audio_objects: String::new(),
            group: String::new(),
            visible: None,
            fault: None,
            retry_at: None,
            last_witness: None,
        }
    }
}
fn object(result: &Value, pointer: &str) -> Result<String, WebError> {
    let value = result
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(WebError::Limit("invalid browser activity remote object"))?;
    Ok(value.to_owned())
}
impl Activity {
    pub fn bootstrap_properties_allowed(&self) -> bool {
        self.phase == Phase::Idle
    }
    pub fn engaged(&self) -> bool {
        self.phase != Phase::Idle
    }
    /// Reports a pause whose applied acknowledgement has been published.
    pub fn paused(&self) -> bool {
        self.phase == Phase::Paused
    }
    pub fn needs_command(&self) -> bool {
        self.waiting.is_none()
            && self.visible.is_none()
            && matches!(
                self.phase,
                Phase::Handles
                    | Phase::Prototype
                    | Phase::Objects
                    | Phase::Snapshot
                    | Phase::AudioPrototype
                    | Phase::AudioObjects
                    | Phase::Prequiesce
                    | Phase::Freeze
                    | Phase::Active
                    | Phase::Restore
                    | Phase::Release
            )
    }
    pub fn request(&mut self, ticket: Ticket, now: Instant) -> Result<(), WebError> {
        if self.waiting.is_some() || !matches!(self.phase, Phase::Idle | Phase::Paused) {
            return Err(WebError::Limit("overlapping browser activity transaction"));
        }
        if ticket.paused {
            if self.phase != Phase::Idle {
                return Err(WebError::Limit("duplicate browser pause transaction"));
            }
            self.group = format!("wlr-browser-activity-{}-{}", ticket.document, ticket.serial);
            self.phase = Phase::Handles;
        } else {
            if self.phase != Phase::Paused
                || self.ticket.is_none_or(|old| {
                    (old.context, old.process, old.document)
                        != (ticket.context, ticket.process, ticket.document)
                })
            {
                return Err(WebError::Limit(
                    "browser resume has no matching paused context",
                ));
            }
            self.phase = Phase::Active;
        }
        self.last_witness = None;
        self.ticket = Some(ticket);
        self.since = Some(now);
        Ok(())
    }
    pub fn check(
        &self,
        document: u64,
        page: Option<(i32, i32)>,
        now: Instant,
    ) -> Result<(), WebError> {
        if let Some(reason) = self.fault {
            return Err(WebError::Limit(reason));
        }
        if self
            .since
            .is_some_and(|since| now.saturating_duration_since(since) >= BUDGET)
        {
            // Fault-only fixed metadata: never include authored code, remote
            // object IDs or CDP payload. Generic timeout hid which native edge
            // was waiting, making an inspector stall indistinguishable from IPC.
            let mut context = format!(
                "browser activity native transaction timeout phase={:?} waiting_id={:?} witness_bits={:?} ticket={:?}",
                self.phase, self.waiting, self.last_witness, self.ticket
            );
            // All fields above are ASCII enums/integers; truncation is UTF-8 safe.
            // Reserve an explicit marker even if a future enum grows the record.
            if context.len() > 320 {
                context.truncate(300);
                context.push_str(" truncated=true");
            }
            return Err(WebError::Browser(context));
        }
        if let Some(ticket) = self.ticket
            && (ticket.document != document || page != Some((ticket.context, ticket.process)))
        {
            return Err(WebError::Limit("browser activity context replaced"));
        }
        Ok(())
    }
    pub fn command(&mut self, id: i32) -> Option<String> {
        if self.waiting.is_some() || self.visible.is_some() {
            return None;
        }
        let (method, params) = match self.phase {
            Phase::Handles => (
                "Runtime.evaluate",
                json!({"expression":"this.__wlr_browser_activity_v1","objectGroup":self.group,"silent":true,"returnByValue":false}),
            ),
            Phase::Prototype => (
                "Runtime.callFunctionOn",
                json!({"objectId":self.handles,"functionDeclaration":"function(){return this.mediaPrototype;}","objectGroup":self.group,"silent":true}),
            ),
            Phase::Objects => (
                "Runtime.queryObjects",
                json!({"prototypeObjectId":self.prototype,"objectGroup":self.group}),
            ),
            Phase::Snapshot => (
                "Runtime.callFunctionOn",
                json!({"objectId":self.objects,"functionDeclaration":include_str!("activity_snapshot.js"),"arguments":[{"objectId":self.handles}],"objectGroup":self.group,"silent":true}),
            ),
            Phase::AudioPrototype => (
                "Runtime.callFunctionOn",
                json!({"objectId":self.handles,"functionDeclaration":"function(){return this.audioPrototype;}","objectGroup":self.group,"silent":true}),
            ),
            Phase::AudioObjects => (
                "Runtime.queryObjects",
                json!({"prototypeObjectId":self.audio_prototype,"objectGroup":self.group}),
            ),
            Phase::Prequiesce => (
                "Runtime.callFunctionOn",
                json!({"objectId":self.snapshot,"functionDeclaration":include_str!("activity_prequiesce.js"),"arguments":[{"objectId":self.handles},{"objectId":self.audio_objects}],"objectGroup":self.group,"silent":true,"awaitPromise":true,"returnByValue":true}),
            ),
            Phase::Freeze => ("Page.setWebLifecycleState", json!({"state":"frozen"})),
            Phase::Active => ("Page.setWebLifecycleState", json!({"state":"active"})),
            Phase::Restore => (
                "Runtime.callFunctionOn",
                json!({"objectId":self.snapshot,"functionDeclaration":include_str!("activity_restore.js"),"arguments":[{"objectId":self.handles}],"objectGroup":self.group,"silent":true,"awaitPromise":true,"returnByValue":true}),
            ),
            Phase::Release => (
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":self.group}),
            ),
            _ => return None,
        };
        self.waiting = Some(id);
        Some(json!({"id":id,"method":method,"params":params}).to_string())
    }
    pub fn expected(&self, id: i32) -> bool {
        self.waiting == Some(id)
    }
    pub fn result(&mut self, id: i32, success: bool, bytes: &[u8]) -> Result<(), WebError> {
        if !self.expected(id) {
            return Err(WebError::Limit("unsolicited activity result"));
        }
        self.waiting = None;
        if !success {
            return Err(WebError::Limit("browser activity DevTools method rejected"));
        }
        let result: Value = serde_json::from_slice(bytes)
            .map_err(|_| WebError::Limit("invalid activity result JSON"))?;
        if result.get("exceptionDetails").is_some() {
            return Err(WebError::Limit(
                "browser activity trusted inspector exception",
            ));
        }
        self.phase = match self.phase {
            Phase::Handles => {
                self.handles = object(&result, "/result/objectId")?;
                Phase::Prototype
            }
            Phase::Prototype => {
                self.prototype = object(&result, "/result/objectId")?;
                Phase::Objects
            }
            Phase::Objects => {
                self.objects = object(&result, "/objects/objectId")?;
                Phase::Snapshot
            }
            Phase::Snapshot => {
                self.snapshot = object(&result, "/result/objectId")?;
                Phase::AudioPrototype
            }
            Phase::AudioPrototype => {
                self.audio_prototype = object(&result, "/result/objectId")?;
                Phase::AudioObjects
            }
            Phase::AudioObjects => {
                self.audio_objects = object(&result, "/objects/objectId")?;
                Phase::Prequiesce
            }
            Phase::Prequiesce => {
                if result.pointer("/result/value") != Some(&Value::Bool(true)) {
                    return Err(WebError::Limit(
                        "browser activity native audio pre-quiescence failed",
                    ));
                }
                self.visible = Some(false);
                Phase::Hide
            }
            Phase::Freeze => Phase::Barrier,
            Phase::Active => {
                self.visible = Some(true);
                Phase::Restore
            }
            Phase::Restore => {
                if result.pointer("/result/value") != Some(&Value::Bool(true)) {
                    return Err(WebError::Limit("browser activity media restoration failed"));
                }
                Phase::Release
            }
            Phase::Release => {
                self.handles.clear();
                self.prototype.clear();
                self.objects.clear();
                self.snapshot.clear();
                self.audio_prototype.clear();
                self.audio_objects.clear();
                self.group.clear();
                Phase::Barrier
            }
            _ => return Err(WebError::Limit("invalid activity result phase")),
        };
        Ok(())
    }
    pub fn fail(&mut self, reason: &'static str) {
        self.fault = Some(reason);
    }
    pub fn take_visibility(&mut self) -> Option<bool> {
        self.visible.take()
    }
    pub fn barrier(&mut self) -> Option<Ticket> {
        if self.visible.is_some() || self.retry_at.is_some_and(|at| Instant::now() < at) {
            return None;
        }
        self.retry_at = None;
        self.phase = match self.phase {
            Phase::Hide => Phase::WaitingHidden,
            Phase::Barrier => Phase::WaitingBarrier,
            _ => return None,
        };
        self.ticket
    }
    pub fn proof_observed(
        &mut self,
        ticket: Ticket,
        proof: Proof,
        witness: u32,
    ) -> Result<(), WebError> {
        if self.ticket != Some(ticket) {
            return Ok(());
        }
        if self.phase == Phase::WaitingHidden {
            self.last_witness = Some(witness);
            if proof == Proof::Invalid {
                return Err(WebError::Limit(
                    "browser activity visibility witness invalid",
                ));
            }
            // Native current-document hidden visibility is a precondition, not
            // the applied pause proof. CDP freeze and frozen witness still follow.
            if witness & 11 == 11 {
                self.phase = Phase::Freeze;
            } else {
                self.phase = Phase::Hide;
                self.retry_at = Some(Instant::now() + Duration::from_millis(10));
            }
            return Ok(());
        }
        if self.phase == Phase::WaitingBarrier {
            self.last_witness = Some(witness);
        }
        self.proof(ticket, proof)
    }
    pub fn proof(&mut self, ticket: Ticket, proof: Proof) -> Result<(), WebError> {
        if self.phase != Phase::WaitingBarrier || self.ticket != Some(ticket) {
            return Ok(());
        }
        match proof {
            Proof::Invalid => {
                return Err(WebError::Limit(
                    "browser activity renderer lifecycle witness invalid",
                ));
            }
            Proof::Pending => {
                self.phase = Phase::Barrier;
                self.retry_at = Some(Instant::now() + Duration::from_millis(10));
                return Ok(());
            }
            Proof::Matched => {}
        }
        self.phase = Phase::Done;
        self.since = None;
        Ok(())
    }
    pub fn done(&self) -> Option<Ticket> {
        (self.phase == Phase::Done).then_some(self.ticket).flatten()
    }
    pub fn published(&mut self) {
        self.phase = if self.ticket.is_some_and(|t| t.paused) {
            Phase::Paused
        } else {
            self.ticket = None;
            Phase::Idle
        };
    }
    pub fn release_command(&self, id: i32) -> Option<String> {
        (!self.group.is_empty()).then(||json!({"id":id,"method":"Runtime.releaseObjectGroup","params":{"objectGroup":self.group}}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeout_reports_exact_pending_native_edge_without_claiming_delivery() {
        let now = Instant::now();
        let ticket = Ticket {
            context: i32::MAX,
            process: i32::MAX,
            document: u64::MAX,
            serial: u64::MAX,
            paused: true,
        };
        let mut activity = Activity::default();
        activity.request(ticket, now).unwrap();
        activity.command(i32::MAX).unwrap();
        let inspector = activity
            .check(
                ticket.document,
                Some((ticket.context, ticket.process)),
                now + BUDGET,
            )
            .unwrap_err()
            .to_string();
        assert!(inspector.contains("phase=Handles waiting_id=Some(2147483647)"));
        assert!(inspector.contains("serial: 18446744073709551615"));
        assert!(inspector.len() < 360); // WebError display includes its fixed prefix.
        activity.waiting = None;
        activity.phase = Phase::Barrier;
        assert_eq!(activity.barrier(), Some(ticket));
        let renderer = activity
            .check(
                ticket.document,
                Some((ticket.context, ticket.process)),
                now + BUDGET,
            )
            .unwrap_err()
            .to_string();
        assert!(renderer.contains("phase=WaitingBarrier waiting_id=None"));
        assert!(!renderer.contains("delivered"));
        activity
            .proof_observed(
                Ticket {
                    serial: ticket.serial - 1,
                    ..ticket
                },
                Proof::Pending,
                25,
            )
            .unwrap();
        assert_eq!(
            activity.last_witness, None,
            "stale metadata is not current evidence"
        );
        activity.proof_observed(ticket, Proof::Pending, 9).unwrap();
        assert_eq!(activity.last_witness, Some(9));
        let current = activity
            .check(
                ticket.document,
                Some((ticket.context, ticket.process)),
                now + BUDGET,
            )
            .unwrap_err()
            .to_string();
        assert!(current.contains("phase=Barrier") && current.contains("witness_bits=Some(9)"));
        activity.phase = Phase::WaitingBarrier;
        activity
            .proof_observed(ticket, Proof::Pending, 0x0fff_ffff)
            .unwrap();
        let WebError::Browser(extreme) = activity
            .check(
                ticket.document,
                Some((ticket.context, ticket.process)),
                now + BUDGET,
            )
            .unwrap_err()
        else {
            panic!("bounded timeout context")
        };
        assert!(extreme.len() <= 320);
        assert!(extreme.contains("witness_bits=Some(268435455)"));
        assert!(extreme.contains("serial: 18446744073709551615"));

        assert!(
            activity.done().is_none(),
            "timeout metadata is never an applied ACK"
        );
        assert!(
            activity
                .check(
                    ticket.document,
                    Some((ticket.context, ticket.process)),
                    now + BUDGET - Duration::from_nanos(1)
                )
                .is_ok(),
            "original deadline unchanged"
        );
    }

    #[test]
    fn osr_hide_and_hidden_renderer_witness_precede_freeze_then_active_precedes_show() {
        let now = Instant::now();
        let ticket = Ticket {
            context: 1,
            process: 1,
            document: 1,
            serial: 1,
            paused: true,
        };
        let mut activity = Activity::default();
        activity.request(ticket, now).unwrap();
        for (id, body) in [
            (1, r#"{"result":{"objectId":"h"}}"#),
            (2, r#"{"result":{"objectId":"p"}}"#),
            (3, r#"{"objects":{"objectId":"a"}}"#),
            (4, r#"{"result":{"objectId":"s"}}"#),
            (5, r#"{"result":{"objectId":"ap"}}"#),
            (6, r#"{"objects":{"objectId":"ac"}}"#),
            (7, r#"{"result":{"value":true}}"#),
        ] {
            activity.command(id).unwrap();
            activity.result(id, true, body.as_bytes()).unwrap();
        }
        assert!(
            activity.command(8).is_none(),
            "never freeze visible renderer"
        );
        assert!(
            activity.barrier().is_none(),
            "native OSR hide must be issued first"
        );
        assert_eq!(activity.take_visibility(), Some(false));
        assert_eq!(activity.barrier(), Some(ticket));
        activity.proof_observed(ticket, Proof::Pending, 9).unwrap();
        assert!(
            activity.command(8).is_none(),
            "actual5 visible observation cannot advance"
        );
        activity.retry_at = Some(now);
        assert_eq!(activity.barrier(), Some(ticket));
        activity.proof_observed(ticket, Proof::Pending, 10).unwrap();
        assert!(
            activity.command(8).is_none(),
            "foreign Document hidden is insufficient"
        );
        activity.retry_at = Some(now);
        activity.barrier().unwrap();
        activity.proof_observed(ticket, Proof::Pending, 11).unwrap();
        assert!(
            activity.done().is_none(),
            "visibility is not applied freeze"
        );
        assert!(activity.command(8).unwrap().contains("frozen"));
        activity.result(8, true, b"{}").unwrap();
        activity.barrier().unwrap();
        activity.proof_observed(ticket, Proof::Matched, 31).unwrap();
        activity.published();
        activity
            .request(
                Ticket {
                    serial: 2,
                    paused: false,
                    ..ticket
                },
                now,
            )
            .unwrap();
        assert_eq!(
            activity.take_visibility(),
            None,
            "never show frozen page before native active"
        );
        assert!(activity.command(9).unwrap().contains("active"));
        activity.result(9, true, b"{}").unwrap();
        assert!(
            activity.command(10).is_none(),
            "restore waits for native OSR show issuance"
        );
        assert_eq!(activity.take_visibility(), Some(true));
    }

    #[test]
    fn native_prequiescence_must_finish_before_visibility_and_never_renews_budget() {
        let now = Instant::now();
        let ticket = Ticket {
            context: 1,
            process: 1,
            document: 1,
            serial: 1,
            paused: true,
        };
        let mut activity = Activity::default();
        activity.request(ticket, now).unwrap();
        // Inspector handles already admitted; exercise the actual awaited
        // pre-quiescence operation and its result/visibility transition.
        activity.phase = Phase::Prequiesce;
        let command: Value = serde_json::from_str(&activity.command(7).unwrap()).unwrap();
        assert_eq!(
            command.pointer("/params/awaitPromise"),
            Some(&Value::Bool(true))
        );
        assert_eq!(activity.take_visibility(), None);
        assert!(activity.barrier().is_none());
        assert!(activity.check(1, Some((1, 1)), now + BUDGET).is_err());
        assert!(
            activity
                .result(7, true, br#"{"result":{"value":false}}"#)
                .is_err()
        );
        assert_eq!(activity.take_visibility(), None);
        // A terminal negative result is retired by the caller; successful
        // admission is a separate transaction, not recovery from that error.
        let mut activity = Activity::default();
        activity.request(ticket, now).unwrap();
        activity.phase = Phase::Prequiesce;
        activity.command(8).unwrap();
        activity
            .result(8, true, br#"{"result":{"value":true}}"#)
            .unwrap();
        assert_eq!(activity.take_visibility(), Some(false));
        assert!(activity.done().is_none());
        assert!(
            activity.check(1, Some((1, 1)), now + BUDGET).is_err(),
            "pre-quiescence never renews native3s"
        );
    }

    #[test]
    fn applied_witness_is_correlated_retryable_and_deadline_bounded() {
        let now = Instant::now();
        let ticket = Ticket {
            context: 2,
            process: 7,
            document: 1,
            serial: 1,
            paused: true,
        };
        let mut activity = Activity::default();
        activity.request(ticket, now).unwrap();
        for (id, body) in [
            (1, r#"{"result":{"objectId":"h"}}"#),
            (2, r#"{"result":{"objectId":"p"}}"#),
            (3, r#"{"objects":{"objectId":"a"}}"#),
            (4, r#"{"result":{"objectId":"s"}}"#),
            (5, r#"{"result":{"objectId":"ap"}}"#),
            (6, r#"{"objects":{"objectId":"ac"}}"#),
            (7, r#"{"result":{"value":true}}"#),
        ] {
            assert!(activity.command(id).is_some());
            assert!(activity.command(id + 100).is_none());
            activity.result(id, true, body.as_bytes()).unwrap();
        }
        assert_eq!(activity.take_visibility(), Some(false));
        assert_eq!(activity.barrier(), Some(ticket));
        activity.proof_observed(ticket, Proof::Pending, 11).unwrap();
        assert!(activity.command(8).unwrap().contains("frozen"));
        activity.result(8, true, b"{}").unwrap();
        assert_eq!(activity.barrier(), Some(ticket));
        activity
            .proof(
                Ticket {
                    serial: 2,
                    ..ticket
                },
                Proof::Matched,
            )
            .unwrap();
        assert!(activity.done().is_none());
        activity.proof(ticket, Proof::Pending).unwrap();
        assert!(activity.barrier().is_none());
        assert!(activity.check(1, Some((2, 7)), now).is_ok());
        assert!(activity.check(1, Some((2, 7)), now + BUDGET).is_err());
        assert!(activity.check(2, Some((2, 7)), now).is_err());
        activity.retry_at = Some(now);
        assert_eq!(activity.barrier(), Some(ticket));
        activity.proof(ticket, Proof::Matched).unwrap();
        assert_eq!(activity.done(), Some(ticket));
        activity.published();
        assert!(activity.engaged());
        activity
            .request(
                Ticket {
                    serial: 2,
                    paused: false,
                    ..ticket
                },
                now,
            )
            .unwrap();
        assert!(activity.command(9).unwrap().contains("active"));
        activity.result(9, true, b"{}").unwrap();
        assert_eq!(activity.take_visibility(), Some(true));
        assert!(activity.command(10).is_some());
        assert!(
            activity
                .result(10, true, b"{\"result\":{\"value\":false}}")
                .is_err()
        );
        assert!(
            object(
                &json!({"result":{"objectId":"x".repeat(129)}}),
                "/result/objectId"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod bootstrap_tests {
    use super::*;
    #[test]
    fn initial_pause_can_settle_configured_properties_before_freeze() {
        use crate::cef_property_state::{Outcome, Properties};
        let mut activity = Activity::default();
        let mut properties = Properties::new(1);
        properties.accept(1, br#"{"flag":{"value":true}}"#).unwrap();
        properties.context(Some((1, 42, 1)));
        assert!(!properties.capture_ready());
        // Output gate is closed by the pending request, but bounded initial
        // author-property bootstrap remains permitted until native freeze starts.
        let delivery = properties
            .request(
                Duration::ZERO,
                activity.bootstrap_properties_allowed(),
                false,
            )
            .unwrap()
            .unwrap();
        properties
            .acknowledge(delivery.ticket, Outcome::Applied, Duration::ZERO)
            .unwrap();
        assert!(properties.capture_ready());
        activity
            .request(
                Ticket {
                    context: 1,
                    process: 42,
                    document: 1,
                    serial: 1,
                    paused: true,
                },
                Instant::now(),
            )
            .unwrap();
        assert!(!activity.bootstrap_properties_allowed());
        properties
            .accept(2, br#"{"flag":{"value":false}}"#)
            .unwrap();
        assert!(
            properties
                .request(
                    Duration::ZERO,
                    activity.bootstrap_properties_allowed(),
                    true
                )
                .unwrap()
                .is_none()
        );
    }
}
