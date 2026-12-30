use std::sync::Arc;

/// Closes a ticket's session row however the turn ends.
///
/// A turn has many exits — stop, a question, an unexecuted tool call, a fatal
/// error — and every one of them has to leave the row saying what is true. A
/// guard makes that automatic: the state is set on the way out, so a new early
/// return cannot leave a session marked `Running` forever.
pub(crate) struct SessionGuard {
    turn: aish_supervisor::session::TurnToken,
    state: aish_supervisor::session::SessionState,
}

impl SessionGuard {
    /// Open the row as running, keeping whatever the last turn recorded.
    pub(crate) fn start(turn: aish_supervisor::session::TurnToken, task: &str) -> Self {
        use aish_supervisor::session::SessionState;
        turn.edit(task, |row| {
            row.state = SessionState::Running;
            row.worker = "aish".to_string();
            // Tool calls belong to one turn; the column shows what this turn
            // is doing, not an accumulating log.
            row.tools.clear();
        });
        Self {
            turn,
            state: SessionState::Idle,
        }
    }

    /// The state the row will carry once the turn ends.
    pub(crate) fn mark(&mut self, state: aish_supervisor::session::SessionState) {
        self.state = state;
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let state = self.state;
        // Fenced by the token: a turn whose ticket was stopped or accepted
        // must not write an `Idle` row for a session the person closed.
        self.turn.edit("", |row| {
            row.state = state;
            row.set_approval(None);
        });
    }
}

/// The person's mid-turn messages, pulled once per model step of an in-process
/// worker turn.
///
/// Behind an [`aish_llm::StepNoticeSource`] because the worker does not own the
/// input table: the supervisor does, and taking a message is what marks it read.
/// A turn that ends before its next step never polls, so the message is still
/// unread and becomes the next turn's prompt.
pub(crate) struct LivePersonSays {
    pub(crate) supervisor: Arc<aish_supervisor::Supervisor>,
    pub(crate) ticket: String,
}

impl aish_llm::StepNoticeSource for LivePersonSays {
    fn drain(&self) -> Vec<aish_llm::StepNotice> {
        self.supervisor
            .take_mid_turn_says(&self.ticket)
            .into_iter()
            .map(|(id, text)| aish_llm::StepNotice::person_with_id(id, text))
            .collect()
    }

    /// A request that failed did not deliver the message: make it unread again
    /// so the next turn carries it as the person's input. The supervisor owns
    /// the input table, which is why this is the only side that can put it back.
    fn restore(&self, notices: Vec<aish_llm::StepNotice>) {
        let ids: Vec<String> = notices
            .iter()
            .filter_map(|notice| notice.raw_id().map(str::to_string))
            .collect();
        // In place, not re-said: a later correction stays later.
        self.supervisor.restore_mid_turn_says(&self.ticket, &ids);
    }
}
