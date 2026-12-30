use super::*;

/// The supervisor's dialogue: a rolling summary plus the turns since.
///
/// Only `record`, compression, and the percent getter mutate or read state;
/// every other method is a projection, so the panel can call them freely
/// while a round is in flight.
#[derive(Default)]
pub struct Conversation {
    /// Everything older than [`Self::turns`], already summarized.
    pub(crate) summary: String,
    /// Turns since the last compression, oldest first. Display/compression
    /// material: the raw words, without any per-turn state snapshot.
    pub(crate) turns: VecDeque<(String, String)>,
    /// Canonical provider messages, tagged with the display turn they belong
    /// to. A user turn is the person's request only; the live `<state>`
    /// observation is never persisted here. Assistant tool calls and their
    /// `tool` results are appended to the same turn, so the next request
    /// replays a standard ReAct trace and keeps its historical prefix stable.
    pub(crate) wire: VecDeque<(usize, ChatMessage)>,
    /// Bytes the display turns occupy (the raw words plus their labels).
    pub(crate) bytes: usize,
    /// Bytes the wire messages occupy. Tool results and the current turn's
    /// state snapshot are invisible to the raw-dialogue meter but fill the
    /// model's window; [`Self::percent`] and compression read the larger value.
    pub(crate) wire_bytes: usize,
    /// Durable archive of folded-away turns. `None` for a scratch conversation
    /// (a read-only filesystem, a bare test), which then never compresses:
    /// turns are only folded away once the archive has accepted them.
    pub(crate) archive: Option<Arc<dyn ArchiveSink>>,
    /// Applied to every turn as it is recorded, and to every summary as it is
    /// installed. The planner prompt and the archive both read from here, so
    /// this is the one place a credential typed on the panel can be stopped
    /// from reaching either.
    pub(crate) redactor: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    /// Completed compression rounds, for diagnostics and tests.
    pub(crate) rounds: u32,
    /// Version of the currently installed summary. It increments only when a
    /// compression installs a new one, so a replayed prefix carries the same
    /// version until the context epoch actually changes.
    pub(crate) summary_version: u32,
}

/// Bytes of model-visible content in one wire message, excluding JSON
/// field names and punctuation. Used only for the context budget; the
/// provider's tokenizer is the real measure.
pub(crate) fn message_content_bytes(message: &ChatMessage) -> usize {
    match message.content.as_ref() {
        Some(MessageContent::Text(text)) => text.len(),
        Some(MessageContent::Blocks(blocks)) => blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.len(),
                ContentBlock::ImageUrl { image_url } => image_url.url.len(),
            })
            .sum(),
        None => message
            .tool_calls
            .as_ref()
            .map(|calls| calls.iter().map(|call| call.arguments.len()).sum())
            .unwrap_or(0),
    }
}

impl Conversation {
    /// A conversation whose folded-away turns survive in `archive`.
    pub fn with_archive(archive: Option<Arc<dyn ArchiveSink>>) -> Self {
        Self {
            archive,
            ..Self::default()
        }
    }

    /// Give the conversation somewhere to archive folded-away turns.
    ///
    /// Idempotent: an already attached archive is kept, so opening the panel
    /// twice does not open a second database connection. Passing `None` is a
    /// no-op rather than a way to detach: a conversation that lost its
    /// archive would quietly stop compressing.
    pub fn attach_archive(&mut self, archive: Option<Arc<dyn ArchiveSink>>) {
        if self.archive.is_none() {
            self.archive = archive;
        }
    }

    /// Whether folded-away turns can be archived.
    pub fn has_archive(&self) -> bool {
        self.archive.is_some()
    }

    /// Install the redactor every recorded turn and installed summary passes
    /// through.
    ///
    /// Same shape and same rule as `AiHandler::set_secret_redactor`: the
    /// panel's dialogue is model input *and* durable archive content, so one
    /// scanner has to sit in front of both. It is a setter rather than a
    /// constructor argument because the shell builds the conversation before
    /// it builds its security manager.
    pub fn set_redactor(&mut self, redactor: Arc<dyn Fn(&str) -> String + Send + Sync>) {
        self.redactor = Some(redactor);
    }

    /// Whether recorded turns are being redacted.
    pub fn has_redactor(&self) -> bool {
        self.redactor.is_some()
    }

    /// A turn after the redactor has had it.
    ///
    /// Applied on the way in as well as on the way out: the archive keeps the
    /// words a compression removed, and a redactor that only ran when the
    /// prompt was assembled would leave the credential on disk.
    fn sanitize(&self, text: &str) -> String {
        match &self.redactor {
            Some(redact) => redact(text),
            None => text.to_string(),
        }
    }

    /// Append one turn.
    ///
    /// Only the two supervisors' voices are conversation: anything else is
    /// worker material and must not reach the planner's context
    /// (one ticket, one turn).
    pub fn record(&mut self, speaker: &str, text: &str) {
        if !matches!(speaker, "you" | "sup") {
            return;
        }
        let text = bounded(text, MAX_INPUT);
        if text.is_empty() {
            return;
        }
        let text = self.sanitize(text);
        if text.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(speaker.len() + text.len() + 3);
        let wire = if speaker == "sup" {
            ChatMessage::assistant(text.clone())
        } else {
            ChatMessage::user(text.clone())
        };
        self.wire_bytes = self.wire_bytes.saturating_add(message_content_bytes(&wire));
        let turn_index = self.turns.len();
        self.turns.push_back((speaker.to_owned(), text));
        self.wire.push_back((turn_index, wire));
    }

    /// Append a host-authored line to the panel dialogue without putting it in
    /// the model's wire history.
    ///
    /// Used for the human-facing `message` carried inside a tool call and for
    /// host refusals: the person sees the line, but the model already has the
    /// tool call arguments and the tool result, so a second copy would only
    /// spend tokens and make the trace ambiguous.
    pub fn record_display(&mut self, speaker: &str, text: &str) {
        if !matches!(speaker, "you" | "sup") {
            return;
        }
        let text = bounded(text, MAX_INPUT);
        if text.is_empty() {
            return;
        }
        let text = self.sanitize(text);
        if text.is_empty() {
            return;
        }
        self.bytes = self.bytes.saturating_add(speaker.len() + text.len() + 3);
        self.turns.push_back((speaker.to_owned(), text));
    }

    /// Append the canonical tool-call/tool-result messages for the current
    /// turn.
    ///
    /// They belong to the user turn that asked for the work (the last display
    /// turn), not to a new dialogue line: the panel keeps showing the person's
    /// words and the assistant's final answer, while the model sees the
    /// standard ReAct trace.
    pub fn record_tool_messages(&mut self, messages: Vec<ChatMessage>) {
        if messages.is_empty() {
            return;
        }
        let turn_index = self.turns.len().saturating_sub(1);
        for message in messages {
            self.wire_bytes = self
                .wire_bytes
                .saturating_add(message_content_bytes(&message));
            self.wire.push_back((turn_index, message));
        }
    }

    /// The dialogue as the planner reads it: the rolling summary first, then
    /// the turns, oldest first.
    ///
    /// Truncation is a last resort, for a dialogue that has passed
    /// [`MAX_RECENT_TURNS`] with no compression available (no archive, or a
    /// refused write): the newest turns are kept, because the oldest are the
    /// ones a compression will fold first. With an archive, a compression
    /// fires at [`COMPRESS_AT_PERCENT`] long before that.
    ///
    /// Callers must read this *before* recording the turn they are about to
    /// send; [`planner_context`] additionally strips a request that was
    /// recorded first, so the request appears exactly once either way.
    pub fn recent(&self) -> String {
        let mut out = String::new();
        if !self.summary.is_empty() {
            out.push_str("summary: ");
            out.push_str(&self.summary);
            out.push('\n');
        }
        for (speaker, text) in self.kept_turns() {
            out.push_str(speaker);
            out.push_str(": ");
            out.push_str(text);
            out.push('\n');
        }
        out
    }

    /// The turns that fit the prompt budget, oldest first.
    ///
    /// Newest first while the budget lasts, then flipped back: an old turn is
    /// the one a compression is about to summarize, so it is the one a tight
    /// prompt may leave out.
    fn kept_turns(&self) -> Vec<&(String, String)> {
        let mut kept: Vec<&(String, String)> = Vec::new();
        let mut used = 0usize;
        for turn in self.turns.iter().rev() {
            let line = turn.0.len() + turn.1.len() + 3;
            if used + line > MAX_RECENT_TURNS && !kept.is_empty() {
                break;
            }
            used += line;
            kept.push(turn);
        }
        kept.reverse();
        kept
    }

    /// The conversation as real chat messages: one versioned summary system
    /// message (when a compression has installed one), then the turns that fit
    /// the budget as `user`/`assistant` messages.
    ///
    /// This is the transport form. [`Self::recent`] remains the flattened
    /// projection used by the fallback prompt and by the byte tests.
    pub fn history_messages(&self) -> Vec<ChatMessage> {
        let mut messages = Vec::new();
        if !self.summary.is_empty() {
            messages.push(ChatMessage::system(format!(
                "<rolling-summary version=\"{}\">\n{}\n</rolling-summary>",
                self.summary_version, self.summary
            )));
        }
        // The wire log is parallel to `turns`; both are trimmed to the same
        // suffix so the summary and the replayed messages describe one
        // contiguous history.
        let kept = self.kept_turns();
        let first = self.turns.len().saturating_sub(kept.len());
        messages.extend(
            self.wire
                .iter()
                .filter(|(turn, _)| *turn >= first)
                .map(|(_, message)| message.clone()),
        );
        messages
    }

    /// Version of the installed rolling summary; `0` means no compression has
    /// happened yet.
    pub fn summary_version(&self) -> u32 {
        self.summary_version
    }

    /// How full the supervisor's context is, in whole percent.
    pub fn percent(&self) -> u8 {
        let used = self.used_bytes().min(CONTEXT_BUDGET);
        ((used * 100) / CONTEXT_BUDGET) as u8
    }

    /// The larger of the display and wire payloads. A state-heavy turn is
    /// invisible to the raw-dialogue meter, but it is exactly what fills the
    /// model's window.
    fn used_bytes(&self) -> usize {
        self.bytes.max(self.wire_bytes)
    }

    /// Whether the next planner round should be preceded by a compression.
    pub fn needs_compression(&self) -> bool {
        self.used_bytes() * 100 >= CONTEXT_BUDGET * COMPRESS_AT_PERCENT
    }

    /// The turns a compression folds in, or `None` when none is due.
    ///
    /// One round folds a contiguous prefix of the dialogue, because a summary
    /// is a running rewrite: folding turns 0..k and keeping k..n is the only
    /// split where the summary is a faithful account of everything older than
    /// what the prompt shows.
    ///
    /// The prefix ends at whichever comes first:
    ///
    /// - [`KEEP_RECENT_TURNS`] turns short of the end, so the immediate
    ///   back-and-forth survives verbatim (a dialogue shorter than that is
    ///   folded whole: keeping nothing is better than a meter that can never
    ///   fall);
    /// - [`MAX_FOLD_BYTES`], the largest input one summary call accepts. A
    ///   longer dialogue shrinks over consecutive rounds, oldest first, instead
    ///   of handing a summary more than it can read.
    ///
    /// Pure: nothing is removed here. The main thread later hands the same
    /// [`Compression`] back to [`Self::commit_compression`], so what the
    /// archive receives is exactly what leaves the context.
    ///
    /// Without an archive nothing is offered: a round whose result could never
    /// be installed would only cost a model call.
    pub fn begin_compression(&self) -> Option<Compression> {
        if self.archive.is_none() || self.turns.is_empty() || !self.needs_compression() {
            return None;
        }
        // Leave the newest turns verbatim — unless that is the whole dialogue,
        // in which case all of it folds: two huge turns must still be able to
        // shrink, otherwise the meter would sit above the trigger with nothing
        // a round could do about it.
        let wanted = if self.turns.len() > KEEP_RECENT_TURNS {
            self.turns.len() - KEEP_RECENT_TURNS
        } else {
            self.turns.len()
        };
        let mut bytes = 0usize;
        let mut fold = 0usize;
        for turn in self.turns.iter().take(wanted) {
            let line = turn.0.len() + turn.1.len() + 3;
            if bytes + line > MAX_FOLD_BYTES {
                break;
            }
            bytes += line;
            fold += 1;
        }
        if fold == 0 {
            // A single turn larger than one summary call's input: it cannot be
            // folded without being archived unread, so the round is refused
            // and the turn stays in context. `MAX_INPUT` keeps this
            // unreachable by construction, and the test below pins it.
            return None;
        }
        Some(Compression {
            previous: self.summary.clone(),
            turns: self.turns.iter().take(fold).cloned().collect(),
        })
    }

    /// Archive one completed compression and only then drop its turns.
    ///
    /// The archive write comes first: a failed write leaves the dialogue
    /// exactly as it was, so a compression can never be the reason words are
    /// lost. The turns removed are the ones actually in front of the queue,
    /// not a count: a turn recorded while the round was in flight must
    /// survive.
    pub fn commit_compression(
        &mut self,
        compression: &Compression,
        summary: &str,
    ) -> Result<(), String> {
        let summary = summary.trim();
        if summary.is_empty() {
            return Err("compression summary is empty".to_string());
        }
        if summary.len() > MAX_SUMMARY {
            return Err("compression summary is too long".to_string());
        }
        if compression.turns.is_empty() {
            return Err("compression folded no turns".to_string());
        }
        // A summary is model output written from turns that were already
        // redacted on the way in, but it is also the text every later planner
        // prompt starts with, so it passes the redactor again before it is
        // stored. Cheap, and it closes the gap where the summarizer itself
        // reproduces a credential it inferred from context.
        let summary = self.sanitize(summary);
        let summary = summary.trim();
        if summary.is_empty() {
            return Err("compression summary is empty".to_string());
        }
        // No archive, no compression: dropping turns with nowhere to keep
        // them is exactly the silent loss this module exists to prevent.
        let Some(archive) = &self.archive else {
            return Err("no archive is configured for the supervisor dialogue".to_string());
        };
        archive.archive(summary, &compression.turns)?;
        let matched = self
            .turns
            .iter()
            .zip(&compression.turns)
            .take_while(|(here, there)| here == there)
            .count();
        for _ in 0..matched {
            self.turns.pop_front();
        }
        self.wire.retain(|(turn, _)| *turn >= matched);
        for (turn, _) in &mut self.wire {
            *turn = turn.saturating_sub(matched);
        }
        self.summary = summary.to_string();
        self.summary_version = self.summary_version.saturating_add(1);
        self.rounds = self.rounds.saturating_add(1);
        self.recount();
        Ok(())
    }

    /// Start a new conversation on the session that is now active.
    ///
    /// Called from `/resume` and `/fork`: the turns a person was reading belong
    /// to the session they left, and a planner that kept them would answer a
    /// new session with the old one's words (the cross-talk in the supervisor
    /// memory evidence). The **archive is deliberately kept**: its
    /// [`crate::session_transcript::TranscriptSessionHandle`] already points at
    /// the session just resumed, so clearing it would leave the conversation
    /// with nowhere to put folded turns — it would stop compressing, the
    /// meter would climb past the trigger, and `recent()` would then truncate
    /// the oldest turns *without* archiving them.
    pub fn reset(&mut self) {
        self.summary.clear();
        self.summary_version = 0;
        self.turns.clear();
        self.wire.clear();
        self.bytes = 0;
        self.wire_bytes = 0;
        self.rounds = 0;
    }

    /// How many compressions this conversation has completed.
    pub fn compression_rounds(&self) -> u32 {
        self.rounds
    }

    /// The rolling summary, as the archive last recorded it.
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// Turns currently held in context (summary excluded).
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    pub(crate) fn recount(&mut self) {
        self.bytes = self.summary.len()
            + self
                .turns
                .iter()
                .map(|(speaker, text)| speaker.len() + text.len() + 3)
                .sum::<usize>();
        self.wire_bytes = self
            .wire
            .iter()
            .map(|(_, message)| message_content_bytes(message))
            .sum::<usize>();
    }
}
