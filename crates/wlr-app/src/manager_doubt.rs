//! Doubt about the end of a display process (decision
//! `shared/display-lifecycle-unit`). It is a fact of the process: its
//! generation keeps it, a Shared member's record keeps the doubt about that
//! member, and both go with the proof of the end. An output keeps none and
//! reads the doubts of the processes that hold it.
use super::*;
use wlr_control::protocol::Problem;

/// The whole forced retirement of a process. An end that is not proven by then
/// is in doubt, and a launch waits as long once more for a process whose
/// doubtful end the user already answered.
pub(super) const FORCED_RETIREMENT: Duration = WORKER_STOP_GRACE
    .saturating_add(WORKER_KILL_RETRY_DELAY)
    .saturating_add(ESCALATION_REAP);

/// What a doubt means for one output. An output the doubt does not name has
/// not met it yet: a deadline of its own still runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asks {
    /// It needs `recover`.
    Recover,
    /// An accepted `recover`, another wallpaper or the same one chosen again
    /// answered: from then on the output only waits for the end, however the
    /// command itself ends (decision `groups/new-intent-clears-recovery`). A
    /// wait that runs out asks again.
    Nothing,
}

/// The end of a process is not proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Doubt {
    pub(super) problem: Problem,
    asks: BTreeMap<String, Asks>,
    /// When a launch that waits for this end gives up; armed by the wait.
    wait_ends: Option<Instant>,
}

impl Doubt {
    /// A doubt that nothing needs `recover` for yet.
    pub(super) fn new(code: ProblemCode, reason: &str) -> Self {
        Self {
            problem: crate::manager::problem(code, reason),
            asks: BTreeMap::new(),
            wait_ends: None,
        }
    }

    /// A doubt read from the Store: nobody has answered it.
    pub(super) fn saved(problem: Problem, output: &str) -> Self {
        Self {
            problem,
            asks: [(output.to_owned(), Asks::Recover)].into(),
            wait_ends: None,
        }
    }

    pub(super) fn needed_by(mut self, output: &str) -> Self {
        self.need(output);
        self
    }

    pub(super) fn need(&mut self, output: &str) {
        self.asks.insert(output.to_owned(), Asks::Recover);
        self.wait_ends = None;
    }

    /// A command of `output` answers, if the doubt is about its own process
    /// or already asked it.
    pub(super) fn answer(&mut self, output: &str, own: bool) {
        if own || self.asks.contains_key(output) {
            self.asks.insert(output.to_owned(), Asks::Nothing);
            self.wait_ends = None;
        }
    }

    pub(super) fn answered_for(&self, output: &str) -> bool {
        self.asks.get(output) == Some(&Asks::Nothing)
    }

    pub(super) fn stands_for(&self, output: &str) -> bool {
        self.asks.get(output) == Some(&Asks::Recover)
    }

    pub(super) fn wait_ends(&self) -> Option<Instant> {
        self.wait_ends
    }

    /// Records `doubt` in `slot`. A process has one doubt: what it reports
    /// later explains the one it has, and an answer to it stays.
    pub(super) fn raise(slot: &mut Option<Self>, doubt: Self) {
        match slot {
            Some(held) => held.problem = doubt.problem,
            None => *slot = Some(doubt),
        }
    }

    /// One pass over the wait of `output` for this end. `true`: it ran out,
    /// and `output` needs `recover` again.
    pub(super) fn wait_ran_out(&mut self, output: &str, waiting: bool, now: Instant) -> bool {
        if !waiting || self.stands_for(output) {
            self.wait_ends = None;
            return false;
        }
        let ends = *self.wait_ends.get_or_insert(now + FORCED_RETIREMENT);
        if now < ends {
            return false;
        }
        self.need(output);
        true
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
    /// The end of generation `request` is in doubt from now on, and its output
    /// needs `recover`.
    pub(super) fn doubt_end(&mut self, request: u64, code: ProblemCode, reason: &str) {
        self.recovery
            .doubt_own_end(request, Doubt::new(code, reason));
        self.store_owed = true;
    }

    /// `worker` ended or will end without proof: it confirmed no cleanup, and
    /// nothing else will tell. A scope tells: its generation raises the doubt
    /// itself, if the scope is not empty at the deadline.
    pub(super) fn leaves_doubt(&self, worker: &Worker) -> bool {
        worker.clean != Some(true) && !self.recovery.proves_extinction(worker.ticket)
    }

    /// Every one of `holders` outlived the deadline of what `name` shows.
    pub(super) fn doubt_holders(&mut self, name: &str, holders: Vec<Holder>, reason: &str) {
        let doubt = Doubt::new(ProblemCode::CleanupUnconfirmed, reason);
        for holder in holders {
            let slot = match holder {
                Holder::Process(request) => self.recovery.doubt_slot(request),
                Holder::Member { output, root } => self.member_doubt_slot(&output, root),
            };
            if let Some(slot) = slot {
                Doubt::raise(slot, doubt.clone());
                slot.as_mut().expect("just raised").need(name);
            }
        }
        self.store_owed = true;
    }

    /// The doubt that needs `recover` for `name`.
    pub(super) fn standing_doubt(&self, name: &str) -> Option<&Doubt> {
        self.previous_doubts
            .get(name)
            .into_iter()
            .chain(self.recovery.doubts())
            .chain(self.member_doubts())
            .filter(|doubt| doubt.stands_for(name))
            .last()
    }

    /// Why `name` needs `recover`, or cannot start yet: processes of the
    /// previous manager may run, a process that holds it may not have ended,
    /// or its launches are stopped.
    pub(super) fn recovery_requirement(&self, name: &str) -> Option<&Problem> {
        self.previous
            .as_ref()
            .map(previous::Previous::problem)
            .or_else(|| self.standing_doubt(name).map(|doubt| &doubt.problem))
            .or_else(|| self.launch_stop(name))
    }

    pub(super) fn output_requires_recovery(&self, name: &str) -> bool {
        self.recovery_requirement(name).is_some()
    }

    /// `name` shows nothing and the manager starts its wallpaper again by
    /// itself. A doubt about the process that ended is the user's to answer.
    pub(super) fn waits_for_restart(&self, name: &str) -> bool {
        let restarts = self
            .attempts
            .get(name)
            .is_some_and(|attempts| attempts.failures().0 > 0 || attempts.retry_armed());
        (self.restart_pending(name)
            || self.waited_peer(name).is_some()
            || (restarts && self.launch_owed_for(name)))
            && self.owners(name).showing.is_none()
            && self.standing_doubt(name).is_none()
    }

    /// An accepted command answers the doubts of `name`, whatever becomes of
    /// that command.
    pub(super) fn answer_doubts(&mut self, name: &str) {
        self.store_owed |= self.standing_doubt(name).is_some();
        self.previous_doubts.remove(name);
        self.recovery.answer_doubts(name);
        for (output, doubt) in self.member_doubts_mut() {
            doubt.answer(name, output == name);
        }
    }

    /// [`Self::answer_doubts`], and the output takes a wallpaper again. A stop
    /// of its launches is the matter of [`Self::follow_command`].
    pub(super) fn answer_recovery(&mut self, name: &str) {
        if self.output_requires_recovery(name) && !self.shows_undisturbed(name) {
            self.state.recovered(name);
        }
        self.answer_doubts(name);
    }

    /// `recover` of `name`: [`Self::answer_recovery`], and its launches are no
    /// longer stopped.
    pub(super) fn recover_output(&mut self, name: &str) {
        self.answer_recovery(name);
        if self.launch_stop(name).is_some()
            && let Some(wanted) = self.desired.get(name)
            && let Some(attempts) = self.attempts.get_mut(name)
        {
            attempts.choose(super::topology_refusals::refusal_key(wanted));
            self.store_owed = true;
        }
    }

    /// An accepted change of `name`, or a launch for it, is on its way.
    pub(super) fn output_waits(&self, name: &str) -> bool {
        self.launch_owed_for(name) || self.rejections.owes(name)
    }

    /// Bounds the wait for a doubtful end that nothing else bounds: a
    /// superseded candidate and a retiring Shared root have their own first
    /// deadline. What waited gives up, and the output needs `recover` again.
    pub(super) fn expire_doubt_waits(&mut self, now: Instant) {
        let mut bounded: BTreeSet<u64> = self
            .candidates
            .values()
            .chain(&self.quarantine)
            .filter(|worker| worker.superseded() && worker.deadline.is_some())
            .map(|worker| worker.ticket.request)
            .collect();
        bounded.extend(
            self.recovery
                .doubted()
                .filter(|(request, _)| self.recovery.unprovable(*request))
                .map(|(request, _)| request),
        );
        let doubted: BTreeSet<String> = self
            .recovery
            .doubted()
            .map(|(_, output)| output.to_owned())
            .chain(self.overdue_members().map(str::to_owned))
            .collect();
        let waiting: BTreeSet<String> = doubted
            .into_iter()
            .filter(|name| self.output_waits(name))
            .collect();
        let mut ran_out = self.recovery.expire_waits(&waiting, &bounded, now);
        ran_out.extend(self.expire_member_waits(&waiting, now));
        for (name, reason) in ran_out {
            self.store_owed = true;
            self.fail_waiting(&name, &reason);
        }
    }

    /// The outputs that need `recover` and whose wallpaper `command` names again:
    /// the user's choice answers the requirement as `recover` does, also when
    /// it is the same wallpaper (decision `groups/new-intent-clears-recovery`).
    pub(super) fn chosen_again(&self, command: &ManagerCommand) -> Result<BTreeSet<String>> {
        let ManagerCommand::Apply {
            config,
            origin,
            chosen,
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
            .filter(|name| *origin == ApplyOrigin::Chosen || chosen.contains(*name))
            .filter(|name| {
                !self.sound_only_outputs.contains(*name) && self.output_requires_recovery(name)
            })
            .map(str::to_owned)
            .collect())
    }
}
