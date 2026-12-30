use super::*;

/// One acceptance criterion, as a review round judged it.
///
/// The verdict is per criterion, not just per ticket, because "every listed
/// acceptance criterion" is a claim about a list: a round that says `accept`
/// and a paragraph has not shown which items it checked, and the person has no
/// way to tell a fully verified result from one where the second requirement
/// was never read. Keeping them separate is what makes the CHAT line able to
/// name the missing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriterionVerdict {
    /// The criterion text, as the *ticket* stated it.
    ///
    /// Always taken from the event, never from the model: a reviewer that
    /// restated the criterion loosely could otherwise pass its own paraphrase.
    pub criterion: String,
    /// Whether the report evidences this criterion.
    pub met: bool,
    /// The concrete evidence, or what is missing. Bounded.
    pub evidence: String,
}

/// One review round's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewReply {
    /// Whether the reviewed work is accepted as finished.
    ///
    /// Never trusted on its own when the ticket listed criteria: the round must
    /// also mark each one, see [`enforce_acceptance`].
    pub accept: bool,
    /// The supervisor's line, plus any follow-up steps, under the same limits
    /// the conversational path enforces.
    pub reply: Reply,
    /// One verdict per acceptance criterion, in the ticket's order.
    ///
    /// Empty for a ticket that listed none, and for a model that answered in the
    /// older shape — which [`enforce_acceptance`] then refuses to accept.
    pub criteria: Vec<CriterionVerdict>,
}

impl ReviewReply {
    /// The steps this round wants dispatched.
    pub fn steps(&self) -> &[PlanStep] {
        &self.reply.steps
    }

    /// The supervisor's line for CHAT, with the verdict in front.
    pub fn verdict_line(&self, event: &ReviewEvent, accepted: bool) -> String {
        let title = bounded_display(&event.title, MAX_TITLE_IN_LINE);
        let verdict = if accepted {
            format!("✓ 复盘通过：{title}")
        } else {
            format!("✗ 要求继续：{title}")
        };
        let message = self.reply.message.trim();
        if message.is_empty() {
            verdict
        } else {
            // One line, not a paragraph. A review message is model prose with no
            // length of its own; observed live, a single verdict filled five
            // wrapped rows of CHAT and pushed the rest of the round off screen.
            // The reasoning that matters is already in the card and the gaps; a
            // person reading CHAT needs the conclusion plus the first sentence.
            format!(
                "{verdict} — {}",
                bounded_display(message, MAX_VERDICT_MESSAGE)
            )
        }
    }
}

/// The three commands a review turns into.
///
/// A trait rather than a direct client call so the policy — accept, hand back,
/// or plan — can run against a real [`aish_supervisor::Supervisor`] in a test and
/// against the daemon in production, with no second copy of the decision.
pub trait ReviewSink {
    /// Accept finished work: end the ticket and release its dependents.
    fn accept(&self, ticket: &str) -> Result<(), String>;
    /// Hand the session an instruction and return it to a worker.
    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String>;
    /// Dispatch follow-up steps; returns the ids actually created.
    fn plan(&self, thread: &str, goal: &str, steps: &[PlanStep]) -> Result<Vec<String>, String>;
    /// Atomically verify the review event is still current, retain its
    /// per-criterion verdicts on the result card, and accept the ticket.
    ///
    /// Defaulted for simple test doubles: they accept without storing
    /// criteria. The supervisor-backed sinks override this with an atomic
    /// implementation.
    fn accept_review(
        &self,
        event: &ReviewEvent,
        _card_acceptance: Vec<String>,
    ) -> Result<(), String> {
        self.accept(&event.ticket)
    }
}

/// What one review round did, in the order it did it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewOutcome {
    /// Whether the reviewed ticket was accepted.
    pub accepted: bool,
    /// Whether the ticket was handed back with an instruction.
    pub returned: bool,
    /// Follow-up tickets this round created.
    pub created: Vec<String>,
    /// Per-criterion verdicts an accepted round retained.
    ///
    /// Stored on the ticket's result card as well, so the detail overlay shows
    /// each criterion with its pass/fail mark and evidence; CHAT still carries
    /// only the one-line summary.
    pub criteria: Vec<CriterionVerdict>,
    /// Lines for CHAT, in the order they happened. The caller posts them as the
    /// supervisor; nothing here reaches the local ring on its own.
    pub lines: Vec<String>,
}

/// Carry out one review verdict.
///
/// Order matters and is the reason this is one function:
///
/// 1. Accepting ends the ticket, which is what releases the plan steps that
///    were waiting on it — so it happens before new steps are registered.
/// 2. Handing back is the alternative: a card that does not meet the goal (or
///    work that is stuck) goes back to the *same* session with the reviewer's
///    words, because a fresh ticket would start from nothing. On the ticket's
///    last round there is nothing to hand back *to* — the per-ticket cap is
///    spent, so the report a handback requests would never be judged — and the
///    round settles the card instead, naming what stayed unevidenced in CHAT.
/// 3. Only then are follow-ups planned, and their ids are recorded in the
///    ledger so the next generation has a depth.
///
/// A failed command does not stop the rest: a ticket that cannot be accepted
/// (somebody already ended it) must still not swallow the follow-ups the round
/// planned, and each failure is its own CHAT line.
pub fn apply(
    event: &ReviewEvent,
    reply: &ReviewReply,
    sink: &dyn ReviewSink,
    ledger: &mut ReviewLedger,
) -> ReviewOutcome {
    let mut outcome = ReviewOutcome::default();
    // The reviewer AI owns the acceptance decision. Per-criterion verdicts are
    // advisory evidence for CHAT and the handback instruction, never a
    // mechanical veto that can override an AI's accept=true.
    let check = enforce_acceptance(event, reply);
    let last_round = event.is_last_round();
    let accepts = check.accept && event.kind == ReviewKind::Completed;
    let mut checklist_summary: Option<(usize, usize)> = None;
    if accepts {
        let card_acceptance = if reply.criteria.is_empty() {
            Vec::new()
        } else {
            review_criteria_lines(event, &reply.criteria)
        };
        if !card_acceptance.is_empty() {
            let met = card_acceptance
                .iter()
                .filter(|line| line.starts_with("✓ "))
                .count();
            checklist_summary = Some((met, card_acceptance.len()));
        }
        match sink.accept_review(event, card_acceptance) {
            Ok(()) => {
                outcome.accepted = true;
                // A title is the person's own sentence and can be 200 characters;
                // pasted into every verdict line it is what turns one CHAT row
                // into four. The summary keeps its room, the title is cut.
                let mut line = format!(
                    "✓ {} 完成：{}",
                    bounded_display(&event.title, MAX_TITLE_IN_LINE),
                    aish_supervisor::card::ResultCard::chat_headline(&event.card, 180)
                );
                let message = reply.reply.message.trim();
                if !message.is_empty() {
                    line.push_str(&format!(" — {}", bounded_display(message, 160)));
                }
                outcome.lines.push(line);
                outcome.criteria = reply.criteria.clone();
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 完成确认失败：{error}", event.title)),
        }
    } else if last_round {
        // Nothing may be handed back now: the ledger's per-ticket cap is spent,
        // so the requested report would never be judged. The doubt goes to CHAT
        // once, where the person can act on it, and the card stays on the board.
        let doubt = if check.gaps.is_empty() {
            reply.reply.message.trim().to_string()
        } else {
            let shown = check.gaps.join("；");
            if reply.reply.message.trim().is_empty() {
                shown
            } else {
                format!("{}；{shown}", reply.reply.message.trim())
            }
        };
        outcome.lines.extend(check.gap_line());
        outcome.lines.push(format!(
            "▲ {} 已是最后一轮复盘，不再回退：{}",
            event.title,
            bounded(&doubt, 500)
        ));
    } else {
        // A rejected review goes back to the *same* ticket/session. It must
        // never create a fresh ticket, session or agenda item: that is how a
        // stubborn acceptance turns into an endless chain of new work.
        let instruction = if check.budget_exhausted {
            let message = reply.reply.message.trim();
            if message.is_empty() {
                check.brief()
            } else {
                format!("{message}\n\n{}", check.brief())
            }
        } else if !reply.reply.message.trim().is_empty() {
            reply.reply.message.trim().to_string()
        } else {
            check.brief()
        };
        // A handback becomes the next turn's whole prompt, so anything the goal
        // said about *who* runs it must travel with it. Without this the
        // instruction that follows a refusal is only the reviewer's words, the
        // dispatcher finds no agent named in them, and the retry starts at the
        // top of the ladder — observed live: a ticket the person gave to omp was
        // re-dispatched to codex (which failed for want of an API key) and then
        // back to omp, three rungs for one follow-up.
        let instruction = match aish_supervisor::escalate::delegation_clause(&event.goal) {
            Some((_, clause)) if !instruction.contains(clause) => {
                format!("{clause}\n{instruction}")
            }
            _ => instruction,
        };
        outcome.lines.extend(check.gap_line());
        match sink.send_back(&event.ticket, &instruction) {
            Ok(()) => {
                outcome.returned = true;
                let line = if check.budget_exhausted {
                    format!(
                        "↶ {} 轮次预算用尽，已缩小任务：{}",
                        event.title,
                        check.gaps.len()
                    )
                } else if !reply.reply.message.trim().is_empty() {
                    format!(
                        "↶ {} 已交代继续：{}",
                        event.title,
                        first_line(reply.reply.message.trim())
                    )
                } else {
                    format!("↶ {} 已交回同一会话继续", event.title)
                };
                outcome.lines.push(line);
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 交代失败：{error}", event.title)),
        }
    }
    // A round that hands the ticket back must not *also* plan the same gaps as
    // new tickets. Observed live: one review answered `↶ 已交代继续` (the same
    // ticket takes the work back) and `→ 新增 1 项后续议程` in the same breath,
    // so every missing sentence spawned a fresh ticket that re-did the same
    // reading. Three levels of that chain ran on one `hello` task.
    //
    // The handback is the assignment: the ticket keeps its history and its
    // report, so quoting the evidence that already exists is cheapest there.
    // Follow-up steps are for work the result *justifies*, not for the gaps the
    // handback just named.
    if !reply.reply.steps.is_empty() && accepts {
        let goal = if event.goal.trim().is_empty() {
            event.title.clone()
        } else {
            event.goal.clone()
        };
        match sink.plan(&event.thread, &goal, &reply.reply.steps) {
            Ok(ids) => {
                ledger.note_created(&event.ticket, &ids);
                if ids.is_empty() {
                    // Every step already existed: a replayed plan, not a new
                    // one. Saying "created 0" would read as a failure.
                    outcome
                        .lines
                        .push(format!("→ {} 的后续议程已在板上", event.title));
                } else {
                    outcome
                        .lines
                        .push(format!("→ {} 新增 {} 项后续议程", event.title, ids.len()));
                }
                outcome.created = ids;
            }
            Err(error) => outcome
                .lines
                .push(format!("▲ {} 后续议程未提交：{error}", event.title)),
        }
    } else if !reply.reply.steps.is_empty() {
        // The steps were dropped because the same round handed the work back.
        // Saying so keeps a reply's prose from being the only account of what
        // happened: the person sees that the gaps went to the ticket itself
        // rather than to a second worker.
        outcome.lines.push(format!(
            "· {} 的 {} 项后续议程已并入本轮交代（同一工单继续，不另开工单）",
            event.title,
            reply.reply.steps.len()
        ));
    }
    // An autonomous round never manages sessions: the review sink has no
    // command for one, so running it is not possible and dropping it silently
    // would leave a board where the model believes it stopped something. The
    // line says which operations were not run, so a person can do them (or ask
    // the board to) instead of discovering the difference later.
    if !reply.reply.sessions.is_empty() {
        outcome.lines.push(sessions_not_run(&reply.reply.sessions));
    }
    // Anything else the reply asked for and did not get — a periodic task the
    // intent guard refused — is reported for the same reason: a reply's prose
    // must never be the only account of what happened.
    outcome.lines.extend(reply.reply.refused.iter().cloned());
    // The verdict line is only written when a verdict was reached: a replayed
    // round (the ticket was already accepted) or a refused command already has
    // its own `▲` line above, and a verdict there would claim a decision nobody
    // made.
    // The acceptance line already states the verdict and result; a second
    // "复盘通过" notice would repeat it. A hand-back still gets its explanatory
    // verdict line because no acceptance line exists for it.
    if outcome.returned {
        outcome
            .lines
            .push(reply.verdict_line(event, outcome.accepted));
    }
    if outcome.accepted {
        if let Some((met, total)) = checklist_summary.filter(|(_, total)| *total > 1) {
            // Count against the same merged checklist written to the card, so
            // an unreturned criterion shows up as unchecked in the denominator.
            outcome.lines.push(format!("· 验收 {met}/{total} 项通过"));
        }
    }
    // A round that reached no verdict at all — an exception the model did not
    // accept (it cannot) and did not answer, with no steps to follow up and no
    // refusal of its own to report — must still say something. Otherwise the
    // card simply stops being looked at (the ledger spent the event) and the
    // person is left with a stalled ticket and no line explaining it.
    if outcome.lines.is_empty()
        && !outcome.accepted
        && !outcome.returned
        && outcome.created.is_empty()
    {
        outcome.lines.push(format!(
            "▲ {} 的复盘没有结论，卡片留在板上等你处理",
            event.title
        ));
    }
    outcome
}

/// The first line of `text`, bounded, for a one-line CHAT notice.
///
/// Characters, not bytes: a Chinese verdict line cut at 120 bytes would be 40
/// characters, which is not what "one line" means to the person reading it.
pub(crate) fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut clipped: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        clipped.push('…');
    }
    clipped
}

/// One line naming the session operations a review asked for and did not run.
///
/// A review round answers in the conversational shape, and the conversational
/// shape has `sessions`. Refusing the reply over it would throw away a verdict
/// that is otherwise valid, so the operations are dropped **loudly**: the line
/// names which verbs were ignored, so a person can repeat them from the board,
/// where every operation has a key.
///
/// A `delete` gets its own clause rather than sharing the list: it is the one
/// operation nothing undoes, and an autonomous round that tried it must read as
/// "nothing was removed" without the person having to reason from the verb
/// names.
pub(crate) fn sessions_not_run(batch: &aish_supervisor::hub::SessionBatch) -> String {
    if let Some(refusal) = &batch.refusal {
        return crate::board_brain::session_refusal_line(refusal);
    }
    let verbs: Vec<&str> = batch.actions.iter().map(|action| action.verb()).collect();
    let line = format!("▲ 复盘轮不执行会话操作，已忽略：{}", verbs.join(", "));
    if verbs.contains(&"delete") {
        return format!("{line}；没有删除任何会话");
    }
    line
}

/// Format per-criterion verdicts for the result card, keeping original
/// criteria the reviewer did not return (marked unchecked).
pub fn review_criteria_lines(event: &ReviewEvent, criteria: &[CriterionVerdict]) -> Vec<String> {
    let format_verdict = |criterion: &str, verdict: &CriterionVerdict| {
        let criterion = criterion.trim();
        let mark = if verdict.met { "✓" } else { "✗" };
        let evidence = verdict.evidence.trim();
        if evidence.is_empty() {
            format!("{mark} {criterion}")
        } else {
            format!("{mark} {criterion} — {evidence}")
        }
    };
    let mut used = vec![false; criteria.len()];
    let mut lines: Vec<String> = Vec::new();
    for (index, original) in event.acceptance.iter().enumerate() {
        let matched = criteria
            .iter()
            .enumerate()
            .find(|(candidate, verdict)| {
                if used[*candidate] {
                    return false;
                }
                let returned = verdict.criterion.trim();
                (!returned.is_empty() && returned == original.trim())
                    || (returned.is_empty() && *candidate == index)
            })
            .map(|(candidate, verdict)| {
                used[candidate] = true;
                verdict
            });
        match matched {
            Some(verdict) => lines.push(format_verdict(original, verdict)),
            // A criterion the reviewer did not return stays listed, unchecked.
            None => lines.push(format!("☐ {}", original.trim())),
        }
    }
    for (candidate, verdict) in criteria.iter().enumerate() {
        if used[candidate] {
            continue;
        }
        let criterion = verdict.criterion.trim();
        if criterion.is_empty() {
            continue;
        }
        lines.push(format_verdict(criterion, verdict));
    }
    lines
}

/// The supervisor-backed atomic review acceptance shared by all sinks.
pub fn accept_review_on(
    supervisor: &aish_supervisor::Supervisor,
    event: &ReviewEvent,
    card_acceptance: Vec<String>,
) -> Result<(), String> {
    supervisor
        .accept_review_with_criteria(
            &event.ticket,
            &event.card,
            event.card_truncated,
            &event.acceptance,
            card_acceptance,
        )
        .map_err(|refusal| refusal.to_string())
}

/// The in-process sink: the supervisor's own commands.
///
/// Exists so a test can drive [`apply`] against the real state machine — real
/// ticket ids, real dependency release, real idempotence — instead of a stub
/// that agrees with whatever the test asserted.
impl ReviewSink for aish_supervisor::Supervisor {
    fn accept(&self, ticket: &str) -> Result<(), String> {
        // Fully qualified: the inherent method is what does the work, and naming
        // it keeps this impl's signature free to change without silently
        // recursing into itself.
        aish_supervisor::Supervisor::accept(self, ticket).map_err(|refusal| refusal.to_string())
    }

    fn send_back(&self, ticket: &str, text: &str) -> Result<(), String> {
        aish_supervisor::Supervisor::say(self, ticket, text).map_err(|refusal| refusal.to_string())
    }

    fn plan(&self, thread: &str, goal: &str, steps: &[PlanStep]) -> Result<Vec<String>, String> {
        let thread = aish_supervisor::domain::ThreadKey(thread.to_owned());
        Ok(aish_supervisor::Supervisor::accept_plan(
            self, &thread, goal, steps,
        ))
    }

    fn accept_review(
        &self,
        event: &ReviewEvent,
        card_acceptance: Vec<String>,
    ) -> Result<(), String> {
        accept_review_on(self, event, card_acceptance)
    }
}
