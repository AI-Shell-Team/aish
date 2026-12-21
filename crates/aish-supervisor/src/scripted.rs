//! A worker that reads its turns from a script instead of from a model.
//!
//! The end-to-end tests that matter for the supervisor are *multi-round*: one
//! ticket that asks a question, waits for the answer, then finishes; an approval
//! that only moves after a person decides; a monitor that fires between rounds.
//! Driving those through a real model is slow and nondeterministic, and driving
//! them through a fake `Hooks` tests the panel against a state machine the panel
//! invented.
//!
//! This executor is the third option: it plugs into the *real* daemon (same
//! socket, store, pass loop, IPC, approval channel, watches, persistence) and
//! answers each turn from a script. What a test then asserts is what the shipped
//! binary would do — ticket ids, stages, cards, session rows, context
//! percentages — with the one nondeterministic component replaced.
//!
//! The script is consumed in order and never rewinds. A turn past the end of the
//! script reports `Failed`, because a real worker that keeps working with nothing
//! left to do is exactly the silent hang the board must never show.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::domain::{Report, ReportState};
use crate::runtime::{CancelToken, Delivery, Executor};
use crate::session::{self, GenerationSet, SessionTable};

/// One structured block a scripted turn writes.
///
/// The scripted worker predates the block ring and is used to drive the real
/// daemon end-to-end, so it has to speak the same two shapes the wire does: a
/// finished block and a coalesced delta that extends the last one.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptedBlock {
    /// A finished block.
    Block(aish_core::OutputBlock),
    /// Coalesced text for the last block of `kind`.
    Delta {
        /// Which block it belongs to.
        kind: aish_core::BlockKind,
        /// Whether it replaces the last block instead of opening one.
        replace: bool,
        /// The block's text so far.
        text: String,
    },
}

/// One scripted turn.
#[derive(Debug, Clone)]
pub struct ScriptedTurn {
    /// What this turn reports.
    pub report: Report,
    /// Events to publish before the report lands.
    ///
    /// This is how a test drives the SESSIONS column and the context meter:
    /// `ToolExecutionStart`/`ToolExecutionEnd` become tool rows, and a
    /// `GenerationStart` carrying `prompt_estimate` sets `ctx_percent`.
    pub events: Vec<aish_core::LlmEvent>,
    /// Structured blocks to publish, in order.
    ///
    /// Separate from `events` because a block is what the panel renders, while
    /// an event is what the session row is built from; a test that asserts the
    /// transcript does not want to go through the event vocabulary.
    pub blocks: Vec<ScriptedBlock>,
    /// The worker's name on the resulting report (`aish`, `claude`, …).
    pub worker: String,
    /// Seconds to wait before the turn returns, so a test can observe the
    /// ticket *while* it runs.
    pub delay: std::time::Duration,
}

impl ScriptedTurn {
    /// A turn that reports `Ready` with `summary`.
    pub fn ready(summary: impl Into<String>) -> Self {
        Self {
            report: Report {
                state: ReportState::Ready,
                summary: summary.into(),
                question: None,
                reviewed: false,
            },
            events: Vec::new(),
            blocks: Vec::new(),
            worker: "scripted".to_string(),
            delay: std::time::Duration::ZERO,
        }
    }

    /// A turn that stops and asks a person.
    pub fn waiting(question: impl Into<String>) -> Self {
        Self {
            report: Report {
                state: ReportState::Waiting,
                summary: String::new(),
                question: Some(question.into()),
                reviewed: false,
            },
            events: Vec::new(),
            blocks: Vec::new(),
            worker: "scripted".to_string(),
            delay: std::time::Duration::ZERO,
        }
    }

    /// A turn that fails.
    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            report: Report {
                state: ReportState::Failed,
                summary: reason.into(),
                question: None,
                reviewed: false,
            },
            events: Vec::new(),
            blocks: Vec::new(),
            worker: "scripted".to_string(),
            delay: std::time::Duration::ZERO,
        }
    }

    /// Add a tool call to this turn (start + end, both recorded).
    pub fn with_tool(mut self, name: &str, target: &str, ok: bool, at: u64) -> Self {
        self.events.push(tool_start(name, target, at));
        self.events.push(tool_end(name, ok, at));
        self
    }

    /// Set the context reading this turn publishes.
    pub fn with_context(mut self, prompt_estimate: u64, at: u64) -> Self {
        self.events.push(generation_start(prompt_estimate, at));
        self
    }

    /// Add one finished block to this turn.
    pub fn with_block(mut self, block: aish_core::OutputBlock) -> Self {
        self.blocks.push(ScriptedBlock::Block(block));
        self
    }

    /// Add a coalesced delta to this turn.
    pub fn with_delta(
        mut self,
        kind: aish_core::BlockKind,
        replace: bool,
        text: impl Into<String>,
    ) -> Self {
        self.blocks.push(ScriptedBlock::Delta {
            kind,
            replace,
            text: text.into(),
        });
        self
    }

    /// Wait before reporting, so the ticket is observable mid-turn.
    pub fn after(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// A `ToolExecutionStart` event, in the shape the executor publishes.
pub fn tool_start(name: &str, target: &str, at: u64) -> aish_core::LlmEvent {
    aish_core::LlmEvent {
        event_type: aish_core::LlmEventType::ToolExecutionStart,
        data: serde_json::json!({
            "tool_name": name,
            "tool_call_id": format!("call-{name}-{at}"),
            "tool_args": { "target": target },
        }),
        timestamp: at as f64,
        metadata: None,
    }
}

/// A `ToolExecutionEnd` event.
pub fn tool_end(name: &str, ok: bool, at: u64) -> aish_core::LlmEvent {
    aish_core::LlmEvent {
        event_type: aish_core::LlmEventType::ToolExecutionEnd,
        data: serde_json::json!({
            "tool_name": name,
            "tool_call_id": format!("call-{name}-{at}"),
            "ok": ok,
            "output_preview": if ok { "done" } else { "failed" },
        }),
        timestamp: at as f64,
        metadata: None,
    }
}

/// A `GenerationStart` event carrying the prompt depth.
pub fn generation_start(prompt_estimate: u64, at: u64) -> aish_core::LlmEvent {
    aish_core::LlmEvent {
        event_type: aish_core::LlmEventType::GenerationStart,
        data: serde_json::json!({ "prompt_estimate": prompt_estimate }),
        timestamp: at as f64,
        metadata: None,
    }
}

/// The window line an event becomes, in the same wording the real worker uses.
fn event_line(event: &aish_core::LlmEvent) -> Option<String> {
    match event.event_type {
        aish_core::LlmEventType::ToolExecutionStart => {
            let name = event.data.get("tool_name").and_then(|v| v.as_str())?;
            Some(format!("→ {name} …"))
        }
        aish_core::LlmEventType::ToolExecutionEnd => {
            let name = event.data.get("tool_name").and_then(|v| v.as_str())?;
            let ok = event
                .data
                .get("ok")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Some(format!("{} {name}", if ok { "✓" } else { "✗" }))
        }
        aish_core::LlmEventType::GenerationStart => Some("[thinking]".to_string()),
        _ => None,
    }
}

/// The script itself, shared by every executor a factory hands out.
///
/// Each pass builds a fresh executor, so the queue lives outside it: a factory
/// that re-created the script per pass would restart the movie every 500 ms.
#[derive(Debug, Clone, Default)]
pub struct Script {
    turns: Arc<Mutex<VecDeque<ScriptedTurn>>>,
    /// What each turn was given, in order, so a test can assert on prompts
    /// (the ticket goal, a dependency card, an answer) without a model.
    prompts: Arc<Mutex<Vec<ScriptedPrompt>>>,
}

/// One turn's inputs, as the executor received them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptedPrompt {
    /// The ticket the turn belongs to.
    pub ticket: String,
    /// The prompt text the runtime built for this turn.
    pub prompt: String,
}

impl Script {
    /// A script that plays `turns` in order.
    pub fn new(turns: impl IntoIterator<Item = ScriptedTurn>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns.into_iter().collect())),
            prompts: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// How many turns are left.
    pub fn remaining(&self) -> usize {
        self.turns.lock().len()
    }

    /// What each turn was asked, in order.
    pub fn prompts(&self) -> Vec<ScriptedPrompt> {
        self.prompts.lock().clone()
    }

    /// Record a turn's prompt and take the next scripted turn.
    fn next_turn(&self, ticket: &str, prompt: &str) -> Option<ScriptedTurn> {
        self.prompts.lock().push(ScriptedPrompt {
            ticket: ticket.to_string(),
            prompt: prompt.to_string(),
        });
        self.turns.lock().pop_front()
    }
}

/// An [`Executor`] that plays a [`Script`].
pub struct ScriptedExecutor {
    script: Script,
    sessions: SessionTable,
    output: aish_core::WorkerOutput,
    /// The structured transcript, when the harness shares one.
    blocks: Option<aish_core::WorkerBlocks>,
    /// The supervisor's turn generations.
    ///
    /// A scripted turn is asynchronous like a real one: the daemon can stop or
    /// accept the ticket while a turn is in its `delay`, and a test can accept a
    /// ticket between two rounds. Writing through a [`TurnToken`] is what makes
    /// those late writes no-ops instead of resurrecting a row the person closed —
    /// the same invariant the real executor holds, so an E2E that passes here
    /// proves something about production.
    generations: GenerationSet,
}

impl ScriptedExecutor {
    /// An executor over `script`, publishing into `sessions` and `output`.
    pub fn new(script: Script, sessions: SessionTable, output: aish_core::WorkerOutput) -> Self {
        Self {
            script,
            sessions,
            output,
            blocks: None,
            generations: session::new_generations(),
        }
    }

    /// Share the harness's block ring so a test can read the transcript the
    /// same way the panel does.
    pub fn with_blocks(mut self, blocks: aish_core::WorkerBlocks) -> Self {
        self.blocks = Some(blocks);
        self
    }

    /// Share the supervisor's generations so a stopped ticket stays closed.
    pub fn with_session_generations(mut self, generations: GenerationSet) -> Self {
        self.generations = generations;
        self
    }

    /// The script this executor plays, so a factory can share it.
    pub fn script(&self) -> Script {
        self.script.clone()
    }
}

impl Executor for ScriptedExecutor {
    fn run(&self, ticket_id: &str, prompt: &str, cancel: &CancelToken) -> Result<Delivery, String> {
        let Some(turn) = self.script.next_turn(ticket_id, prompt) else {
            // Running past the script is a test bug, but reporting it beats
            // blocking the daemon's pass thread forever.
            return Ok(Delivery {
                report: Report {
                    state: ReportState::Failed,
                    summary: "scripted worker ran out of turns".to_string(),
                    question: None,
                    reviewed: false,
                },
                worker: "scripted".to_string(),
                relay: None,
                result_body: None,
                conversing: false,
                direct_command: false,
            });
        };

        // One token for this turn, from the supervisor's map: a ticket retired
        // between dispatch and here gets a token that cannot write.
        let token = session::turn(&self.generations, &self.sessions, ticket_id);
        token.edit(prompt, |row| {
            row.state = session::SessionState::Running;
        });

        for block in &turn.blocks {
            if let Some(ring) = self.blocks.as_ref() {
                match block {
                    ScriptedBlock::Block(block) => {
                        aish_core::record_block(ring, ticket_id, block.clone());
                    }
                    ScriptedBlock::Delta {
                        kind,
                        replace,
                        text,
                    } => {
                        aish_core::record_delta(ring, ticket_id, *kind, *replace, text);
                    }
                }
            }
        }

        for event in &turn.events {
            // The output ring is the only thing a test can see between dispatch
            // and report; write the same line the real executor would.
            if let Some(line) = event_line(event) {
                let mut ring = self.output.lock();
                let entry = ring.entry(ticket_id.to_string()).or_default();
                entry.push_back(line);
                let excess = entry.len().saturating_sub(aish_core::WORKER_OUTPUT_LINES);
                if excess > 0 {
                    entry.drain(..excess);
                }
            }
            let at = event.timestamp as u64;
            match event.event_type {
                aish_core::LlmEventType::ToolExecutionStart => {
                    let name = event
                        .data
                        .get("tool_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string();
                    let target = event
                        .data
                        .get("tool_args")
                        .map(|args| args.to_string())
                        .unwrap_or_default();
                    token.edit("", |row| {
                        row.record_tool(name, target, None, at);
                    });
                }
                aish_core::LlmEventType::ToolExecutionEnd => {
                    let name = event
                        .data
                        .get("tool_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string();
                    let ok = event
                        .data
                        .get("ok")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    token.edit("", |row| {
                        row.finish_tool(&name, ok);
                    });
                }
                aish_core::LlmEventType::GenerationStart => {
                    if let Some(estimate) =
                        event.data.get("prompt_estimate").and_then(|v| v.as_u64())
                    {
                        token.edit("", |row| {
                            row.ctx_percent = estimate.min(100) as u8;
                        });
                    }
                }
                _ => {}
            }
        }

        if !turn.delay.is_zero() {
            let step = std::time::Duration::from_millis(25);
            let mut waited = std::time::Duration::ZERO;
            while waited < turn.delay {
                if cancel.is_cancelled() {
                    return Ok(Delivery {
                        report: Report {
                            state: ReportState::Dropped,
                            summary: "stopped by the person".to_string(),
                            question: None,
                            reviewed: false,
                        },
                        worker: turn.worker,
                        relay: None,
                        result_body: None,
                        conversing: false,
                        direct_command: false,
                    });
                }
                std::thread::sleep(step);
                waited += step;
            }
        }

        token.edit("", |row| {
            row.state = if turn.report.question.is_some() {
                session::SessionState::Waiting
            } else {
                session::SessionState::Idle
            };
        });
        Ok(Delivery {
            report: turn.report,
            worker: turn.worker,
            relay: None,
            result_body: None,
            conversing: false,
            direct_command: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output() -> aish_core::WorkerOutput {
        Arc::new(Mutex::new(Default::default()))
    }

    #[test]
    fn turns_play_in_order_and_are_never_reused() {
        let script = Script::new([ScriptedTurn::ready("one"), ScriptedTurn::ready("two")]);
        let table = session::new_table();
        let executor = ScriptedExecutor::new(script.clone(), Arc::clone(&table), output());
        let cancel = CancelToken::new();

        let first = executor.run("tk-1", "do it", &cancel).expect("first turn");
        assert_eq!(first.report.summary, "one");
        let second = executor
            .run("tk-1", "answer", &cancel)
            .expect("second turn");
        assert_eq!(second.report.summary, "two");
        assert_eq!(script.remaining(), 0);

        // Running past the end fails loudly instead of hanging the pass loop.
        let third = executor.run("tk-1", "more", &cancel).expect("third turn");
        assert_eq!(third.report.state, ReportState::Failed);
        assert!(third.report.summary.contains("ran out of turns"));

        assert_eq!(
            script.prompts(),
            vec![
                ScriptedPrompt {
                    ticket: "tk-1".into(),
                    prompt: "do it".into()
                },
                ScriptedPrompt {
                    ticket: "tk-1".into(),
                    prompt: "answer".into()
                },
                ScriptedPrompt {
                    ticket: "tk-1".into(),
                    prompt: "more".into()
                },
            ]
        );
    }

    #[test]
    fn events_drive_the_session_row() {
        let table = session::new_table();
        let script = Script::new([ScriptedTurn::ready("done")
            .with_tool("bash", "cargo test", true, 10)
            .with_context(42, 11)]);
        let executor = ScriptedExecutor::new(script, Arc::clone(&table), output());
        executor
            .run("tk-1", "run the tests", &CancelToken::new())
            .expect("turn");

        let rows = session::snapshot(&table);
        let row = rows.iter().find(|row| row.ticket == "tk-1").expect("row");
        assert_eq!(row.ctx_percent, 42);
        assert_eq!(row.tools.len(), 1);
        assert_eq!(row.tools[0].name, "bash");
        assert_eq!(row.tools[0].ok, Some(true));
        assert_eq!(row.state, session::SessionState::Idle);
    }

    #[test]
    fn a_waiting_turn_marks_the_session_waiting_and_a_cancelled_delay_drops_it() {
        let table = session::new_table();
        let script = Script::new([ScriptedTurn::waiting("which branch?")]);
        let executor = ScriptedExecutor::new(script, Arc::clone(&table), output());
        executor
            .run("tk-1", "start", &CancelToken::new())
            .expect("turn");
        let rows = session::snapshot(&table);
        assert_eq!(rows[0].state, session::SessionState::Waiting);

        // A cancelled turn that was still sleeping reports Dropped.
        let table = session::new_table();
        let script =
            Script::new([ScriptedTurn::ready("late").after(std::time::Duration::from_millis(300))]);
        let executor = ScriptedExecutor::new(script, Arc::clone(&table), output());
        let cancel = CancelToken::new();
        cancel.cancel();
        let delivery = executor.run("tk-1", "start", &cancel).expect("turn");
        assert_eq!(delivery.report.state, ReportState::Dropped);
    }
}
