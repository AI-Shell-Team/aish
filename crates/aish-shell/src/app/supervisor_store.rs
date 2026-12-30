use super::*;

impl AishShell {
    /// Build the supervisor seam once at startup.
    ///
    /// `Daemon`/`Auto` modes discover (or spawn) the resident daemon and talk
    /// to it over the socket; `Local`, and every failure to reach a daemon,
    /// keep today's in-process supervisor. The caller wires the returned
    /// client into `/delegate` and the panel; the in-process supervisor fields
    /// stay for the local path and stay untouched on the daemon path.
    pub(super) fn build_supervisor_client(
        &mut self,
        mode: aish_config::SupervisorMode,
    ) -> Option<Arc<dyn crate::supervisor_client::SupervisorClient>> {
        if mode == aish_config::SupervisorMode::Local {
            return None;
        }
        // Already running?
        if let Some(ipc) = live_daemon() {
            tracing::info!("supervisor: using resident daemon");
            return Some(Arc::new(crate::supervisor_client::DaemonClientHost::new(
                ipc,
            )));
        }
        if mode == aish_config::SupervisorMode::Daemon {
            tracing::warn!("supervisor daemon requested but not reachable; staying local");
            return None;
        }
        // Everything below decides who writes supervisor.db, so it happens
        // under one lock across the whole machine:
        //
        // - a daemon must not start while a local writer holds the store (each
        //   rewrites the whole table set, so the second erases the first's
        //   tickets and approval cards);
        // - two shells must not both start a daemon (`bind_socket` replaces the
        //   socket file, so the first daemon keeps saving with nothing able to
        //   reach it);
        // - a local writer must not take the lease while a daemon is starting.
        //
        // Losing the lock means someone else is mid-decision; this shell then
        // declines to spawn *and* declines the store (the local opener takes the
        // same lock), so a daemon the other shell started is never raced.
        let store_path = supervisor_store_path();
        let spawn_lock = store_path
            .as_deref()
            .and_then(|path| lock_daemon_spawn(path, SPAWN_LOCK_WAIT_TRIES));
        if store_path.is_some() && spawn_lock.is_none() {
            // Another shell is starting a daemon right now. Not waiting here
            // keeps startup bounded, but its child may still come up and take
            // the store — so this session must not own the file. Flagging the
            // spawn as unconfirmed is what makes the local path memory-only.
            tracing::warn!(
                "supervisor: another shell is starting the daemon; keeping this board in memory"
            );
            self.supervisor_spawn_unconfirmed = true;
            return None;
        }

        // A daemon writes the store, so it must not be started while a local
        // writer holds it. That state is ordinary — a second shell in `local`
        // mode, or one that fell back here — and the answer is to stay local
        // (memory-only) rather than to spawn.
        if let Some(path) = store_path.as_deref() {
            if another_shell_owns_store(path) {
                tracing::warn!(
                    path = %path.display(),
                    "supervisor: a local writer owns the store; not starting a daemon"
                );
                return None;
            }
        }
        // A daemon writes the store without taking a lease, so the check above
        // cannot see it. The sidecar names it, and its pid is only accepted when
        // the process really is a supervisor daemon: a live one that failed its
        // ping is wedged or mid-restart, and spawning a second one would replace
        // the socket file under it while it kept saving. Staying local is
        // recoverable; two daemons rewriting one table set is not.
        if let Some(pid) = daemon_owning_store_pid() {
            tracing::warn!(
                pid,
                "supervisor: daemon is alive but not answering; not starting a second one"
            );
            return None;
        }
        // Auto: spawn one, bounded by the same 8 s startup window the PTY
        // daemon uses. Failure falls back silently — the in-process path is
        // always there.
        let _spawn_lock = spawn_lock;
        match spawn_supervisor_daemon() {
            Ok(()) => {
                for _ in 0..40 {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if let Some(ipc) = live_daemon() {
                        tracing::info!("supervisor: daemon spawned and reachable");
                        return Some(Arc::new(crate::supervisor_client::DaemonClientHost::new(
                            ipc,
                        )));
                    }
                }
                tracing::warn!("supervisor daemon did not come up in 8s; staying local");
                // The child may still wake up and open the store. Treat the
                // store as not-ours for this run: a process that starts writing
                // seconds later would otherwise erase what this shell saved.
                self.supervisor_spawn_unconfirmed = true;
                None
            }
            Err(err) => {
                tracing::warn!(%err, "could not spawn the supervisor daemon; staying local");
                None
            }
        }
    }

    /// Show expand panel for browsing collapsed output history.
    /// `/delegate <task>` — hand a task to the background supervisor.
    ///
    /// This is the only way to start persistent work: the interactive AI path
    /// stays a single foreground turn, so nothing is ever run twice.
    ///
    /// Daemon mode forwards the trigger and stops there: the daemon owns the
    /// store and the pass loop. Local mode receives and persists. Both print
    /// the handoff, so a request that created no ticket says so instead of the
    /// old unconditional "delegated".
    pub(super) fn handle_delegate_command(&mut self, parts: &[&str]) {
        let Some(trigger) = delegate_trigger(parts, self.session_uuid.as_str(), &self.state.cwd)
        else {
            println!("{}", t("shell.delegate.usage"));
            return;
        };
        // The master switch outranks the client: with the feature off, no
        // daemon is consulted and no ticket is created — locally or remotely.
        if !self.config.supervisor_enabled() {
            println!("{}", theme::warning(&t("shell.supervisor.disabled_hint")));
            return;
        }
        let handoff = match self.supervisor_client.as_ref() {
            Some(client) => match client.receive(&trigger) {
                Ok(handoff) => handoff,
                Err(err) => {
                    println!("{}", theme::error(&format!("delegate failed: {err}")));
                    return;
                }
            },
            None => {
                // Local mode answers the same way the daemon does: the
                // decision alone cannot tell a created ticket from a request
                // the open ticket already carries, so the handoff is what gets
                // printed.
                let handoff = aish_supervisor::DelegateHandoff::from_outcome(
                    &self.supervisor.receive_with_tickets(&trigger),
                );
                // Persist before telling the user: a ticket accepted in memory
                // but not on disk would vanish on a crash right after
                // "started".
                self.persist_supervisor();
                handoff
            }
        };
        println!("{}", delegate_handoff_line(&handoff));
    }

    /// `/proactive` — open the fullscreen supervisor with the proactive panel.
    ///
    /// Closing the overlay returns to the supervisor console; `Ctrl+C` leaves
    /// the fullscreen. This makes `/proactive` a way into the board on machines
    /// whose Shift+Tab chord is taken over.
    pub(super) fn handle_proactive_command(&mut self) {
        self.run_fullscreen_mode_with_proactive(true);
    }

    /// `/supervisor` — open the fullscreen supervisor console directly.
    ///
    /// The slash-command equivalent of Shift+Tab, for terminals where that
    /// chord does something else.
    pub(super) fn handle_supervisor_command(&mut self) {
        self.run_fullscreen_mode();
    }

    /// `/schedule <every Ns|Nm|Nh> <task>` — register a periodic task.
    ///
    /// The daemon's scheduler turns a due timer into a Timer trigger; in
    /// local mode the timers live in this shell and never fire (there is no
    /// clock here), so registering without a daemon is refused rather than
    /// silently accepted.
    pub(super) fn handle_schedule_command(&mut self, parts: &[&str]) {
        // The master switch outranks the client: with the feature off, no
        // daemon is consulted and no timer is registered anywhere.
        if !self.config.supervisor_enabled() {
            println!("{}", theme::warning(&t("shell.supervisor.disabled_hint")));
            return;
        }
        let Some(client) = self.supervisor_client.clone() else {
            println!("{}", theme::warning(&t("shell.schedule.needs_daemon")));
            return;
        };
        // Parse: /schedule every 30s check CI  |  /schedule unschedule <id>
        let rest: Vec<&str> = parts.iter().skip(1).copied().collect();
        if rest.first() == Some(&"unschedule") {
            let Some(id) = rest.get(1) else {
                println!("usage: /schedule unschedule <id>");
                return;
            };
            // A refused unschedule is reported, not swallowed: printing
            // "unscheduled" for a timer that is still registered is the worst
            // kind of feedback — the person stops watching a job that will
            // still fire.
            match client.unschedule(id) {
                Ok(true) => println!("unscheduled {id}"),
                Ok(false) => println!("{}", theme::warning(&format!("没有 {id} 这个定时任务"))),
                Err(err) => println!("{}", theme::error(&format!("unschedule failed: {err}"))),
            }
            return;
        }
        let parse = parse_schedule_args(&rest, self.session_uuid.as_str());
        let Some((timer, task)) = parse else {
            println!("usage: /schedule every <Ns|Nm|Nh> <task...>");
            println!("       /schedule run <Ns|Nm|Nh> <command...>");
            println!("       /schedule unschedule <id>");
            return;
        };
        let kind = match timer.kind {
            aish_supervisor::TimerKind::Command => "命令",
            aish_supervisor::TimerKind::Goal => "目标",
        };
        match client.schedule(&timer) {
            Ok(()) => {
                let mut args = std::collections::HashMap::new();
                args.insert("id".to_string(), timer.id.clone());
                println!("{}", t_with_args("shell.schedule.started", &args));
                println!("{}", theme::dim(&format!("{kind} · {task}")));
            }
            Err(err) => println!("{}", theme::error(&format!("schedule failed: {err}"))),
        }
    }

    /// The directory workers run in, when isolation is available.
    ///
    /// `AISH_SUPERVISOR_WORK_ROOT` overrides it; the default sits next to the
    /// session data so a worker's scratch files are found where the user
    /// already looks for shell state.
    pub(super) fn supervisor_work_root(&self) -> Option<std::path::PathBuf> {
        if let Ok(configured) = std::env::var("AISH_SUPERVISOR_WORK_ROOT") {
            let path = std::path::PathBuf::from(configured);
            return std::fs::create_dir_all(&path).ok().map(|()| path);
        }
        let base = dirs::data_local_dir()?.join("aish").join("work");
        std::fs::create_dir_all(&base).ok()?;
        Some(base)
    }

    /// Open the supervisor store for this process, if this process may write it.
    ///
    /// Returns the notice to show a person when the board cannot be durable, or
    /// `None` when the store was taken (or there is nothing to take).
    ///
    /// Outcomes, all of them recoverable:
    ///
    /// - The lease is taken and the store reads completely → the in-process
    ///   supervisor is rebuilt from disk and every later pass saves.
    /// - Another process holds the lease → this shell keeps the board in memory.
    ///   Writing would erase that process's tickets: `Store::save` rewrites the
    ///   whole table set, so "two writers" here means "one writer plus data
    ///   loss", not a merge.
    /// - A live daemon owns the file → same, because it never takes the lease
    ///   and so is invisible to it.
    /// - The file cannot be opened or read → same, plus a notice, because a
    ///   start that silently forgets a person's accepted work is the bug this
    ///   whole path exists to prevent.
    ///
    /// Nothing here panics: a read-only `$XDG_DATA_HOME`, a full disk or a
    /// foreign user's file must not make the shell unusable — the supervisor is
    /// an enhancement, and the shell around it works without durable tickets.
    pub(super) fn open_local_supervisor_store(&mut self) -> Option<StoreNotice> {
        // A disabled supervisor never owns the store: taking the lease here
        // would block a future daemon for a feature the user turned off.
        if !self.config.supervisor_enabled() {
            return None;
        }
        let path = supervisor_store_path()?;

        // Serialized against daemon spawning: `build_supervisor_client` either
        // decides to spawn or gives up, and only one of the two outcomes may own
        // the file. Without this lock the decisions interleave — this shell
        // takes the lease while another shell has already passed its "is a
        // local writer around" check — and the result is a daemon and a local
        // writer at once, which is the corruption, not a slower start.
        //
        // Not getting the lock means someone else is deciding right now, and
        // their daemon may come up and take the file. This session stays in
        // memory: the only answer that cannot lose their work. One attempt
        // only — a person who chose `local` should not wait for a daemon they
        // did not ask for, and the spawn decision already waited its turn.
        let Some(_spawn_lock) = lock_daemon_spawn(&path, 1) else {
            tracing::warn!(
                path = %path.display(),
                "supervisor: another aish is starting the daemon; keeping this board in memory"
            );
            return Some(StoreNotice::warn(spawn_pending_notice()));
        };

        // Take the lease before opening the store: `Location::open` creates the
        // file and its schema, so a shell that lost the race would be mutating
        // the winner's store from the moment it started. Held in a local until
        // the very end: a lease without a working store handle would be a
        // promise this process cannot keep.
        let lease = match acquire_store_lease(&path) {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                // Another aish holds it. Saying so is not noise: without it the
                // person delegates, reads "started", and wonders on the next
                // launch why the ticket is gone.
                tracing::info!(
                    path = %path.display(),
                    "supervisor: another process owns the store; keeping this board in memory"
                );
                return Some(StoreNotice::quiet(store_busy_notice()));
            }
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "supervisor: store lease unavailable");
                return Some(StoreNotice::warn(store_lease_notice()));
            }
        };

        // A daemon is a writer the lease cannot see: it never takes one, so a
        // successful lease here proves only that no other *shell* is writing.
        // That makes this the one owner an in-process supervisor cannot share a
        // file with — and the fallback path lands here routinely, because
        // `build_supervisor_client` degrades to local whenever the ping fails.
        // A slow or wedged daemon keeps saving; a local board then rewrites the
        // same tables and the daemon's next save erases this shell's tickets and
        // approvals, or vice versa. So: memory only, and say why.
        //
        // Checked after the lease on purpose: whichever shell spawned a daemon
        // waits here while it comes up, so the answer is about a daemon that
        // exists now rather than one about to.
        if let Some(pid) = daemon_owning_store_pid() {
            tracing::warn!(
                pid,
                path = %path.display(),
                "supervisor: local fallback while a daemon owns the store"
            );
            return Some(StoreNotice::warn(store_daemon_owns_notice(pid)));
        }

        let store = match aish_supervisor::Location::File(path.clone()).open() {
            Ok(store) => store,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "supervisor: store open failed");
                // Exclusivity is not ownership of a usable store: `lease` is
                // dropped here, so the next process may try.
                return Some(StoreNotice::warn(store_lease_notice()));
            }
        };

        // A partial read is not a state to build on: `try_load` reports the
        // failing table instead of handing back an empty one, and `save` would
        // then delete every row this read never saw.
        let restored = match store.try_load() {
            Ok(state) => state,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "supervisor: store load failed");
                return Some(StoreNotice::warn(store_load_notice(&err)));
            }
        };

        if restored != aish_supervisor::Persisted::default() {
            let queued = self.supervisor.export().effects;
            let merged = aish_supervisor::Persisted {
                tickets: restored.tickets,
                // Effects already queued in this process win; the stored ones
                // are appended so nothing decided earlier is dropped.
                effects: restored.effects.into_iter().chain(queued).collect(),
                timers: restored.timers,
                decisions: restored.decisions,
                watch: restored.watch,
                notices: restored.notices,
                explore: restored.explore,
                timer_health: restored.timer_health,
                grants: restored.grants,
                proactive_state: restored.proactive_state,
                proactive_log: restored.proactive_log,
                timer_runs: restored.timer_runs,
                timer_run_totals: restored.timer_run_totals,
            };
            self.supervisor =
                std::sync::Arc::new(aish_supervisor::Supervisor::from_persisted(merged));
            // `from_persisted` builds a fresh supervisor, so the policy the
            // constructor installed is not carried over; without this a
            // restarted shell would retry with the compiled-in defaults while
            // the config says otherwise.
            self.supervisor
                .set_retry_policy(aish_supervisor::RetryPolicy::new(
                    self.config.supervisor.max_attempts,
                    self.config.supervisor.retry_backoff_secs,
                ));
            self.supervisor.set_proactive_policy(
                crate::board_proactive::effective_proactive_policy(&self.config.supervisor),
            );
        }
        // `supervisor_runtime` is built after this call and captures the new
        // `Arc`, so restoring here reaches the pass loop too. Store and lease
        // are installed together: from here on this process is the writer, and
        // the lease is what the next shell's opener will see.
        self.supervisor_store = Some(store);
        self._supervisor_lease = Some(lease);
        None
    }

    /// Write the supervisor's state to disk, if a store is configured.
    ///
    /// Failure stays non-fatal — a full disk or a revoked lease must not stop
    /// the shell — but it is reported once per fault episode instead of only
    /// being logged: a board that silently stops being durable is exactly how
    /// accepted work appears to disappear on the next start.
    pub(super) fn persist_supervisor(&self) {
        // A disabled supervisor keeps its in-memory state but never writes:
        // the store stays with whoever owns it (a daemon), and no ticket
        // state changes while the feature sleeps. Nothing is erased.
        if !self.config.supervisor_enabled() {
            return;
        }
        let Some(store) = self.supervisor_store.as_ref() else {
            return;
        };
        // A daemon that appeared after startup owns the file now. Writing would
        // erase whatever it has accepted; the local board keeps working in
        // memory, which is the only honest option left.
        if !self.supervisor_store_guard.writable() {
            if self.supervisor_store_guard.take_notice() {
                let line = match self.supervisor_store_guard.owner_pid() {
                    Some(pid) => store_daemon_owns_notice(pid),
                    None => store_lease_notice(),
                };
                tracing::warn!("supervisor: store taken over by a daemon; saving disabled");
                println!("{}", theme::warning(&line));
            }
            return;
        }
        match self.supervisor.save(store) {
            Ok(()) => self.supervisor_write_fault.clear(),
            Err(err) => {
                self.supervisor_write_fault.record();
                if self.supervisor_write_fault.take_report() {
                    tracing::warn!(%err, "failed to persist supervisor state");
                    println!("{}", theme::warning(&store_write_fault_notice(&err)));
                } else {
                    // A latched fault still failing: the person already knows,
                    // and a warning per prompt line would bury the prompt.
                    tracing::debug!(%err, "supervisor state still not persisted");
                }
            }
        }
    }

    /// Report one shell command's outcome to whoever owns the `cmdfail` watch.
    ///
    /// The shell runs commands whether or not a supervisor exists, so a missing
    /// seam is not an error: the watch simply has no rate to show. Failure is
    /// logged at debug because it happens once per prompt line.
    pub(super) fn report_command_outcome(&self, ok: bool) {
        // The feature is off: no one owns the `cmdfail` watch, so the report
        // would land nowhere. Keep it that way instead of feeding an in-memory
        // supervisor that is not supposed to be running.
        if !self.config.supervisor_enabled() {
            return;
        }
        match self.supervisor_client.as_ref() {
            Some(client) => {
                if let Err(err) = client.record_command(ok) {
                    tracing::debug!(%err, "supervisor: could not report the command outcome");
                }
            }
            // No daemon: the in-process supervisor owns the same window, and
            // reaching it directly keeps local mode's rate identical.
            None => self.supervisor.record_command_outcome(ok),
        }
    }
}

#[cfg(test)]
mod supervisor_store_tests {
    use super::{
        acquire_store_lease, another_shell_owns_store, lease_lock_path, lock_daemon_spawn,
        spawn_lock_path, store_busy_notice, store_daemon_owns_notice, store_lease_notice,
        store_load_notice, store_write_fault_notice, StoreGuard, StoreWriteFault,
    };

    /// The lease exists to stop a second writer, so "one holder at a time" is
    /// the property under test, not the file layout.
    #[test]
    fn a_second_lease_on_the_same_store_is_refused_while_the_first_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("supervisor.db");

        let first = acquire_store_lease(&store).expect("lease can be taken");
        assert!(first.is_some(), "the first holder must get the lease");
        assert!(
            acquire_store_lease(&store)
                .expect("lease can be probed")
                .is_none(),
            "a second writer on one store must be refused, not queued"
        );

        // Dropping the descriptor is the whole release protocol: no cleanup
        // call, no stale file that blocks the next shell.
        drop(first);
        assert!(
            acquire_store_lease(&store)
                .expect("lease can be retaken")
                .is_some(),
            "the lease must be available again once its holder exits"
        );
    }

    /// A lease path is derived from the store it protects, so two stores in the
    /// same directory must never share one lock.
    #[test]
    fn leases_on_different_stores_do_not_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("a.db");
        let two = dir.path().join("b.db");
        let held = acquire_store_lease(&one)
            .expect("first lease")
            .expect("taken");
        assert!(acquire_store_lease(&two).expect("second lease").is_some());
        drop(held);
    }

    #[test]
    fn the_spawn_lock_lives_beside_the_store_it_serializes() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("supervisor.db");
        let lock = spawn_lock_path(&store);
        assert_eq!(lock.parent(), store.parent());
        assert_ne!(lock, store, "the spawn lock must not be the store itself");

        let held = lock_daemon_spawn(&store, 1).expect("spawn lock is takeable");
        drop(held);
        // Released on drop, so the next shell can spawn after a crash.
        assert!(lock_daemon_spawn(&store, 1).is_some());
    }

    /// The fault latch is what keeps a full disk from printing on every prompt
    /// line: one report per episode, and a fresh one after a recovery.
    #[test]
    fn a_store_write_fault_is_reported_once_and_rearmed_by_a_success() {
        let fault = StoreWriteFault::default();
        assert!(!fault.take_report(), "a healthy store reports nothing");

        fault.record();
        fault.record();
        assert!(fault.take_report(), "the first failure is reported");
        assert!(!fault.take_report(), "repeats stay silent");

        fault.clear();
        assert!(!fault.take_report(), "a recovered store reports nothing");

        fault.record();
        assert!(fault.take_report(), "a later fault is reported afresh");
    }

    /// The notices are what a person reads instead of "the board silently
    /// forgot my tickets", so they must carry the reason and the consequence.
    #[test]
    fn store_notices_name_the_reason_and_the_consequence() {
        let write = store_write_fault_notice("disk full");
        assert!(write.contains("disk full"), "{write}");
        assert!(write.contains("memory-only"), "{write}");

        let read = store_load_notice("no such table: ticket");
        assert!(read.contains("no such table"), "{read}");
        assert!(
            read.contains("untouched"),
            "a failed read must promise the file is not overwritten: {read}"
        );

        let lease = store_lease_notice();
        assert!(lease.contains("memory-only"), "{lease}");
        assert!(lease.contains("another process"), "{lease}");

        let busy = store_busy_notice();
        assert!(busy.contains("another aish session"), "{busy}");
        assert!(
            busy.contains("memory"),
            "a second session must be told the board is memory-only: {busy}"
        );

        let daemon = store_daemon_owns_notice(4242);
        assert!(daemon.contains("4242"), "{daemon}");
        assert!(daemon.contains("memory"), "{daemon}");
    }

    /// The lease lives in a sidecar: starting a shell must not create (or even
    /// touch) a zero-byte `supervisor.db` just to take a lock.
    #[test]
    fn taking_the_lease_leaves_the_database_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("supervisor.db");
        let lease = acquire_store_lease(&store).expect("lease").expect("taken");
        assert!(
            !store.exists(),
            "the store file must not be created by a lock"
        );
        assert!(
            lease_lock_path(&store).exists(),
            "the lock itself is a sidecar next to the store"
        );
        assert_ne!(lease_lock_path(&store), spawn_lock_path(&store));
        drop(lease);
    }

    /// The spawner's own gate: a held lease means "a local writer is around",
    /// which is what stops a daemon from being started under it.
    #[test]
    fn a_held_lease_reads_as_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("supervisor.db");
        assert!(
            !another_shell_owns_store(&store),
            "a free store has no writer"
        );
        let held = acquire_store_lease(&store).expect("lease").expect("taken");
        assert!(another_shell_owns_store(&store));
        drop(held);
        assert!(!another_shell_owns_store(&store));
    }

    /// A takeover is what stops every later save. The latch is written directly
    /// here (the probe itself is a filesystem question, not this test's).
    #[test]
    fn a_taken_over_store_stops_being_writable_and_reports_once() {
        let guard = StoreGuard::default();
        assert!(!guard.take_notice(), "nothing was taken over yet");

        guard
            .superseded
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!guard.writable(), "a daemon owns the store now");
        assert!(guard.take_notice(), "the takeover is reported once");
        assert!(!guard.take_notice(), "and not again");
        assert!(
            guard.owner_pid().is_none(),
            "no pid was read, so the notice falls back to the generic text"
        );

        guard
            .owner_pid
            .store(4242, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(guard.owner_pid(), Some(4242));
    }

    /// The probe must be free while a daemon is already known to own the store:
    /// it sits on the prompt path.
    #[test]
    fn a_superseded_guard_does_not_probe_again() {
        let guard = StoreGuard::default();
        guard
            .superseded
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Any probe would rewrite this; the timestamp must survive untouched.
        guard
            .last_probe
            .store(7, std::sync::atomic::Ordering::Relaxed);
        assert!(!guard.writable());
        assert_eq!(
            guard.last_probe.load(std::sync::atomic::Ordering::Relaxed),
            7
        );
    }
}
