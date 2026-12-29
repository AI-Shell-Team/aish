//! The one approval gate both kinds of worker share.
//!
//! A worker can be a thread inside the supervisor or a separate `aish --exec`
//! process. The two differ in *transport* — a callback in one, a socket message
//! in the other — and must not differ in *policy*: `supervisor.autonomy: off`
//! has to refuse a MEDIUM file write whether or not the worker happens to have
//! a process boundary. So the policy lives here once, and both transports call
//! it.
//!
//! The order of answers, and why each one is where it is:
//!
//! 1. **The autonomy mode decides what it can.** `off` refuses LOW/MEDIUM,
//!    `ask` has no opinion, `auto` approves LOW and approves MEDIUM only when a
//!    judge says the action belongs to the ticket's mandate. HIGH is never
//!    decided here — see the `auto_verdict_with` contract.
//! 2. **A judge, when the mode consults one.** A bounded, tool-less turn. Only
//!    an explicit approval runs the tool; a denial, a timeout, an unparseable
//!    answer and a missing judge all mean "keep asking".
//! 3. **A person, through the sink.** This is the only path that can wait.
//! 4. **Nobody reachable means no.** With no sink every tier is refused: a
//!    channel that was removed did not authorize anything.
//!
//! `PreflightResult::Block` never reaches this module at all: the preflight
//! returns it before any callback, so no configuration here can turn a refusal
//! into a run.

use std::sync::Arc;

use aish_supervisor::decision::{
    ApprovalOutcome, ApprovalRequest, ApprovalSink, AutonomyMode, MandateScope, RiskTier,
};
use aish_supervisor::judge::{AiJudge, JudgeInput, Judgement, MandateText};
use aish_supervisor::session::{SessionRow, SessionState, TurnToken};

/// Everything the policy needs to answer one confirmation.
pub struct ApprovalGate {
    /// The turn being decided for. It names the ticket *and* carries the right
    /// to publish the question on its session row, so a gate whose ticket was
    /// stopped while the worker waited cannot leave a parked approval behind.
    pub turn: TurnToken,
    /// Who answers when the policy cannot. `None` means nobody is reachable.
    pub sink: Option<Arc<dyn ApprovalSink>>,
    /// What the configured policy may decide on its own.
    pub autonomy: AutonomyMode,
    /// The bounded judgement turn, when the mode consults one.
    pub judge: Option<Arc<dyn AiJudge>>,
    /// The ticket's mandate, whose scope the judge may consider.
    pub mandate: Option<Arc<MandateText>>,
}

impl ApprovalGate {
    /// A gate for one turn.
    pub fn new(
        turn: TurnToken,
        sink: Option<Arc<dyn ApprovalSink>>,
        autonomy: AutonomyMode,
        judge: Option<Arc<dyn AiJudge>>,
        mandate: Option<Arc<MandateText>>,
    ) -> Self {
        Self {
            turn,
            sink,
            autonomy,
            judge,
            mandate,
        }
    }

    /// Decide one confirmation.
    ///
    /// Synchronous on purpose: the preflight is synchronous and the worker
    /// really does wait. Every wait is bounded — by the judge's own timeout and
    /// by the sink's contract — so this returns.
    pub fn decide(&self, request: ApprovalRequest) -> ApprovalOutcome {
        let mut request = request;
        // The gate owns the turn; a child's copied ticket is not trusted for
        // addressing a card or a standing grant.
        request.ticket = self.turn.ticket().to_string();
        if request.requires_explicit_confirmation {
            // Mandatory human confirmation: bypass standing grants, autonomy
            // policy, and the AI judge. Without a person the answer is no.
            let Some(sink) = &self.sink else {
                self.publish_approval(None);
                return ApprovalOutcome::Denied;
            };
            self.publish_approval(Some(format!("{} {}", request.tool, request.args_summary)));
            let outcome = sink.ask(request);
            self.publish_approval(None);
            return outcome;
        }
        let risk = request.risk;
        // A standing answer for this ticket comes first: it is an explicit yes
        // for this exact tool and target, which is stronger evidence than the
        // autonomy mode's guess or a judge's reading of the mandate. HIGH is
        // excluded — a destructive call is never covered by a blanket answer.
        if risk != RiskTier::High {
            if let Some(sink) = &self.sink {
                if sink.granted(&request) {
                    sink.record_auto(&request, ApprovalOutcome::Approved);
                    return ApprovalOutcome::Approved;
                }
            }
        }
        let mandate_scope = self.mandate.as_ref().map(|owned| MandateScope {
            scope: &owned.scope,
            acceptance: &owned.acceptance,
        });
        if let Some(verdict) = aish_supervisor::decision::auto_verdict_with(
            self.autonomy,
            risk,
            &request,
            mandate_scope,
        ) {
            // Borrowed, then the verdict is read for its outcome: it owns the
            // denial reason (`String`), and this path runs on every tool
            // preflight, so a clone per call is a real allocation for nothing.
            self.record_auto(&request, &verdict);
            return verdict.outcome();
        }
        // The policy has no opinion on this tier: a person is the answer. With
        // nobody reachable it is a refusal, and the row is cleared either way so
        // the board never shows a wait that nobody is serving.
        let Some(sink) = &self.sink else {
            self.publish_approval(None);
            return ApprovalOutcome::Denied;
        };
        if risk != RiskTier::High {
            if let Some(judge) = &self.judge {
                let input = match &self.mandate {
                    Some(mandate) => JudgeInput::new(
                        mandate.scope.clone(),
                        mandate.acceptance.clone(),
                        request.tool.clone(),
                        aish_supervisor::judge::redact_action(&request.args_summary),
                        risk,
                    ),
                    None => JudgeInput::new(
                        String::new(),
                        Vec::new(),
                        request.tool.clone(),
                        aish_supervisor::judge::redact_action(&request.args_summary),
                        risk,
                    ),
                };
                match judge.judge(&input) {
                    Some(Judgement::Approve) => {
                        sink.record_auto(&request, ApprovalOutcome::Approved);
                        return ApprovalOutcome::Approved;
                    }
                    Some(Judgement::Deny { reason }) => {
                        let mut recorded = request.clone();
                        // The AUTO column must say why: a refusal printed as
                        // the security analysis' text reads like policy rather
                        // than like the judge's answer.
                        recorded.why = reason;
                        sink.record_auto(&recorded, ApprovalOutcome::Denied);
                        return ApprovalOutcome::Denied;
                    }
                    None => {}
                }
            }
        }
        self.publish_approval(Some(format!("{} {}", request.tool, request.args_summary)));
        let outcome = sink.ask(request);
        self.publish_approval(None);
        outcome
    }

    /// Record the verdict the policy reached, with the reason the panel shows.
    fn record_auto(
        &self,
        request: &ApprovalRequest,
        verdict: &aish_supervisor::decision::AutoVerdict,
    ) {
        let Some(sink) = &self.sink else {
            return;
        };
        let mut recorded = request.clone();
        let reason = verdict.reason();
        if !reason.is_empty() {
            recorded.why = reason.to_string();
        }
        sink.record_auto(&recorded, verdict.outcome());
    }

    /// Record (or clear) the approval the session is parked on.
    ///
    /// Runs inside a tool call, long after the row was opened, so it edits the
    /// row in place instead of owning the turn's state.
    fn publish_approval(&self, approval: Option<String>) {
        self.turn.edit("", |row: &mut SessionRow| {
            if approval.is_some() {
                row.state = SessionState::Waiting;
            } else if matches!(row.state, SessionState::Waiting) {
                row.state = SessionState::Running;
            }
            row.set_approval(approval);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    struct Sink {
        outcome: ApprovalOutcome,
        asked: Mutex<Vec<ApprovalRequest>>,
        auto: Mutex<Vec<(String, ApprovalOutcome)>>,
        granted: bool,
    }

    impl Sink {
        fn new(outcome: ApprovalOutcome) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                asked: Mutex::new(Vec::new()),
                auto: Mutex::new(Vec::new()),
                granted: false,
            })
        }

        fn with_grant(outcome: ApprovalOutcome, granted: bool) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                asked: Mutex::new(Vec::new()),
                auto: Mutex::new(Vec::new()),
                granted,
            })
        }
    }

    impl ApprovalSink for Sink {
        fn ask(&self, req: ApprovalRequest) -> ApprovalOutcome {
            self.asked.lock().push(req);
            self.outcome
        }
        fn record_auto(&self, req: &ApprovalRequest, outcome: ApprovalOutcome) {
            self.auto.lock().push((req.why.clone(), outcome));
        }
        fn granted(&self, _req: &ApprovalRequest) -> bool {
            self.granted
        }
    }

    struct Judge(Option<Judgement>);

    impl AiJudge for Judge {
        fn judge(&self, _input: &JudgeInput) -> Option<Judgement> {
            self.0.clone()
        }
    }

    fn request(risk: RiskTier) -> ApprovalRequest {
        ApprovalRequest {
            ticket: "tk-1".to_string(),
            tool: "bash".to_string(),
            args_summary: "ls".to_string(),
            target: "ls".to_string(),
            risk,
            why: "asked".to_string(),
            requires_explicit_confirmation: false,
        }
    }

    fn make_gate(
        sink: Option<Arc<dyn ApprovalSink>>,
        autonomy: AutonomyMode,
        judge: Option<Arc<dyn AiJudge>>,
    ) -> ApprovalGate {
        let table = aish_supervisor::session::new_table();
        let generations = aish_supervisor::session::new_generations();
        ApprovalGate::new(
            aish_supervisor::session::turn(&generations, &table, "tk-1"),
            sink,
            autonomy,
            judge,
            None,
        )
    }

    fn explicit_request(risk: RiskTier) -> ApprovalRequest {
        let mut req = request(risk);
        req.requires_explicit_confirmation = true;
        req
    }

    #[test]
    fn explicit_confirmation_requires_a_person_and_bypasses_grants_auto_and_judge() {
        // No reachable person: even Auto with an approving judge must deny.
        let judge = Arc::new(Judge(Some(Judgement::Approve)));
        let gate = make_gate(None, AutonomyMode::Auto, Some(judge));
        assert_eq!(
            gate.decide(explicit_request(RiskTier::Medium)),
            ApprovalOutcome::Denied
        );

        // A standing grant and an approving judge are both bypassed; the sink
        // is asked.
        let sink = Sink::with_grant(ApprovalOutcome::Denied, true);
        let gate = make_gate(
            Some(sink.clone() as Arc<dyn ApprovalSink>),
            AutonomyMode::Auto,
            Some(Arc::new(Judge(Some(Judgement::Approve)))),
        );
        assert_eq!(
            gate.decide(explicit_request(RiskTier::Medium)),
            ApprovalOutcome::Denied
        );
        assert_eq!(sink.asked.lock().len(), 1);
        assert!(sink.asked.lock()[0].requires_explicit_confirmation);
        assert!(
            sink.auto.lock().is_empty(),
            "no automatic verdict is recorded"
        );

        // Human approval allows once, and a repeat still asks again.
        let sink = Sink::new(ApprovalOutcome::Approved);
        let gate = make_gate(
            Some(sink.clone() as Arc<dyn ApprovalSink>),
            AutonomyMode::Auto,
            None,
        );
        assert_eq!(
            gate.decide(explicit_request(RiskTier::Medium)),
            ApprovalOutcome::Approved
        );
        assert_eq!(
            gate.decide(explicit_request(RiskTier::Medium)),
            ApprovalOutcome::Approved
        );
        assert_eq!(sink.asked.lock().len(), 2);
        assert!(sink.auto.lock().is_empty());
    }

    #[test]
    fn auto_approves_low_and_medium_without_a_sink() {
        let gate = make_gate(None, AutonomyMode::Auto, None);
        assert_eq!(
            gate.decide(request(RiskTier::Low)),
            ApprovalOutcome::Approved
        );
        assert_eq!(
            gate.decide(request(RiskTier::Medium)),
            ApprovalOutcome::Approved
        );
    }

    /// A standing answer for this ticket skips the question, but never for
    /// HIGH: a destructive call is decided by a person each time.
    #[test]
    fn a_standing_answer_answers_a_medium_call_without_asking() {
        let sink = Sink::with_grant(ApprovalOutcome::Denied, true);
        let gate = make_gate(
            Some(sink.clone() as Arc<dyn ApprovalSink>),
            AutonomyMode::Off,
            None,
        );
        assert_eq!(
            gate.decide(request(RiskTier::Medium)),
            ApprovalOutcome::Approved
        );
        assert!(sink.asked.lock().is_empty(), "nobody was asked");
        // HIGH still asks; this sink denies.
        assert_eq!(
            gate.decide(request(RiskTier::High)),
            ApprovalOutcome::Denied
        );
        assert_eq!(sink.asked.lock().len(), 1, "the high call was asked");
    }

    #[test]
    fn high_always_needs_a_person_and_is_refused_without_one() {
        let gate = make_gate(None, AutonomyMode::Auto, None);
        assert_eq!(
            gate.decide(request(RiskTier::High)),
            ApprovalOutcome::Denied
        );
        let sink = Sink::new(ApprovalOutcome::Approved);
        let gate = make_gate(Some(sink.clone()), AutonomyMode::Auto, None);
        assert_eq!(
            gate.decide(request(RiskTier::High)),
            ApprovalOutcome::Approved
        );
        assert_eq!(sink.asked.lock().len(), 1);
    }

    #[test]
    fn ask_sends_every_tier_to_the_person() {
        let sink = Sink::new(ApprovalOutcome::Approved);
        let gate = make_gate(Some(sink.clone()), AutonomyMode::Ask, None);
        assert_eq!(
            gate.decide(request(RiskTier::Low)),
            ApprovalOutcome::Approved
        );
        assert_eq!(sink.asked.lock().len(), 1);
        assert!(sink.auto.lock().is_empty());
    }

    #[test]
    fn off_refuses_the_middle_without_asking_anyone() {
        let sink = Sink::new(ApprovalOutcome::Approved);
        let gate = make_gate(Some(sink.clone()), AutonomyMode::Off, None);
        assert_eq!(
            gate.decide(request(RiskTier::Medium)),
            ApprovalOutcome::Denied
        );
        assert!(sink.asked.lock().is_empty(), "off must not raise a card");
        let auto = sink.auto.lock();
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].1, ApprovalOutcome::Denied);
        assert!(!auto[0].0.is_empty(), "the reason is recorded");
    }

    #[test]
    fn the_judges_approval_is_the_only_automatic_way_past_ask() {
        let sink = Sink::new(ApprovalOutcome::Denied);
        let gate = make_gate(
            Some(sink.clone()),
            AutonomyMode::Ask,
            Some(Arc::new(Judge(Some(Judgement::Approve)))),
        );
        assert_eq!(
            gate.decide(request(RiskTier::Medium)),
            ApprovalOutcome::Approved
        );
        assert!(sink.asked.lock().is_empty());
        assert_eq!(sink.auto.lock().len(), 1);

        // No answer from the judge falls through to the person, whose refusal
        // stands.
        let sink = Sink::new(ApprovalOutcome::Denied);
        let gate = make_gate(
            Some(sink.clone()),
            AutonomyMode::Ask,
            Some(Arc::new(Judge(None))),
        );
        assert_eq!(
            gate.decide(request(RiskTier::Medium)),
            ApprovalOutcome::Denied
        );
        assert_eq!(sink.asked.lock().len(), 1);
    }

    #[test]
    fn the_judge_is_never_asked_about_a_high_risk_call() {
        let sink = Sink::new(ApprovalOutcome::Denied);
        let judge = Arc::new(Judge(Some(Judgement::Approve)));
        let gate = make_gate(Some(sink.clone()), AutonomyMode::Ask, Some(judge));
        assert_eq!(
            gate.decide(request(RiskTier::High)),
            ApprovalOutcome::Denied
        );
        assert_eq!(sink.asked.lock().len(), 1, "HIGH goes to the person");
    }
}
