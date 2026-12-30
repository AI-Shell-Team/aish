use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use aish_config::ConfigModel;
use aish_supervisor::worker_channel::WorkerClient;

use super::turn::PROMPT_WAIT;
use super::WORKER_STATE_DIR_ENV;

// --- child side -------------------------------------------------------------

/// What a child did with its turn, for the CLI to turn into an exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnd {
    /// The turn finished and its text was sent to the host.
    Done(String),
    /// The worker needs a person; the question was sent and the turn ends.
    Asked(String),
    /// The turn hit its budget with the work unfinished. The reason says so,
    /// and the host was told the ending was incomplete.
    Incomplete(String),
    /// Nothing usable came out.
    Failed(String),
    /// The supervisor stopped the turn.
    Cancelled,
}

/// The tool slots a `--exec` worker turn runs with.
///
/// A child has no terminal, so PTY, vault and the question box stay empty: it
/// asks through `ask_supervisor` instead. The policy and memory slots are
/// filled from disk, because a worker must still refuse what the person's
/// policy forbids and must be able to record and recall memory.
///
/// Memory resolves through `MemoryManager::default_path`, which goes through
/// `ConfigLoader::config_dir`, so `AISH_CONFIG_DIR` applies and a sandbox never
/// reads the real profile. A file that cannot be opened degrades to "memory
/// unavailable" — the same best-effort behaviour the shell has — rather than
/// failing the turn. The scanner comes from the policy on disk so a secret the
/// model chose to remember is redacted both on the way in and on the way out.
pub(crate) fn worker_tool_slots() -> aish_tools::build::ToolSlots {
    let policy = aish_security::load_policy(None);
    let scanner = aish_security::SecurityManager::new(policy.clone())
        .secret_scanner()
        .clone();
    let memory: aish_memory::SharedMemoryManager = Arc::new(std::sync::Mutex::new(
        aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path()).ok(),
    ));
    aish_tools::build::ToolSlots {
        policy: Some(Arc::new(std::sync::Mutex::new(Some(policy)))),
        memory: Some(aish_tools::MemoryWiring {
            mm: memory,
            // A `--exec` child has no interactive session, so there is no
            // session UUID or host to stamp on an entry; both are optional
            // provenance.
            session_uuid: None,
            audit_host: None,
            scanner: Some(scanner),
        }),
        ..aish_tools::build::ToolSlots::default()
    }
}

/// Run one turn as a supervised worker child.
///
/// Called from `aish --exec` when the channel variable is present. Everything
/// this function decides is reported to the host before it returns: a question
/// becomes a `Question` line, a result a `Finished` line, and a stop is left as
/// the socket closing. The host never has to guess from an exit code alone.
pub fn run_child_turn(
    config: &ConfigModel,
    prompt: &str,
    dir: &Path,
    max_turns: u32,
    channel_path: &Path,
    ticket: &str,
) -> ChildEnd {
    run_child_turn_with(config, prompt, dir, max_turns, channel_path, ticket, false)
}

/// The person's mid-turn messages as the child receives them.
///
/// Pulled at each step of the child's own tool loop, which is the only place
/// that knows a step boundary. Empty between messages, so a step nobody
/// interrupted sends exactly what it would have sent without this source.
struct ChannelSteers {
    client: Arc<WorkerClient>,
}

impl aish_llm::StepNoticeSource for ChannelSteers {
    fn drain(&self) -> Vec<aish_llm::StepNotice> {
        self.client
            .try_steer()
            .into_iter()
            .map(|(id, text)| aish_llm::StepNotice::person_with_id(id, text))
            .collect()
    }

    /// A request that never reached the model did not deliver the message.
    ///
    /// The id was recorded when the step drained it; forget it before the turn
    /// reports `finished`, or the host would exclude it from recovery and the
    /// person's correction would be lost with the failed request.
    fn restore(&self, notices: Vec<aish_llm::StepNotice>) {
        let ids: Vec<String> = notices
            .iter()
            .filter_map(|notice| notice.raw_id().map(str::to_string))
            .collect();
        self.client.forget_steered(&ids);
    }
}

/// [`run_child_turn`], with a say over whether the child waits for follow-ups.
///
/// `converse` is explicit because the two shapes have different lifetimes: a
/// one-shot child must exit the moment it answers, or a host that never sends
/// another prompt leaves the process holding a worker slot. A conversing child
/// waits, which is what lets the hub's dialog continue a task instead of
/// starting a new one.
#[allow(clippy::too_many_arguments)]
pub fn run_child_turn_with(
    config: &ConfigModel,
    prompt: &str,
    dir: &Path,
    max_turns: u32,
    channel_path: &Path,
    ticket: &str,
    converse: bool,
) -> ChildEnd {
    use aish_llm::{PromptContext, ToolLoopConfig};
    use aish_supervisor::worker_channel::{CHANNEL_ENV, CONNECT_BUDGET};

    let _ = CHANNEL_ENV;
    let dialog_dir = match std::env::var_os(WORKER_STATE_DIR_ENV) {
        Some(value) => std::path::PathBuf::from(value),
        None => {
            // Never fall back to the project directory: a worker's dialog
            // belongs beside the ticket's scratch artifacts, and writing it
            // into the project tree would leak the conversation into a repo.
            let why = format!(
                "{WORKER_STATE_DIR_ENV} is not set; refusing to write the dialog into the project directory"
            );
            eprintln!("aish exec: {why}");
            return ChildEnd::Failed(why);
        }
    };
    let base = Arc::new(crate::llm_session_from_config(config));
    let cancel = aish_supervisor::runtime::CancelToken::new();
    let client = match WorkerClient::connect(channel_path, CONNECT_BUDGET, cancel.clone()) {
        Ok(client) => Arc::new(client),
        Err(err) => {
            eprintln!("aish exec: cannot reach the supervisor channel: {err}");
            return ChildEnd::Failed(format!("channel connect failed: {err}"));
        }
    };
    if let Err(err) = client.ready(ticket) {
        eprintln!("aish exec: channel handshake failed: {err}");
        return ChildEnd::Failed(format!("channel handshake failed: {err}"));
    }

    // The child's own session: the same provider and window the supervisor
    // configured, with the worker tool set and no terminal-only tools.
    let mut session = base.create_subsession();
    let slots = worker_tool_slots();
    for tool in
        aish_tools::build::build_tools(config, &slots, aish_tools::build::ToolProfile::Worker)
    {
        session.register_tool(tool);
    }
    // A person's correction travels over the channel and is handed to the
    // session at its next step; the loop, not this file, picks the moment.
    session.set_step_notice_source(Arc::new(ChannelSteers {
        client: Arc::clone(&client),
    }));

    // Confirmation: the host owns the policy, so the child only transports the
    // question. A missing answer is a refusal — for every tier.
    let approval_timeout = config.supervisor.stall_timeout();
    let request_client = Arc::clone(&client);
    session.set_confirmation_callback(Arc::new(move |ctx| {
        use aish_llm::ApprovalChoice;
        let request = crate::approval_request_for(ctx);
        match request_client.request_approval(&request, approval_timeout) {
            aish_supervisor::decision::ApprovalOutcome::Approved => ApprovalChoice::Once,
            aish_supervisor::decision::ApprovalOutcome::Denied => ApprovalChoice::Deny,
        }
    }));

    // Live feedback: the SESSIONS column and the output window are built from
    // these, not from the final text.
    let event_client = Arc::clone(&client);
    let window = base.context_window_tokens();
    // Streaming text is batched here, in the child, before it reaches the
    // wire: a delta per token would be hundreds of lines a second for text the
    // panel renders once. The batching policy lives in `crate::blocks`, so the
    // in-process worker groups its deltas identically.
    let stream = Arc::new(parking_lot::Mutex::new(crate::blocks::BlockStream::new()));
    session.set_event_callback(Arc::new(move |event| {
        use aish_core::LlmEventType;
        match event.event_type {
            LlmEventType::ToolExecutionStart => {
                let name = event
                    .data
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let target = event
                    .data
                    .get("tool_args")
                    .map(child_tool_target)
                    .unwrap_or_default();
                let _ = event_client.tool_start(name, &target, event.timestamp as u64);
            }
            LlmEventType::ToolExecutionEnd => {
                let name = event
                    .data
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let ok = event
                    .data
                    .get("ok")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let _ = event_client.tool_end(name, ok);
            }
            LlmEventType::GenerationStart => {
                if let Some(estimate) = event.data.get("prompt_estimate").and_then(|v| v.as_u64()) {
                    let _ = event_client.context(crate::ctx_percent(estimate, window));
                }
            }
            _ => {}
        }
        // The structured transcript: deltas are coalesced, tool boundaries
        // close the open block and open a card of their own.
        {
            let actions = {
                let mut stream = stream.lock();
                crate::blocks::apply_event(&mut stream, &event, Instant::now())
            };
            for action in actions {
                match action {
                    crate::blocks::BlockAction::Delta(payload) => {
                        let _ = event_client.delta(payload.kind, payload.replace, &payload.text);
                    }
                    crate::blocks::BlockAction::Block(block) => {
                        let _ = event_client.block(&block);
                    }
                }
            }
        }
        if let Some(line) = crate::worker_event_line(&event) {
            let _ = event_client.log(&line);
        }
        None
    }));

    // A worker's only way to reach a person: the question is sent to the host
    // and the turn ends, so the answer arrives as the next turn's input.
    let questions = aish_tools::ask_supervisor::QuestionSink::new();
    session.register_shared_tool(aish_tools::ask_supervisor::AskSupervisorTool::shared(
        questions.clone(),
    ));

    // Bridge the host's stop into the session: the model stream, the bash tool
    // and the Python tool all watch the session token. A listener rather than a
    // thread polling every 100 ms, for the same reason the host side uses one:
    // the child must stop when it is told, not at its next tick.
    let session_cancel = session.cancellation_token_arc();
    let channel_cancel = client.cancel_token();
    if channel_cancel.is_cancelled() {
        session_cancel.cancel();
    } else {
        let session_cancel = std::sync::Arc::clone(&session_cancel);
        channel_cancel.on_cancel(std::sync::Arc::new(move || session_cancel.cancel()));
    }

    // The ticket's standing rules: the person's preferences and the
    // environment facts a worker's task may depend on. Read here, in the child,
    // because this process is the worker — the in-process path injects the same
    // block from the same file, so a ticket behaves the same whichever rung ran
    // it. Opened through `ConfigLoader::config_dir`, so `AISH_CONFIG_DIR`
    // applies and a sandbox never reads the real profile. A missing or
    // unreadable store simply means "no standing rules", never a failed turn.
    let memory = {
        let scanner = aish_security::load_policy(None);
        let scanner = aish_security::SecurityManager::new(scanner);
        aish_supervisor::memory::SupervisorMemory::open(
            &aish_config::ConfigLoader::config_dir(),
            scanner.secret_scanner().clone(),
        )
        .ok()
        .map(|store| store.worker_block(aish_supervisor::memory::WORKER_BLOCK_BYTES))
        .unwrap_or_default()
    };

    let loop_config = ToolLoopConfig {
        max_turns,
        // An empty *present* system message: the prompt assembly only emits the
        // system turn when it is `Some`, and that turn carries the tool
        // appendix. `None` leaves the model inventing its own envelope. The
        // worker contract is the base the appendix is merged onto, with the
        // person's standing rules after it — the same composition the
        // in-process rung uses, from the same constant.
        system_message: Some(aish_supervisor::card::worker_system_message(&memory)),
        prompt_context: PromptContext::MainChat,
        // The host paints blocks from the channel as they arrive: a long
        // model call shows reasoning and prose instead of a silent spinner.
        // A dead stream is retried once without streaming inside the loop, so
        // the turn's result does not depend on this.
        stream: true,
        ..ToolLoopConfig::default()
    };
    let user = crate::worker_user_message(prompt, Some(dir));

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let why = format!("no runtime: {err}");
            let _ = client.finished(false, &why, false);
            return ChildEnd::Failed(why);
        }
    };
    // Every turn so far, replayed as context for the next one. `run_tool_loop`
    // builds its message list from scratch on each call, so a follow-up without
    // this would answer as if the first turn never happened — the model would
    // see a new question with no history behind it.
    let mut history: Vec<aish_llm::ChatMessage> = Vec::new();
    // A resumed worker starts from the conversation on disk, so a process that
    // ended — a stop, the idle timeout, a restart — does not cost the person
    // everything the worker already learned. Only the text turns are replayed:
    // the tool calls of a past turn are not something this model can re-execute,
    // and replaying them as prose would tell it work happened that did not.
    let dialog = crate::dialog::Dialog::in_dir(&dialog_dir);
    // A conversation on disk outlives the process, is replayed into every later
    // turn, and sits in a directory an earlier agent on the same ticket may
    // read. A token the person pasted or a worker quoted is redacted before it
    // is written, the same way the board's own transcript redacts its turns.
    let scanner = aish_security::SecurityManager::new(aish_security::load_policy(None))
        .secret_scanner()
        .clone();
    // What the person said for this turn, recorded with the answer it produced.
    let mut first_user_text = prompt.to_string();
    for turn in dialog.read() {
        let message = match turn.role.as_str() {
            "user" => aish_llm::ChatMessage::user(turn.text),
            _ => aish_llm::ChatMessage::assistant(turn.text),
        };
        history.push(message);
    }
    let mut next = user;
    // What the conversation ended with, once a turn is genuinely over.
    let ending: ChildEnd = loop {
        let outcome = runtime.block_on(aish_llm::agents::run_tool_loop_until_done(
            &session,
            &next,
            &history,
            &loop_config,
        ));

        if client.cancelled() {
            let _ = client.finished(false, "stopped by the person", false);
            break ChildEnd::Cancelled;
        }
        if let Some(question) = questions.take() {
            // A question ends the turn: the answer has to reach the worker as
            // the next turn's input, which is the host's job, not a reply here.
            let _ = client.question(&question);
            break ChildEnd::Asked(question);
        }
        // The loop that ran out of budget did not finish the task. Its text is
        // the last progress line, and handing that back as the answer (which
        // the old shape did, because the text was non-empty) is how a half-done
        // ticket reached the board marked `ready`. The host is told which it
        // is; the CLI exits non-zero for the same reason, so the standalone
        // `--exec` caller cannot mistake it for a result either.
        if outcome.status == aish_llm::LoopStatus::Incomplete {
            let why = aish_llm::incomplete_summary(max_turns, &outcome.text);
            // Send the worker's own closing report, not just the 160-char
            // summary. The host builds the result card and the reviewer's
            // bounded report from this text; dropping it here was why a
            // budget stop reached review with only its last line.
            let _ = client.finished(false, &outcome.text, true);
            break ChildEnd::Incomplete(why);
        }
        if outcome.text.trim().is_empty() {
            let why = format!("worker ended with {:?}", outcome.status);
            let _ = client.finished(false, &why, false);
            break ChildEnd::Failed(why);
        }
        if crate::looks_like_unescaped_tool_call(&outcome.text) {
            let why =
                "the model returned an unexecuted tool call instead of running it".to_string();
            let _ = client.finished(false, &why, false);
            break ChildEnd::Failed(why);
        }

        // This turn is an answer. Report it, then wait: the person may have
        // more to say, and a worker that exits here would make the hub's dialog
        // a transcript instead of a conversation.
        let _ = client.finished(true, &outcome.text, false);
        // Persist the exchange before anything can end the process, so a worker
        // that is stopped or times out can be resumed with its memory intact.
        dialog.append(&crate::dialog::Turn::user(
            aish_security::secret::redact_secrets(&first_user_text, &scanner),
        ));
        dialog.append(&crate::dialog::Turn::assistant(
            aish_security::secret::redact_secrets(&outcome.text, &scanner),
        ));
        history.push(next);
        history.extend(outcome.new_messages);

        if !converse {
            break ChildEnd::Done(outcome.text);
        }
        // Wait for the person. The wait is short and repeated: a host that is
        // alive but silent keeps the conversation open, while one that went away
        // ends it — the reader thread's exit closes the prompt channel, so a
        // dead socket wakes this at once instead of stranding the process.
        let text = loop {
            if client.cancelled() {
                break None;
            }
            match client.next_prompt(PROMPT_WAIT) {
                Some(text) => break Some(text),
                None if !client.host_alive() => break None,
                None => continue,
            }
        };
        let Some(text) = text else {
            break ChildEnd::Done(outcome.text);
        };
        if text.trim().is_empty() {
            break ChildEnd::Done(outcome.text);
        }
        first_user_text = text.clone();
        next = aish_llm::ChatMessage::user(text);
    };
    ending
}

/// The one-line target of a tool call, from its raw arguments.
///
/// The child sends the same summary the in-process worker's session row shows,
/// so both kinds of worker produce rows a person reads the same way.
pub fn child_tool_target(args: &serde_json::Value) -> String {
    use serde_json::Value;
    match args {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(|v| v.as_str()) {
                return crate::summarize(command);
            }
            if let Some(path) = map.get("path").and_then(|v| v.as_str()) {
                return crate::summarize(path);
            }
            if let Some(pattern) = map.get("pattern").and_then(|v| v.as_str()) {
                return crate::summarize(pattern);
            }
            crate::args_summary(args)
        }
        other => crate::summarize(&other.to_string()),
    }
}
