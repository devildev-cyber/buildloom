//! The coordinator: runs a [`BuildPlan`] with at most `jobs` tasks at a
//! time, decides which actions must run, owns every write to the state
//! database, applies the failure policy, and handles interrupts.
//!
//! Each action goes through two tasks. **Evaluate** observes its inputs,
//! tool and outputs on a worker thread; the coordinator then reads the
//! record and decides. An up-to-date action is final at once. An action
//! that must run has its invalidation committed durably by the coordinator
//! before **Execute** is started (ARCHITECTURE.md §10.2).
//!
//! Task completions and interrupts arrive on one channel, so they are
//! handled in the order they happened.
//!
//! **Completion boundary.** An action's outcome is decided when the
//! coordinator processes its completion message, not when the task
//! finishes. Once cancellation has taken effect (an interrupt or an
//! infrastructure abort was processed), every completion processed later
//! is `Cancelled`, even if the task verified its outputs, and those outputs
//! are discarded. The record is committed only after that check, and
//! dependents are released only after the commit succeeds.

pub mod plan;
pub mod task;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::decide::{self, Facts, InputFact, InputSource, ProducerState, Reason};
use crate::exec::{CancelToken, LeaderExit};
use crate::fingerprint::{Fingerprint, GeneratedState};
use crate::manifest::ActionId;
use crate::path::WorkspacePath;
use crate::state::{Record, Store, StoreError};

pub use plan::{BuildPlan, PlanInput, PreparedAction, Program, ToolProblem};
pub use task::{
    ActionFailure, ActionStatus, Observation, TaskContext, TaskResult, discard_outputs,
    evaluate_action, observe_action, run_action,
};

/// Runs the tasks of plan actions. Implemented over real files and
/// processes by [`ProcessWorker`]; tests substitute their own.
pub trait Worker: Sync {
    /// Observes action `i` once all its predecessors are final.
    fn evaluate(&self, i: usize) -> Result<Observation, ActionFailure>;
    /// Executes action `i`; `before` is the observation it was decided on.
    fn execute(&self, i: usize, before: &Observation) -> TaskResult;
    /// Discards the outputs of action `i`; returns problems to report.
    fn discard(&self, i: usize) -> Vec<String>;
}

/// The [`Worker`] that observes real files and runs real processes.
pub struct ProcessWorker<'a> {
    pub plan: &'a BuildPlan,
    pub ctx: TaskContext<'a>,
}

impl Worker for ProcessWorker<'_> {
    fn evaluate(&self, i: usize) -> Result<Observation, ActionFailure> {
        evaluate_action(&self.ctx, &self.plan.actions[i])
    }

    fn execute(&self, i: usize, before: &Observation) -> TaskResult {
        run_action(&self.ctx, &self.plan.actions[i], before)
    }

    fn discard(&self, i: usize) -> Vec<String> {
        discard_outputs(self.ctx.root, &self.plan.actions[i])
    }
}

/// The state database as the coordinator uses it. Implemented by
/// [`Store`]; tests substitute their own to inject failures.
pub trait Ledger {
    fn record(&self, action: &ActionId) -> Result<Option<Record>, StoreError>;
    fn invalidate(
        &mut self,
        action: &ActionId,
        outputs: &[WorkspacePath],
        reasons: &[String],
    ) -> Result<(), StoreError>;
    fn commit_record(
        &mut self,
        action: &ActionId,
        record: &Record,
        reasons: &[String],
    ) -> Result<(), StoreError>;
    fn set_outcome(
        &mut self,
        action: &ActionId,
        outcome: &str,
        reasons: &[String],
        exit_status: Option<i32>,
        signal: Option<i32>,
    ) -> Result<(), StoreError>;
}

impl Ledger for Store {
    fn record(&self, action: &ActionId) -> Result<Option<Record>, StoreError> {
        Store::record(self, action)
    }

    fn invalidate(
        &mut self,
        action: &ActionId,
        outputs: &[WorkspacePath],
        reasons: &[String],
    ) -> Result<(), StoreError> {
        Store::invalidate(self, action, outputs, reasons)
    }

    fn commit_record(
        &mut self,
        action: &ActionId,
        record: &Record,
        reasons: &[String],
    ) -> Result<(), StoreError> {
        Store::commit_record(self, action, record, reasons)
    }

    fn set_outcome(
        &mut self,
        action: &ActionId,
        outcome: &str,
        reasons: &[String],
        exit_status: Option<i32>,
        signal: Option<i32>,
    ) -> Result<(), StoreError> {
        Store::set_outcome(self, action, outcome, reasons, exit_status, signal)
    }
}

/// Messages to the coordinator.
#[derive(Debug)]
pub enum Event {
    Evaluated(usize, Result<Box<Observation>, ActionFailure>),
    Finished(usize, TaskResult),
    /// SIGINT or SIGTERM (the signal number).
    Interrupt(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildOptions {
    pub jobs: usize,
    pub keep_going: bool,
}

/// Progress callbacks, called on the coordinator thread.
pub trait Reporter {
    /// Action `action` must run, for `reasons`; it is about to execute.
    fn started(&mut self, action: &PreparedAction, reasons: &[String]);
    /// Action `action` is final. `result.reasons` holds why it ran, or the
    /// notes of an up-to-date action.
    fn finished(&mut self, action: &PreparedAction, result: &TaskResult, done: usize, total: usize);
    fn interrupted(&mut self, signal: i32, forced: bool);
}

#[derive(Debug, Clone)]
pub struct BuildReport {
    /// Final status of every plan action, by plan index.
    pub statuses: Vec<ActionStatus>,
    /// Plan indices in the order their tasks finished.
    pub completion_order: Vec<usize>,
    /// The first interrupt received.
    pub interrupted: Option<i32>,
    /// An infrastructure failure stopped the build.
    pub aborted: bool,
    /// Infrastructure errors not attached to an action's result.
    pub errors: Vec<String>,
}

impl BuildReport {
    pub fn count(&self, pred: impl Fn(&ActionStatus) -> bool) -> usize {
        self.statuses.iter().filter(|s| pred(s)).count()
    }

    pub fn succeeded(&self) -> bool {
        self.interrupted.is_none()
            && !self.aborted
            && self.statuses.iter().all(ActionStatus::is_success)
    }

    pub fn exit_code(&self) -> i32 {
        match self.interrupted {
            Some(libc::SIGTERM) => crate::exit_code::TERMINATED,
            Some(_) => crate::exit_code::INTERRUPTED,
            None if self.succeeded() => crate::exit_code::SUCCESS,
            None => crate::exit_code::BUILD_FAILED,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Waiting(usize),
    Ready,
    Evaluating,
    /// Invalidation committed; Execute queued or running.
    Running,
    Done(ActionStatus),
}

/// The inputs of plan action `i` as decision facts. `producer_state` gives
/// the state of each generated input's producer by plan index.
pub fn input_facts(
    plan: &BuildPlan,
    i: usize,
    observation: &Observation,
    producer_state: impl Fn(usize) -> ProducerState,
) -> Vec<InputFact> {
    plan.actions[i]
        .inputs
        .iter()
        .zip(&observation.inputs)
        .map(|(input, (path, observed))| InputFact {
            path: path.to_string(),
            source: match input.producer {
                None => InputSource::Source,
                Some(p) => InputSource::Generated {
                    producer: plan.actions[p].id.clone(),
                    state: producer_state(p),
                },
            },
            observed: observed.map(|o| o.fingerprint),
        })
        .collect()
}

/// The outputs of an observation as decision facts.
pub fn output_facts(observation: &Observation) -> Vec<(String, GeneratedState)> {
    observation
        .outputs
        .iter()
        .map(|(path, state)| (path.to_string(), *state))
        .collect()
}

/// The external tool of an observation as (canonical path, fingerprint).
pub fn tool_fact(observation: &Observation) -> Option<(String, Fingerprint)> {
    observation.tool.as_ref().map(|t| {
        let path = t
            .path
            .to_str()
            .expect("resolution rejects non-UTF-8 tool paths");
        (path.to_owned(), t.fingerprint)
    })
}

/// Decides action `i` of `plan` from `observation` and `record`.
pub fn decide_action(
    plan: &BuildPlan,
    i: usize,
    observation: &Observation,
    record: Option<&Record>,
    producer_state: impl Fn(usize) -> ProducerState,
) -> decide::Decision {
    let action = &plan.actions[i];
    let inputs = input_facts(plan, i, observation, producer_state);
    let outputs = output_facts(observation);
    let tool = tool_fact(observation);
    decide::decide(
        &Facts {
            key: action.key,
            definition: &action.definition,
            always_run: action.always_run,
            forced: action.forced,
            inputs: &inputs,
            tool: tool.as_ref().map(|(p, f)| (p.as_str(), *f)),
            outputs: &outputs,
        },
        record,
    )
}

/// Runs `plan`. `events` must be the receiving end of the channel whose
/// senders are `sender` (used by tasks) and the interrupt forwarder.
#[allow(clippy::too_many_arguments)]
pub fn run(
    plan: &BuildPlan,
    worker: &dyn Worker,
    ledger: &mut dyn Ledger,
    cancel: &CancelToken,
    options: BuildOptions,
    sender: &Sender<Event>,
    events: &Receiver<Event>,
    reporter: &mut dyn Reporter,
) -> BuildReport {
    let mut coordinator = Coordinator {
        plan,
        worker,
        ledger,
        cancel,
        options,
        states: plan
            .dependencies
            .iter()
            .map(|deps| State::Waiting(deps.len()))
            .collect(),
        ready: BinaryHeap::new(),
        execute: Vec::new(),
        observations: vec![None; plan.len()],
        reasons: vec![Vec::new(); plan.len()],
        running: 0,
        stop_new: false,
        completion_order: Vec::new(),
        interrupted: None,
        aborted: false,
        errors: Vec::new(),
    };
    for i in 0..plan.len() {
        if coordinator.states[i] == State::Waiting(0) {
            coordinator.make_ready(i);
        }
    }
    std::thread::scope(|scope| {
        loop {
            // Execute tasks take over the slot of the evaluation that
            // decided them, so they start first and never exceed `jobs`.
            for i in std::mem::take(&mut coordinator.execute) {
                let before = coordinator.observations[i]
                    .clone()
                    .expect("an action is executed only after evaluation");
                coordinator.running += 1;
                let sender = sender.clone();
                scope.spawn(move || {
                    let result = worker.execute(i, &before);
                    // The coordinator outlives every task, so this cannot
                    // fail; ignore it rather than panic in a worker.
                    let _ = sender.send(Event::Finished(i, result));
                });
            }
            while !coordinator.stop_new
                && coordinator.running < options.jobs.max(1)
                && let Some((_, _, i)) = coordinator.ready.pop()
            {
                coordinator.states[i] = State::Evaluating;
                coordinator.running += 1;
                let sender = sender.clone();
                scope.spawn(move || {
                    let observation = worker.evaluate(i).map(Box::new);
                    let _ = sender.send(Event::Evaluated(i, observation));
                });
            }
            if coordinator.running == 0 {
                break;
            }
            let Ok(event) = events.recv() else { break };
            coordinator.handle(event, reporter);
            while let Ok(event) = events.try_recv() {
                coordinator.handle(event, reporter);
            }
        }
    });
    // An interrupt that arrived after the last task still counts.
    while let Ok(event) = events.try_recv() {
        coordinator.handle(event, reporter);
    }
    coordinator.finish()
}

struct Coordinator<'a> {
    plan: &'a BuildPlan,
    worker: &'a dyn Worker,
    ledger: &'a mut dyn Ledger,
    cancel: &'a CancelToken,
    options: BuildOptions,
    states: Vec<State>,
    ready: BinaryHeap<(u32, Reverse<String>, usize)>,
    /// Actions whose invalidation is committed, waiting to be executed.
    execute: Vec<usize>,
    /// The observation each action was decided on.
    observations: Vec<Option<Observation>>,
    /// Why each action ran, or the notes of an up-to-date action.
    reasons: Vec<Vec<String>>,
    running: usize,
    stop_new: bool,
    completion_order: Vec<usize>,
    interrupted: Option<i32>,
    aborted: bool,
    errors: Vec<String>,
}

impl Coordinator<'_> {
    fn make_ready(&mut self, i: usize) {
        self.states[i] = State::Ready;
        let id = self.plan.actions[i].id.as_str().to_owned();
        self.ready.push((self.plan.priority[i], Reverse(id), i));
    }

    fn handle(&mut self, event: Event, reporter: &mut dyn Reporter) {
        match event {
            Event::Evaluated(i, observation) => {
                self.running -= 1;
                self.evaluated(i, observation.map(|o| *o), reporter);
            }
            Event::Finished(i, result) => {
                self.running -= 1;
                self.completion_order.push(i);
                self.finished(i, result, reporter);
            }
            Event::Interrupt(signal) => {
                let forced = self.interrupted.is_some();
                if forced {
                    self.cancel.force();
                } else {
                    self.interrupted = Some(signal);
                    self.stop_new = true;
                    self.cancel.cancel();
                }
                reporter.interrupted(signal, forced);
            }
        }
    }

    /// Cancellation has taken effect: no completion processed from now on
    /// can succeed, and nothing new is started.
    fn cancelling(&self) -> bool {
        self.interrupted.is_some() || self.aborted
    }

    fn abort(&mut self) {
        self.aborted = true;
        self.stop_new = true;
        self.cancel.cancel();
    }

    fn evaluated(
        &mut self,
        i: usize,
        observation: Result<Observation, ActionFailure>,
        reporter: &mut dyn Reporter,
    ) {
        if self.cancelling() {
            // Nothing was written or changed for this action.
            self.states[i] = State::Done(ActionStatus::NotStarted);
            return;
        }
        let action = &self.plan.actions[i];
        let observation = match observation {
            Ok(observation) => observation,
            Err(failure) => {
                let result = TaskResult::new(ActionStatus::Failed(failure));
                return self.finished(i, result, reporter);
            }
        };
        let record = match self.ledger.record(&action.id) {
            Ok(record) => record,
            Err(e) => {
                let result = TaskResult::new(ActionStatus::Failed(ActionFailure::Infrastructure(
                    e.to_string(),
                )));
                return self.finished(i, result, reporter);
            }
        };
        // During a build every producer is final when its consumers are
        // evaluated.
        let decision = decide_action(self.plan, i, &observation, record.as_ref(), |_| {
            ProducerState::Final
        });
        debug_assert!(decision.pending.is_empty());
        if decision.reasons.is_empty() {
            let mut result = TaskResult::new(ActionStatus::UpToDate);
            result.reasons = self.skip_notes(i);
            return self.finished(i, result, reporter);
        }
        if self.stop_new {
            // Stop on failure: nothing new starts executing. Its state and
            // record are untouched.
            self.states[i] = State::Done(ActionStatus::NotStarted);
            return;
        }
        let reasons: Vec<String> = decision.reasons.iter().map(Reason::to_string).collect();
        // Step 2: durable before the action is spawned (I4).
        if let Err(e) = self
            .ledger
            .invalidate(&action.id, &action.outputs, &reasons)
        {
            let mut result = TaskResult::new(ActionStatus::Failed(ActionFailure::Infrastructure(
                format!("cannot invalidate the record: {e}"),
            )));
            result.reasons = reasons;
            return self.finished(i, result, reporter);
        }
        reporter.started(action, &reasons);
        self.reasons[i] = reasons;
        self.observations[i] = Some(observation);
        self.states[i] = State::Running;
        self.execute.push(i);
    }

    /// Notes for an up-to-date action whose generated inputs were rewritten
    /// in this build with the contents it was built from (early cutoff).
    fn skip_notes(&self, i: usize) -> Vec<String> {
        self.plan.actions[i]
            .inputs
            .iter()
            .filter_map(|input| {
                let p = input.producer?;
                (self.states[p] == State::Done(ActionStatus::Succeeded)).then(|| {
                    format!(
                        "{} regenerated identically by {}; skipped",
                        input.path, self.plan.actions[p].id
                    )
                })
            })
            .collect()
    }

    fn finished(&mut self, i: usize, mut result: TaskResult, reporter: &mut dyn Reporter) {
        let plan = self.plan;
        let action = &plan.actions[i];
        if result.reasons.is_empty() {
            result.reasons = std::mem::take(&mut self.reasons[i]);
        }
        // The completion boundary (§12.3).
        if result.status == ActionStatus::Succeeded && self.cancelling() {
            result.status = ActionStatus::Cancelled;
            result
                .notes
                .push("completed after cancellation began; outputs discarded".to_owned());
            result.notes.extend(self.worker.discard(i));
        }
        let written = match &result.status {
            ActionStatus::Succeeded if !action.always_run => {
                let record = self.record_of(i, &result);
                // Step 10: on failure the outputs stay unrecorded; the next
                // build finds no record and runs the action again.
                self.ledger
                    .commit_record(&action.id, &record, &result.reasons)
                    .map_err(|e| format!("cannot commit the record: {e}"))
            }
            status => {
                let (exit, signal) = match result.exit {
                    Some(LeaderExit::Code(code)) => (Some(code), None),
                    Some(LeaderExit::Signal(signal)) => (None, Some(signal)),
                    None => (None, None),
                };
                let mut reasons = result.reasons.clone();
                if let ActionStatus::Failed(failure) = status {
                    reasons.push(failure.to_string());
                }
                reasons.extend(result.notes.iter().cloned());
                self.ledger
                    .set_outcome(&action.id, status.outcome_name(), &reasons, exit, signal)
                    .map_err(|e| format!("cannot record the outcome: {e}"))
            }
        };
        if let Err(message) = written {
            if result.status.is_success() {
                result.status = ActionStatus::Failed(ActionFailure::Infrastructure(message));
            } else {
                result.infrastructure.push(message);
            }
        }
        if result.aborts_build() {
            self.abort();
        }
        match &result.status {
            // Only now, with the record committed, are consumers released.
            status if status.is_success() => {
                for &next in &plan.dependents[i] {
                    if let State::Waiting(n) = &mut self.states[next] {
                        *n -= 1;
                        if *n == 0 {
                            self.make_ready(next);
                        }
                    }
                }
            }
            ActionStatus::Failed(_) => {
                self.skip_dependents(i);
                if !self.options.keep_going {
                    self.stop_new = true;
                }
            }
            _ => {}
        }
        self.observations[i] = None;
        self.states[i] = State::Done(result.status.clone());
        let done = self
            .states
            .iter()
            .filter(|s| matches!(s, State::Done(_)))
            .count();
        reporter.finished(action, &result, done, plan.len());
    }

    fn record_of(&self, i: usize, result: &TaskResult) -> Record {
        let action = &self.plan.actions[i];
        let observation = self.observations[i]
            .as_ref()
            .expect("an executed action was evaluated");
        Record {
            key: action.key,
            definition: action.definition.clone(),
            // The observation taken before execution (§9.4).
            inputs: observation
                .inputs
                .iter()
                .filter_map(|(path, o)| Some((path.to_string(), o.as_ref()?.fingerprint)))
                .collect(),
            tool: tool_fact(observation),
            outputs: result
                .outputs
                .iter()
                .map(|(path, f)| (path.to_string(), *f))
                .collect(),
            finished_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
            duration_ms: result.duration.as_millis() as i64,
        }
    }

    /// Marks every transitive successor of `i` (data and order) skipped.
    fn skip_dependents(&mut self, i: usize) {
        let mut stack = self.plan.dependents[i].clone();
        while let Some(next) = stack.pop() {
            if matches!(self.states[next], State::Waiting(_) | State::Ready) {
                self.states[next] = State::Done(ActionStatus::Skipped);
                stack.extend(self.plan.dependents[next].iter().copied());
            }
        }
        // Skipped actions may still sit in the ready queue.
        let states = &self.states;
        self.ready.retain(|(_, _, j)| states[*j] == State::Ready);
    }

    fn finish(mut self) -> BuildReport {
        let statuses: Vec<ActionStatus> = std::mem::take(&mut self.states)
            .into_iter()
            .map(|state| match state {
                State::Done(status) => status,
                _ => ActionStatus::NotStarted,
            })
            .collect();
        // Actions that never ran still get this build's outcome.
        for (i, status) in statuses.iter().enumerate() {
            if !matches!(status, ActionStatus::Skipped | ActionStatus::NotStarted) {
                continue;
            }
            let reasons = match status {
                ActionStatus::Skipped => vec!["a predecessor failed".to_owned()],
                _ => Vec::new(),
            };
            let id = &self.plan.actions[i].id;
            if let Err(e) = self
                .ledger
                .set_outcome(id, status.outcome_name(), &reasons, None, None)
            {
                self.errors
                    .push(format!("{id}: cannot record the outcome: {e}"));
                self.aborted = true;
                break;
            }
        }
        BuildReport {
            statuses,
            completion_order: self.completion_order,
            interrupted: self.interrupted,
            aborted: self.aborted,
            errors: self.errors,
        }
    }
}
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::identity::Definition;

    /// Stamped actions `names` (so each is recorded), with dependencies
    /// given as (dependent, predecessor) pairs of plan indices.
    fn plan(names: &[&str], edges: &[(usize, usize)]) -> BuildPlan {
        let mut dependencies = vec![Vec::new(); names.len()];
        let mut dependents = vec![Vec::new(); names.len()];
        for &(i, d) in edges {
            dependencies[i].push(d);
            dependents[d].push(i);
        }
        BuildPlan {
            actions: names
                .iter()
                .map(|name| {
                    let definition = Definition {
                        argv: vec!["true".to_owned(), (*name).to_owned()],
                        env: BTreeMap::new(),
                        cwd: ".".to_owned(),
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        stamp: true,
                    };
                    PreparedAction {
                        id: ActionId::new(*name),
                        program: Program::Resolved("/bin/true".into()),
                        tool: None,
                        argv: definition.argv.clone(),
                        env: Vec::new(),
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        key: definition.key(),
                        definition,
                        always_run: false,
                        forced: false,
                    }
                })
                .collect(),
            dependencies,
            dependents,
            priority: vec![1; names.len()],
        }
    }

    fn result(status: ActionStatus) -> TaskResult {
        TaskResult::new(status)
    }

    fn empty() -> Observation {
        Observation {
            inputs: Vec::new(),
            tool: None,
            outputs: Vec::new(),
        }
    }

    /// Each action blocks until the test releases it with a result, and
    /// announces when it has started.
    struct GatedWorker {
        started: Mutex<Sender<usize>>,
        gates: Mutex<HashMap<usize, Receiver<TaskResult>>>,
        discarded: Mutex<Vec<usize>>,
        executed: Mutex<Vec<usize>>,
        /// Evaluations that wait for the test.
        evaluation_gates: Mutex<HashMap<usize, Receiver<()>>>,
    }

    impl Worker for GatedWorker {
        fn evaluate(&self, i: usize) -> Result<Observation, ActionFailure> {
            let gate = self.evaluation_gates.lock().unwrap().remove(&i);
            if let Some(gate) = gate {
                gate.recv().unwrap();
            }
            Ok(empty())
        }

        fn execute(&self, i: usize, _: &Observation) -> TaskResult {
            self.executed.lock().unwrap().push(i);
            let gate = self.gates.lock().unwrap().remove(&i).unwrap();
            self.started.lock().unwrap().send(i).unwrap();
            gate.recv().unwrap()
        }

        fn discard(&self, i: usize) -> Vec<String> {
            self.discarded.lock().unwrap().push(i);
            Vec::new()
        }
    }

    /// Writes nothing; logs every write, in order, and fails the ones the
    /// test names.
    #[derive(Default)]
    struct FakeLedger {
        records: HashMap<String, Record>,
        log: Vec<String>,
        fail: Vec<String>,
    }

    impl FakeLedger {
        fn write(&mut self, entry: String) -> Result<(), StoreError> {
            let failed = self.fail.contains(&entry);
            self.log.push(entry);
            if failed {
                Err(StoreError::Corrupt {
                    action: "test".into(),
                    message: "injected failure".into(),
                })
            } else {
                Ok(())
            }
        }
    }

    impl Ledger for FakeLedger {
        fn record(&self, action: &ActionId) -> Result<Option<Record>, StoreError> {
            Ok(self.records.get(action.as_str()).cloned())
        }

        fn invalidate(
            &mut self,
            action: &ActionId,
            _: &[WorkspacePath],
            _: &[String],
        ) -> Result<(), StoreError> {
            self.records.remove(action.as_str());
            self.write(format!("invalidate {action}"))
        }

        fn commit_record(
            &mut self,
            action: &ActionId,
            record: &Record,
            _: &[String],
        ) -> Result<(), StoreError> {
            self.write(format!("commit {action}"))?;
            self.records.insert(action.to_string(), record.clone());
            Ok(())
        }

        fn set_outcome(
            &mut self,
            action: &ActionId,
            outcome: &str,
            _: &[String],
            _: Option<i32>,
            _: Option<i32>,
        ) -> Result<(), StoreError> {
            self.write(format!("{outcome} {action}"))
        }
    }

    /// Reports each processed completion by action name.
    struct Notify(Sender<String>);
    impl Reporter for Notify {
        fn started(&mut self, _: &PreparedAction, _: &[String]) {}
        fn finished(&mut self, action: &PreparedAction, _: &TaskResult, _: usize, _: usize) {
            let _ = self.0.send(action.id.to_string());
        }
        fn interrupted(&mut self, _: i32, _: bool) {}
    }

    struct Harness {
        worker: GatedWorker,
        releases: Vec<Sender<TaskResult>>,
        started: Receiver<usize>,
    }

    fn harness(n: usize) -> Harness {
        let (started_tx, started) = mpsc::channel();
        let mut gates = HashMap::new();
        let mut releases = Vec::new();
        for i in 0..n {
            let (tx, rx) = mpsc::channel();
            gates.insert(i, rx);
            releases.push(tx);
        }
        Harness {
            worker: GatedWorker {
                started: Mutex::new(started_tx),
                gates: Mutex::new(gates),
                discarded: Mutex::new(Vec::new()),
                executed: Mutex::new(Vec::new()),
                evaluation_gates: Mutex::new(HashMap::new()),
            },
            releases,
            started,
        }
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Runs the coordinator on another thread while `script` drives it.
    fn drive(
        plan: &BuildPlan,
        worker: &GatedWorker,
        ledger: &mut FakeLedger,
        options: BuildOptions,
        script: impl FnOnce(&Sender<Event>, &CancelToken, &Receiver<String>),
    ) -> BuildReport {
        let cancel = CancelToken::new().unwrap();
        let (sender, events) = mpsc::channel();
        let (finished_tx, finished) = mpsc::channel();
        let task_sender = sender.clone();
        std::thread::scope(|scope| {
            let cancel_ref = &cancel;
            let coordinator = scope.spawn(move || {
                let mut reporter = Notify(finished_tx);
                run(
                    plan,
                    worker,
                    ledger,
                    cancel_ref,
                    options,
                    &task_sender,
                    &events,
                    &mut reporter,
                )
            });
            script(&sender, &cancel, &finished);
            coordinator.join().unwrap()
        })
    }

    const TWO_JOBS: BuildOptions = BuildOptions {
        jobs: 2,
        keep_going: false,
    };

    // SC14: a success that completes after cancellation took effect is
    // cancelled, its outputs are discarded, and no record is committed.
    #[test]
    fn sc14_success_after_interrupt_is_cancelled_and_discarded() {
        let plan = plan(&["a"], &[]);
        let h = harness(1);
        let mut ledger = FakeLedger::default();
        let report = drive(
            &plan,
            &h.worker,
            &mut ledger,
            TWO_JOBS,
            |sender, cancel, _| {
                assert_eq!(h.started.recv().unwrap(), 0);
                sender.send(Event::Interrupt(libc::SIGINT)).unwrap();
                wait_until(|| cancel.is_cancelled());
                // The task verified its outputs and reports success.
                h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
            },
        );
        assert_eq!(report.statuses, vec![ActionStatus::Cancelled]);
        assert_eq!(*h.worker.discarded.lock().unwrap(), vec![0]);
        assert_eq!(report.exit_code(), 130);
        assert_eq!(ledger.log, ["invalidate a", "cancelled a"]);
        assert!(ledger.records.is_empty());
    }

    // SC14: a completion processed before the interrupt keeps its success
    // and its record.
    #[test]
    fn sc14_success_before_interrupt_stands() {
        let plan = plan(&["a", "b"], &[]);
        let h = harness(2);
        let mut ledger = FakeLedger::default();
        let report = drive(
            &plan,
            &h.worker,
            &mut ledger,
            TWO_JOBS,
            |sender, _, finished| {
                let mut started = vec![h.started.recv().unwrap(), h.started.recv().unwrap()];
                started.sort();
                assert_eq!(started, [0, 1]);
                h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
                // The coordinator has processed a's completion.
                assert_eq!(finished.recv().unwrap(), "a");
                sender.send(Event::Interrupt(libc::SIGTERM)).unwrap();
                h.releases[1].send(result(ActionStatus::Succeeded)).unwrap();
            },
        );
        assert_eq!(
            report.statuses,
            vec![ActionStatus::Succeeded, ActionStatus::Cancelled]
        );
        assert_eq!(*h.worker.discarded.lock().unwrap(), vec![1]);
        assert_eq!(report.exit_code(), 143);
        assert!(ledger.records.contains_key("a"));
        assert!(!ledger.records.contains_key("b"));
    }

    // SC15: an infrastructure failure aborts the build: running siblings are
    // cancelled (even if they then succeed) and nothing new starts.
    #[test]
    fn sc15_infrastructure_failure_cancels_siblings_and_stops() {
        let plan = plan(&["a", "b", "c"], &[]);
        let h = harness(3);
        let mut ledger = FakeLedger::default();
        let keep_going = BuildOptions {
            jobs: 2,
            keep_going: true,
        };
        let report = drive(&plan, &h.worker, &mut ledger, keep_going, |_, cancel, _| {
            let mut started = vec![h.started.recv().unwrap(), h.started.recv().unwrap()];
            started.sort();
            assert_eq!(started, [0, 1]);
            h.releases[0]
                .send(result(ActionStatus::Failed(ActionFailure::Unkillable {
                    pids: vec![42],
                })))
                .unwrap();
            wait_until(|| cancel.is_cancelled());
            h.releases[1].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert!(report.aborted);
        assert_eq!(report.statuses[1], ActionStatus::Cancelled);
        assert_eq!(report.statuses[2], ActionStatus::NotStarted);
        assert_eq!(*h.worker.discarded.lock().unwrap(), vec![1]);
        assert_eq!(report.exit_code(), 1);
    }

    // SC15: a log I/O failure is kept, and aborts, even when the command
    // itself failed.
    #[test]
    fn sc15_log_failure_alongside_command_failure_aborts() {
        let plan = plan(&["a", "b"], &[]);
        let h = harness(2);
        let mut ledger = FakeLedger::default();
        let one_job_keep_going = BuildOptions {
            jobs: 1,
            keep_going: true,
        };
        let report = drive(
            &plan,
            &h.worker,
            &mut ledger,
            one_job_keep_going,
            |_, _, _| {
                assert_eq!(h.started.recv().unwrap(), 0);
                let mut failed = result(ActionStatus::Failed(ActionFailure::Process(
                    crate::exec::ProcessFailure::Exit(1),
                )));
                failed
                    .infrastructure
                    .push(".buildloom/logs/a.log: write: No space left".to_owned());
                h.releases[0].send(failed).unwrap();
            },
        );
        assert!(report.aborted);
        assert!(matches!(report.statuses[0], ActionStatus::Failed(_)));
        assert_eq!(report.statuses[1], ActionStatus::NotStarted);
    }

    #[test]
    fn supervision_errors_are_infrastructure_failures() {
        let failure = ActionFailure::Process(crate::exec::ProcessFailure::Supervision(
            "scan: /proc/7/stat: Permission denied".to_owned(),
        ));
        assert!(failure.is_infrastructure());
        assert!(!ActionFailure::Process(crate::exec::ProcessFailure::Exit(1)).is_infrastructure());
    }

    // The protocol order: invalidation before execution, the record before
    // dependents are evaluated.
    #[test]
    fn is19_records_are_committed_before_dependents_are_released() {
        let plan = plan(&["a", "b"], &[(1, 0)]);
        let h = harness(2);
        let mut ledger = FakeLedger::default();
        let report = drive(&plan, &h.worker, &mut ledger, TWO_JOBS, |_, _, _| {
            assert_eq!(h.started.recv().unwrap(), 0);
            h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
            assert_eq!(h.started.recv().unwrap(), 1);
            h.releases[1].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert!(report.succeeded());
        assert_eq!(
            ledger.log,
            ["invalidate a", "commit a", "invalidate b", "commit b"]
        );
    }

    // A failed invalidation commit: the action is never executed and the
    // build aborts.
    #[test]
    fn is19_invalidation_failure_prevents_execution_and_aborts() {
        let plan = plan(&["a", "b"], &[(1, 0)]);
        let h = harness(2);
        let mut ledger = FakeLedger {
            fail: vec!["invalidate a".into()],
            ..FakeLedger::default()
        };
        let report = drive(&plan, &h.worker, &mut ledger, TWO_JOBS, |_, _, _| {});
        assert!(report.aborted);
        assert!(h.worker.executed.lock().unwrap().is_empty());
        assert!(matches!(
            &report.statuses[0],
            ActionStatus::Failed(ActionFailure::Infrastructure(m)) if m.contains("invalidate")
        ));
        assert_eq!(report.statuses[1], ActionStatus::Skipped);
    }

    // A failed record commit: the action is not a success, its dependents
    // are not released, its outputs are left unrecorded, the build aborts.
    #[test]
    fn is19_record_failure_holds_dependents_and_aborts() {
        let plan = plan(&["a", "b"], &[(1, 0)]);
        let h = harness(2);
        let mut ledger = FakeLedger {
            fail: vec!["commit a".into()],
            ..FakeLedger::default()
        };
        let report = drive(&plan, &h.worker, &mut ledger, TWO_JOBS, |_, _, _| {
            assert_eq!(h.started.recv().unwrap(), 0);
            h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert!(report.aborted);
        assert!(matches!(
            &report.statuses[0],
            ActionStatus::Failed(ActionFailure::Infrastructure(m)) if m.contains("record")
        ));
        assert_eq!(report.statuses[1], ActionStatus::Skipped);
        assert!(h.worker.discarded.lock().unwrap().is_empty());
        assert!(ledger.records.is_empty());
        assert_eq!(*h.worker.executed.lock().unwrap(), vec![0]);
    }

    // An action whose record matches is up to date: it is not executed, and
    // its dependents proceed.
    #[test]
    fn is19_matching_record_is_up_to_date_and_releases_dependents() {
        let plan = plan(&["a", "b"], &[(1, 0)]);
        let h = harness(2);
        let a = &plan.actions[0];
        let mut ledger = FakeLedger::default();
        ledger.records.insert(
            "a".into(),
            Record {
                key: a.key,
                definition: a.definition.clone(),
                inputs: BTreeMap::new(),
                tool: None,
                outputs: BTreeMap::new(),
                finished_at: 0,
                duration_ms: 0,
            },
        );
        let report = drive(&plan, &h.worker, &mut ledger, TWO_JOBS, |_, _, _| {
            assert_eq!(h.started.recv().unwrap(), 1);
            h.releases[1].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert_eq!(
            report.statuses,
            [ActionStatus::UpToDate, ActionStatus::Succeeded]
        );
        assert_eq!(*h.worker.executed.lock().unwrap(), vec![1]);
        assert_eq!(ledger.log, ["up_to_date a", "invalidate b", "commit b"]);
        assert!(report.succeeded());
    }

    // A failed action's dependents are skipped and recorded as such; an
    // independent action still runs with --keep-going.
    #[test]
    fn is19_failure_outcomes_are_written() {
        let plan = plan(&["a", "b", "c"], &[(1, 0)]);
        let h = harness(3);
        let mut ledger = FakeLedger::default();
        let one_job_keep_going = BuildOptions {
            jobs: 1,
            keep_going: true,
        };
        let report = drive(
            &plan,
            &h.worker,
            &mut ledger,
            one_job_keep_going,
            |_, _, _| {
                assert_eq!(h.started.recv().unwrap(), 0);
                h.releases[0]
                    .send(result(ActionStatus::Failed(ActionFailure::Process(
                        crate::exec::ProcessFailure::Exit(2),
                    ))))
                    .unwrap();
                assert_eq!(h.started.recv().unwrap(), 2);
                h.releases[2].send(result(ActionStatus::Succeeded)).unwrap();
            },
        );
        assert_eq!(report.statuses[1], ActionStatus::Skipped);
        assert_eq!(
            ledger.log,
            [
                "invalidate a",
                "failed a",
                "invalidate c",
                "commit c",
                "skipped b"
            ]
        );
    }

    // Stop on failure: an action whose evaluation completes after the
    // failure was processed does not start executing.
    #[test]
    fn is20_evaluation_completed_after_a_failure_does_not_execute() {
        let plan = plan(&["a", "b"], &[]);
        let h = harness(2);
        let (hold_b, b_gate) = mpsc::channel();
        h.worker.evaluation_gates.lock().unwrap().insert(1, b_gate);
        let mut ledger = FakeLedger::default();
        let report = drive(&plan, &h.worker, &mut ledger, TWO_JOBS, |_, _, finished| {
            assert_eq!(h.started.recv().unwrap(), 0);
            h.releases[0]
                .send(result(ActionStatus::Failed(ActionFailure::Process(
                    crate::exec::ProcessFailure::Exit(1),
                ))))
                .unwrap();
            assert_eq!(finished.recv().unwrap(), "a");
            hold_b.send(()).unwrap();
        });
        assert_eq!(report.statuses[1], ActionStatus::NotStarted);
        assert_eq!(*h.worker.executed.lock().unwrap(), vec![0]);
        assert_eq!(ledger.log, ["invalidate a", "failed a", "not_started b"]);
    }
}
