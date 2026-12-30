use aish_context::{ContextCompactReport, ContextManager, ContextMessage, ContextPressureLevel};
use aish_core::PlanModeState;
use aish_llm::LlmSession;

use super::AiHandler;

impl AiHandler {
    pub(super) async fn compact_context_before_send(
        &mut self,
        plan_state: &PlanModeState,
    ) -> ContextCompactReport {
        let before_state = self.context_manager.budget_state();
        let before_tokens = before_state.estimated_tokens;
        let mut emitted_compaction_start = false;
        let mut report = ContextCompactReport {
            before_tokens,
            pressure_before: Some(before_state.pressure),
            ..ContextCompactReport::default()
        };

        let policy = self.context_manager.budget_policy().clone();
        if !policy.enabled {
            report.after_tokens = before_tokens;
            report.pressure_after = Some(before_state.pressure);
            return report;
        }

        if matches!(
            before_state.pressure,
            ContextPressureLevel::Warning
                | ContextPressureLevel::AutoCompact
                | ContextPressureLevel::Blocking
        ) {
            report.microcompact = self.context_manager.microcompact();
        }

        let after_micro_state = self.context_manager.budget_state();
        if after_micro_state.is_above_auto_compact_threshold && policy.full_compact_enabled {
            self.llm_session
                .emit_context_compaction_start("persistent_context", "full_compact");
            emitted_compaction_start = true;
            if self.context_manager.compact_consecutive_failures()
                >= policy.max_consecutive_failures
            {
                report.skipped_full_compact_due_to_fuse = true;
                tracing::warn!(
                    failures = self.context_manager.compact_consecutive_failures(),
                    "persistent context model compact skipped because failure fuse is open"
                );
            } else {
                let candidates = self.context_manager.full_compact_candidate_messages();
                if candidates.is_empty() {
                    self.context_manager.record_compact_failure();
                } else {
                    match self
                        .llm_session
                        .summarize_context_messages(
                            &candidates,
                            Some(plan_state),
                            policy.summary_max_tokens,
                            None,
                        )
                        .await
                    {
                        Ok(summary) => {
                            match self.context_manager.apply_full_compact_summary(summary) {
                                Ok(full_report) => {
                                    self.context_manager.reset_compact_failures();
                                    report.full_compact = Some(full_report);
                                }
                                Err(err) => {
                                    self.context_manager.record_compact_failure();
                                    tracing::warn!(
                                        error = %err,
                                        failures = self.context_manager.compact_consecutive_failures(),
                                        "persistent context model compact summary could not be applied"
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            self.context_manager.record_compact_failure();
                            tracing::warn!(
                                error = %err,
                                failures = self.context_manager.compact_consecutive_failures(),
                                "persistent context model compact failed; falling back to final trim"
                            );
                        }
                    }
                }
            }
        }

        let after_state = self.context_manager.budget_state();
        report.after_tokens = after_state.estimated_tokens;
        report.pressure_after = Some(after_state.pressure);
        let compaction_changed =
            report.microcompact.changed_messages > 0 || report.full_compact.is_some();
        if emitted_compaction_start || compaction_changed {
            let mode = if report.full_compact.is_some() {
                "full_compact"
            } else {
                "microcompact"
            };
            self.llm_session.emit_context_compaction_end(
                "persistent_context",
                mode,
                before_tokens,
                report.after_tokens,
                compaction_changed,
            );
        }
        report
    }

    /// Manually compact the persistent context (`/compact [focus]`).
    ///
    /// Reuses the same compaction primitives as the automatic path
    /// (microcompact + LLM summary + atomic summary rewrite) but bypasses the
    /// pressure gate, the full-compact toggle, and the failure fuse: an
    /// explicit user request must compact even when the automatic path would
    /// refuse (e.g. the fuse opened after repeated provider failures).
    ///
    /// Failure safety: the context is snapshotted up front and restored
    /// byte-identically when the summary request fails or is cancelled, so a
    /// failed manual compact never rewrites the context. Cancels surface as
    /// `AishError::Cancelled` so callers can discriminate cancel from failure
    /// the way `CompactionCancelledError` does in the reference
    /// implementation.
    pub async fn compact_manual(
        &mut self,
        focus: Option<&str>,
    ) -> aish_core::Result<ContextCompactReport> {
        let plan_state = self.plan_state();
        // Snapshot before any mutation: microcompact rewrites messages in
        // place, so a later summary failure must be able to undo it too. The
        // guard owns the snapshot and borrows the context exclusively for
        // the compaction window; its Drop restores the snapshot on BOTH the
        // explicit error path and a dropped future — when the caller's
        // tokio::select! races an Esc against this request, the future is
        // cancelled at the next await point and the guard's Drop still runs.
        let mut guard = CompactionScope {
            backup: Some(self.context_manager.messages_snapshot()),
            context: &mut self.context_manager,
        };
        let (outcome, mut report) =
            run_manual_compact(&mut guard, &self.llm_session, &plan_state, focus).await;
        let succeeded = outcome.is_ok();
        // Disarm on success (keep the compacted context); on failure the
        // drop below restores the snapshot.
        if succeeded {
            guard.backup.take();
        }
        drop(guard);
        outcome?;

        if report.full_compact.is_some() {
            self.context_manager.reset_compact_failures();
        }
        let after_state = self.context_manager.budget_state();
        report.after_tokens = after_state.estimated_tokens;
        report.pressure_after = Some(after_state.pressure);
        Ok(report)
    }
}

/// Borrowed compaction scope: owns the pre-compaction context snapshot and
/// the exclusive context borrow for the compaction window. Its Drop restores
/// the snapshot on BOTH the explicit error path and a dropped future — when
/// the caller's tokio::select! races an Esc against the request, the future
/// is cancelled at the next await point and this Drop still runs (mirroring
/// the append-only model where a cancelled compaction is a structural no-op
/// in the reference implementation).
pub(crate) struct CompactionScope<'a> {
    backup: Option<Vec<ContextMessage>>,
    context: &'a mut ContextManager,
}

impl Drop for CompactionScope<'_> {
    fn drop(&mut self) {
        if let Some(backup) = self.backup.take() {
            self.context.replace_messages(backup);
        }
    }
}

/// Core of the manual compaction: microcompact + LLM summary + atomic
/// rewrite, wrapped by the scope so any failure or drop restores the context.
/// Returns the report alongside the outcome so the caller can disarm the
/// scope and finish the report on success.
async fn run_manual_compact(
    scope: &mut CompactionScope<'_>,
    llm_session: &LlmSession,
    plan_state: &PlanModeState,
    focus: Option<&str>,
) -> (aish_core::Result<()>, ContextCompactReport) {
    // Reborrow the context through the scope so the snapshot restore in
    // Drop keeps working while this function holds the mutable borrow.
    let context = &mut *scope.context;
    let before_state = context.budget_state();
    let mut report = ContextCompactReport {
        before_tokens: before_state.estimated_tokens,
        pressure_before: Some(before_state.pressure),
        ..ContextCompactReport::default()
    };

    llm_session.emit_context_compaction_start("persistent_context", "manual_compact");

    // Deliberately NO microcompact here: it rewrites old tool outputs in
    // place before the summary is generated, so the summarizer would only
    // see "[old shell/tool output cleared...]" placeholders and produce a
    // summary about the missing content instead of the content itself. The
    // full compact rewrites the same messages anyway; the automatic path
    // keeps its micro-first ordering because there the micro pass already
    // reclaims enough space to avoid the LLM call entirely.

    let candidates = context.full_compact_candidate_messages();
    if candidates.is_empty() {
        llm_session.emit_context_compaction_end(
            "persistent_context",
            "manual_compact",
            report.before_tokens,
            report.before_tokens,
            false,
        );
        return (Ok(()), report);
    }

    let summary = match llm_session
        .summarize_context_messages(
            &candidates,
            Some(plan_state),
            context.budget_policy().summary_max_tokens,
            focus,
        )
        .await
    {
        Ok(summary) => summary,
        Err(err) => {
            llm_session.emit_context_compaction_end(
                "persistent_context",
                "manual_compact",
                report.before_tokens,
                report.before_tokens,
                false,
            );
            return (Err(err), report);
        }
    };

    match context.apply_full_compact_summary(summary) {
        Ok(full_report) => {
            report.full_compact = Some(full_report);
        }
        Err(err) => {
            llm_session.emit_context_compaction_end(
                "persistent_context",
                "manual_compact",
                report.before_tokens,
                report.before_tokens,
                false,
            );
            return (
                Err(aish_core::AishError::Llm(format!(
                    "compact summary could not be applied: {err}"
                ))),
                report,
            );
        }
    }

    let after_state = context.budget_state();
    let changed = report.microcompact.changed_messages > 0 || report.full_compact.is_some();
    llm_session.emit_context_compaction_end(
        "persistent_context",
        "manual_compact",
        report.before_tokens,
        after_state.estimated_tokens,
        changed,
    );
    (Ok(()), report)
}
