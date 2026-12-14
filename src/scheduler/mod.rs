//! The coordinator: runs a [`BuildPlan`] with at most `jobs` actions at a
//! time, applies the failure policy, and handles interrupts.
//!
//! Task completions and interrupts arrive on one channel, so they are
//! handled in the order they happened. Results are not persisted yet; every
//! action of the plan runs.
//!
//! **Completion boundary.** An action's outcome is decided when the
//! coordinator processes its completion message, not when the task
//! finishes. Once cancellation has taken effect (an interrupt or an
//! infrastructure abort was processed), every completion processed later
//! is `Cancelled`, even if the task verified its outputs, and those outputs
//! are discarded. So nothing can be recorded for an action that was still
//! pending completion when cancellation began.

pub mod plan;
pub mod task;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::mpsc::{Receiver, Sender};

use crate::exec::CancelToken;

pub use plan::{BuildPlan, PreparedAction, Program, ToolProblem};
pub use task::{ActionFailure, ActionStatus, TaskContext, TaskResult, discard_outputs, run_action};

/// Runs the tasks of plan actions. Implemented over real processes by
/// [`ProcessWorker`]; tests substitute their own.
pub trait Worker: Sync {
    /// Executes action `i` to completion.
    fn execute(&self, i: usize) -> TaskResult;
    /// Discards the outputs of action `i`; returns problems to report.
    fn discard(&self, i: usize) -> Vec<String>;
}

/// The [`Worker`] that runs actions as processes.
pub struct ProcessWorker<'a> {
    pub plan: &'a BuildPlan,
    pub ctx: TaskContext<'a>,
}

impl Worker for ProcessWorker<'_> {
    fn execute(&self, i: usize) -> TaskResult {
        run_action(&self.ctx, &self.plan.actions[i])
    }

    fn discard(&self, i: usize) -> Vec<String> {
        discard_outputs(self.ctx.root, &self.plan.actions[i])
    }
}

/// Messages to the coordinator.
#[derive(Debug)]
pub enum Event {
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
    fn started(&mut self, action: &PreparedAction);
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
}

impl BuildReport {
    pub fn count(&self, pred: impl Fn(&ActionStatus) -> bool) -> usize {
        self.statuses.iter().filter(|s| pred(s)).count()
    }

    pub fn succeeded(&self) -> bool {
        self.interrupted.is_none()
            && !self.aborted
            && self
                .statuses
                .iter()
                .all(|s| matches!(s, ActionStatus::Succeeded))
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
    Running,
    Done(ActionStatus),
}

/// Runs `plan`. `events` must be the receiving end of the channel whose
/// senders are `sender` (used by tasks) and the interrupt forwarder.
pub fn run(
    plan: &BuildPlan,
    worker: &dyn Worker,
    cancel: &CancelToken,
    options: BuildOptions,
    sender: &Sender<Event>,
    events: &Receiver<Event>,
    reporter: &mut dyn Reporter,
) -> BuildReport {
    let mut coordinator = Coordinator {
        plan,
        worker,
        cancel,
        options,
        states: plan
            .dependencies
            .iter()
            .map(|deps| State::Waiting(deps.len()))
            .collect(),
        ready: BinaryHeap::new(),
        running: 0,
        stop_new: false,
        completion_order: Vec::new(),
        interrupted: None,
        aborted: false,
    };
    for i in 0..plan.len() {
        if coordinator.states[i] == State::Waiting(0) {
            coordinator.make_ready(i);
        }
    }
    std::thread::scope(|scope| {
        loop {
            while !coordinator.stop_new
                && coordinator.running < options.jobs.max(1)
                && let Some((_, _, i)) = coordinator.ready.pop()
            {
                coordinator.states[i] = State::Running;
                coordinator.running += 1;
                reporter.started(&plan.actions[i]);
                let sender = sender.clone();
                scope.spawn(move || {
                    let result = worker.execute(i);
                    // The coordinator outlives every task, so this cannot
                    // fail; ignore it rather than panic in a worker.
                    let _ = sender.send(Event::Finished(i, result));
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
    cancel: &'a CancelToken,
    options: BuildOptions,
    states: Vec<State>,
    ready: BinaryHeap<(u32, Reverse<String>, usize)>,
    running: usize,
    stop_new: bool,
    completion_order: Vec<usize>,
    interrupted: Option<i32>,
    aborted: bool,
}

impl Coordinator<'_> {
    fn make_ready(&mut self, i: usize) {
        self.states[i] = State::Ready;
        let id = self.plan.actions[i].id.as_str().to_owned();
        self.ready.push((self.plan.priority[i], Reverse(id), i));
    }

    fn handle(&mut self, event: Event, reporter: &mut dyn Reporter) {
        match event {
            Event::Finished(i, result) => self.finished(i, result, reporter),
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
    /// can succeed.
    fn cancelling(&self) -> bool {
        self.interrupted.is_some() || self.aborted
    }

    fn abort(&mut self) {
        self.aborted = true;
        self.stop_new = true;
        self.cancel.cancel();
    }

    fn finished(&mut self, i: usize, mut result: TaskResult, reporter: &mut dyn Reporter) {
        self.running -= 1;
        self.completion_order.push(i);
        if result.status == ActionStatus::Succeeded && self.cancelling() {
            result.status = ActionStatus::Cancelled;
            result
                .notes
                .push("completed after cancellation began; outputs discarded".to_owned());
            result.notes.extend(self.worker.discard(i));
        }
        if result.aborts_build() {
            self.abort();
        }
        match &result.status {
            ActionStatus::Succeeded => {
                for &next in &self.plan.dependents[i] {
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
        self.states[i] = State::Done(result.status.clone());
        let done = self
            .states
            .iter()
            .filter(|s| matches!(s, State::Done(_)))
            .count();
        reporter.finished(&self.plan.actions[i], &result, done, self.plan.len());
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

    fn finish(self) -> BuildReport {
        let statuses = self
            .states
            .into_iter()
            .map(|state| match state {
                State::Done(status) => status,
                _ => ActionStatus::NotStarted,
            })
            .collect();
        BuildReport {
            statuses,
            completion_order: self.completion_order,
            interrupted: self.interrupted,
            aborted: self.aborted,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::exec::CapturedOutput;
    use crate::manifest::ActionId;

    /// Independent actions `names`, with no dependencies.
    fn plan(names: &[&str]) -> BuildPlan {
        BuildPlan {
            actions: names
                .iter()
                .map(|name| PreparedAction {
                    id: ActionId::new(*name),
                    program: Program::Resolved("/bin/true".into()),
                    argv: vec!["true".to_owned()],
                    env: Vec::new(),
                    outputs: Vec::new(),
                })
                .collect(),
            dependencies: vec![Vec::new(); names.len()],
            dependents: vec![Vec::new(); names.len()],
            priority: vec![1; names.len()],
        }
    }

    fn result(status: ActionStatus) -> TaskResult {
        TaskResult {
            status,
            output: CapturedOutput::default(),
            duration: Duration::ZERO,
            notes: Vec::new(),
            infrastructure: Vec::new(),
        }
    }

    /// Each action blocks until the test releases it with a result, and
    /// announces when it has started.
    struct GatedWorker {
        started: Mutex<Sender<usize>>,
        gates: Mutex<HashMap<usize, Receiver<TaskResult>>>,
        discarded: Mutex<Vec<usize>>,
    }

    impl Worker for GatedWorker {
        fn execute(&self, i: usize) -> TaskResult {
            let gate = self.gates.lock().unwrap().remove(&i).unwrap();
            self.started.lock().unwrap().send(i).unwrap();
            gate.recv().unwrap()
        }

        fn discard(&self, i: usize) -> Vec<String> {
            self.discarded.lock().unwrap().push(i);
            Vec::new()
        }
    }

    /// Reports each processed completion by action name.
    struct Notify(Sender<String>);
    impl Reporter for Notify {
        fn started(&mut self, _: &PreparedAction) {}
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
    // cancelled, and its outputs are discarded.
    #[test]
    fn sc14_success_after_interrupt_is_cancelled_and_discarded() {
        let plan = plan(&["a"]);
        let h = harness(1);
        let report = drive(&plan, &h.worker, TWO_JOBS, |sender, cancel, _| {
            assert_eq!(h.started.recv().unwrap(), 0);
            sender.send(Event::Interrupt(libc::SIGINT)).unwrap();
            wait_until(|| cancel.is_cancelled());
            // The task verified its outputs and reports success.
            h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert_eq!(report.statuses, vec![ActionStatus::Cancelled]);
        assert_eq!(*h.worker.discarded.lock().unwrap(), vec![0]);
        assert_eq!(report.exit_code(), 130);
    }

    // SC14: a completion processed before the interrupt keeps its success.
    #[test]
    fn sc14_success_before_interrupt_stands() {
        let plan = plan(&["a", "b"]);
        let h = harness(2);
        let report = drive(&plan, &h.worker, TWO_JOBS, |sender, _, finished| {
            let mut started = vec![h.started.recv().unwrap(), h.started.recv().unwrap()];
            started.sort();
            assert_eq!(started, [0, 1]);
            h.releases[0].send(result(ActionStatus::Succeeded)).unwrap();
            // The coordinator has processed a's completion.
            assert_eq!(finished.recv().unwrap(), "a");
            sender.send(Event::Interrupt(libc::SIGTERM)).unwrap();
            h.releases[1].send(result(ActionStatus::Succeeded)).unwrap();
        });
        assert_eq!(
            report.statuses,
            vec![ActionStatus::Succeeded, ActionStatus::Cancelled]
        );
        assert_eq!(*h.worker.discarded.lock().unwrap(), vec![1]);
        assert_eq!(report.exit_code(), 143);
    }

    // SC15: an infrastructure failure aborts the build: running siblings are
    // cancelled (even if they then succeed) and nothing new starts.
    #[test]
    fn sc15_infrastructure_failure_cancels_siblings_and_stops() {
        let plan = plan(&["a", "b", "c"]);
        let h = harness(3);
        let keep_going = BuildOptions {
            jobs: 2,
            keep_going: true,
        };
        let report = drive(&plan, &h.worker, keep_going, |_, cancel, _| {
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
        let plan = plan(&["a", "b"]);
        let h = harness(2);
        let one_job_keep_going = BuildOptions {
            jobs: 1,
            keep_going: true,
        };
        let report = drive(&plan, &h.worker, one_job_keep_going, |_, _, _| {
            assert_eq!(h.started.recv().unwrap(), 0);
            let mut failed = result(ActionStatus::Failed(ActionFailure::Process(
                crate::exec::ProcessFailure::Exit(1),
            )));
            failed
                .infrastructure
                .push(".buildloom/logs/a.log: write: No space left".to_owned());
            h.releases[0].send(failed).unwrap();
        });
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
}
