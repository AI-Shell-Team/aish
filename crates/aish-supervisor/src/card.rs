//! The result card: what one session hands back when it ends.
//!
//! A worker's raw answer is prose of arbitrary length, and the board must not
//! grow with it. The card is that answer reduced to the three things the next
//! reader needs — what was done, what was produced, what is still open — under a
//! token budget (the card's section budget).
//!
//! Two rules shape this module:
//!
//! 1. **Nothing is invented.** `did` comes from the worker's own final text,
//!    `artifacts` from file paths its tools actually touched, `open_questions`
//!    from the question the turn was blocked on. A card with an empty section is
//!    honest; a card filled from guesses is not.
//! 2. **The budget is enforced here, once.** Every producer (the executor, the
//!    supervisor's relay, the panel) renders through [`ResultCard::render`], so
//!    there is one definition of "≤400 tokens" rather than one per caller.

use std::sync::OnceLock;

/// How many tokens a card may spend.
///
/// This is the default. The value a process actually renders under is
/// [`card_token_budget`], which a host may install once at startup.
pub const CARD_TOKEN_BUDGET: u32 = 400;

/// Environment variable that overrides [`CARD_TOKEN_BUDGET`].
///
/// Temporary: the budget belongs in `ConfigModel`'s `supervisor:` section, and
/// until that field exists the daemon reads this variable so a person can tune
/// the card without a rebuild. [`token_budget_from_env`] is the reader.
pub const CARD_TOKEN_BUDGET_ENV: &str = "AISH_CARD_TOKEN_BUDGET";

/// Process-wide card budget, installed once by the host.
///
/// `OnceLock` rather than `LazyLock`: the value is runtime input (the daemon
/// reads it from config/env at startup), so there is no initializer to fold
/// into the static.
static CARD_TOKEN_BUDGET_OVERRIDE: OnceLock<u32> = OnceLock::new();

/// The card budget this process renders under.
///
/// Defaults to [`CARD_TOKEN_BUDGET`]; [`set_token_budget`] replaces it for the
/// life of the process. Never zero: a zero budget would render every card as a
/// bare ellipsis, which reads as "the worker said nothing".
pub fn card_token_budget() -> u32 {
    CARD_TOKEN_BUDGET_OVERRIDE
        .get()
        .copied()
        .unwrap_or(CARD_TOKEN_BUDGET)
        .max(1)
}

/// Install the process-wide card budget.
///
/// Only the first call takes effect. The budget is read on every render, so a
/// value that changed between two sections of one card would make them
/// disagree; a host installs it once, before any card is built.
pub fn set_token_budget(budget: usize) {
    let _ = CARD_TOKEN_BUDGET_OVERRIDE.set(clamp_budget(budget));
}

/// Clamp a configured budget into the range a card can render under.
///
/// Zero is not a budget: every card would collapse to a bare ellipsis, which
/// reads as "the worker said nothing". A value past `u32::MAX` is not
/// representable in the token counter either, so both ends are clamped.
fn clamp_budget(budget: usize) -> u32 {
    budget.clamp(1, u32::MAX as usize) as u32
}

/// The budget named by [`CARD_TOKEN_BUDGET_ENV`], or the default.
///
/// An unparseable or zero value is ignored rather than refused: the card is a
/// display bound, and a typo in an environment variable must not stop a
/// supervisor from starting.
pub fn token_budget_from_env() -> u32 {
    resolve_budget(std::env::var(CARD_TOKEN_BUDGET_ENV).ok().as_deref())
}

/// Resolve a raw environment value into a budget.
///
/// Split from [`token_budget_from_env`] so the fallbacks are testable without
/// mutating the process environment.
fn resolve_budget(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|budget| *budget > 0)
        .unwrap_or(CARD_TOKEN_BUDGET)
}

/// The contract every dispatched worker runs under.
///
/// A worker is a full agent loop with no conversation history, so without this
/// text the model sees only a ticket body and behaves like a chat partner: it
/// asks questions nobody will answer, and it ends a long turn with a one-line
/// ack that the bounded result card then reduces to nothing a reviewer can
/// judge (observed: a 14 KB report on disk and `did: Done. report.md now
/// contains only …` in the card). The three call sites that assemble a worker's
/// first message all pass this as the system prompt, merged with the person's
/// standing memory block when one exists.
///
/// Lives here — the lowest crate both `aish-supervisor-exec` and `aish-shell`
/// already depend on — so the contract is written once.
pub const WORKER_SYSTEM: &str = "\
You are executing one dispatched ticket. This is not a chat with a person: nobody \
will answer a question mid-turn, so do not ask one — if a fact is missing, run a \
read-only command that finds it, and report what you could not determine.

The ticket below is your entire task. You get no conversation history and no \
sibling steps: do not wait for context that is not in this message, and do not \
assume another turn will finish the work.

Long evidence — logs, full command output, diffs — goes into `report.md` (or \
`report.txt`) in this working directory. Your reply is not where it lives.

Your final reply is the result card. It is bounded to a few hundred bytes and it \
is the only thing the supervisor sees, so lead with the concrete outcome — values, \
paths, exit codes — at most one decisive line per result, and never paste a \
transcript there. For code or test work, state the changed files, the exact test \
command, and its pass/fail counts.

The acceptance criteria listed in the ticket are what you are judged on. Satisfy \
exactly those, and stop as soon as they are satisfied: do not add self-verification \
the ticket did not ask for.

A constraint the ticket states explicitly wins over this contract's guidance. When \
it says not to call a tool — no command, no file write, no network — obey it and \
answer in your reply instead of saving evidence to a file, even if that makes the \
reply longer than a card; say in one line that the constraint is why.

When a criterion asks for evidence that would not fit the card, save that evidence \
to the report file and quote the decisive lines beside its path in your reply.

Create the files the ticket asks for with the file tools (write_file, edit_file) \
rather than a shell heredoc. The card's artifact list is built from those calls, so \
a file written through bash is invisible to the person reading the result.";

/// The system prompt one worker turn runs under.
///
/// [`WORKER_SYSTEM`] always comes first; the person's standing rules follow it
/// when the store has any. The memory block used to be the whole system prompt,
/// and an empty store therefore left the worker with none at all.
pub fn worker_system_message(memory: &str) -> String {
    let memory = memory.trim();
    if memory.is_empty() {
        WORKER_SYSTEM.to_string()
    } else {
        format!("{WORKER_SYSTEM}\n\n{memory}")
    }
}

/// How many paths a card lists before it says "and N more".
///
/// The details overlay scrolls, but a card is bounded: more paths belong in the diff.
pub const MAX_ARTIFACTS: usize = 8;

/// Bytes one CHAT line may occupy.
///
/// A notice is one row in the conversation: enough for an outcome and the file
/// it lives in, never a second copy of the card.
pub const CHAT_LINE_BYTES: usize = 300;

/// Minimum meaningful characters before a line counts as a result.
///
/// `done`, `ok`, `finished` and a bare path all fail this check: they tell a
/// reviewer nothing about what happened.
pub const MIN_SUBSTANTIVE_CHARS: usize = 12;

/// Minimum length of a line promoted out of the body to stand in for a thin
/// opening line.
///
/// Shorter than this is an ack in other words (`all good`, `no changes`), which
/// is no more judgeable than the line it replaces.
pub const PROMOTED_LINE_CHARS: usize = 20;

/// Maximum worker closing text retained as a card body, in bytes.
pub const MAX_BODY_BYTES: usize = 12 * 1024;

/// How many `did` lines a card keeps.
pub const MAX_DID_LINES: usize = 4;

/// A conservative token count for `text`.
///
/// A tokenizer would be exact, but the supervisor crate is a leaf and the only
/// consequence of over-counting is a slightly shorter card. So this is an upper
/// bound rather than a guess:
///
/// - ASCII is billed at four bytes per token, which is the usual English
///   average and never understates it.
/// - Every non-ASCII character is billed as a whole token. CJK text is roughly
///   one token per character and emoji are one to two, so a 1600-character
///   Chinese card counts 1600 tokens here and is cut, which is the safe
///   direction: an over-long card would blow the very window it was meant to
///   protect.
///
/// Separators, labels and the ellipsis are ordinary characters and are
/// therefore included by construction.
pub fn tokens_of(text: &str) -> u32 {
    let mut ascii_bytes = 0usize;
    let mut wide_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            wide_chars += 1;
        }
    }
    let ascii_tokens = ascii_bytes.div_ceil(4);
    (ascii_tokens + wide_chars).max(1) as u32
}

/// Truncate `text` to at most `budget` tokens, on a character boundary.
///
/// Costs are accumulated per character with the same bound as [`tokens_of`], so
/// the result always satisfies `tokens_of(result) <= budget`. The cut prefers
/// whitespace so a word is not split in half; a single unbroken run longer than
/// the budget is cut hard, because dropping the tail beats blowing the window.
pub fn limit_tokens(text: &str, budget: u32) -> String {
    if tokens_of(text) <= budget {
        return text.to_string();
    }
    let budget = budget.max(1) as usize;
    // Reserve one token for the ellipsis, so the result still fits.
    let room = budget.saturating_sub(1);
    let mut ascii_bytes = 0usize;
    let mut wide_chars = 0usize;
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        let (next_ascii, next_wide) = if ch.is_ascii() {
            (ascii_bytes + 1, wide_chars)
        } else {
            (ascii_bytes, wide_chars + 1)
        };
        if next_ascii.div_ceil(4) + next_wide > room {
            break;
        }
        ascii_bytes = next_ascii;
        wide_chars = next_wide;
        end = index + ch.len_utf8();
    }
    let mut out = text[..end].to_string();
    // Only honour a word boundary when it does not throw away most of the
    // allowed space.
    if let Some(cut) = out.rfind(char::is_whitespace) {
        if cut >= out.len() / 2 {
            out.truncate(cut);
        }
    }
    out.push('…');
    out
}
/// Truncate on a UTF-8 boundary while keeping the body marker inside its budget.
fn limit_bytes(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_string();
    }
    let mut end = budget.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Whether `text` fits in `budget` tokens.
pub fn fits_tokens(text: &str, budget: u32) -> bool {
    tokens_of(text) <= budget
}

/// One session's result, as the board shows it.
///
/// Serializable because the card is the durable record of a session: it is
/// what survives a restart and what a resume hands to the next worker
/// (`crate::hub`). Carrying the read-only struct instead would make the store
/// reconstruct it from report text, which is exactly the unbounded value this
/// type exists to bound.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResultCard {
    /// The bounded worker closing text, preserved verbatim for review.
    #[serde(default)]
    pub body: String,
    /// Acceptance criteria that this result must satisfy.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// What was done, one line each, in the worker's own words.
    pub did: Vec<String>,
    /// Files (or other paths) the worker's tools actually touched.
    pub artifacts: Vec<String>,
    /// Paths confirmed as written, carried separately from display artifacts.
    #[serde(default)]
    pub write_receipts: Vec<String>,
    /// What the session still needs from a person.
    pub open_questions: Vec<String>,
}

impl ResultCard {
    /// Build a card from a finished turn.
    ///
    /// `summary` is the worker's final text (already bounded by the caller when
    /// it is enormous), `artifacts` are the paths its tool calls named, and
    /// `question` is the one it was blocked on, if any. Each part is reduced
    /// again here so a caller that forgot to bound its input still cannot blow
    /// the card's budget.
    pub fn from_turn(summary: &str, artifacts: Vec<String>, question: Option<&str>) -> ResultCard {
        let body = limit_bytes(summary.trim(), MAX_BODY_BYTES);
        let mut did = summary_lines(&body);
        // A thin opening line — an ack, or nothing but a path — is not a
        // result, and a card whose only `did` entry says `/…/report.md` gives a
        // reviewer nothing to judge. The worker did state what happened
        // somewhere in its closing text, so the last substantive line is
        // promoted ahead of the thin one instead of being left in the tail.
        if is_thin(did.first().map(String::as_str).unwrap_or_default()) {
            if let Some(line) = last_substantive_line(&body) {
                let line = limit_tokens(&line, card_token_budget() / 4);
                // The line may already be a `did` entry further down; promote it
                // instead of appending a duplicate.
                did.retain(|kept| kept != &line);
                did.insert(0, line);
                did.truncate(MAX_DID_LINES);
            }
        }
        let mut seen = std::collections::HashSet::new();
        let artifacts = artifacts
            .into_iter()
            .filter(|path| !path.trim().is_empty())
            .filter(|path| seen.insert(path.clone()))
            .take(MAX_ARTIFACTS)
            .collect();
        ResultCard {
            body,
            acceptance: Vec::new(),
            did,
            artifacts,
            write_receipts: Vec::new(),
            open_questions: question
                .map(|question| vec![limit_tokens(question.trim(), card_token_budget() / 4)])
                .unwrap_or_default(),
        }
    }

    /// Attach the ticket's acceptance contract to this result.
    pub fn with_acceptance(mut self, acceptance: &[String]) -> ResultCard {
        self.acceptance = acceptance.to_vec();
        self
    }

    /// Whether the card says anything at all.
    pub fn is_empty(&self) -> bool {
        self.body.is_empty() && self.artifacts.is_empty() && self.open_questions.is_empty()
    }

    /// The card as display lines, under [`card_token_budget()`].
    ///
    /// Labels are the board's, so a details overlay and a CHAT line agree on
    /// what each section means.
    pub fn render(&self) -> Vec<String> {
        let budget = card_token_budget();
        let mut lines = Vec::new();
        if !self.did.is_empty() {
            lines.push(format!("did: {}", self.did.join(" · ")));
        }
        if !self.artifacts.is_empty() {
            lines.push(format!("artifacts: {}", self.artifacts.join(", ")));
        }
        if !self.open_questions.is_empty() {
            lines.push(format!("open: {}", self.open_questions.join(" · ")));
        }
        let mut kept = Vec::new();
        let mut used = 0u32;
        for line in lines {
            let cost = tokens_of(&line);
            if used + cost > budget {
                if kept.is_empty() {
                    kept.push(limit_tokens(&line, budget));
                } else if used < budget {
                    kept.push("…".to_string());
                }
                break;
            }
            used += cost;
            kept.push(line);
        }
        kept
    }

    /// The CHAT line a finished ticket posts: outcome first, then the file.
    ///
    /// Deliberately not [`Self::one_line`]: a notice is one row in the
    /// conversation, so it carries the first two `did` entries and the first
    /// two artifacts under [`CHAT_LINE_BYTES`], and never the whole card. The
    /// outcome comes before the path because the path is where the evidence
    /// lives, not what the work was.
    pub fn chat_line(&self) -> String {
        let outcome: Vec<&str> = self.did.iter().take(2).map(String::as_str).collect();
        let paths: Vec<&str> = self.artifacts.iter().take(2).map(String::as_str).collect();
        let outcome = outcome.join(" · ");
        let paths = paths.join(", ");
        let line = match (outcome.trim().is_empty(), paths.trim().is_empty()) {
            (true, true) => String::new(),
            (true, false) => paths,
            (false, true) => outcome,
            (false, false) => format!("{outcome} — {paths}"),
        };
        limit_bytes(line.trim(), CHAT_LINE_BYTES)
    }

    /// The card as one line, for a CHAT notice or a log row.
    pub fn one_line(&self) -> String {
        let rendered = self.render().join(" | ");
        limit_tokens(&rendered, card_token_budget() / 2)
    }

    /// The card as the handoff text a relay session starts from.
    ///
    /// Newlines rather than `|` separators: the successor reads this as its
    /// task input, and a section per line is what a model parses most
    /// reliably. The whole card budget is allowed here — this text replaces a
    /// conversation the next session cannot see.
    pub fn handoff_text(&self) -> String {
        limit_tokens(&self.render().join("\n"), card_token_budget())
    }
}

/// Build the handoff a session at its context limit leaves behind.
///
/// `summary` is the worker's own closing text, and `row` is its session row —
/// the only place the files its tools touched are still recorded. Neither is
/// paraphrased: the successor gets the worker's words and the paths it named.
pub fn handoff_for(row: &crate::session::SessionRow, summary: &str) -> String {
    let mut card = card_for_turn(Some(row), summary, None);
    // The relay's own situation is part of what the successor must know: the
    // previous window ended on a budget, not on finished work.
    if card.did.is_empty() {
        card.did
            .push("the previous window ended before it could finish".to_string());
    }
    card.handoff_text()
}

/// The card for one finished turn.
///
/// `row` supplies the artifacts — the file paths its tools actually named — so
/// the card never lists something no tool touched. A turn with no row (a check,
/// a test) still yields a card, just without artifacts.
pub fn card_for_turn(
    row: Option<&crate::session::SessionRow>,
    summary: &str,
    question: Option<&str>,
) -> ResultCard {
    let artifacts = match row {
        // The deliverables the row recorded as they happened. Reading the tool
        // ring instead lost every write past its three entries, so a ticket that
        // created three files reported only `report.md`.
        Some(row) if !row.artifacts.is_empty() => row.artifacts.clone(),
        // Nothing was produced: show what the turn looked at, which is the only
        // path-like fact there is. A read-only ticket's card should still name
        // the file it read.
        Some(row) => inspected_paths(row),
        None => Vec::new(),
    };
    let mut card = ResultCard::from_turn(summary, artifacts, question);
    card.write_receipts = row
        .map(|row| row.write_receipts.clone())
        .unwrap_or_default();
    card
}

/// Paths from the display ring, for a turn that produced nothing.
fn inspected_paths(row: &crate::session::SessionRow) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for call in &row.tools {
        if !TOUCHES_A_FILE.contains(&call.name.as_str()) {
            continue;
        }
        let target = call.target.trim();
        if target.is_empty() || is_internal_path(target) {
            continue;
        }
        if !out.iter().any(|seen| seen == target) {
            out.push(target.to_string());
        }
    }
    out
}

/// Paths one tool call created or changed.
///
/// The session row calls this as each tool finishes, so the record survives the
/// three-entry display ring rotating. Two shapes write a file: a file tool, and a
/// shell command with a redirect or `tee` — a heredoc (`cat > stats.py <<'EOF'`)
/// is how a model often writes a file, and it produces a deliverable just as
/// surely as `write_file` does.
pub fn written_paths(name: &str, target: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if WRITES_A_FILE.contains(&name) {
        let path = target.trim();
        if !path.is_empty() && !path.ends_with('…') && !is_internal_path(path) {
            out.push(path.to_string());
        }
        return out;
    }
    if name != "bash" {
        return out;
    }
    for path in shell_write_targets(target) {
        if !out.iter().any(|seen| seen == &path) {
            out.push(path);
        }
    }
    out
}

/// Paths a shell command writes to, in order, from `>`/`>>` and `tee`.
///
/// Deliberately narrow: only destinations that look like file paths (`/…`, `./…`,
/// `~/…`) and never the null or stream pseudo-files, which are redirects that
/// write nothing a person would open.
fn shell_write_targets(command: &str) -> Vec<String> {
    let command = strip_heredoc_bodies(command);
    let mut found: Vec<String> = Vec::new();
    scan_redirect_targets(&command, &mut found);
    // `tee` writes its output arguments, and a heredoc through `tee` is a
    // common shape. Parse only the `tee` invocation itself so words from an
    // earlier pipeline command are not mistaken for its outputs.
    for segment in shell_command_segments(&command) {
        let Some((program, args)) = segment.split_first() else {
            continue;
        };
        if program != "tee" {
            continue;
        }
        let mut options_open = true;
        for word in args {
            if options_open {
                if word == "--" {
                    options_open = false;
                    continue;
                }
                if word.starts_with('-') {
                    continue;
                }
            }
            if is_file_destination(word) && !found.contains(word) {
                found.push(word.clone());
            }
        }
    }
    found.retain(|path| !is_internal_path(path) && !path.ends_with('…'));
    found
}

/// Collect `>`/`>>` destinations outside quotes, honoring shell escaping.
fn scan_redirect_targets(command: &str, found: &mut Vec<String>) {
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if q == '\'' {
                if ch == '\'' {
                    quote = None;
                }
            } else if ch == '\\' && q == '"' {
                chars.next();
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => {
                chars.next();
            }
            '\'' | '"' | '`' => quote = Some(ch),
            '>' => {
                while matches!(chars.peek(), Some('>')) {
                    chars.next();
                }
                while matches!(chars.peek(), Some(next) if next.is_whitespace()) {
                    chars.next();
                }
                let token = read_shell_word(&mut chars);
                if is_file_destination(&token) && !found.contains(&token) {
                    found.push(token);
                }
            }
            _ => {}
        }
    }
}

/// Read one shell word from `chars`, stripping quote characters and handling
/// backslash escapes in unquoted and double-quoted text.
fn read_shell_word(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut token = String::new();
    let mut quote: Option<char> = None;
    while let Some(&ch) = chars.peek() {
        if let Some(q) = quote {
            chars.next();
            if q == '\'' {
                if ch == '\'' {
                    quote = None;
                } else {
                    token.push(ch);
                }
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    token.push(next);
                }
            } else if ch == q {
                quote = None;
            } else {
                token.push(ch);
            }
            continue;
        }
        if ch == '\\' {
            chars.next();
            if let Some(next) = chars.next() {
                token.push(next);
            }
        } else if ch == '\'' || ch == '"' || ch == '`' {
            chars.next();
            quote = Some(ch);
        } else if ch.is_whitespace() || ";|&)<>".contains(ch) {
            break;
        } else {
            chars.next();
            token.push(ch);
        }
    }
    token
}

/// A heredoc delimiter parsed from a command line.
struct HeredocDelimiter {
    token: String,
    strip_tabs: bool,
}

/// Delimiters introduced by unquoted `<<`/`<<-` operators on one command line.
fn heredoc_delimiters(line: &str) -> Vec<HeredocDelimiter> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if q == '\'' {
                if ch == '\'' {
                    quote = None;
                }
            } else if ch == '\\' && q == '"' {
                chars.next();
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => {
                chars.next();
            }
            '\'' | '"' | '`' => quote = Some(ch),
            '<' => {
                if matches!(chars.peek(), Some('<')) {
                    chars.next();
                    // `<<<` is a here-string, not a heredoc.
                    if matches!(chars.peek(), Some('<')) {
                        chars.next();
                        continue;
                    }
                    let strip_tabs = if matches!(chars.peek(), Some('-')) {
                        chars.next();
                        true
                    } else {
                        false
                    };
                    while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                        chars.next();
                    }
                    let token = read_shell_word(&mut chars);
                    if !token.is_empty() {
                        out.push(HeredocDelimiter { token, strip_tabs });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Remove heredoc bodies so text inside them is not parsed as shell syntax.
fn strip_heredoc_bodies(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut pending: std::collections::VecDeque<HeredocDelimiter> =
        std::collections::VecDeque::new();
    for raw_line in command.split_inclusive('\n') {
        let (line, newline) = match raw_line.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (raw_line, ""),
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(delimiter) = pending.front() {
            let candidate = if delimiter.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delimiter.token {
                pending.pop_front();
                out.push_str(newline);
            }
            continue;
        }
        out.push_str(line);
        out.push_str(newline);
        if newline.is_empty() {
            continue;
        }
        for delimiter in heredoc_delimiters(line) {
            pending.push_back(delimiter);
        }
    }
    out
}

/// Split a shell command into simple command segments of quote-stripped words.
/// Redirections are consumed without ending the segment so later arguments
/// (`tee` after a redirect, for example) stay attached to their command.
fn shell_command_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut segment: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut plain_digits = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    let flush_word = |word: &mut String,
                      in_word: &mut bool,
                      plain_digits: &mut bool,
                      segment: &mut Vec<String>| {
        if *in_word {
            segment.push(std::mem::take(word));
        }
        *in_word = false;
        *plain_digits = false;
    };
    let flush_segment = |segment: &mut Vec<String>, segments: &mut Vec<Vec<String>>| {
        if !segment.is_empty() {
            segments.push(std::mem::take(segment));
        }
    };

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if q == '\'' {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else if ch == q {
                quote = None;
            } else {
                word.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                in_word = true;
                plain_digits = false;
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            '\'' | '"' | '`' => {
                in_word = true;
                plain_digits = false;
                quote = Some(ch);
            }
            ' ' | '\t' | '\r' => {
                flush_word(&mut word, &mut in_word, &mut plain_digits, &mut segment);
            }
            '\n' | ';' | '|' | '&' | '(' | ')' => {
                flush_word(&mut word, &mut in_word, &mut plain_digits, &mut segment);
                flush_segment(&mut segment, &mut segments);
            }
            '<' | '>' => {
                if in_word {
                    if plain_digits {
                        // An unquoted fd number belongs to the operator (`2>`).
                        word.clear();
                        in_word = false;
                        plain_digits = false;
                    } else {
                        flush_word(&mut word, &mut in_word, &mut plain_digits, &mut segment);
                    }
                }
                while matches!(chars.peek(), Some('<' | '>')) {
                    chars.next();
                }
                while matches!(chars.peek(), Some(' ' | '\t' | '\r')) {
                    chars.next();
                }
                if matches!(chars.peek(), Some('&')) {
                    chars.next();
                }
                let _ = read_shell_word(&mut chars);
            }
            _ => {
                if !in_word {
                    in_word = true;
                    plain_digits = ch.is_ascii_digit();
                } else if !ch.is_ascii_digit() {
                    plain_digits = false;
                }
                word.push(ch);
            }
        }
    }
    flush_word(&mut word, &mut in_word, &mut plain_digits, &mut segment);
    flush_segment(&mut segment, &mut segments);
    segments
}

/// Whether a redirect destination is a real file someone would want to open.
fn is_file_destination(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let absolute = token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("~/")
        || token.starts_with("../");
    // A relative redirect like `cat > inventory.py` names a deliverable just
    // as clearly; require a path separator or extension so a descriptor dup
    // such as `>&1` or a bare word is not mistaken for a file.
    let relative_file = !token.starts_with('-')
        && (token.contains('/') || token.contains('.'))
        && !token.contains('*')
        && !token.contains('?');
    (absolute || relative_file) && !token.starts_with("/dev/") && !token.starts_with("/proc/")
}

/// Whether a path belongs to aish's own machinery rather than to the work.
///
/// Narrow on purpose: only the directories and file names this program creates
/// for itself. A ticket whose real task *is* to inspect one of them is served by
/// the report, not by the artifact list.
fn is_internal_path(path: &str) -> bool {
    // Pseudo-filesystems are never deliverables: a worker that redirected to
    // `/dev/null` or read `/proc/self/status` produced nothing a person opens.
    // Live, a card listed `/dev/null` among its five artifacts.
    const PREFIXES: [&str; 8] = [
        "/tmp/aish-offload/",
        "/tmp/aish-command-",
        "/tmp/aish-rc-",
        "/dev/",
        "/proc/",
        "/sys/",
        "/run/user/",
        "/run/aish/",
    ];
    const NAMES: [&str; 3] = [".aish-omp.log", "supervisor.db", "sessions.db"];
    PREFIXES.iter().any(|prefix| path.starts_with(prefix))
        || NAMES.iter().any(|name| path.ends_with(name))
}

/// Tools whose argument names something a successor should look at.
pub const TOUCHES_A_FILE: [&str; 8] = [
    "write_file",
    "edit_file",
    "read_file",
    "undo_edit",
    "grep",
    "write",
    "edit",
    "read",
];

/// The subset of [`TOUCHES_A_FILE`] that creates or changes a file.
///
/// Their targets are the turn's deliverables, so the card lists them first.
/// External agents (`omp`, `codex`) name the same tools `write`/`edit`; those
/// aliases must record artifacts too or an external run's result card reports
/// no deliverables even when it changed files.
const WRITES_A_FILE: [&str; 6] = [
    "write_file",
    "edit_file",
    "undo_edit",
    "write",
    "edit",
    "patch",
];

/// Whether a `did` line says nothing a reviewer can judge.
///
/// Two shapes are thin: an acknowledgement (`done`, `ok`, `finished`) and a
/// pointer (`/…/report.md`, `report.md`). Both are true statements and neither
/// answers "what happened", which is what the card exists to carry. The test is
/// on the words left after the paths are removed, so a line that names its file
/// and then says what the file proves passes.
fn is_thin(line: &str) -> bool {
    let meaningful = strip_paths(line)
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .count();
    meaningful < MIN_SUBSTANTIVE_CHARS
}

/// `line` with its path-like tokens removed.
fn strip_paths(line: &str) -> String {
    line.split_whitespace()
        .filter(|token| !is_path_token(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `token` names a file rather than something that happened.
///
/// A URL is not a path here: it is a source the worker read, and stripping it
/// would hide a result. A relative name with a report extension is one, because
/// that is how a worker refers to the file it saved without a directory.
fn is_path_token(token: &str) -> bool {
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | ':' | '。' | '，' | '、'
        )
    });
    if token.is_empty() || token.contains("://") {
        return false;
    }
    if token.contains('/') || token.contains('\\') {
        return true;
    }
    let lowered = token.to_ascii_lowercase();
    [".md", ".txt", ".log", ".json", ".yaml", ".yml", ".csv"]
        .iter()
        .any(|extension| lowered.ends_with(extension))
}

/// The last line of the closing text that states an outcome.
///
/// The fallback for a worker whose reply opens with an ack and buries the result
/// at the end: the tail is where a model puts its conclusion, so the last
/// substantive line is a better `did` entry than the acknowledgement in front of
/// it. A line has to be at least [`PROMOTED_LINE_CHARS`] long to qualify, or the
/// promotion would swap one ack for another.
fn last_substantive_line(body: &str) -> Option<String> {
    body.lines()
        .rev()
        .map(|raw| raw.trim().trim_start_matches(['-', '*', '•', '#']).trim())
        .find(|line| line.chars().count() >= PROMOTED_LINE_CHARS && !is_thin(line))
        .map(str::to_string)
}

/// The `did` lines of a card: the first few non-empty lines of a summary.
///
/// A worker usually answers with a short paragraph or a bullet list; taking the
/// opening lines keeps its own wording instead of paraphrasing it, which would
/// be the supervisor claiming work in words the worker never used.
fn summary_lines(summary: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in summary.lines() {
        let line = raw.trim().trim_start_matches(['-', '*', '•']).trim();
        if line.is_empty() {
            continue;
        }
        lines.push(limit_tokens(line, card_token_budget() / 4));
        if lines.len() >= MAX_DID_LINES {
            break;
        }
    }
    if lines.is_empty() {
        // A single-line answer has no newlines to split on: fall back to the
        // first sentence-sized run so the card is not empty for a real answer.
        let text = summary.trim();
        if !text.is_empty() {
            lines.push(limit_tokens(text, card_token_budget() / 2));
        }
    }
    lines
}

/// The input text a relayed session starts from.
///
/// The next session is a fresh conversation with no memory of the previous one,
/// so this repeats the handoff verbatim and says explicitly what must not be
/// redone: a worker that re-does finished work spends the new window on the same
/// problem the old one ran out of room for.
pub fn relay_input(handoff: &str) -> String {
    format!(
        "A previous session worked on this task and ran out of context. Its handoff:\n\n\
         --- handoff ---\n{}\n--- end of handoff ---\n\n\
         Continue from where it stopped. Do not repeat work it reports as finished; \
         verify only what you need to build on. Work in the same directory.",
        limit_tokens(handoff.trim(), card_token_budget())
    )
}

/// How many acceptance criteria a rework brief lists.
///
/// Reserve room for evidence even when the ticket has a long contract.
const MAX_BRIEF_CRITERIA: usize = 10;

/// Tokens one acceptance criterion may spend in a rework brief.
const BRIEF_CRITERION_TOKENS: u32 = 40;

/// Tokens one artifact path may spend in a rework brief.
const BRIEF_ARTIFACT_TOKENS: u32 = 30;

/// The token budget of a rework brief, previous report included.
///
/// Fixed so a ticket cannot grow its prompt by being handed back: the brief is
/// charged against the same window the work runs in.
pub const REWORK_BUDGET_TOKENS: u32 = 1_200;

/// The brief a ticket's next turn starts from when it already ran.
///
/// Every turn is a fresh conversation: the worker that answers a hand-back
/// cannot see the previous turn's tool calls or their output. Without the
/// previous report in its prompt, the only way to answer "prove that command's
/// exit status" is to run the command again — which is why a report missing one
/// field used to cost a full replay of already successful work.
///
/// So the brief carries the last report's own words, the paths its tools
/// touched, and the acceptance criteria the report is judged against, and it
/// states the rule that keeps the two cases apart: amend the report when the
/// evidence is already in front of the worker, run something again only when
/// that result is missing, may have changed, or fresh verification was asked
/// for.
///
/// A hand-back from the reviewer arrives as a `say` input and a person's
/// message arrives the same way (`Supervisor::say`); both continue one ticket,
/// so both get the same brief.
pub fn rework_input(card: Option<&ResultCard>, acceptance: &[String]) -> String {
    let mut head = String::from(
        "This ticket already ran in this directory, so this turn continues existing work \
         rather than starting a fresh task. Do not start over, and do not repeat work the \
         last report says is finished.\n\
         When the instruction asks for detail the last report left out, amend the report \
         instead of replaying the work:\n\
         - Restate evidence you already have. The report section below is what the last turn \
           returned. Consult relevant artifacts only within the permitted working directory.\n\
         - Run a command or check again only when its result is not in the last report, may \
           have changed since it ran, or the instruction asks for fresh verification.\n\
         - Never restate a result you cannot see: say that it was not kept, and run it once \
           if you need it. Keep output and exit status from the same run. Once the evidence \
           is sufficient, submit the revised report.\n\
         - The result card is bounded, so a criterion that asks for full output is met by saving \
           that output to report.md (or report.txt) in this working directory and quoting the \
           decisive lines beside its path. Do not paste the whole text into the report.\n",
    );
    if !acceptance.is_empty() {
        head.push_str("\nAcceptance criteria the report is judged against:\n");
        for (index, item) in acceptance.iter().take(MAX_BRIEF_CRITERIA).enumerate() {
            head.push_str(&format!(
                "{}. {}\n",
                index + 1,
                limit_tokens(item.trim(), BRIEF_CRITERION_TOKENS)
            ));
        }
        if acceptance.len() > MAX_BRIEF_CRITERIA {
            head.push_str(&format!(
                "({} additional criteria not shown)\n",
                acceptance.len() - MAX_BRIEF_CRITERIA
            ));
        }
    }
    let artifacts = card.map(|card| card.artifacts.as_slice()).unwrap_or(&[]);
    if !artifacts.is_empty() {
        let listed: Vec<String> = artifacts
            .iter()
            .take(MAX_ARTIFACTS)
            .map(|path| limit_tokens(path.trim(), BRIEF_ARTIFACT_TOKENS))
            .collect();
        head.push_str(&format!(
            "\nFiles the last turn touched: {}\n",
            listed.join(", ")
        ));
    }
    let lead = "\n--- last report ---\n";
    let tail = "\n--- end of last report ---";
    // The report gets exactly what the fixed parts leave of the budget. Every
    // fixed part is itself capped above, so the brief as a whole stays inside
    // one bound however many criteria a step declares.
    let body_budget =
        REWORK_BUDGET_TOKENS.saturating_sub(tokens_of(&head) + tokens_of(lead) + tokens_of(tail));
    let body = card
        .map(|card| card.body.trim())
        .filter(|body| !body.is_empty())
        .map(|body| limit_tokens(body, body_budget))
        .unwrap_or_else(|| "(the previous turn left no report text)".to_string());
    format!("{head}{lead}{body}{tail}")
}

/// The percent at which a session hands off instead of filling its window.
///
/// The board contract fixes it at the `aish-context` warning threshold:
/// past it the turn is one tool result away from compaction, and a handoff at a
/// clean boundary beats compaction in the middle of an edit.
pub const RELAY_THRESHOLD_PERCENT: u8 = 70;

/// How many relays one ticket may spend before it is left to a person.
///
/// Each relay starts a fresh window, so a task that needs more than this is not
/// a context problem any more — it is a task the worker cannot finish, and
/// looping on it would burn the model budget silently.
pub const MAX_RELAYS_PER_TICKET: u8 = 3;

/// Whether a session at `ctx_percent` should hand off.
pub fn relay_due(ctx_percent: u8) -> bool {
    ctx_percent >= RELAY_THRESHOLD_PERCENT
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ticket that forbids tools outranks the contract's evidence-file
    /// guidance: observed live, an "do not call any tools" ticket still got
    /// bash/read_file/write_file calls because the contract pushes hard for a
    /// report file.
    #[test]
    fn the_worker_contract_lets_an_explicit_ticket_constraint_win() {
        assert!(WORKER_SYSTEM.contains("wins over this contract's guidance"));
        assert!(WORKER_SYSTEM.contains("obey it and answer in your reply"));
    }

    /// The budget is a display bound: a missing, malformed or zero value falls
    /// back to the documented default instead of refusing to start.
    #[test]
    fn the_budget_falls_back_to_the_documented_default() {
        assert_eq!(resolve_budget(None), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("")), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("   ")), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("not-a-number")), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("0")), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("-5")), CARD_TOKEN_BUDGET);
        assert_eq!(resolve_budget(Some("1200")), 1_200);
        assert_eq!(resolve_budget(Some(" 800 ")), 800);
    }

    /// Zero is not a budget: every card would render as a bare ellipsis, which
    /// reads as "the worker said nothing".
    #[test]
    fn a_configured_budget_is_clamped_into_a_renderable_range() {
        assert_eq!(clamp_budget(0), 1);
        assert_eq!(clamp_budget(1), 1);
        assert_eq!(clamp_budget(400), 400);
        assert_eq!(clamp_budget(u32::MAX as usize), u32::MAX);
        assert_eq!(clamp_budget(usize::MAX), u32::MAX);
    }

    /// An uninstalled process renders under the constant, so every caller that
    /// never installs a budget keeps the documented behaviour.
    #[test]
    fn the_process_budget_defaults_to_the_constant() {
        // No test in this crate installs a budget: the setter is a startup
        // hook, and a test that called it would change every sibling's cards.
        assert_eq!(card_token_budget(), CARD_TOKEN_BUDGET);
    }

    /// The reported defect: a worker wrote a 14 KB report and ended with a
    /// one-sentence ack naming the file. `did` then held the path alone, and the
    /// reviewer had nothing to judge — so the card must carry the substantive
    /// line the worker did state, beside the path.
    #[test]
    fn a_path_only_reply_still_carries_a_substantive_line() {
        let summary = "Done. `/tmp/x/report.md` now contains only output I captured, \
                       because the ticket asked for a file rather than a transcript.\n\
                       all five probes finished; gcc -fopenmp exited 0";
        let card = ResultCard::from_turn(
            &format!("done: /tmp/x/report.md\n{summary}"),
            vec!["/tmp/x/report.md".to_string()],
            None,
        );
        assert!(
            !is_thin(card.did.first().expect("a did line")),
            "the first did line is a path or an ack: {:?}",
            card.did
        );
        assert!(
            card.did.iter().any(|line| line.contains("gcc -fopenmp")),
            "the worker's own outcome line must survive: {:?}",
            card.did
        );
        // The path is still in the card: it is where the evidence lives.
        assert_eq!(card.artifacts, vec!["/tmp/x/report.md".to_string()]);
    }

    /// A CHAT notice is one row: the outcome first, the file second, bounded.
    #[test]
    fn a_chat_line_puts_the_outcome_before_the_path_and_stays_bounded() {
        let card = ResultCard::from_turn(
            "all five probes finished; gcc -fopenmp exited 0\nthe fallback path is B",
            vec![
                "/work/tk-plan-2fa1dd8b82f1/report.md".to_string(),
                "notes.txt".to_string(),
            ],
            None,
        );
        let line = card.chat_line();
        assert!(line.len() <= CHAT_LINE_BYTES, "{line}");
        assert!(
            line.starts_with("all five probes finished"),
            "the outcome comes first: {line}"
        );
        assert!(
            line.ends_with("notes.txt"),
            "the artifact paths close the line: {line}"
        );
        assert!(
            line.find("report.md").unwrap_or(usize::MAX) > line.find("gcc").unwrap_or(usize::MAX),
            "the path is never ahead of the outcome: {line}"
        );

        // A card with nothing but a path still yields the path, not an empty line.
        let bare = ResultCard::from_turn("report.md", vec!["/tmp/x/report.md".to_string()], None);
        assert!(
            bare.chat_line().contains("report.md"),
            "{:?}",
            bare.chat_line()
        );
    }

    #[test]
    fn a_card_lists_what_was_done_and_produced() {
        let card = ResultCard::from_turn(
            "Rotated the staging token.\nUpdated deploy.yaml.",
            vec![
                "src/deploy.yaml".to_string(),
                "src/deploy.yaml".to_string(),
                " ".to_string(),
            ],
            None,
        );
        assert_eq!(
            card.did,
            vec![
                "Rotated the staging token.".to_string(),
                "Updated deploy.yaml.".to_string()
            ]
        );
        assert_eq!(card.artifacts, vec!["src/deploy.yaml".to_string()]);
        assert!(card.open_questions.is_empty());
        assert!(card.open_questions.is_empty());
        let lines = card.render();
        assert_eq!(
            lines[0],
            "did: Rotated the staging token. · Updated deploy.yaml."
        );
        assert_eq!(lines[1], "artifacts: src/deploy.yaml");
    }

    #[test]
    fn a_long_report_keeps_its_conclusion_table_after_the_display_summary() {
        let report = format!(
            "{}\nconclusion-table-marker: all checks passed",
            "detail\n".repeat(20)
        );
        let card = ResultCard::from_turn(&report, Vec::new(), None);
        assert!(card.did.len() <= MAX_DID_LINES);
        assert!(card
            .body
            .contains("conclusion-table-marker: all checks passed"));
        let encoded = serde_json::to_string(&card).expect("serialize");
        let decoded: ResultCard = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded.body, card.body);
    }

    #[test]
    fn a_report_body_is_bounded_on_utf8_boundaries() {
        let card = ResultCard::from_turn(&"验收".repeat(MAX_BODY_BYTES), Vec::new(), None);
        assert!(card.body.len() <= MAX_BODY_BYTES);
        assert!(card.body.ends_with('…'));
    }

    #[test]
    fn a_question_becomes_the_open_section() {
        let card = ResultCard::from_turn("Paused.", Vec::new(), Some("Which branch?"));
        assert_eq!(card.open_questions, vec!["Which branch?".to_string()]);
        assert!(card.render().iter().any(|line| line.starts_with("open: ")));
    }

    #[test]
    fn a_card_never_exceeds_its_token_budget() {
        // A pathological single-line answer in a wide-character script.
        let huge = "改".repeat(4_000);
        let card = ResultCard::from_turn(&huge, Vec::new(), Some(&huge));
        for line in card.render() {
            assert!(
                fits_tokens(&line, CARD_TOKEN_BUDGET),
                "{} chars exceeds {} tokens",
                line.chars().count(),
                CARD_TOKEN_BUDGET
            );
            assert!(tokens_of(&line) <= CARD_TOKEN_BUDGET);
        }
        assert!(fits_tokens(&card.one_line(), CARD_TOKEN_BUDGET / 2));
    }

    #[test]
    fn an_empty_answer_makes_an_empty_card() {
        let card = ResultCard::from_turn("   \n\n", Vec::new(), None);
        assert!(card.is_empty());
        assert!(card.render().is_empty());
    }

    #[test]
    fn artifacts_are_deduped_and_capped() {
        let many: Vec<String> = (0..20).map(|i| format!("f{i}.rs")).collect();
        let card = ResultCard::from_turn("done", many, None);
        assert_eq!(card.artifacts.len(), MAX_ARTIFACTS);
        assert_eq!(card.artifacts[0], "f0.rs");
    }

    #[test]
    fn the_limit_prefers_a_word_boundary_but_not_at_any_price() {
        assert_eq!(limit_tokens("short", 100), "short");
        let words = "alpha beta gamma delta";
        let cut = limit_tokens(words, 2);
        assert!(cut.ends_with('…'), "{cut}");
        assert!(!cut.contains('\n'));
        assert!(fits_tokens(&cut, 2), "{cut} costs {}", tokens_of(&cut));
        // One long unbroken run is cut hard rather than kept whole: four ASCII
        // bytes are one token, so a four-token budget keeps a dozen characters.
        let run = "x".repeat(200);
        let cut = limit_tokens(&run, 4);
        assert!(cut.ends_with('…'));
        assert!(fits_tokens(&cut, 4), "{cut}");
        assert_eq!(cut.chars().count(), 13);
    }

    #[test]
    fn the_token_bound_counts_cjk_and_emoji_at_one_token_each() {
        // A char-count estimate called 1600 ideographs "400 tokens"; every one
        // of them is at least one token, so the card must cut long before that.
        let cjk = "改".repeat(1_600);
        assert_eq!(tokens_of(&cjk), 1_600);
        let cut = limit_tokens(&cjk, CARD_TOKEN_BUDGET);
        assert!(
            fits_tokens(&cut, CARD_TOKEN_BUDGET),
            "cost {}",
            tokens_of(&cut)
        );
        assert!(cut.chars().count() <= CARD_TOKEN_BUDGET as usize);
        assert!(cut.ends_with('…'));

        // Emoji are outside the BMP and count as one token each here, which is
        // the low end of their real cost: never an undercount for ASCII text
        // and never an underestimate of how much room they need.
        let emoji = "🚀".repeat(1_000);
        assert_eq!(tokens_of(&emoji), 1_000);
        assert!(fits_tokens(&limit_tokens(&emoji, 50), 50));

        // Mixed text adds both parts.
        let mixed = format!("{}{}", "a".repeat(400), "改".repeat(100));
        assert_eq!(tokens_of(&mixed), 200);
    }

    #[test]
    fn a_relay_input_states_the_handoff_and_forbids_repeating_work() {
        let text = relay_input("step 1 done, step 2 half done");
        assert!(text.contains("step 1 done, step 2 half done"));
        assert!(text.contains("Do not repeat work"));
        assert!(fits_tokens(&text, CARD_TOKEN_BUDGET + 60));
    }

    #[test]
    fn a_rework_brief_carries_the_report_and_prefers_amending_it() {
        let card = ResultCard::from_turn(
            "hostname returned testhost and `uptime` exited 0",
            vec!["reports/host.txt".to_string()],
            None,
        );
        let text = rework_input(
            Some(&card),
            &["the report states the uptime load average".to_string()],
        );
        // The previous report is what the worker is asked to amend, so its own
        // words must be in the prompt: a turn that cannot see them can only
        // replay the commands.
        assert!(
            text.contains("hostname returned testhost and `uptime` exited 0"),
            "{text}"
        );
        assert!(text.contains("reports/host.txt"), "{text}");
        assert!(
            text.contains("the report states the uptime load average"),
            "{text}"
        );
        // Both behaviours the acceptance names are stated: amend first, run
        // again only under the listed conditions.
        assert!(text.contains("amend the report"), "{text}");
        assert!(
            text.contains("Run a command or check again only when"),
            "{text}"
        );
        assert!(text.contains("fresh verification"), "{text}");
        assert!(text.contains("may have changed"), "{text}");
        assert!(fits_tokens(&text, REWORK_BUDGET_TOKENS), "{text}");
    }

    #[test]
    fn a_rework_brief_without_a_report_says_so_instead_of_inventing_one() {
        let text = rework_input(None, &[]);
        assert!(text.contains("left no report text"), "{text}");
        assert!(
            !text.contains("Acceptance criteria"),
            "no criteria means no section, not an empty one: {text}"
        );
        assert!(fits_tokens(&text, REWORK_BUDGET_TOKENS), "{text}");
    }

    #[test]
    fn a_long_report_is_bounded_and_keeps_the_rule_and_the_criteria() {
        let card = ResultCard::from_turn(&"detail ".repeat(4_000), Vec::new(), None);
        let criteria: Vec<String> = (0..40).map(|i| format!("criterion {i}")).collect();
        let text = rework_input(Some(&card), &criteria);
        assert!(fits_tokens(&text, REWORK_BUDGET_TOKENS), "{text}");
        // Bounding the report must not cost the instruction or the contract:
        // those two are what the turn is judged by.
        assert!(text.contains("amend the report"), "{text}");
        assert!(text.contains("1. criterion 0"), "{text}");
        assert!(
            !text.contains("criterion 39"),
            "the criteria are capped: {text}"
        );
    }

    #[test]
    fn a_relay_is_due_at_the_documented_threshold() {
        assert!(!relay_due(0));
        assert!(!relay_due(RELAY_THRESHOLD_PERCENT - 1));
        assert!(relay_due(RELAY_THRESHOLD_PERCENT));
        assert!(relay_due(100));
    }

    /// A session row whose tools named `paths`.
    fn row_with_tools(paths: &[(&str, &str)]) -> crate::session::SessionRow {
        let mut row = crate::session::SessionRow::new("tk-1", "aish", "rotate the token");
        for (i, (tool, target)) in paths.iter().enumerate() {
            row.record_tool(*tool, *target, Some(true), i as u64);
        }
        row
    }

    #[test]
    fn a_card_names_only_files_a_tool_actually_touched() {
        let row = row_with_tools(&[
            ("read_file", "src/a.rs"),
            ("bash", "cargo test"),
            ("edit_file", "src/a.rs"),
        ]);
        let card = card_for_turn(Some(&row), "Edited a.rs", None);
        // `bash` is not a file tool: its command is not an artifact.
        assert_eq!(card.artifacts, vec!["src/a.rs".to_string()]);
        assert_eq!(card.did, vec!["Edited a.rs".to_string()]);
    }

    #[test]
    fn a_handoff_carries_the_workers_words_and_its_files() {
        let row = row_with_tools(&[("edit_file", "src/parse.rs")]);
        let text = handoff_for(&row, "Rewrote the matcher; tests not run yet");
        assert!(
            text.contains("Rewrote the matcher; tests not run yet"),
            "{text}"
        );
        assert!(text.contains("src/parse.rs"), "{text}");
        assert!(fits_tokens(&text, CARD_TOKEN_BUDGET));
        // A turn that says nothing still hands over why the window ended.
        let quiet = handoff_for(&row_with_tools(&[]), "   ");
        assert!(quiet.contains("the previous window ended"), "{quiet}");
    }

    #[test]
    fn a_card_without_a_row_still_renders_its_summary() {
        let card = card_for_turn(None, "checked the claim", None);
        assert_eq!(card.did, vec!["checked the claim".to_string()]);
        assert!(card.artifacts.is_empty());
        assert!(card.write_receipts.is_empty());
    }

    #[test]
    fn write_receipts_are_copied_without_replacing_display_artifacts() {
        let mut row = row_with_tools(&[("read_file", "src/a.rs")]);
        row.write_receipts = vec!["src/written.rs".to_string()];
        let card = card_for_turn(Some(&row), "wrote it", None);
        assert_eq!(card.write_receipts, vec!["src/written.rs".to_string()]);
        // The display artifacts still fall back to what the turn inspected.
        assert_eq!(card.artifacts, vec!["src/a.rs".to_string()]);
        assert!(ResultCard::from_turn("wrote it", Vec::new(), None)
            .write_receipts
            .is_empty());
    }
}

#[cfg(test)]
mod artifact_tier_tests {
    use super::*;

    /// A row built the way a real turn builds one: through `record_tool`, so the
    /// durable artifact list is filled exactly as in production.
    fn row_with(calls: Vec<(&str, &str)>) -> crate::session::SessionRow {
        let mut row = crate::session::SessionRow::new("tk-1", "aish", "do it");
        for (name, target) in calls {
            row.record_tool(name, target, Some(true), 1);
        }
        row
    }

    /// A read of aish's own offloaded output is not a deliverable.
    ///
    /// Live: the card listed `/tmp/aish-offload/<uuid>/stdout.txt` as the
    /// artifact of a ticket that had written two Python files.
    #[test]
    fn an_offloaded_output_file_is_not_an_artifact() {
        let row = row_with(vec![
            ("write_file", "/work/stats.py"),
            ("read_file", "/tmp/aish-offload/abc/stdout.txt"),
        ]);
        let card = card_for_turn(Some(&row), "wrote stats.py", None);
        assert_eq!(card.artifacts, vec!["/work/stats.py".to_string()]);
    }

    /// The reason the list moved off the tool ring: the ring keeps three rows.
    ///
    /// Live: a ticket created three files, the last calls were a test run and the
    /// report, and the card named only `report.md`.
    #[test]
    fn every_write_survives_the_tool_ring_rotating() {
        let row = row_with(vec![
            ("write_file", "/w/wordfreq.py"),
            ("write_file", "/w/test_wordfreq.py"),
            ("write_file", "/w/README.md"),
            ("bash", "python3 -m unittest"),
            ("bash", "python3 wordfreq.py sample.txt"),
            ("write_file", "/w/report.md"),
        ]);
        let card = card_for_turn(Some(&row), "done", None);
        assert_eq!(
            card.artifacts,
            vec![
                "/w/wordfreq.py".to_string(),
                "/w/test_wordfreq.py".to_string(),
                "/w/README.md".to_string(),
                "/w/report.md".to_string(),
            ]
        );
    }

    /// A heredoc is how a model often writes a file; the card must see it.
    #[test]
    fn a_shell_heredoc_counts_as_a_deliverable() {
        let row = row_with(vec![
            (
                "bash",
                "mkdir -p /w && cat > /w/stats.py <<'EOF'\nprint(1)\nEOF",
            ),
            ("bash", "cat > /w/test_stats.py <<'EOF'\nimport stats\nEOF"),
            ("write_file", "/w/README.md"),
        ]);
        let card = card_for_turn(Some(&row), "wrote them", None);
        assert_eq!(
            card.artifacts,
            vec![
                "/w/stats.py".to_string(),
                "/w/test_stats.py".to_string(),
                "/w/README.md".to_string(),
            ]
        );
    }

    #[test]
    fn a_redirect_to_a_stream_is_not_an_artifact() {
        let row = row_with(vec![("bash", "python3 x.py > /dev/null 2>&1")]);
        let card = card_for_turn(Some(&row), "ran it", None);
        assert!(card.artifacts.is_empty(), "{:?}", card.artifacts);
    }

    #[test]
    fn an_offload_write_is_still_filtered_out() {
        let row = row_with(vec![("bash", "echo hi > /tmp/aish-offload/abc/stdout.txt")]);
        let card = card_for_turn(Some(&row), "ran it", None);
        assert!(card.artifacts.is_empty(), "{:?}", card.artifacts);
    }

    /// A read-only turn produced nothing, so the card names what it inspected.
    #[test]
    fn a_read_only_turn_still_names_the_file_it_read() {
        let row = row_with(vec![("read_file", "/home/xzx/.config/aish/config.yaml")]);
        let card = card_for_turn(Some(&row), "read it", None);
        assert_eq!(
            card.artifacts,
            vec!["/home/xzx/.config/aish/config.yaml".to_string()]
        );
    }

    #[test]
    fn a_real_temp_deliverable_is_kept() {
        // Only aish's own machinery is skipped: a ticket that writes into /tmp
        // on purpose still reports what it made.
        let row = row_with(vec![("write_file", "/tmp/report-for-the-person.md")]);
        let card = card_for_turn(Some(&row), "wrote it", None);
        assert_eq!(
            card.artifacts,
            vec!["/tmp/report-for-the-person.md".to_string()]
        );
    }
}

#[cfg(test)]
mod pseudo_filesystem_tests {
    use super::written_paths;

    /// Live, a card listed `/dev/null` among its artifacts: a redirect target
    /// is not a deliverable.
    #[test]
    fn a_device_or_proc_path_is_never_an_artifact() {
        assert!(written_paths("write_file", "/dev/null").is_empty());
        assert!(written_paths("bash", "echo hi > /dev/null").is_empty());
        assert!(written_paths("write_file", "/proc/self/status").is_empty());
        assert!(written_paths("bash", "cat x > /sys/kernel/notes").is_empty());
    }

    #[test]
    fn a_real_file_next_to_a_device_still_counts() {
        assert_eq!(
            written_paths("write_file", "/home/xzx/report.md"),
            vec!["/home/xzx/report.md".to_string()]
        );
    }

    #[test]
    fn external_write_and_edit_tools_record_artifacts() {
        assert_eq!(
            written_paths("write", "inventory.py"),
            vec!["inventory.py".to_string()]
        );
        assert_eq!(
            written_paths("edit", "/tmp/repo/orders.py"),
            vec!["/tmp/repo/orders.py".to_string()]
        );
        assert_eq!(
            written_paths("bash", "cat > notes.md <<'EOF'\nhello\nEOF"),
            vec!["notes.md".to_string()]
        );
    }

    #[test]
    fn truncated_display_targets_are_not_artifacts() {
        assert!(written_paths("bash", "cat > /de… 2>&1").is_empty());
        assert!(written_paths("write", "/tmp/very-long…").is_empty());
    }

    #[test]
    fn literal_ellipsis_inside_a_filename_is_not_truncation() {
        assert_eq!(
            written_paths("write_file", "/tmp/run…1.txt"),
            vec!["/tmp/run…1.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "echo hi > /tmp/run…1.txt"),
            vec!["/tmp/run…1.txt".to_string()]
        );
    }

    #[test]
    fn heredoc_body_redirects_are_ignored() {
        assert_eq!(
            written_paths(
                "bash",
                "cat > notes.md <<'EOF'\nhello\nx > bogus.txt\ntee bad.txt\nEOF"
            ),
            vec!["notes.md".to_string()]
        );
        // A here-string is not a heredoc.
        assert_eq!(
            written_paths("bash", "cat <<< hello > notes.md"),
            vec!["notes.md".to_string()]
        );
    }

    #[test]
    fn chained_redirect_words_end_at_the_next_redirect() {
        assert_eq!(
            written_paths("bash", "printf x >a.txt>b.txt"),
            vec!["a.txt".to_string(), "b.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "printf x > 'a>b.txt'"),
            vec!["a>b.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "printf x > a\\>b.txt"),
            vec!["a>b.txt".to_string()]
        );
    }

    #[test]
    fn tee_keeps_arguments_after_a_redirect() {
        assert_eq!(
            written_paths(
                "bash",
                "tee /tmp/first.txt > /tmp/stdout.log /tmp/second.txt"
            ),
            vec![
                "/tmp/stdout.log".to_string(),
                "/tmp/first.txt".to_string(),
                "/tmp/second.txt".to_string(),
            ]
        );
        assert_eq!(
            written_paths(
                "bash",
                "pytest tests/test_parser.py > out.log | tee report.txt"
            ),
            vec!["out.log".to_string(), "report.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "tee /tmp/first.txt > /tmp/stdout.log"),
            vec!["/tmp/stdout.log".to_string(), "/tmp/first.txt".to_string()]
        );
        assert!(written_paths("bash", "pytest tests/test_parser.py 2>&1").is_empty());
    }

    #[test]
    fn quoted_redirect_text_is_not_an_artifact() {
        assert!(written_paths("bash", "printf 'a -> b.txt'").is_empty());
        assert!(written_paths("bash", "printf \"a >> b.txt\"").is_empty());
        assert!(written_paths("bash", "printf `a > b.txt`").is_empty());
        assert_eq!(
            written_paths("bash", "printf a > b.txt"),
            vec!["b.txt".to_string()]
        );
    }

    #[test]
    fn tee_records_only_its_own_output_arguments() {
        assert_eq!(
            written_paths("bash", "pytest tests/test_parser.py | tee report.txt"),
            vec!["report.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "cat x | tee -a report.txt other.log"),
            vec!["report.txt".to_string(), "other.log".to_string()]
        );
        assert_eq!(
            written_paths("bash", "tee -a report.txt"),
            vec!["report.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "tee -- report.txt"),
            vec!["report.txt".to_string()]
        );
        assert_eq!(
            written_paths("bash", "cat > inventory.py | tee report.txt"),
            vec!["inventory.py".to_string(), "report.txt".to_string()]
        );
    }
}
