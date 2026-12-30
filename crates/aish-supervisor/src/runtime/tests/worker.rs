use super::super::*;
use super::{ask, ready, RecordingExecutor};
use crate::domain::{Actor, Report, ReportState, ThreadKey, Trigger, TriggerKind};
use crate::Supervisor;
use parking_lot::Mutex as ParkingMutex;
use std::sync::Arc;

#[test]
fn the_synchronous_pass_defers_a_deliver_for_a_live_worker() {
    // The detached loop learned this guard first; `pass` used to start a
    // second turn synchronously for a deliver naming a live ticket,
    // overwriting the running slot and racing it on the same sandbox and
    // session row. The same guard must hold here.
    struct Gate {
        release: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for Gate {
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
    let live: Arc<dyn Executor> = Arc::new(Gate {
        release: Arc::clone(&release),
    });

    supervisor.receive(&ask("slow job", "th1"));
    runtime.pass_detached(Arc::clone(&live));
    let id = supervisor.view().rows()[0].id.clone();
    assert!(
        runtime.is_running(&id),
        "the first turn must be live for the race to be reachable"
    );

    supervisor.say(&id, "add a note").expect("say");
    let recorder = RecordingExecutor::new(ready());
    let outcome = runtime.pass(&recorder);
    assert_eq!(
        outcome.dispatched, 0,
        "a deliver for a live worker must not start a second worker: {outcome:?}"
    );
    assert_eq!(
        recorder.launched(),
        0,
        "the synchronous executor must not run while the ticket is live"
    );
    assert_eq!(
        supervisor.export().tickets[0].assignments.len(),
        1,
        "no second assignment row for a turn nobody started"
    );

    // Once the live turn ends, the queued deliver gets its own turn.
    release.store(true, std::sync::atomic::Ordering::SeqCst);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while runtime.is_running(&id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!runtime.is_running(&id), "the first turn ends");
    let outcome = runtime.pass(&recorder);
    assert_eq!(
        outcome.dispatched, 1,
        "the deferred deliver runs once the worker is gone: {outcome:?}"
    );
    assert_eq!(recorder.launched(), 1);
}

#[test]
fn a_running_worker_is_visible_to_the_runtime() {
    struct Slow {
        saw_running: ParkingMutex<bool>,
        runtime: ParkingMutex<Option<Arc<Runtime>>>,
    }
    impl Executor for Slow {
        fn run(&self, ticket_id: &str, _: &str, _cancel: &CancelToken) -> Result<Delivery, String> {
            if let Some(runtime) = self.runtime.lock().as_ref() {
                *self.saw_running.lock() = runtime.is_running(ticket_id);
            }
            Ok(ready())
        }
    }
    let supervisor = Arc::new(Supervisor::new());
    let slow = Slow {
        saw_running: ParkingMutex::new(false),
        runtime: ParkingMutex::new(None),
    };
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    *slow.runtime.lock() = Some(Arc::clone(&runtime));

    supervisor.receive(&ask("fix", "th1"));
    runtime.pass(&slow);
    assert!(
        *slow.saw_running.lock(),
        "the runtime should know the ticket is running"
    );
    assert!(!runtime.is_running("tk-h-fix"));
}

/// Stopping a ticket must reach the worker, not just the bookkeeping.
///
/// The old behaviour removed the slot entry and called the ticket stopped
/// while the thread kept running a model call; the slot count and the real
/// concurrency then disagreed. Here the worker blocks until it is told to
/// stop, which is the only way to observe that the signal arrives.
#[test]
fn a_cancelled_worker_is_signalled_and_its_result_is_dropped() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Patient {
        stopped: Arc<AtomicBool>,
        released: Arc<AtomicBool>,
    }

    impl Executor for Patient {
        fn run(
            &self,
            _ticket: &str,
            _prompt: &str,
            cancel: &CancelToken,
        ) -> Result<Delivery, String> {
            // Wait for the supervisor's stop, then report anyway: a
            // cancelled worker's report must not reach the ticket.
            while !cancel.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            self.stopped.store(true, Ordering::SeqCst);
            self.released.store(true, Ordering::SeqCst);
            Ok(Delivery::built_in(Report {
                state: ReportState::Ready,
                summary: "work nobody wants any more".to_string(),
                question: None,
                reviewed: false,
            }))
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let stopped = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Patient {
        stopped: Arc::clone(&stopped),
        released: Arc::clone(&released),
    });

    supervisor.receive(&Trigger {
        id: "cancel-1".to_string(),
        kind: TriggerKind::UserAsk,
        actor: Actor::User,
        text: "block until stopped".to_string(),
        thread: ThreadKey("cancel-thread".to_string()),
        acceptance: Vec::new(),
        at: 0,
    });
    runtime.pass_detached(Arc::clone(&executor));

    // The worker is now blocked, holding a slot.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !runtime.is_running("tk-cancel-1") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(runtime.is_running("tk-cancel-1"), "worker must be running");

    supervisor.stop("tk-cancel-1").expect("stop accepted");
    // The stop arrives as an effect; a pass turns it into a signal.
    runtime.pass_detached(Arc::clone(&executor));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        stopped.load(Ordering::SeqCst),
        "the worker must observe the stop"
    );

    // The slot is released only after the thread returns.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while runtime.is_running("tk-cancel-1") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!runtime.is_running("tk-cancel-1"), "slot must be released");
    // And the stopped ticket never takes the cancelled work as a result.
    assert_eq!(
        supervisor.view().rows()[0].stage,
        crate::stage::Stage::Ended
    );
}

/// A cancel listener runs on the stopping thread, not on the next poll.
///
/// This is the difference between "stopped" as a label and "stopped" as a
/// fact: a turn blocked inside a model call cannot poll anything, so the
/// only way a stop reaches it promptly is a callback fired by the stop
/// itself. The test asserts both halves — the listener runs, and it runs
/// once even when two stops land.
#[test]
fn a_cancel_listener_fires_immediately_and_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let token = CancelToken::new();
    let fired = Arc::new(AtomicUsize::new(0));
    {
        let fired = Arc::clone(&fired);
        token.on_cancel(Arc::new(move || {
            fired.fetch_add(1, Ordering::SeqCst);
        }));
    }
    assert_eq!(fired.load(Ordering::SeqCst), 0, "not before a stop");

    // The stop thread itself runs the listener, so the count is already
    // right when `cancel` returns.
    token.cancel();
    assert_eq!(fired.load(Ordering::SeqCst), 1, "the stop runs it");
    token.cancel();
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "a second stop must not run it again"
    );

    // A listener registered after the stop is not lost: it runs at once. A
    // worker that started while the stop was landing would otherwise miss
    // it and keep working.
    let late = CancelToken::new();
    late.cancel();
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let ran = Arc::clone(&ran);
        late.on_cancel(Arc::new(move || {
            ran.store(true, Ordering::SeqCst);
        }));
    }
    assert!(ran.load(Ordering::SeqCst), "a late listener runs at once");
}

/// A stopped turn never reports its result, and the ticket stays stopped.
///
/// The defect: a worker that finished its model call *after* the person
/// stopped the ticket reported `Ready`, which the supervisor accepted as
/// new work on an ended ticket. The runtime must drop the delivery of a
/// cancelled turn instead of recording it.
#[test]
fn a_stopped_turns_late_report_is_dropped() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SlowButSure {
        finished: Arc<AtomicBool>,
    }
    impl Executor for SlowButSure {
        fn run(&self, _: &str, _prompt: &str, cancel: &CancelToken) -> Result<Delivery, String> {
            // The work lands *after* the stop: exactly the race.
            while !cancel.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.finished.store(true, Ordering::SeqCst);
            Ok(Delivery::built_in(Report {
                state: ReportState::Ready,
                summary: "finished anyway".to_string(),
                question: None,
                reviewed: false,
            }))
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let finished = Arc::new(AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(SlowButSure {
        finished: Arc::clone(&finished),
    });

    supervisor.receive(&ask("race", "race-th"));
    runtime.pass_detached(Arc::clone(&executor));
    let id = supervisor.view().rows()[0].id.clone();
    supervisor.stop(&id).expect("stopped");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !finished.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(finished.load(Ordering::SeqCst), "the turn ran to its end");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while runtime.is_running(&id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!runtime.is_running(&id), "the slot is released");
    // The ended ticket never sees the late "finished anyway".
    let row = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .expect("row");
    assert_eq!(row.stage, crate::stage::Stage::Ended);
    assert!(
        !row.detail.contains("finished anyway"),
        "a stopped turn's report must be dropped: {row:?}"
    );
}

/// A registered process handle is signalled by a stop, not only the token.
///
/// The cooperative token can only reach a worker that polls it. A child
/// process blocked inside its own model call does not, so a stop must also
/// reach the handle the executor registered — otherwise "stopped" would be
/// a bookkeeping fact while the child kept running.
#[test]
fn a_stop_reaches_a_registered_process_handle() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Handle {
        cancelled: Arc<AtomicBool>,
        kills: Arc<AtomicUsize>,
    }
    impl WorkerControl for Handle {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        fn kill(&self) {
            self.kills.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Blocks until the token, the handle or the budget says stop.
    struct Registers {
        handle: Arc<Handle>,
    }
    impl Executor for Registers {
        fn run(
            &self,
            _ticket: &str,
            _prompt: &str,
            _cancel: &CancelToken,
        ) -> Result<Delivery, String> {
            // Model a process worker that only stops when its handle is
            // signalled: exiting on the cooperative token would race this
            // test — the worker could clean up its slot before the second
            // pass dispatches the queued `Cancel`, and `signal_cancel`
            // would find no entry to signal. The token is what reaches a
            // turn parked in a model call; the handle is what reaches a
            // child process, which is the path this test pins.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !self.handle.cancelled.load(Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(ready())
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let handle = Arc::new(Handle {
        cancelled: Arc::new(AtomicBool::new(false)),
        kills: Arc::new(AtomicUsize::new(0)),
    });
    let executor: Arc<dyn Executor> = Arc::new(Registers {
        handle: Arc::clone(&handle),
    });

    supervisor.receive(&ask("long turn", "proc-th"));
    let ticket = "tk-h-long turn";
    // Register from the worker's own start, as an executor does right after
    // spawn: the slot exists before `run` is entered. The token is captured
    // here too, so the assertion does not race the worker's exit.
    let workers = Arc::clone(&runtime.workers);
    let control: Arc<dyn WorkerControl> = Arc::clone(&handle) as Arc<dyn WorkerControl>;
    let register = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let mut guard = workers.lock();
            if let Some(slot) = guard.get_mut("tk-h-long turn") {
                slot.control = Some(control);
                return slot.cancel.clone();
            }
            drop(guard);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the worker never took a slot");
    });
    runtime.pass_detached(Arc::clone(&executor));
    let token = register.join().unwrap();

    supervisor.stop(ticket).expect("stop accepted");
    // The stop arrives as an effect; a pass turns it into a signal.
    runtime.pass_detached(executor);

    assert!(
        handle.cancelled.load(Ordering::SeqCst),
        "the registered handle must be told to stop"
    );
    assert!(
        token.is_cancelled(),
        "the cooperative token is signalled as well"
    );
    assert_eq!(handle.kills.load(Ordering::SeqCst), 0, "cancel, not kill");
}

/// A reaped ticket has a cancelled turn and a fresh one at the same time.
///
/// The cancelled thread used to remove the slot unconditionally, which
/// deleted the *replacement's* entry: the runtime then believed nothing was
/// running while a model call was in flight, so the card showed an idle
/// ticket and the stall watchdog could never see it again.
#[test]
fn a_cancelled_worker_does_not_erase_its_replacement_slot() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Patient {
        started: Arc<AtomicBool>,
        released: Arc<AtomicBool>,
    }

    impl Executor for Patient {
        fn run(
            &self,
            _ticket: &str,
            prompt: &str,
            cancel: &CancelToken,
        ) -> Result<Delivery, String> {
            self.started.store(true, Ordering::SeqCst);
            if prompt.contains("second") {
                // The replacement stays in flight until the test releases it.
                while !self.released.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                return Ok(ready());
            }
            // The first turn ends as soon as it is cancelled.
            while !cancel.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err("stopped".to_string())
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Arc::new(Runtime::new(Arc::clone(&supervisor)));
    let started = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Patient {
        started: Arc::clone(&started),
        released: Arc::clone(&released),
    });

    supervisor.receive(&ask("first", "slot-thread"));
    let id = supervisor.view().rows()[0].id.clone();
    runtime.pass_detached(Arc::clone(&executor));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let old_token = runtime
        .workers
        .lock()
        .get(&id)
        .map(|slot| slot.cancel.clone())
        .expect("the first turn holds a slot");

    // Stop and relaunch, as a person's follow-up does: the old thread
    // retires its own entry, and the replacement's slot survives. The
    // deliver waits for the old worker to be gone first — one worker per
    // ticket is the invariant; starting the replacement while the first
    // thread still wound down is the race the live-deliver guard pins.
    supervisor.say(&id, "second").expect("message accepted");
    old_token.cancel();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while runtime.is_running(&id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    runtime.pass_detached(Arc::clone(&executor));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !runtime.is_running(&id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let current = runtime
        .workers
        .lock()
        .get(&id)
        .map(|slot| slot.cancel.clone());
    assert!(
        current
            .as_ref()
            .is_some_and(|token| !token.same_as(&old_token)),
        "the replacement holds its own slot"
    );
    released.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while runtime.is_running(&id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!runtime.is_running(&id), "the replacement retires it");
}

/// A reply the person just typed must not queue behind machine work.
///
/// This is the invariant the reserved slot exists for: with every ordinary
/// slot taken, a ticket carrying an unanswered human input still starts.
/// `pass_detached` used to pass `by_person=false` unconditionally, so a
/// person waited behind their own background jobs.
#[test]
fn a_persons_reply_takes_the_reserved_slot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting {
        ran: Arc<AtomicUsize>,
    }
    impl Executor for Counting {
        fn run(&self, _: &str, _prompt: &str, _c: &CancelToken) -> Result<Delivery, String> {
            self.ran.fetch_add(1, Ordering::SeqCst);
            Ok(Delivery::built_in(Report {
                state: ReportState::Waiting,
                summary: "waiting".to_string(),
                question: None,
                reviewed: false,
            }))
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let ran = Arc::new(AtomicUsize::new(0));
    let executor: Arc<dyn Executor> = Arc::new(Counting {
        ran: Arc::clone(&ran),
    });

    // Occupy every ordinary slot. `pass` is the synchronous path, so each
    // turn has finished before the next check and the slot accounting is
    // deterministic.
    for index in 0..crate::MAX_WORKERS {
        supervisor.receive(&ask(&format!("background {index}"), &format!("th{index}")));
    }
    runtime.pass(executor.as_ref());
    assert_eq!(
        ran.load(Ordering::SeqCst),
        crate::MAX_WORKERS,
        "the machine workers should have started"
    );
    // A Waiting report releases the slot; re-take them so the board is
    // full when the person speaks.
    for index in 0..crate::MAX_WORKERS {
        let ticket = supervisor
            .view()
            .rows()
            .iter()
            .find(|row| row.thread == format!("th{index}"))
            .map(|row| row.id.clone())
            .expect("background ticket");
        let _ = supervisor.answer(&ticket, "keep going");
    }
    runtime.pass(executor.as_ref());

    // The person answers a question on a *new* ticket while every slot is
    // busy: it must start anyway.
    supervisor.receive(&ask("what did you change?", "person-th"));
    let ticket = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.thread == "person-th")
        .map(|row| row.id.clone())
        .expect("person ticket");
    supervisor
        .report(
            &ticket,
            Report {
                state: ReportState::Waiting,
                summary: "which branch?".to_string(),
                question: Some("which branch?".to_string()),
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.answer(&ticket, "main").expect("answer");

    let before = ran.load(Ordering::SeqCst);
    runtime.pass(executor.as_ref());
    assert!(
        ran.load(Ordering::SeqCst) > before,
        "the answered ticket must start even with every normal slot taken"
    );
}

/// The detached path must honour the same reserved slot.
///
/// `pass` and `pass_detached` are separate dispatch loops, and only the
/// detached one runs in production. A fix that lands in `pass` alone would
/// pass every test while the product still queued a person behind their
/// own workers.
#[test]
fn the_detached_path_counts_an_answer_as_person_work() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Blocking {
        started: Arc<AtomicUsize>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Executor for Blocking {
        fn run(&self, _: &str, _prompt: &str, _c: &CancelToken) -> Result<Delivery, String> {
            self.started.fetch_add(1, Ordering::SeqCst);
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(Delivery::built_in(Report {
                state: ReportState::Ready,
                summary: "done".to_string(),
                question: None,
                reviewed: false,
            }))
        }
    }

    let supervisor = Arc::new(Supervisor::new());
    let runtime = Runtime::new(Arc::clone(&supervisor));
    let started = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor: Arc<dyn Executor> = Arc::new(Blocking {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });

    // One answered question that is ready to run, and MAX_WORKERS busy
    // background tickets, all dispatched through the detached path.
    for index in 0..crate::MAX_WORKERS {
        supervisor.receive(&ask(&format!("background {index}"), &format!("th{index}")));
    }
    runtime.pass_detached(Arc::clone(&executor));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < crate::MAX_WORKERS
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        started.load(Ordering::SeqCst),
        crate::MAX_WORKERS,
        "the board must be full"
    );

    // The person answers on a fourth ticket.
    supervisor.receive(&ask("what changed?", "person-th"));
    let ticket = supervisor
        .view()
        .rows()
        .iter()
        .find(|row| row.thread == "person-th")
        .map(|row| row.id.clone())
        .expect("person ticket");
    supervisor
        .report(
            &ticket,
            Report {
                state: ReportState::Waiting,
                summary: "which branch?".to_string(),
                question: Some("which branch?".to_string()),
                reviewed: false,
            },
        )
        .expect("report");
    supervisor.answer(&ticket, "main").expect("answer");

    let before = started.load(Ordering::SeqCst);
    runtime.pass_detached(Arc::clone(&executor));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while started.load(Ordering::SeqCst) == before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let extra = started.load(Ordering::SeqCst) > before;
    release.store(true, Ordering::SeqCst);
    assert!(
        extra,
        "the detached path must start an answered ticket with every normal slot taken"
    );
}
