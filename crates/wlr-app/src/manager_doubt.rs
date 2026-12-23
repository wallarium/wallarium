//! Doubt about the end of a display process (decision
//! `shared/display-lifecycle-unit`). It is a fact of the process: its
//! generation keeps it, a Shared member's record keeps the doubt about that
//! member, and both go with the proof of the end. An output keeps none and
//! reads the doubts of the processes that hold it.
use super::*;
use wlr_control::protocol::Problem;

/// The end of a process is not proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Doubt {
    pub(super) problem: Problem,
    /// The manager revision at which the doubt arose. A command accepted
    /// later knew of it: that command waits for the end, it needs no
    /// `recover` (decision `groups/new-intent-clears-recovery`).
    pub(super) revision: u64,
}

impl Doubt {
    pub(super) fn new(code: ProblemCode, reason: &str, revision: u64) -> Self {
        Self {
            problem: crate::manager::problem(code, reason),
            revision,
        }
    }

    /// Whether the change accepted at `owed` is newer than the doubt.
    pub(super) fn answered_by(&self, owed: Option<u64>) -> bool {
        owed.is_some_and(|accepted| accepted > self.revision)
    }
}

/// What still holds an output next to the process that shows it.
#[derive(Debug, Clone)]
pub(super) enum Holder {
    /// A generation: an independent process, its sound, or a Shared root.
    Process(u64),
    /// The member on `output` of the Shared root `root`.
    Member { output: String, root: u64 },
}

impl Server {
    /// The end of generation `request` is in doubt from now on.
    pub(super) fn doubt_end(&mut self, request: u64, code: ProblemCode, reason: &str) {
        self.recovery
            .doubt_end(request, Doubt::new(code, reason, self.revision));
        self.store_owed = true;
    }

    /// `worker` ended or will end without proof: it confirmed no cleanup, and
    /// nothing else will tell. A process that lost its display seldom can
    /// confirm it; its scope then proves the end in the bounded retirement.
    pub(super) fn leaves_doubt(&self, worker: &Worker) -> bool {
        worker.clean != Some(true)
            && !(worker.compositor_lost && self.recovery.proves_extinction(worker.ticket))
    }

    /// Every one of `holders` outlived its deadline.
    pub(super) fn doubt_holders(&mut self, holders: Vec<Holder>, reason: &str) {
        for holder in holders {
            match holder {
                Holder::Process(request) => {
                    self.doubt_end(request, ProblemCode::CleanupUnconfirmed, reason);
                }
                Holder::Member { output, root } => {
                    let doubt = Doubt::new(ProblemCode::CleanupUnconfirmed, reason, self.revision);
                    self.doubt_member(&output, root, &doubt);
                }
            }
        }
    }

    /// Doubts about the processes that hold `name`, whether or not a later
    /// command answered them.
    fn doubts<'a>(&'a self, name: &'a str) -> Vec<&'a Doubt> {
        let mut doubts: Vec<_> = self
            .previous_doubts
            .get(name)
            .into_iter()
            .chain(
                self.independent_resource_generations(name)
                    .filter_map(|request| self.recovery.doubt(request)),
            )
            .chain(self.member_doubts(name))
            .collect();
        // Its group shows but waits for what the other outputs still hold. A
        // change that is still waiting has its own deadline for that.
        let joined = (!self.rejections.owes(name)).then(|| self.joined_holders(name));
        for holder in joined.flatten().into_iter().flatten() {
            match holder {
                Holder::Process(request) => doubts.extend(self.recovery.doubt(request)),
                Holder::Member { output, root } => {
                    doubts.extend(self.member_doubt(&output, root));
                }
            }
        }
        doubts
    }

    pub(super) fn has_doubt(&self, name: &str) -> bool {
        !self.doubts(name).is_empty()
    }

    /// The doubt that needs `recover`: none newer command waits for its end.
    pub(super) fn standing_doubt<'a>(&'a self, name: &'a str) -> Option<&'a Doubt> {
        let owed = self.rejections.owed(name);
        self.doubts(name)
            .into_iter()
            .filter(|doubt| !doubt.answered_by(owed))
            .max_by_key(|doubt| doubt.revision)
    }

    /// Why `name` needs `recover`: a process that holds it may not have ended,
    /// or its launches are stopped.
    pub(super) fn recovery_requirement<'a>(&'a self, name: &'a str) -> Option<&'a Problem> {
        self.standing_doubt(name)
            .map(|doubt| &doubt.problem)
            .or_else(|| self.state.outputs.get(name)?.recovery_required.as_ref())
    }

    pub(super) fn output_requires_recovery(&self, name: &str) -> bool {
        self.recovery_requirement(name).is_some()
    }

    /// An accepted command wants `name` shown again: it lifts a stop of its
    /// launches and answers for the processes of the previous service.
    pub(super) fn answer_recovery(&mut self, name: &str) -> Result<()> {
        self.state.recovered(name)?;
        self.store_owed |= self.previous_doubts.remove(name).is_some()
            || self.saved_output_recovery.contains(name);
        Ok(())
    }

    /// The outputs that need `recover` and whose wallpaper `command` names again:
    /// the user's choice answers the requirement as `recover` does, also when
    /// it is the same wallpaper (decision `groups/new-intent-clears-recovery`).
    pub(super) fn chosen_again(&self, command: &ManagerCommand) -> Result<BTreeSet<String>> {
        let ManagerCommand::Apply {
            config,
            origin: ApplyOrigin::Chosen,
            ..
        } = command
        else {
            return Ok(BTreeSet::new());
        };
        Ok(config["assignments"]
            .as_array()
            .context("a chosen assignment is missing")?
            .iter()
            .filter_map(|assignment| assignment["output"].as_str())
            .filter(|name| {
                !self.sound_only_outputs.contains(*name) && self.output_requires_recovery(name)
            })
            .map(str::to_owned)
            .collect())
    }

    /// The launch of `name` gave up waiting for a process to end. That stops
    /// the attempt, not the process: the proof of the end does not bring the
    /// launch back.
    pub(super) fn stop_waiting_launch(&mut self, name: &str, reason: &str) {
        if let Some(output) = self.state.outputs.get_mut(name) {
            output.recovery_required.get_or_insert_with(|| {
                crate::manager::problem(ProblemCode::CleanupUnconfirmed, reason)
            });
            self.store_owed = true;
        }
    }
}
