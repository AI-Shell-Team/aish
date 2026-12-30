use aish_llm::LlmSession;
use std::sync::Arc;

use crate::approval_gate::ApprovalGate;
use crate::output::summarize;

/// The supervisor's risk tier for one preflight context.
///
/// A context with no security decision carries no analysis, which is what a
/// tool raising its own confirmation prompt looks like (an edit, a web fetch).
/// Those are `Medium`: a confirmation exists precisely because the tool judged
/// its own action as not safe to run unattended. `None` mapped to `Low` would
/// auto-approve exactly the calls a tool bothered to gate.
pub fn risk_tier(ctx: &aish_llm::PreflightSecurityContext) -> aish_supervisor::decision::RiskTier {
    use aish_supervisor::decision::RiskTier;
    let Some(decision) = ctx.decision.as_ref() else {
        return RiskTier::Medium;
    };
    match decision.level {
        aish_security::RiskLevel::Low => RiskTier::Low,
        aish_security::RiskLevel::Medium => RiskTier::Medium,
        aish_security::RiskLevel::High => RiskTier::High,
    }
}

/// Build the supervisor approval request for one preflight context.
///
/// Both worker transports use this so `requires_explicit_confirmation` travels
/// identically through the in-process callback and the child-process wire.
pub fn approval_request_for(
    ctx: &aish_llm::PreflightSecurityContext,
) -> aish_supervisor::decision::ApprovalRequest {
    use aish_supervisor::decision::ApprovalRequest;
    let requires_explicit_confirmation = ctx
        .decision
        .as_ref()
        .is_some_and(|decision| decision.analysis.requires_explicit_confirmation);
    let target = ctx.target.clone().unwrap_or_else(|| ctx.message.clone());
    ApprovalRequest {
        ticket: String::new(),
        tool: ctx.tool_name.clone(),
        args_summary: summarize(&target),
        target,
        risk: risk_tier(ctx),
        why: ctx.message.clone(),
        requires_explicit_confirmation,
    }
}

/// The preflight's confirmation, answered by whoever supervises the worker.
///
/// Installed on every worker sub-session. Without it `run_tool_preflight`
/// falls back to `ApprovalChoice::Once`, which is why a daemon worker used to run
/// HIGH-risk commands with nobody asked. The policy answers what it can
/// ([`aish_supervisor::decision::auto_verdict`]); everything else becomes a
/// question for a person and this thread waits for the answer.
///
/// `turn` is where the question is published while it is open: a worker blocked
/// in this callback is not running anything, and the board must be able to say
/// so instead of drawing a spinner for work that is not happening. The token
/// also fades the publish when the ticket was stopped while the question was
/// open — a stopped session has nobody waiting and must not keep showing a
/// parked approval.
/// # Fail-closed
///
/// With no sink, *every* call that reached a confirmation is refused — not just
/// HIGH. "Nobody can be asked" must never be read as "go ahead" for any tier,
/// because a configuration that removed the channel did not thereby authorize
/// the action.
///
/// # Judgement
///
/// The middle of the ladder is decided by a bounded, tool-less turn
/// ([`aish_supervisor::judge`]) that sees the ticket's goal and a redacted action
/// summary. It is the only automatic path, and it fails closed: no judge, a
/// timeout, an unparseable answer or a transport error all mean "deny".
pub fn install_approval_callback(
    sub: &mut LlmSession,
    turn: aish_supervisor::session::TurnToken,
    approvals: Option<Arc<dyn aish_supervisor::decision::ApprovalSink>>,
    autonomy: aish_supervisor::decision::AutonomyMode,
    judge: Option<Arc<dyn aish_supervisor::judge::AiJudge>>,
    mandate: Option<Arc<aish_supervisor::judge::MandateText>>,
) {
    use aish_llm::ApprovalChoice;
    use aish_supervisor::decision::ApprovalOutcome;

    let gate = Arc::new(ApprovalGate::new(turn, approvals, autonomy, judge, mandate));
    sub.set_confirmation_callback(Arc::new(move |ctx| {
        match gate.decide(approval_request_for(ctx)) {
            ApprovalOutcome::Approved => ApprovalChoice::Once,
            ApprovalOutcome::Denied => ApprovalChoice::Deny,
        }
    }));
}

/// Record (or clear) the approval a session is parked on.
///
/// Kept for the session-row tests that exercise a late write after a stop; the
/// approval gate has its own copy for runtime use.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn publish_approval(
    turn: &aish_supervisor::session::TurnToken,
    approval: Option<String>,
) {
    turn.edit("", |row| {
        if approval.is_some() {
            row.state = aish_supervisor::session::SessionState::Waiting;
        } else if matches!(row.state, aish_supervisor::session::SessionState::Waiting) {
            row.state = aish_supervisor::session::SessionState::Running;
        }
        row.set_approval(approval);
    });
}

/// The supervisor's bounded judgement, run against the same model a worker uses.
///
/// One tool-less completion on a fresh sub-session: the judge never sees the
/// conversation, the worker's transcript or any other ticket, and it holds no
/// tools, so its worst possible answer is a wrong word. Every failure — a
/// transport error, a timeout on the runtime, an answer that is not
/// `APPROVE`/`DENY` — yields `None`, and the caller then refuses the action.
///
/// `timeout` is what keeps a wedged provider from holding a worker thread: the
/// tool preflight is synchronous, so this must return regardless.
pub struct LlmJudge {
    base: Arc<LlmSession>,
    runtime: tokio::runtime::Handle,
    timeout: std::time::Duration,
}

impl LlmJudge {
    /// A judge answering through `base`'s provider.
    pub fn new(
        base: Arc<LlmSession>,
        runtime: tokio::runtime::Handle,
        timeout: std::time::Duration,
    ) -> Self {
        Self {
            base,
            runtime,
            timeout,
        }
    }
}

impl aish_supervisor::judge::AiJudge for LlmJudge {
    fn judge(
        &self,
        input: &aish_supervisor::judge::JudgeInput,
    ) -> Option<aish_supervisor::judge::Judgement> {
        use aish_supervisor::judge::{judge_prompt, parse_judgement, JUDGE_SYSTEM};

        // The judge runs with the tools stripped: `create_subsession` starts
        // with an empty registry, and nothing is registered on it.
        let session = self.base.create_subsession();
        if !session.tool_specs().is_empty() {
            // A judge that can act is not a judge. Refuse rather than ask it.
            tracing::warn!("judge session unexpectedly holds tools; refusing to consult it");
            return None;
        }
        let prompt = judge_prompt(input);
        let timeout = self.timeout;
        let answer = self.runtime.block_on(async move {
            tokio::time::timeout(
                timeout,
                session.completion(&prompt, Some(JUDGE_SYSTEM), false),
            )
            .await
        });
        match answer {
            Ok(Ok(text)) => parse_judgement(&text),
            Ok(Err(error)) => {
                tracing::warn!(%error, "judge turn failed; refusing the action");
                None
            }
            Err(_) => {
                tracing::warn!(?timeout, "judge turn timed out; refusing the action");
                None
            }
        }
    }
}
