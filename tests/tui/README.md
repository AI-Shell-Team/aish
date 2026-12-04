# Interactive (CUI) tests

End-to-end tests for aish's interactive surface: the prompt, slash-command
popups, TUI panels, animations and cursor state. They drive the **real
`aish` binary** through a PTY and assert on the rendered cell grid.

## Why not a shell script

`tests/dejagnu/**` drives the same surface through `tmux` and greps
`capture-pane`. That is fine for "does `/mcp status` print a line", and it is
what those scripts keep doing. It cannot do the rest:

| Need | tmux + grep | tui-test |
| --- | --- | --- |
| Per-cell foreground colour | no | yes |
| Cursor visibility / shape | `#{cursor_flag}` per pane, not per frame | `get_cursor()` |
| Sampling rate | one `capture-pane` per process (~30 ms) | 218 reads/s measured |
| Screen geometry | whatever the pane is | `resize(cols, rows)` |
| Structured failure | scrollback text | `trace.json`, `timeline.json`, `session.cast` |

Animation is the reason this suite exists. aish's shimmer and spinner never
change *characters* — they change cell style and cursor state. A text
assertion sees a static screen; these tests assert the transition.

## Setup

```bash
# One-time: the Python binding (the repo venv already carries pytest).
uv pip install --python .venv/bin/python tui-test

# One-time: the standalone CLI, only needed for `tui-test` shell commands.
curl -LsSf https://raw.githubusercontent.com/microsoft/tui-test/main/install/install.sh | sh

# Build the binary the suite drives.
cargo build
```

`tui-test` starts its own embedded terminal emulator (Alacritty by default), so
no X server, `DISPLAY` or `tmux` is required — it runs headless in CI.

## Running

```bash
# Everything.
.venv/bin/python -m pytest tests/tui -q

# One module, with output.
.venv/bin/python -m pytest tests/tui/test_animation.py -v

# Against a release binary.
AISH_BIN=target/release/aish .venv/bin/python -m pytest tests/tui -q
```

`AISH_BIN` overrides the default `target/debug/aish`; when neither exists the
suite skips instead of failing.

## Two front ends

`feat/bg-task` made the dual-channel REPL the default and kept the rustyline
loop behind `--legacy-ui`. The two render differently, so a test that pins one
interaction cannot run against the other:

| | legacy (rustyline) | v2 (dual-channel) |
| --- | --- | --- |
| Prompt | streams with output | pinned to the last row |
| Slash menu | opens as soon as `/` is typed | ghost hint; **Tab** opens the menu |
| `/model` | Space + Enter through the popup | `submit("/model")` directly |
| Supervision | — | Ctrl+S panel (`q` closes; see below) |
| Status HUD | — | row 0, blank while idle |

`conftest.py` detects the front end from `--help` and skips tests marked for the
other one:

```python
@pytest.mark.front_end("v2")        # or "legacy"
```

Unmarked tests must hold for **both** front ends. A new build that swaps the
default therefore shows up as skips (never as silent passes) and the counts
below change.

| Binary | Result |
| --- | --- |
| `aish` main (`d0accf4`) | 20 passed, 7 skipped |
| `aish-bg-task` (`feat/bg-task`) | 18 passed, 9 skipped |

## What each module covers

| File | Surface |
| --- | --- |
| `test_smoke.py` | Startup banner, prompt, plain command round-trip |
| `test_slash_popup.py` | `/` popup listing, live filtering, Escape dismissal, shell still usable after (legacy only) |
| `test_animation.py` | Shimmer sweep (style frames + per-cell colour churn), cursor hide/restore, static panel redraws nothing, `wait_idle` semantics (legacy only) |
| `test_spinner.py` | `;` AI turn: spinner redraws in place, cursor hidden then restored (loopback endpoint, no network) |
| `test_panel_layout.py` | `/live_sessions` panel: rows, resize re-fit, Escape erase, control returned to the shell |
| `test_v2_repl.py` | Front-end contract: prompt row, idle HUD, Ctrl+S panel + Tab + `q`, Tab-opened completion menu, `/model` shimmer |


## Conventions

**Never reach the network.** `conftest.py` writes a config whose `api_base` is
`http://127.0.0.1:9/v1` (unroutable) and disables the startup update check.
A test that needs a reply runs a loopback `HTTPServer` (see
`test_spinner.py`).

**Never touch real state.** Each test gets its own XDG root —
`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` and
`XDG_RUNTIME_DIR` all point inside `tmp_path`. Without this a run writes
sessions into `~/.local/share/aish` and leaves daemons behind.

**`NO_COLOR` is popped in `conftest.py`.** `theme.rs` treats the variable as
"disable all colour", and tui-test's child inherits this process's environment.
Left set, every cell reports the default foreground and *every animation
assertion silently passes for the wrong reason*. There is a discrimination
check below for this.

**Type at human speed.** aish opens the slash popup as soon as the line starts
with `/`, and a burst of keystrokes is swallowed by the popup redraw. Use the
`slow_type` fixture (100 ms per character).

**Wait on a cue, not a sleep.** aish does not emit shell-integration prompt
markers, so `run(..., wait_ready=False)` plus `prompt_ready(terminal)` (waits
for `➜`). `get_by_text(...).expect()` already retries with the text timeout.

**Enter belongs to the popup.** With the popup open, Enter completes the line
rather than executing it. To run a slash command, press `Space` (dismiss the
completion into the line) then `Enter`.

## Proving a test still discriminates

An animation assertion that cannot fail is worse than no test. Two probes are
worth re-running whenever this suite changes:

```bash
# 1. Remove the NO_COLOR pop -> the shimmer tests must FAIL.
sed -i 's/^os.environ.pop("NO_COLOR", None)$/pass/' tests/tui/conftest.py
NO_COLOR=1 .venv/bin/python -m pytest tests/tui/test_animation.py -q
git checkout tests/tui/conftest.py

# 2. Break a panel assertion -> it must FAIL.
sed -i 's/assert PANEL_TITLE in text, "panel disappeared after resize"/assert "NEVER-RENDERED" in text/' \
    tests/tui/test_panel_layout.py
.venv/bin/python -m pytest tests/tui/test_panel_layout.py -q
git checkout tests/tui/test_panel_layout.py
```

Both were run when this suite landed; the expected failures are recorded in the
PR description.

## Failure artifacts

tui-test writes structured diagnostics when a locator assertion fails. To keep
them:

```python
TuiTest(artifacts={"dir": "artifacts/failures", "on_failure": "all"},
        trace={"mode": "on-failure", "directory": "artifacts/traces"})
```

Read `trace.md` first, then `trace.json` / `timeline.json`. Note that
`timeline.json` keeps only the last four frames — it is a failure snapshot, not
an animation log. Full-fidelity frame capture is `session.cast`, which is a
complete asciicast (measured: 30/30 frames at a 30 fps source).

## Known gaps

* `/model` and `/live_sessions` panels are reached through the popup
  (`Space` + `Enter`); a shell-side "run this slash command" entry point does
  not exist yet.
* `get_exit_code()`, `get_command()` and `get_cwd()` return `None`: aish does
  not emit OSC 133 prompt markers, so tui-test has nothing to track. Assert on
  rendered output instead.
* Snapshot assertions (`expect_snapshot`) are not used for animated screens —
  sampling phase is random, so a byte-exact capture is flaky by construction.

## Defects found on the v2 build

Measured against `aish-bg-task` `04eec18`; both are pinned by
`test_v2_repl.py` and neither reproduces on the legacy binary.

**A single `Esc` does not close the supervision panel.** `panel.rs` maps
`KeyCode::Esc` to `InputHandled::Cancel`, but a bare `0x1b` reaches the editor
as an ambiguous prefix: `InputParser::flush()` is only called on EOF
(`repl.rs`, the `Ok(0)` arm), so a lone Escape sits in the buffer until another
byte arrives. Pressing `Esc` twice, or `Esc` then any key, closes the panel;
`q` works. Fix: give the parser a key-timeout deadline (the paste path already
has `flush_paste_deadline`) and call `flush()` from the read loop.

**The completion menu only lists three demo words.** `shell_repl.rs` builds the
sources as `WordListSource::new(demo_words())`, and `demo_words()` hardcodes
`/help`, `/exit`, `/clear` before appending `PATH` executables. The real slash
commands (`/model`, `/diagnose`, `/status`, `/live_sessions`, …) are therefore
absent from Tab completion, and typing an unknown `/foo` reaches
`demo_submit`'s "unknown command" arm instead of the shell.

Also worth noting: `PanelAction::CancelAgent` and `PanelAction::AttachSession`
print "not wired up yet" (`main.rs`), so the panel's Enter on those rows is a
no-op.

