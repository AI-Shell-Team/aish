use crate::decision::{ApprovalOutcome, ApprovalRequest, ApprovalSink, DecisionState, NewDecision};
use crate::Supervisor;
use std::{sync::Arc, time::Duration};

/// Routes worker confirmations to the supervisor that owns the board.
pub struct SupervisorApprovals {
    pub supervisor: Arc<Supervisor>,
    pub timeout: Duration,
}

fn card(req: &ApprovalRequest) -> NewDecision {
    NewDecision::tool(&req.ticket, &req.tool, req.risk)
        .with_args(&req.args_summary)
        .with_target(&req.target)
        .why(&req.why)
        .with_explicit_confirmation(req.requires_explicit_confirmation)
}

impl ApprovalSink for SupervisorApprovals {
    fn ask(&self, req: ApprovalRequest) -> ApprovalOutcome {
        let id = self.supervisor.request_decision(card(&req));
        if self.supervisor.await_decision(&id, self.timeout) == DecisionState::Approved {
            ApprovalOutcome::Approved
        } else {
            ApprovalOutcome::Denied
        }
    }

    fn record_auto(&self, req: &ApprovalRequest, outcome: ApprovalOutcome) {
        self.supervisor.record_auto_decision(card(req), outcome);
    }

    fn granted(&self, req: &ApprovalRequest) -> bool {
        if req.requires_explicit_confirmation {
            return false;
        }
        let target = if req.target.is_empty() {
            req.args_summary.as_str()
        } else {
            req.target.as_str()
        };
        self.supervisor
            .approval_granted(&req.ticket, &req.tool, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::{ApprovalScope, RiskTier};

    fn request(target: &str, summary: &str) -> ApprovalRequest {
        ApprovalRequest {
            ticket: "tk-1".to_string(),
            tool: "bash".to_string(),
            args_summary: summary.to_string(),
            target: target.to_string(),
            risk: RiskTier::Medium,
            why: "writes a file".to_string(),
            requires_explicit_confirmation: false,
        }
    }

    #[test]
    fn a_standing_grant_uses_the_full_target_not_the_display_summary() {
        let supervisor = Arc::new(Supervisor::new());
        let first = supervisor.request_decision(card(&request("touch 'a  b'", "touch 'a b'")));
        supervisor
            .decide_with_scope(&first, true, ApprovalScope::Ticket)
            .expect("approve");
        let sink = SupervisorApprovals {
            supervisor: supervisor.clone(),
            timeout: Duration::from_secs(1),
        };

        assert!(sink.granted(&request("touch 'a  b'", "touch 'a b'")));
        assert!(
            !sink.granted(&request("touch 'a b'", "touch 'a b'")),
            "two commands with the same display summary must not share a grant"
        );
    }
}
