use std::borrow::Cow;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rustyline::completion::{Completer, Pair};
use rustyline::config::Configurer;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::Helper;
use rustyline::{
    Cmd, CompletionType, ConditionalEventHandler, Config, Context, EditMode, Editor, Event,
    EventContext, EventHandler, KeyCode, KeyEvent, Modifiers, RepeatCount,
};

use aish_pty::readline_tab::clamp_pos;

use crate::autosuggest::AutoSuggest;
use crate::completion::CompletionEngine;

/// Group a slash command belongs to in the popup panel. Groups render as
/// headers and fix the display order regardless of locale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashGroup {
    Diagnostics,
    Sessions,
    ModelSettings,
    Skills,
    FilesMemory,
    RecordShare,
    SecurityAudit,
    Exit,
}

impl SlashGroup {
    /// All groups in popup display order.
    pub const ALL: [SlashGroup; 8] = [
        SlashGroup::Diagnostics,
        SlashGroup::Sessions,
        SlashGroup::ModelSettings,
        SlashGroup::Skills,
        SlashGroup::FilesMemory,
        SlashGroup::RecordShare,
        SlashGroup::SecurityAudit,
        SlashGroup::Exit,
    ];

    /// i18n key suffix under `shell.slash_group.`.
    pub fn key(&self) -> &'static str {
        match self {
            SlashGroup::Diagnostics => "diagnostics",
            SlashGroup::Sessions => "sessions",
            SlashGroup::ModelSettings => "model_settings",
            SlashGroup::Skills => "skills",
            SlashGroup::FilesMemory => "files_memory",
            SlashGroup::RecordShare => "record_share",
            SlashGroup::SecurityAudit => "security_audit",
            SlashGroup::Exit => "exit",
        }
    }
}

/// What Enter does when a command is picked from the popup without extra
/// arguments typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterPolicy {
    /// Bare call is safe: run the command as typed.
    Execute,
    /// Bare call needs args, opens a picker, or is destructive: only fill
    /// the input line and let the user confirm with a second Enter.
    Fill,
}

/// Metadata for one built-in slash command shown in the popup panel.
#[derive(Debug, Clone, Copy)]
pub struct SlashCommandMeta {
    pub name: &'static str,
    /// English fallback description (popup renders the i18n one).
    pub desc: &'static str,
    pub group: SlashGroup,
    /// Extra fuzzy-search terms: English aliases + scenario words.
    pub keywords: &'static [&'static str],
    pub enter: EnterPolicy,
}

/// Slash commands with metadata for the searchable grouped popup.
pub const SLASH_COMMANDS: &[SlashCommandMeta] = &[
    SlashCommandMeta {
        name: "/help",
        desc: "Show help information",
        group: SlashGroup::Diagnostics,
        keywords: &["help", "usage"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/doctor",
        desc: "Run system diagnostics",
        group: SlashGroup::Diagnostics,
        keywords: &["doctor", "health"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/diagnose",
        desc: "Read-only diagnosis for last failed command",
        group: SlashGroup::Diagnostics,
        keywords: &["diagnose", "troubleshoot", "error"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/status",
        desc: "Show system environment status",
        group: SlashGroup::Diagnostics,
        keywords: &["status", "env"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/resume",
        desc: "Resume previous session",
        group: SlashGroup::Sessions,
        keywords: &["resume", "continue", "history"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/sessions",
        desc: "Show the session tree (roots + forks)",
        group: SlashGroup::Sessions,
        keywords: &["sessions", "tree"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/fork",
        desc: "Branch the current session into a new one (copied context)",
        group: SlashGroup::Sessions,
        keywords: &["fork", "branch", "copy"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/live_sessions",
        desc: "List live PTY sessions",
        group: SlashGroup::Sessions,
        keywords: &["live", "pty", "active"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/kill_live_sessions",
        desc: "Kill live PTY session(s) by ID",
        group: SlashGroup::Sessions,
        keywords: &["kill", "terminate", "pty"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/model",
        desc: "Show or switch AI model",
        group: SlashGroup::ModelSettings,
        keywords: &["model", "llm", "switch"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/effort",
        desc: "Show or set model reasoning effort (faster vs deeper thinking)",
        group: SlashGroup::ModelSettings,
        keywords: &["effort", "reasoning", "thinking", "fast", "speed"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/setting",
        desc: "Open interactive settings panel",
        group: SlashGroup::ModelSettings,
        keywords: &["setting", "config", "preference"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/setup",
        desc: "Open setup wizard",
        group: SlashGroup::ModelSettings,
        keywords: &["setup", "wizard", "init"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/token",
        desc: "Show token usage",
        group: SlashGroup::ModelSettings,
        keywords: &["token", "usage", "cost"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/plan",
        desc: "Plan mode control (start/status/exit/review)",
        group: SlashGroup::ModelSettings,
        keywords: &["plan", "mode"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/readonly",
        desc: "Enter read-only mode; /readonly exit|quit|off leaves it",
        group: SlashGroup::SecurityAudit,
        keywords: &[
            "readonly",
            "read-only",
            "read only",
            "mode",
            "safety",
            "write",
        ],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/compact",
        desc: "Compact the AI context now (optional focus text)",
        group: SlashGroup::ModelSettings,
        keywords: &["compact", "context", "summarize", "shrink"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/skill",
        desc: "Browse, install, trust, verify skills; manage registries",
        group: SlashGroup::Skills,
        keywords: &["skill", "plugin", "market"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/delegate",
        desc: "Run a task in the background supervisor",
        group: SlashGroup::Sessions,
        keywords: &["delegate", "background", "supervisor", "agent", "task"],
        // `Execute` because the task is typed after the command: the popup only
        // ever holds the bare name, and `handle_delegate_command` prints usage
        // for an empty one. `Fill` looked better on paper but the popup's
        // selection is driven by its own ordering, so it did not reduce the
        // keystrokes and only added a state where the line sat half-filled.
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/proactive",
        desc: "Open the proactive supervisor panel",
        group: SlashGroup::Sessions,
        keywords: &["proactive", "supervisor", "notifications"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/supervisor",
        desc: "Open the supervisor panel",
        group: SlashGroup::Sessions,
        keywords: &["supervisor", "board", "panel", "fullscreen"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/schedule",
        desc: "Register a periodic task with the supervisor daemon",
        group: SlashGroup::Sessions,
        keywords: &["schedule", "timer", "cron", "periodic", "recurring"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/mcp",
        desc: "Inspect, reload and reconnect MCP servers and their tools",
        group: SlashGroup::Skills,
        keywords: &["mcp", "server", "tools", "plugin"],
        // Bare `/mcp` is safe and useful on its own: it prints the status block
        // and opens the interactive menu, so Enter runs it instead of only
        // filling the line.
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/undo",
        desc: "Undo the most recent AI file edit (edit_file/write_file)",
        group: SlashGroup::FilesMemory,
        keywords: &["undo", "revert"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/rollback",
        desc: "Review and roll back AI file edits (edit_file/write_file) this session",
        group: SlashGroup::FilesMemory,
        keywords: &["rollback", "revert", "restore"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/memory",
        desc: "View, verify, or forget long-term memories (list/verify/forget/clear-expired)",
        group: SlashGroup::FilesMemory,
        keywords: &["memory", "recall", "forget"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/record",
        desc: "Record terminal session (start/stop)",
        group: SlashGroup::RecordShare,
        keywords: &["record", "capture", "asciinema"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/export",
        desc: "Export current session to Markdown",
        group: SlashGroup::RecordShare,
        keywords: &["export", "markdown", "save"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/report",
        desc: "Write the latest answer to an HTML page and open it on a desktop session",
        group: SlashGroup::RecordShare,
        keywords: &["report", "html", "artifact"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/instructions",
        desc: "Toggle project AGENTS.md instruction loading (on/off/status; this session)",
        group: SlashGroup::FilesMemory,
        keywords: &["instructions", "agents", "toggle"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/feedback",
        desc: "Submit feedback",
        group: SlashGroup::RecordShare,
        keywords: &["feedback", "report", "issue"],
        enter: EnterPolicy::Execute,
    },
    SlashCommandMeta {
        name: "/audit",
        desc: "Query audit log or export audit package (who/when/what/AI suggestion/confirm)",
        group: SlashGroup::SecurityAudit,
        keywords: &["audit", "log", "trace"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/forget-approvals",
        desc: "Clear remembered command approvals (this session)",
        group: SlashGroup::SecurityAudit,
        keywords: &["forget", "approvals", "reset"],
        enter: EnterPolicy::Fill,
    },
    SlashCommandMeta {
        name: "/quit",
        desc: "Exit AI Shell",
        group: SlashGroup::Exit,
        keywords: &["quit", "exit", "close"],
        enter: EnterPolicy::Fill,
    },
];

/// Aliases accepted for built-in slash commands: `(alias, canonical)`.
/// Aliases behave like their canonical command but add no popup row.
pub const SLASH_COMMAND_ALIASES: &[(&str, &str)] = &[("/settings", "/setting")];

/// Canonical name for a built-in slash command or one of its aliases.
pub fn canonical_slash_command(name: &str) -> Option<&'static str> {
    SLASH_COMMANDS
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.name)
        .or_else(|| {
            SLASH_COMMAND_ALIASES
                .iter()
                .find(|(alias, _)| *alias == name)
                .map(|(_, canonical)| *canonical)
        })
}

/// True when `name` is a built-in slash command or a known alias.
pub fn is_slash_command_name(name: &str) -> bool {
    canonical_slash_command(name).is_some()
}

/// Text to pre-fill the slash popup with when Tab is pressed on a
/// `/`-prefixed first word, or `None` when it is not a slash command (or
/// alias) prefix and normal completion should run. An exact alias pre-fills
/// its canonical name so the popup filters to the existing row.
fn slash_tab_prefill(before: &str) -> Option<String> {
    let query = before.to_lowercase();
    if SLASH_COMMANDS
        .iter()
        .any(|c| c.name.to_lowercase().starts_with(&query))
    {
        return Some(before.to_string());
    }
    SLASH_COMMAND_ALIASES
        .iter()
        .find(|(alias, _)| alias.to_lowercase().starts_with(&query))
        .map(|(_, canonical)| (*canonical).to_string())
}

// ---------------------------------------------------------------------------
// Mode toggle key binding handler
// ---------------------------------------------------------------------------

/// Flag set by `ModeToggleHandler` when Shift+Tab or F2 is pressed.
static MODE_TOGGLE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Set by [`UiModeToggleHandler`] when Shift+Tab asks for the fullscreen front
/// end. Kept apart from [`MODE_TOGGLE_REQUESTED`] so plan mode and the layout
/// can never be toggled by the same chord.
static UI_MODE_TOGGLE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Flag set by `CtrlOHandler` when Ctrl+O is pressed.
static CTRL_O_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Flag set by `SlashHandler` when `/` is pressed on an empty line, or by
/// `TabCompletionHandler` when Tab is pressed on a `/`-prefixed first word.
static SLASH_REQUESTED: AtomicBool = AtomicBool::new(false);

/// When the slash popup is triggered by Tab (not by bare `/`), this holds
/// the current line text so the popup can pre-fill its input field. Set by
/// `TabCompletionHandler`, consumed by `run_slash_input_session`.
static SLASH_PREFILL: Mutex<String> = Mutex::new(String::new());

/// Store the text to pre-fill the slash popup with (called from Tab handler).
fn set_slash_prefill(text: String) {
    if let Ok(mut s) = SLASH_PREFILL.lock() {
        *s = text;
    }
}
/// Consume the stored pre-fill text, returning an empty `String` if none.
pub(crate) fn take_slash_prefill() -> String {
    match SLASH_PREFILL.lock() {
        Ok(mut s) => std::mem::take(&mut *s),
        Err(_) => String::new(),
    }
}
/// Flag set by `AtFileHandler` when `@` is typed inside an AI prompt line.
static AT_FILE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Snapshot of the readline buffer captured when `@` triggers the file
/// mention popup: the full line text (without the `@`) and the cursor
/// offset where `@` was about to be inserted. Consumed by
/// `run_file_mention_session` to splice the selected path back in.
#[derive(Clone)]
struct AtFileContext {
    line: String,
    at_pos: usize,
}

static AT_FILE_CONTEXT: Mutex<Option<AtFileContext>> = Mutex::new(None);

/// Record the readline state at the moment `@` was pressed (called from
/// `AtFileHandler`). `line` excludes the `@` itself; `at_pos` is the byte
/// offset where `@` would have been inserted.
fn set_at_file_context(line: String, at_pos: usize) {
    if let Ok(mut guard) = AT_FILE_CONTEXT.lock() {
        *guard = Some(AtFileContext { line, at_pos });
    }
}

/// Consume the captured readline state, returning `(line, at_pos)` or
/// `None` if no `@` trigger is pending.
pub(crate) fn take_at_file_context() -> Option<(String, usize)> {
    match AT_FILE_CONTEXT.lock() {
        Ok(mut guard) => guard.take().map(|c| (c.line, c.at_pos)),
        Err(_) => None,
    }
}

/// Max gap between Tab presses to count as "double Tab" (bash second-tab list).
const DOUBLE_TAB_MS: u128 = 800;

struct TabCompletionState {
    last_tab_at: Option<Instant>,
    pending_list: bool,
}

static TAB_STATE: Mutex<TabCompletionState> = Mutex::new(TabCompletionState {
    last_tab_at: None,
    pending_list: false,
});

thread_local! {
    static CURRENT_TERMINAL_SIZE: Cell<(u16, u16)> = const { Cell::new((80, 24)) };
    static CURRENT_PROMPT_WIDTH: Cell<usize> = const { Cell::new(0) };
}

/// Terminal size last seen by rustyline (cols, rows).
pub fn current_terminal_size() -> (u16, u16) {
    CURRENT_TERMINAL_SIZE.with(|s| s.get())
}

/// Visible width (terminal columns) of the prompt for the current `read_line`
/// call. Set just before each readline; read by `InlineCompleter` to detect
/// input wrap.
pub fn current_prompt_width() -> usize {
    CURRENT_PROMPT_WIDTH.with(|c| c.get())
}

pub(crate) fn set_current_prompt_width(width: usize) {
    CURRENT_PROMPT_WIDTH.with(|c| c.set(width));
}

fn refresh_terminal_size<H: Helper>(editor: &mut Editor<H, rustyline::history::DefaultHistory>) {
    if let Some((cols, rows)) = editor.dimensions() {
        CURRENT_TERMINAL_SIZE.with(|s| s.set((cols, rows)));
    }
}

/// Reset double-Tab tracking so a new prompt line starts clean.
pub fn clear_tab_completion_state() {
    if let Ok(mut state) = TAB_STATE.lock() {
        state.last_tab_at = None;
        state.pending_list = false;
    }
}

/// Intercept the second Tab to print a bash-style column list ourselves.
struct TabCompletionHandler {
    engine: Arc<CompletionEngine>,
}

impl ConditionalEventHandler for TabCompletionHandler {
    fn handle(
        &self,
        evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        let Event::KeySeq(keys) = evt else {
            return None;
        };
        let key = keys.first()?;
        if key.0 != KeyCode::Tab || key.1 != Modifiers::NONE {
            return None;
        }

        let line = ctx.line();
        let pos = clamp_pos(line, ctx.pos());

        // When Tab is pressed on a `/`-prefixed first word that matches a
        // built-in slash command, re-open the interactive popup (with the
        // current text pre-filled) instead of showing a bash-style column
        // list. This covers the case where the popup dismissed to readline
        // and the user backspaced to a partial prefix.
        let before = line.get(..pos).unwrap_or(line);
        if before.starts_with('/') && !before.contains(char::is_whitespace) {
            if let Some(prefill) = slash_tab_prefill(before) {
                set_slash_prefill(prefill);
                SLASH_REQUESTED.store(true, Ordering::SeqCst);
                return Some(Cmd::Interrupt);
            }
        }
        let Some((_word_start, pairs)) = self.engine.complete(line, pos) else {
            if let Ok(mut state) = TAB_STATE.lock() {
                state.pending_list = false;
            }
            return None;
        };

        let now = Instant::now();
        let Ok(mut state) = TAB_STATE.lock() else {
            return None;
        };

        let consecutive = state
            .last_tab_at
            .is_some_and(|t| now.duration_since(t).as_millis() < DOUBLE_TAB_MS);
        if !consecutive {
            state.pending_list = false;
        }
        state.last_tab_at = Some(now);

        if pairs.len() <= 1 {
            state.pending_list = false;
            return None;
        }

        let show_list = consecutive && state.pending_list;
        if show_list {
            state.pending_list = false;
            drop(state);
            let _ = crate::completion_list::print_completion_list(&pairs);
            // Repaint: rustyline must redraw prompt+line; manual stdout redraw
            // overwrites the buffer when the aish prompt uses ANSI/control chars.
            return Some(Cmd::Repaint);
        }

        state.pending_list = true;
        None
    }
}

/// Event handler that sets a flag when Shift+Tab asks for the fullscreen UI.
struct UiModeToggleHandler;

impl ConditionalEventHandler for UiModeToggleHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        UI_MODE_TOGGLE_REQUESTED.store(true, Ordering::SeqCst);
        Some(Cmd::Interrupt)
    }
}

/// Event handler that sets a flag when F2 is pressed,
/// then returns `Cmd::Interrupt` to break out of `read_line`.
struct ModeToggleHandler;

impl ConditionalEventHandler for ModeToggleHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        MODE_TOGGLE_REQUESTED.store(true, Ordering::SeqCst);
        Some(Cmd::Interrupt)
    }
}

/// Event handler that sets a flag when Ctrl+O is pressed,
/// then returns `Cmd::Interrupt` to break out of `read_line`.
struct CtrlOHandler;

impl ConditionalEventHandler for CtrlOHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        CTRL_O_REQUESTED.store(true, Ordering::SeqCst);
        Some(Cmd::Interrupt)
    }
}

/// Event handler that sets a flag when `/` is typed on an empty line,
/// then returns `Cmd::Interrupt` to break out of `read_line` for the
/// slash command completion popup.
struct SlashHandler;

impl ConditionalEventHandler for SlashHandler {
    fn handle(
        &self,
        evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        // Only trigger for plain `/` key press (no modifiers)
        if let Event::KeySeq(keys) = evt {
            if let Some(key) = keys.first() {
                if key.1 == Modifiers::NONE && key.0 == KeyCode::Char('/') && ctx.line().is_empty()
                {
                    SLASH_REQUESTED.store(true, Ordering::SeqCst);
                    return Some(Cmd::Interrupt);
                }
            }
        }
        None
    }
}

/// Event handler that sets a flag when `@` is typed inside an AI prompt
/// line (`;` / `；` prefix), then returns `Cmd::Interrupt` to break out of
/// `read_line` for the file-mention popup. The `@` must sit at a token
/// boundary (after whitespace, tab, or the `;` prefix) so prose like
/// `user@host` never triggers it.
struct AtFileHandler;

impl ConditionalEventHandler for AtFileHandler {
    fn handle(
        &self,
        evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        if let Event::KeySeq(keys) = evt {
            if let Some(key) = keys.first() {
                if key.1 == Modifiers::NONE && key.0 == KeyCode::Char('@') {
                    let line = ctx.line();
                    if crate::input::is_ai_prompt_line(line) {
                        let pos = ctx.pos();
                        let before_ok = pos == 0
                            || matches!(
                                line[..pos].chars().next_back(),
                                Some(' ') | Some('\t') | Some(';') | Some('\u{ff1b}')
                            );
                        if before_ok {
                            set_at_file_context(line.to_string(), pos);
                            AT_FILE_REQUESTED.store(true, Ordering::SeqCst);
                            return Some(Cmd::Interrupt);
                        }
                    }
                }
            }
        }
        None
    }
}

/// Accept the inline AI completion ghost text (if any) when the user presses
/// Right Arrow or Ctrl+F while in AI mode with the cursor at end of line.
/// Falls through to default behavior otherwise.
struct AcceptInlineHintHandler {
    inline_ai: Arc<crate::inline_completion::InlineCompleter>,
}

impl ConditionalEventHandler for AcceptInlineHintHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        if ctx.pos() != ctx.line().len() {
            return None;
        }
        if !crate::input::is_ai_prompt_line(ctx.line()) {
            return None;
        }
        self.inline_ai
            .take_hint()
            .map(|suffix| Cmd::Insert(1, suffix))
    }
}

/// On Enter (or any line-submit key): clear the visible ghost text before
/// rustyline accepts the line. Our ghost is rendered directly via ANSI
/// escapes, so rustyline doesn't know to clear it during its own repaint.
/// Without this, the ghost would remain frozen on the submitted line.
struct ClearGhostOnSubmitHandler {
    inline_ai: Arc<crate::inline_completion::InlineCompleter>,
}

impl ConditionalEventHandler for ClearGhostOnSubmitHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n_repeat: RepeatCount,
        _positive: bool,
        _ctx: &EventContext<'_>,
    ) -> Option<Cmd> {
        // Take the hint BEFORE cancel clears the slot, so we know whether
        // a ghost was visible and needs `\x1b[K` to erase it.
        let had_hint = self.inline_ai.take_hint().is_some();
        // Cancel any in-flight prefetch (debounce / LLM call) and stop the
        // spinner. Without this, a prefetch task dispatched before Enter
        // would keep running — the spinner would re-appear mid-execution
        // of the submitted line, and any late LLM result would render a
        // stale ghost on the already-submitted line.
        self.inline_ai.cancel();
        if had_hint {
            eprint!("\x1b[K");
            use std::io::Write;
            let _ = std::io::stderr().flush();
        }
        None
    }
}

/// Which inline-AI handler to attach for a given key.
enum HandlerKind {
    AcceptInline,
    ClearGhost,
}

/// Bind multiple (key, handler-kind) pairs to the same `InlineCompleter`.
/// Exists because rustyline's `EventHandler` is not `Clone`, so each key
/// needs its own handler instance — this helper hides the repetition.
fn bind_conditional_handlers(
    editor: &mut Editor<ShellHelper, rustyline::history::DefaultHistory>,
    bindings: &[(KeyEvent, HandlerKind)],
    ai: &Arc<crate::inline_completion::InlineCompleter>,
) {
    for (key, kind) in bindings {
        let handler: Box<dyn ConditionalEventHandler> = match kind {
            HandlerKind::AcceptInline => Box::new(AcceptInlineHintHandler {
                inline_ai: Arc::clone(ai),
            }),
            HandlerKind::ClearGhost => Box::new(ClearGhostOnSubmitHandler {
                inline_ai: Arc::clone(ai),
            }),
        };
        editor.bind_sequence(*key, EventHandler::Conditional(handler));
    }
}

/// Shell readline helper: tab completion via CompletionEngine.
struct ShellHelper {
    engine: Arc<CompletionEngine>,
    autosuggest: Arc<Mutex<AutoSuggest>>,
    inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>>,
    /// When false, history-based autosuggest hints are suppressed (the
    /// `auto_suggest` config knob). Inline AI completion is unaffected.
    auto_suggest: bool,
}

impl ShellHelper {
    fn new(
        engine: Arc<CompletionEngine>,
        autosuggest: Arc<Mutex<AutoSuggest>>,
        inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>>,
        auto_suggest: bool,
    ) -> Self {
        Self {
            engine,
            autosuggest,
            inline_ai,
            auto_suggest,
        }
    }
}

impl Helper for ShellHelper {}

impl Highlighter for ShellHelper {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(crate::theme::dim(hint))
    }
}

impl Hinter for ShellHelper {
    type Hint = String;

    fn hint(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> Option<String> {
        // Cursor not at end-of-line: just bail. Don't cancel the in-flight
        // prefetch — a cursor move alone isn't an input change, and the
        // Right-Arrow accept handler already guards against stale hints via
        // its own `pos == line.len()` check, so no need to abort the request.
        if pos == 0 || pos < line.len() {
            return None;
        }

        let is_ai = crate::input::is_ai_prompt_line(line);
        if let Some(ai) = &self.inline_ai {
            if is_ai {
                ai.hint(line);
                return None;
            }
            ai.cancel();
        }

        // History-based autosuggest is gated by the `auto_suggest` config
        // knob. Inline AI completion above is independent of this toggle.
        if !self.auto_suggest {
            return None;
        }
        let trimmed = line.trim_start();
        let guard = self.autosuggest.lock().unwrap();
        guard.suggest(trimmed).and_then(|s| {
            let start = line.len();
            if start < s.len() && s.is_char_boundary(start) {
                Some(s[start..].to_string())
            } else {
                None
            }
        })
    }
}

impl Validator for ShellHelper {}

impl Completer for ShellHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let pos = clamp_pos(line, pos);
        let Some((start, pairs)) = self.engine.complete(line, pos) else {
            return Ok((0, Vec::new()));
        };

        // If our Tab handler already armed a list, block rustyline's own column listing
        // on the matching second Tab (handler normally Interrupts before we get here).
        if pairs.len() > 1 {
            if let Ok(state) = TAB_STATE.lock() {
                if state.pending_list {
                    if let Some(last) = state.last_tab_at {
                        let elapsed = last.elapsed().as_millis();
                        if (100..DOUBLE_TAB_MS).contains(&elapsed) {
                            return Ok((start, Vec::new()));
                        }
                    }
                }
            }
        }

        Ok((start, pairs))
    }
}

/// Wrapper around rustyline Editor with shell-friendly configuration.
pub struct ShellReadline {
    editor: Editor<ShellHelper, rustyline::history::DefaultHistory>,
    /// Shared autosuggest engine so both Hinter and external callers can add
    /// suggestions without needing Editor::helper_mut().
    autosuggest: Arc<Mutex<AutoSuggest>>,
    /// Inline AI completer, kept here so we can cancel any in-flight
    /// spinner / prefetch on every readline entry. The submit keys
    /// (Enter/Ctrl+J/Ctrl+M/Ctrl+C) also clear it via bound handlers,
    /// but this guard covers every return path (Interrupted, error, EOF)
    /// so a spinner can never outlive its `read_line` call.
    inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>>,
}

impl ShellReadline {
    pub fn new(
        pty: Arc<Mutex<aish_pty::PersistentPty>>,
        mcp_names: Arc<Mutex<Vec<String>>>,
        autosuggest: Arc<Mutex<AutoSuggest>>,
        inline_ai: Option<Arc<crate::inline_completion::InlineCompleter>>,
        history_size: usize,
        auto_suggest: bool,
    ) -> rustyline::Result<Self> {
        let engine = Arc::new(CompletionEngine::new(pty).with_mcp_names(mcp_names));

        let builder = Config::builder()
            .completion_type(CompletionType::List)
            .edit_mode(EditMode::Emacs)
            .auto_add_history(true);
        let config = builder.history_ignore_dups(true)?.build();

        let mut editor = Editor::with_config(config)?;
        editor.set_helper(Some(ShellHelper::new(
            engine.clone(),
            autosuggest.clone(),
            inline_ai.clone(),
            auto_suggest,
        )));
        editor.set_max_history_size(history_size.max(1))?;

        editor.bind_sequence(
            KeyEvent(KeyCode::Tab, Modifiers::NONE),
            EventHandler::Conditional(Box::new(TabCompletionHandler {
                engine: engine.clone(),
            })),
        );

        // F2 toggles plan mode. Shift+Tab used to share this binding; it now
        // switches the front end (scrolling <-> fullscreen), so the two are
        // deliberately separate: a chord that changes the layout must not also
        // change what the model is allowed to do.
        editor.bind_sequence(
            KeyEvent(KeyCode::F(2), Modifiers::NONE),
            EventHandler::Conditional(Box::new(ModeToggleHandler)),
        );
        editor.bind_sequence(
            KeyEvent(KeyCode::BackTab, Modifiers::NONE),
            EventHandler::Conditional(Box::new(UiModeToggleHandler)),
        );

        // Bind Ctrl+O for expand/collapsed output browsing
        editor.bind_sequence(
            KeyEvent(KeyCode::Char('O'), Modifiers::CTRL),
            EventHandler::Conditional(Box::new(CtrlOHandler)),
        );

        // Bind `/` on empty line for slash command completion popup
        editor.bind_sequence(
            KeyEvent(KeyCode::Char('/'), Modifiers::NONE),
            EventHandler::Conditional(Box::new(SlashHandler)),
        );

        // Bind `@` in AI-mode lines for the file-mention popup
        editor.bind_sequence(
            KeyEvent(KeyCode::Char('@'), Modifiers::NONE),
            EventHandler::Conditional(Box::new(AtFileHandler)),
        );

        // Bind Right Arrow and Ctrl+F to accept the inline AI ghost, and
        // bind the line-submit keys to clear it before rustyline repaints.
        // rustyline's `EventHandler` is not `Clone`, so each binding needs
        // its own handler instance — the helpers below hide that.
        if let Some(ref ai) = inline_ai {
            bind_conditional_handlers(
                &mut editor,
                &[
                    (
                        KeyEvent(KeyCode::Right, Modifiers::NONE),
                        HandlerKind::AcceptInline,
                    ),
                    (
                        KeyEvent(KeyCode::Char('f'), Modifiers::CTRL),
                        HandlerKind::AcceptInline,
                    ),
                    (
                        KeyEvent(KeyCode::Enter, Modifiers::NONE),
                        HandlerKind::ClearGhost,
                    ),
                    (
                        KeyEvent(KeyCode::Enter, Modifiers::SHIFT),
                        HandlerKind::ClearGhost,
                    ),
                    (
                        KeyEvent(KeyCode::Char('j'), Modifiers::CTRL),
                        HandlerKind::ClearGhost,
                    ),
                    (
                        KeyEvent(KeyCode::Char('m'), Modifiers::CTRL),
                        HandlerKind::ClearGhost,
                    ),
                    // Ctrl+C: cancel the spinner / clear the ghost BEFORE
                    // rustyline raises `Interrupted`. Without this the
                    // animation keeps running because nothing calls cancel()
                    // on the Interrupted path.
                    (
                        KeyEvent(KeyCode::Char('c'), Modifiers::CTRL),
                        HandlerKind::ClearGhost,
                    ),
                ],
                ai,
            );
        }

        Ok(Self {
            editor,
            autosuggest,
            inline_ai,
        })
    }

    /// Check whether Shift+Tab asked to switch to the fullscreen front end.
    /// The flag is consumed on read.
    pub fn was_ui_mode_toggle_requested(&self) -> bool {
        UI_MODE_TOGGLE_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Check whether the plan-mode toggle key (F2) triggered the last
    /// `Interrupted` error. The flag is consumed on read.
    pub fn was_mode_toggle_requested(&self) -> bool {
        MODE_TOGGLE_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Check whether Ctrl+O triggered the last `Interrupted` error.
    /// The flag is consumed on read.
    pub fn was_ctrl_o_requested(&self) -> bool {
        CTRL_O_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Check whether `/` on an empty line triggered the last `Interrupted` error.
    /// The flag is consumed on read.
    pub fn was_slash_requested(&self) -> bool {
        SLASH_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Check whether `@` in an AI prompt triggered the last `Interrupted`
    /// error. The flag is consumed on read.
    pub fn was_at_file_requested(&self) -> bool {
        AT_FILE_REQUESTED.swap(false, Ordering::SeqCst)
    }

    /// Read a line with initial text pre-filled, letting the user edit and
    /// submit. Returns `None` on EOF (Ctrl-D).
    pub fn read_line_with_initial(
        &mut self,
        prompt: &str,
        initial: (&str, &str),
    ) -> rustyline::Result<Option<String>> {
        clear_tab_completion_state();
        refresh_terminal_size(&mut self.editor);
        set_current_prompt_width(crate::prompt::strip_ansi_len(prompt));
        // Cancel any spinner / prefetch left over from a previous readline
        // (e.g. after Ctrl+C, an error, or a mode-toggle Interrupted).
        if let Some(ai) = &self.inline_ai {
            ai.cancel();
        }
        // Discard terminal query responses (CPR/DA) that leaked into stdin
        // while the prompt was away — otherwise rustyline reads them as
        // key events and corrupts the input line.
        crate::keyboard::drain_terminal_responses();
        match self.editor.readline_with_initial(prompt, initial) {
            Ok(line) => Ok(Some(line)),
            Err(rustyline::error::ReadlineError::Eof) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Read a line with the given prompt.
    /// Returns None on EOF (Ctrl-D).
    /// Supports backslash continuation: lines ending with `\` read
    /// additional lines with a `> ` prompt.
    pub fn read_line(&mut self, prompt: &str) -> rustyline::Result<Option<String>> {
        clear_tab_completion_state();
        refresh_terminal_size(&mut self.editor);
        set_current_prompt_width(crate::prompt::strip_ansi_len(prompt));
        // Cancel any spinner / prefetch left over from a previous readline
        // (e.g. after Ctrl+C, an error, or a mode-toggle Interrupted).
        if let Some(ai) = &self.inline_ai {
            ai.cancel();
        }
        // Discard terminal query responses (CPR/DA) that leaked into stdin
        // while the prompt was away — otherwise rustyline reads them as
        // key events and corrupts the input line.
        crate::keyboard::drain_terminal_responses();
        let line = match self.editor.readline(prompt) {
            Ok(line) => line,
            Err(rustyline::error::ReadlineError::Eof) => return Ok(None),
            Err(e) => return Err(e),
        };

        // Handle multiline continuation (trailing backslash)
        if !line.ends_with('\\') {
            return Ok(Some(line));
        }

        let mut result = line;
        result.truncate(result.len() - 1); // remove trailing backslash

        loop {
            crate::keyboard::drain_terminal_responses();
            match self.editor.readline("> ") {
                Ok(next) => {
                    if next.is_empty() {
                        break;
                    }
                    let has_continuation = next.ends_with('\\');
                    let trimmed = if has_continuation {
                        let mut s = next;
                        s.truncate(s.len() - 1);
                        s
                    } else {
                        next
                    };
                    result.push(' ');
                    result.push_str(&trimmed);
                    if !has_continuation {
                        break;
                    }
                }
                Err(rustyline::error::ReadlineError::Eof) => return Ok(None),
                Err(rustyline::error::ReadlineError::Interrupted) => {
                    // Ctrl-C during continuation cancels multiline
                    return Ok(Some(result));
                }
                Err(e) => return Err(e),
            }
        }

        Ok(Some(result))
    }

    /// Add a line to the history and autosuggest.
    pub fn add_history_entry(&mut self, line: &str) {
        let _ = self.editor.add_history_entry(line);
        self.autosuggest.lock().unwrap().add(line);
    }

    /// Add a command to the autosuggest engine without adding to history.
    /// Useful for pre-loading history entries so they appear as hints.
    pub fn add_suggestion(&self, command: &str) {
        self.autosuggest.lock().unwrap().add(command);
    }

    /// Update the inline-completion model (called on `/model` switch).
    pub fn update_inline_model(&self, model: &str) {
        if let Some(ai) = &self.inline_ai {
            ai.update_model(model);
        }
    }

    /// Load history from a file (best-effort).
    /// Also populates the autosuggest engine so hints appear immediately.
    pub fn load_history(&mut self, path: &std::path::Path) {
        if self.editor.load_history(path).is_ok() {
            let history = self.editor.history();
            let mut guard = self.autosuggest.lock().unwrap();
            for entry in history.iter() {
                guard.add(entry);
            }
        }
    }

    /// Save history to a file (best-effort).
    pub fn save_history(&mut self, path: &std::path::Path) {
        let _ = self.editor.save_history(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slash_commands_format() {
        for cmd in SLASH_COMMANDS {
            assert!(
                cmd.name.starts_with('/'),
                "slash command must start with /: {}",
                cmd.name
            );
            assert!(
                !cmd.desc.is_empty(),
                "description must not be empty for {}",
                cmd.name
            );
        }
        assert_eq!(SLASH_COMMANDS.len(), 34);
    }

    #[test]
    fn supervisor_slash_command_opens_with_enter() {
        let cmd = SLASH_COMMANDS
            .iter()
            .find(|cmd| cmd.name == "/supervisor")
            .expect("/supervisor is registered");
        assert_eq!(cmd.enter, EnterPolicy::Execute);
        assert!(cmd.keywords.contains(&"supervisor"));
        assert!(cmd.keywords.contains(&"panel"));
        assert_eq!(canonical_slash_command("/supervisor"), Some("/supervisor"));
        assert!(is_slash_command_name("/supervisor"));
    }

    #[test]
    fn proactive_slash_command_opens_with_enter() {
        let cmd = SLASH_COMMANDS
            .iter()
            .find(|cmd| cmd.name == "/proactive")
            .expect("/proactive is registered");
        assert_eq!(cmd.enter, EnterPolicy::Execute);
        assert!(cmd.keywords.contains(&"proactive"));
        assert!(cmd.keywords.contains(&"supervisor"));
        assert!(cmd.keywords.contains(&"notifications"));
        assert_eq!(canonical_slash_command("/proactive"), Some("/proactive"));
        assert!(is_slash_command_name("/proactive"));
    }

    #[test]
    fn slash_command_aliases_resolve_without_duplicating_popup_rows() {
        assert_eq!(canonical_slash_command("/settings"), Some("/setting"));
        assert_eq!(canonical_slash_command("/setting"), Some("/setting"));
        assert!(is_slash_command_name("/settings"));
        for (alias, canonical) in SLASH_COMMAND_ALIASES {
            assert!(SLASH_COMMANDS.iter().any(|c| c.name == *canonical));
            assert!(!SLASH_COMMANDS.iter().any(|c| c.name == *alias));
        }
    }

    #[test]
    fn slash_tab_prefill_handles_settings_alias() {
        assert_eq!(slash_tab_prefill("/settings").as_deref(), Some("/setting"));
        assert_eq!(slash_tab_prefill("/setting").as_deref(), Some("/setting"));
        assert_eq!(slash_tab_prefill("/SETTINGS").as_deref(), Some("/setting"));
        assert_eq!(slash_tab_prefill("/set").as_deref(), Some("/set"));
        assert_eq!(slash_tab_prefill("/settingzz"), None);
    }

    #[test]
    fn slash_commands_have_i18n_descriptions() {
        // Every SLASH_COMMANDS entry must resolve shell.slash.<cmd> to a real
        // translation, not the raw key. Regression: a slash command once
        // rendered its raw i18n key in the popup (shell.slash.<cmd> missing).
        aish_i18n::set_locale("en-US");
        for cmd in SLASH_COMMANDS {
            let name = cmd.name.trim_start_matches('/');
            let key = format!("shell.slash.{name}");
            let translated = aish_i18n::t(&key);
            assert_ne!(
                translated, key,
                "missing i18n key {key} for slash command {}",
                cmd.name
            );
        }
    }
}
