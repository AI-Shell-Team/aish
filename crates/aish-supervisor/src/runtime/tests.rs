use super::pass::WorkerSlot;
use super::*;
use crate::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
use crate::Supervisor;
use parking_lot::Mutex as ParkingMutex;
use std::sync::Arc;

/// An executor that records prompts and replies with a scripted report.
struct RecordingExecutor {
    prompts: ParkingMutex<Vec<(String, String)>>,
    reply: Delivery,
}

impl RecordingExecutor {
    fn new(reply: Delivery) -> Self {
        Self {
            prompts: ParkingMutex::new(Vec::new()),
            reply,
        }
    }

    fn launched(&self) -> usize {
        self.prompts.lock().len()
    }
}

impl Executor for RecordingExecutor {
    fn run(
        &self,
        ticket_id: &str,
        prompt: &str,
        _cancel: &CancelToken,
    ) -> Result<Delivery, String> {
        self.prompts
            .lock()
            .push((ticket_id.to_string(), prompt.to_string()));
        Ok(self.reply.clone())
    }
}

fn ask(text: &str, thread: &str) -> Trigger {
    Trigger {
        id: format!("h-{text}"),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: text.to_string(),
        thread: ThreadKey(thread.to_string()),
        acceptance: Vec::new(),
        at: 0,
    }
}

/// A delivery from the built-in worker, as a real turn would produce.
fn ready() -> Delivery {
    Delivery::built_in(Report {
        state: ReportState::Ready,
        summary: "done".to_string(),
        question: None,
        reviewed: false,
    })
}

#[test]
fn a_worker_prompt_carries_the_tickets_acceptance_criteria() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let mut trigger = ask("fix the parser", "th1");
    trigger.acceptance = vec!["the parser test passes".to_string()];
    supervisor.receive(&trigger);

    runtime.pass(&executor);

    let prompts = executor.prompts.lock();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0].1;
    assert!(prompt.contains("fix the parser"), "{prompt}");
    assert!(
        prompt.contains("Acceptance criteria"),
        "the worker must be told what it is judged on: {prompt}"
    );
    assert!(
        prompt.contains("1. the parser test passes"),
        "the criterion itself must travel: {prompt}"
    );
}

#[test]
fn a_prompt_mentioning_the_acceptance_heading_still_gets_ticket_criteria() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let mut trigger = ask("write 'Acceptance criteria' in the docs", "th1");
    trigger.acceptance = vec!["the parser test passes".to_string()];
    supervisor.receive(&trigger);

    runtime.pass(&executor);

    let prompts = executor.prompts.lock();
    let prompt = &prompts[0].1;
    assert!(
        prompt.contains("1. the parser test passes"),
        "a user phrase must not suppress the real criteria list: {prompt}"
    );
}

#[test]
fn a_command_timer_runs_without_calling_the_executor() {
    use crate::store::{TimerKind, TimerSpec};
    let supervisor = Arc::new(Supervisor::new());
    supervisor.schedule(TimerSpec {
        id: "timer-echo".to_string(),
        task: "echo direct-42".to_string(),
        every_seconds: 60,
        thread: "th1".to_string(),
        next_due: 5,
        kind: TimerKind::Command,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(10), 1);
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    let outcome = runtime.pass(&executor);

    assert_eq!(outcome.dispatched, 1);
    assert!(
        executor.prompts.lock().is_empty(),
        "a literal command timer must not call an LLM executor"
    );
    let view = supervisor.view();
    let runs = supervisor.timer_runs("timer-echo");
    assert_eq!(runs.len(), 1, "the direct run is recorded on its timer");
    assert_eq!(runs[0].title, "echo direct-42");
    assert!(
        runs[0].detail.contains("direct-42"),
        "the run detail carries the output: {runs:?}"
    );
    assert!(
        view.pending_effects() == 0,
        "no work is left queued after the direct run"
    );
    assert!(
        supervisor
            .notices()
            .iter()
            .any(|notice| notice.text.contains("echo direct-42")
                && notice.text.contains("direct-42")),
        "CHAT carries the command and its output: {:?}",
        supervisor.notices()
    );
}

#[test]
fn a_human_followup_on_a_failed_direct_command_reaches_the_executor() {
    use crate::store::{TimerKind, TimerSpec};
    let supervisor = Arc::new(Supervisor::new());
    supervisor.schedule(TimerSpec {
        id: "timer-fail".to_string(),
        task: "exit 3".to_string(),
        every_seconds: 60,
        thread: "th1".to_string(),
        next_due: 5,
        kind: TimerKind::Command,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(10), 1);
    let id = supervisor.view().rows()[0].id.clone();
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let outcome = runtime.pass(&executor);
    assert_eq!(outcome.dispatched, 1);
    assert!(
        executor.prompts.lock().is_empty(),
        "the first dispatch runs the literal command directly"
    );

    supervisor
        .say(&id, "explain the failure without running it again")
        .expect("say");
    let outcome = runtime.pass(&executor);
    assert_eq!(outcome.dispatched, 1);
    let prompts = executor.prompts.lock();
    assert_eq!(prompts.len(), 1, "the follow-up goes to the executor");
    assert!(
        prompts[0].1.contains("explain the failure"),
        "the human message reaches the worker, not the old command: {prompts:?}"
    );
    drop(prompts);
    assert_eq!(
        supervisor.view().rows()[0].stage.label(),
        "Awaiting review",
        "an executor follow-up Ready must not auto-complete the direct-command ticket"
    );
}

#[test]
fn direct_command_output_is_redacted_before_it_reaches_the_board() {
    use crate::store::{TimerKind, TimerSpec};
    let secret = "sk-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuv";
    let supervisor = Arc::new(Supervisor::new());
    supervisor.schedule(TimerSpec {
        id: "timer-secret".to_string(),
        task: format!("printf 'sk-%s' '{}'", secret.trim_start_matches("sk-")),
        every_seconds: 60,
        thread: "th1".to_string(),
        next_due: 5,
        kind: TimerKind::Command,
        once: true,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(10), 1);
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    runtime.pass(&executor);
    let notices = supervisor.notices();
    assert!(
        notices.iter().all(|notice| !notice.text.contains(secret)),
        "no notice may leak the secret: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.contains("[REDACTED")),
        "the printed secret is redacted, not dropped: {notices:?}"
    );
    let runs = supervisor.timer_runs("timer-secret");
    assert!(
        runs.iter()
            .all(|run| !run.detail.contains(secret) && !run.title.contains(secret)),
        "timer history must not leak the secret: {runs:?}"
    );
}

#[test]
fn a_command_followup_does_not_reclassify_a_normal_ticket() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("fix the parser", "th1"));
    let followup = Trigger {
        id: "timer-command-x-1".to_string(),
        kind: TriggerKind::Timer,
        actor: Actor::User,
        text: "echo not-direct".to_string(),
        thread: ThreadKey("th1".to_string()),
        acceptance: Vec::new(),
        at: 0,
    };
    supervisor.receive(&followup);
    let view = supervisor.view();
    assert_eq!(view.rows().len(), 1);
    assert!(
        supervisor.direct_command(&view.rows()[0].id).is_none(),
        "only a ticket created as direct command may execute directly"
    );
}

#[test]
fn a_pass_launches_a_worker_and_reports_back() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&ask("fix the parser", "th1"));
    let outcome = runtime.pass(&executor);

    assert_eq!(outcome.dispatched, 1);
    let prompts = executor.prompts.lock();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].1, "fix the parser", "the ask is the prompt");
    drop(prompts);

    let view = supervisor.view();
    assert_eq!(
        view.rows()[0].stage.label(),
        "Awaiting review",
        "the report reached the ticket"
    );
}

#[test]
fn the_panel_learns_which_worker_ran_the_ticket() {
    // The regression: `Assignment.worker` existed, was persisted and was
    // drawn on the card, but nothing ever wrote it — every ticket read
    // "not dispatched yet" however it had been run.
    struct Omp;
    impl Executor for Omp {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            Ok(Delivery {
                report: Report {
                    state: ReportState::Ready,
                    summary: "migrated".to_string(),
                    question: None,
                    reviewed: false,
                },
                worker: "omp".to_string(),
                relay: None,
                result_body: None,
                conversing: false,
                direct_command: false,
            })
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&ask("migrate the module", "th1"));
    runtime.pass(&Omp);

    let view = supervisor.view();
    assert_eq!(view.rows()[0].worker, "omp");
}

#[test]
fn a_failed_turn_names_no_worker() {
    // Nothing ran, so there is nobody to credit; the summary says who was
    // tried instead, and the card must not claim a worker.
    struct AllRefused;
    impl Executor for AllRefused {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            Err("claude: not logged in".to_string())
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&ask("fix it", "th1"));
    runtime.pass(&AllRefused);

    let view = supervisor.view();
    let row = &view.rows()[0];
    assert_eq!(row.worker, "");
    assert_eq!(row.detail, "claude: not logged in");
}

#[test]
fn a_worker_failure_still_reaches_a_person() {
    struct Failing;
    impl Executor for Failing {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            Err("no session".to_string())
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&ask("fix", "th1"));
    runtime.pass(&Failing);

    let view = supervisor.view();
    assert_eq!(view.rows()[0].stage.label(), "Failed");
    assert_eq!(view.rows()[0].detail, "no session");
}

#[test]
fn a_pass_never_starts_more_work_than_there_are_slots() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    for i in 0..(crate::MAX_WORKERS + 2) {
        supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
    }
    runtime.pass(&executor);

    assert_eq!(
        executor.launched(),
        crate::MAX_WORKERS,
        "one pass must respect the slot limit"
    );
    assert!(
        supervisor.view().pending_effects() > 0,
        "the deferred launches must stay queued, not vanish"
    );
}

#[test]
fn a_second_pass_picks_up_work_the_first_deferred() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    for i in 0..(crate::MAX_WORKERS + 1) {
        supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
    }
    runtime.pass(&executor);
    // The first pass filled every slot; the reports ended those turns, so
    // the next pass can start the rest.
    runtime.pass(&executor);
    assert_eq!(executor.launched(), crate::MAX_WORKERS + 1);
}

#[test]
fn an_idle_pass_does_nothing() {
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let executor = RecordingExecutor::new(ready());
    assert_eq!(runtime.pass(&executor), PassOutcome::default());
    assert_eq!(executor.launched(), 0);
}

#[test]
fn a_ticket_with_no_input_builds_no_assignment() {
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    // Consume the input before the pass runs, as a lost delivery would.
    let _ = supervisor.take_inputs(&id);

    let outcome = runtime.pass(&executor);
    assert_eq!(outcome.dispatched, 0, "nothing was dispatched: {outcome:?}");
    assert_eq!(executor.launched(), 0, "nothing to run");
    // The launch is settled, not deferred: an effect that can never run
    // must not stay on the queue and make the board animate forever.
    assert_eq!(
        supervisor.view().pending_effects(),
        0,
        "the effect is dropped, not re-queued"
    );
    let ticket = &supervisor.export().tickets[0];
    assert!(
        ticket.assignments.is_empty(),
        "an empty prompt must not spend an assignment row: {:?}",
        ticket.assignments
    );
    assert!(
        ticket.latest_report().is_none(),
        "no 'no input to run' report is recorded: {:?}",
        ticket.latest_report()
    );
    assert!(
        supervisor.view().rows()[0].detail.is_empty(),
        "the board says nothing happened, because nothing did"
    );
}

#[test]
fn a_deliver_for_an_already_consumed_input_starts_no_turn() {
    // The audit's loop: an effect reaches dispatch after its input was
    // taken by an earlier turn. Starting a worker for it produced an
    // assignment, a "no input to run" report and a review round on work
    // nobody asked for again.
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "one more thing").expect("said");
    let _ = supervisor.take_inputs(&id);
    let assignments_before = supervisor.export().tickets[0].assignments.len();

    let outcome = runtime.pass(&executor);
    assert_eq!(outcome.dispatched, 0, "no worker ran: {outcome:?}");
    assert_eq!(executor.launched(), 0, "the executor was not called");
    assert_eq!(
        supervisor.export().tickets[0].assignments.len(),
        assignments_before,
        "the deliver must not push an assignment"
    );
    assert!(
        supervisor
            .export()
            .tickets
            .iter()
            .all(|ticket| ticket.latest_report().is_none()),
        "no waiting report was recorded"
    );
    assert_eq!(supervisor.view().pending_effects(), 0, "the effect is gone");
}

#[test]
fn one_input_never_starts_two_turns() {
    // A launch and a deliver can both name one unread input: the launch is
    // queued first and takes it, and the deliver that follows has nothing
    // left to hand over. It must settle silently instead of starting a
    // second, empty turn.
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.say(&id, "one more thing").expect("said");

    let outcome = runtime.pass(&executor);
    assert_eq!(outcome.dispatched, 1, "one turn for one input: {outcome:?}");
    assert_eq!(executor.launched(), 1);
    assert_eq!(
        supervisor.export().tickets[0].assignments.len(),
        1,
        "the second effect must not push a second assignment"
    );
    let prompts = executor.prompts.lock();
    assert!(
        prompts[0].1.contains("fix") && prompts[0].1.contains("one more thing"),
        "the single turn carries both inputs: {}",
        prompts[0].1
    );
}

#[test]
fn a_message_to_an_idle_ticket_wakes_a_worker() {
    // The ticket's turn ended, then a person posted a message. Without a
    // wake-up the message would sit unread forever.
    let supervisor = Arc::new(Supervisor::new());
    let executor = RecordingExecutor::new(ready());
    let runtime = Runtime::new(Arc::clone(&supervisor));

    supervisor.receive(&ask("fix", "th1"));
    runtime.pass(&executor);
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.say(&id, "one more thing").unwrap();

    let outcome = runtime.pass(&executor);
    assert_eq!(
        outcome.dispatched, 1,
        "the message must start a turn: {outcome:?}"
    );
    let prompts = executor.prompts.lock();
    assert_eq!(prompts.len(), 2);
    // The message leads (it is what the turn is doing) and the brief after
    // it is what lets the turn answer from the previous report instead of
    // replaying the work.
    assert!(
        prompts[1].1.starts_with("one more thing"),
        "the worker's task leads the prompt: {}",
        prompts[1].1
    );
    assert!(
        prompts[1].1.contains("already ran in this directory"),
        "a hand-back carries the previous result: {}",
        prompts[1].1
    );
    assert!(
        !prompts[0].1.contains("already ran in this directory"),
        "the first dispatch is the task itself, not a hand-back: {}",
        prompts[0].1
    );
}

#[test]
fn a_detached_pass_returns_before_the_worker_finishes() {
    // The panel must stay responsive: pass_detached answers immediately,
    // the turn lands later.
    struct Slow {
        done: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for Slow {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            std::thread::sleep(std::time::Duration::from_millis(120));
            self.done.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(ready())
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Slow {
        done: Arc::clone(&done),
    });

    supervisor.receive(&ask("fix", "th1"));
    let outcome = runtime.pass_detached(executor);
    assert_eq!(outcome.dispatched, 1);
    assert!(
        !done.load(std::sync::atomic::Ordering::SeqCst),
        "pass_detached must not block on the turn"
    );
    assert!(runtime.any_running());

    // The report lands on its own.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !done.load(std::sync::atomic::Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let after = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while supervisor.view().rows()[0].stage.label() != "Awaiting review"
        && std::time::Instant::now() < after
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(supervisor.view().rows()[0].stage.label(), "Awaiting review");
    assert!(!runtime.any_running(), "the slot is released");
}

#[test]
fn a_relaying_turn_queues_the_handoff_for_a_fresh_session() {
    // The 70% handoff (one ticket, one turn): a turn that ends on its
    // context limit must not report "done" and must not stop — the work
    // continues in a new session whose input is the worker's handoff.
    struct HandsOff {
        second: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for HandsOff {
        fn run(&self, _: &str, prompt: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            if prompt.contains("Continue from where it stopped") {
                self.second.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(ready());
            }
            Ok(Delivery::relayed(
                Report {
                    state: ReportState::Waiting,
                    summary: "context 82%".to_string(),
                    question: None,
                    reviewed: false,
                },
                "aish",
                "step 1 done, step 2 pending".to_string(),
            ))
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let executor = HandsOff {
        second: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    supervisor.receive(&ask("do a big task", "th1"));
    runtime.pass(&executor);
    runtime.pass(&executor);
    assert!(
        executor.second.load(std::sync::atomic::Ordering::SeqCst),
        "the relayed handoff must reach a fresh session"
    );
    // The handoff turn never reported finished work: the ticket ends on the
    // successor's own result, not on the window that ran out of room.
    assert_eq!(supervisor.view().rows()[0].stage.label(), "Awaiting review");
    assert_eq!(supervisor.session_rows()[0].relays, 1);
}

#[test]
fn a_detached_pass_respects_the_slot_limit() {
    struct Blocking {
        release: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for Blocking {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(ready())
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Blocking {
        release: Arc::clone(&release),
    });
    for i in 0..(crate::MAX_WORKERS + 2) {
        supervisor.receive(&ask(&format!("t{i}"), &format!("th{i}")));
    }
    let outcome = runtime.pass_detached(executor);
    assert_eq!(outcome.dispatched, crate::MAX_WORKERS);
    assert!(outcome.deferred >= 2, "the rest must stay queued");
    release.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[test]
fn the_detached_path_settles_an_effect_with_no_unread_input() {
    // `pass_detached` is the production loop (the daemon and the panel both
    // call it), so the empty-prompt rule must hold there too: a launch
    // whose input an earlier turn already took must not start a worker,
    // spend an assignment row, or record a "no input" report.
    let supervisor = Arc::new(Supervisor::new());
    let executor = Arc::new(RecordingExecutor::new(ready()));
    let runtime = Runtime::new(Arc::clone(&supervisor));
    supervisor.receive(&ask("fix", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);

    let outcome = runtime.pass_detached(executor.clone());
    assert_eq!(outcome.dispatched, 0, "no worker ran: {outcome:?}");
    assert_eq!(executor.launched(), 0, "the executor was not called");
    assert!(
        supervisor.export().tickets[0].assignments.is_empty(),
        "no assignment row is spent"
    );
    assert!(
        supervisor.export().tickets[0].latest_report().is_none(),
        "no 'no input to run' report is recorded"
    );
    assert_eq!(supervisor.view().pending_effects(), 0, "the effect is gone");
}

#[test]
fn a_deliver_for_a_live_worker_defers_instead_of_spawning_a_second_worker() {
    // A person's `say` landing while a worker turn is in flight must hand
    // its text to the NEXT turn, not start a second concurrent worker on
    // the same ticket. Spawning one is the defect this pins: two threads
    // racing one sandbox, one result overwriting the other (the follow-up's
    // report was lost to the slower turn), and the superseded cancel token
    // leaving the first thread unstoppable (evidence: assignment 0 stayed
    // `running` forever while assignment 1 delivered twice, its report
    // erased by the slower turn).
    struct Gate {
        release: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for Gate {
        fn run(&self, _: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(Delivery::built_in(Report {
                state: ReportState::Ready,
                summary: "slow turn done".to_string(),
                question: None,
                reviewed: false,
            }))
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Gate {
        release: Arc::clone(&release),
    });

    supervisor.receive(&ask("slow job", "th1"));
    runtime.pass_detached(Arc::clone(&executor));
    let id = supervisor.view().rows()[0].id.clone();
    assert!(
        runtime.is_running(&id),
        "the first turn must be live for the race to be reachable"
    );

    // The person speaks while the turn runs: the deliver must not displace
    // the running worker.
    supervisor.say(&id, "add a note").expect("say");
    let after_say = runtime.pass_detached(Arc::clone(&executor));
    assert_eq!(
        after_say.dispatched, 0,
        "a deliver for a live worker must not start a second worker: {after_say:?}"
    );
    assert_eq!(
        supervisor.export().tickets[0].assignments.len(),
        1,
        "no second assignment row for a turn nobody started"
    );

    // The queued deliver still gets its turn after the live one ends. The
    // executor unblocks, the first report lands, the slot is freed, and a
    // following pass dispatches the deliver.
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while supervisor.export().tickets[0].assignments.len() < 2
        && std::time::Instant::now() < deadline
    {
        runtime.pass_detached(Arc::clone(&executor));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        supervisor.export().tickets[0].assignments.len(),
        2,
        "the follow-up turn runs once the first worker is gone"
    );
}

#[test]
fn a_mid_turn_say_reaches_a_running_child_and_is_not_repeated() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    let control = Arc::new(RecordingControl {
        accept: true,
        ..Default::default()
    });
    runtime.workers.lock().insert(
        id.clone(),
        WorkerSlot {
            running: true,
            cancel: CancelToken::new(),
            control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
        },
    );

    runtime.steer_live_worker(&id);

    let sends = control.steers();
    assert_eq!(sends.len(), 1, "one message, one write");
    assert_eq!(sends[0].1, "use the staging key");
    assert!(
        sends[0].0.starts_with(crate::SAY_PREFIX),
        "the write carries the input id the child reports back"
    );
    assert!(
        supervisor.take_mid_turn_says(&id).is_empty(),
        "a message the child took must not become a second turn"
    );
}

#[test]
fn a_mid_turn_say_stays_queued_when_no_child_can_take_it() {
    // An in-process turn has no control handle: its executor polls the
    // supervisor at each step, so the input must stay unread here.
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    runtime.steer_live_worker(&id);

    let says = supervisor.take_mid_turn_says(&id);
    assert_eq!(says.len(), 1, "the poller still finds the correction");
    assert_eq!(says[0].1, "use the staging key");
}

#[test]
fn a_failed_turn_queues_its_steered_message_again() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    let control = Arc::new(RecordingControl {
        accept: true,
        ..Default::default()
    });
    runtime.workers.lock().insert(
        id.clone(),
        WorkerSlot {
            running: true,
            cancel: CancelToken::new(),
            control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
        },
    );
    runtime.steer_live_worker(&id);
    assert_eq!(
        runtime.steered.lock().get(&id).map(Vec::len),
        Some(1),
        "the input id is held until the turn settles"
    );

    Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

    let says = supervisor.take_mid_turn_says(&id);
    assert_eq!(
        says.len(),
        1,
        "a failed turn makes the correction unread again"
    );
    assert_eq!(says[0].1, "use the staging key");
    assert!(
        runtime.steered.lock().get(&id).is_none(),
        "the entry is consumed"
    );
}

#[test]
fn a_delivered_message_is_not_repeated_by_a_successful_turn() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    let control = Arc::new(RecordingControl {
        accept: true,
        ..Default::default()
    });
    runtime.workers.lock().insert(
        id.clone(),
        WorkerSlot {
            running: true,
            cancel: CancelToken::new(),
            control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
        },
    );
    runtime.steer_live_worker(&id);
    // The child reports the id it drained in its `finished` report.
    let drained = runtime.steered.lock().get(&id).cloned().unwrap_or_default();
    control.delivered.lock().extend(drained);
    Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

    assert!(
        supervisor.take_mid_turn_says(&id).is_empty(),
        "a delivered message is not repeated"
    );
}

#[test]
fn a_late_steer_on_a_successful_turn_stays_unread() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    let control = Arc::new(RecordingControl {
        accept: true,
        ..Default::default()
    });
    runtime.workers.lock().insert(
        id.clone(),
        WorkerSlot {
            running: true,
            cancel: CancelToken::new(),
            control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
        },
    );
    runtime.steer_live_worker(&id);
    // The write succeeded, but the child finished before its next step: no
    // id in the report. The message must survive as the next turn's input.
    Runtime::recover_steers(&supervisor, &runtime.workers, &runtime.steered, &id, false);

    let says = supervisor.take_mid_turn_says(&id);
    assert_eq!(says.len(), 1, "a late correction is not lost");
    assert_eq!(says[0].1, "use the staging key");
}

#[test]
fn a_write_that_fails_puts_the_message_back_immediately() {
    let supervisor = Arc::new(Supervisor::new());
    supervisor.receive(&ask("deploy the api", "th1"));
    let id = supervisor.view().rows()[0].id.clone();
    let _ = supervisor.take_inputs(&id);
    supervisor.say(&id, "use the staging key").expect("said");

    let runtime = Runtime::new(Arc::clone(&supervisor));
    // The control refuses the write: the turn ended between the pass's look
    // and the socket write.
    let control = Arc::new(RecordingControl::default());
    runtime.workers.lock().insert(
        id.clone(),
        WorkerSlot {
            running: true,
            cancel: CancelToken::new(),
            control: Some(Arc::clone(&control) as Arc<dyn crate::worker_channel::WorkerControl>),
        },
    );
    runtime.steer_live_worker(&id);

    assert!(
        runtime.steered.lock().get(&id).is_none(),
        "a refused write is not recorded as pending"
    );
    let says = supervisor.take_mid_turn_says(&id);
    assert_eq!(says.len(), 1, "the message is unread again");
    assert_eq!(says[0].1, "use the staging key");
}

/// A worker control that records what it was asked to hand to the turn.
#[derive(Default)]
struct RecordingControl {
    steers: parking_lot::Mutex<Vec<(String, String)>>,
    delivered: parking_lot::Mutex<Vec<String>>,
    accept: bool,
}

impl RecordingControl {
    fn steers(&self) -> Vec<(String, String)> {
        self.steers.lock().clone()
    }
}

impl crate::worker_channel::WorkerControl for RecordingControl {
    fn cancel(&self) {}
    fn kill(&self) {}
    fn steer(&self, id: &str, text: &str) -> bool {
        self.steers.lock().push((id.to_string(), text.to_string()));
        self.accept
    }
    fn delivered(&self) -> Vec<String> {
        self.delivered.lock().clone()
    }
}

mod worker;
