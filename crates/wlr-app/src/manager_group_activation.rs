//! How far an activated member got towards its first confirmed frame.
use std::time::Instant;

use crate::manager::group_control::PresentStep;

/// Kept from `Activate` on; names the step that never came when the gate runs out.
#[derive(Debug)]
pub(super) struct Activation {
    started: Instant,
    reached: Vec<(PresentStep, Instant)>,
}

impl Activation {
    pub(super) fn new(started: Instant) -> Self {
        Self {
            started,
            reached: Vec::with_capacity(PresentStep::ALL.len()),
        }
    }

    /// Steps only go forward; the member reports each once.
    pub(super) fn reached(&mut self, step: PresentStep, at: Instant) {
        if self.reached.last().is_none_or(|(last, _)| *last < step) {
            self.reached.push((step, at));
        }
    }

    /// Every step with the time it took, then the missing one with the time waited for it.
    pub(super) fn stuck(&self, now: Instant) -> String {
        let mut text = String::new();
        let mut since = self.started;
        for (step, at) in &self.reached {
            let took = at.saturating_duration_since(since).as_millis();
            text += &format!("{} after {took} ms, ", step.label());
            since = *at;
        }
        let missing = match self.reached.last() {
            None => PresentStep::ALL.first(),
            Some((last, _)) => PresentStep::ALL.iter().find(|step| *step > last),
        }
        .map_or("confirmed frame", |step| step.label());
        let waited = now.saturating_duration_since(since).as_millis();
        text + &format!("no {missing} for {waited} ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_stuck_activation_names_the_missing_step_and_every_duration() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut activation = Activation::new(start);
        assert_eq!(activation.stuck(at(9)), "no picture for 9 ms");
        activation.reached(PresentStep::Picture, at(10));
        activation.reached(PresentStep::Target, at(15));
        activation.reached(PresentStep::Picture, at(16));
        assert_eq!(
            activation.stuck(at(115)),
            "picture after 10 ms, surface image after 5 ms, no drawn frame for 100 ms"
        );
        activation.reached(PresentStep::Drawn, at(20));
        activation.reached(PresentStep::Committed, at(21));
        assert!(
            activation
                .stuck(at(10_021))
                .ends_with("commit after 1 ms, no frame request from the compositor for 10000 ms")
        );
        activation.reached(PresentStep::Requested, at(30));
        assert!(
            activation
                .stuck(at(40))
                .ends_with("no confirmed frame for 10 ms")
        );
    }
}
