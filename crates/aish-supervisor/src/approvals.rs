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
        self.supervisor
            .approval_granted(&req.ticket, &req.tool, &req.args_summary)
    }
}
