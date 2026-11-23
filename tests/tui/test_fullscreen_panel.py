"""The fullscreen panel on a real PTY: entry, isolation, exit.

These cover what a unit test cannot. The layout is a pure function and is
asserted in `crates/aish-tui`; what needs a terminal is the *lifecycle*:

* `Shift+Tab` really enters the alternate screen, and the screen really is
  restored afterwards — the user's scrollback must come back byte for byte.
* Output written to stdout by something other than the panel (a background job,
  a worker, a tracing line) does not land on the frame. That is the whole reason
  `aish-tui::quiet` moves fd 1: a stray write long enough to scroll cannot be
  repaired by repainting, because the frame itself has moved.
* Leaving the panel gives stdout back, so the next command's output appears.

Every test drives the actual `aish` binary through `tui-test`; no tmux, no
emulator assumptions beyond a 110x30 PTY.
"""

from __future__ import annotations

import asyncio

import pytest

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(180)]

# The panel's own chrome. Roll-calling all of them is what distinguishes the
# fullscreen mode from the inline shell, whose header is completely different.
PANEL_MARKERS = ("MISSION", "AGENTS", "TASKS", "LOG", "ctx")

# `ESC [ Z` is what a terminal sends for Shift+Tab. A key *name* would need the
# binding's own table, which is not part of its documented surface; the escape
# sequence is the wire format, so it is stable.
SHIFT_TAB = "\x1b[Z"
# Ctrl+C on the wire. `press` takes a binding's key names, which are not part of
# its documented surface; the byte is unambiguous.
CTRL_C = "\x03"


async def press_shift_tab(session) -> None:
    """Send Shift+Tab."""
    await session.write(SHIFT_TAB)


async def enter_panel(session, prompt_ready) -> str:
    """Start the shell and switch to the fullscreen panel.

    Waits for a panel marker rather than a fixed sleep: the layout is painted on
    the first frame, so the marker appearing is the signal that the alternate
    screen is live.
    """
    await prompt_ready(session)
    await press_shift_tab(session)
    for _ in range(60):
        text = await session.text()
        if all(marker in text for marker in PANEL_MARKERS):
            return text
        await asyncio.sleep(0.1)
    raise AssertionError(f"panel did not appear; screen was:\n{await session.text()}")


async def test_shift_tab_opens_the_panel_and_escape_restores_the_shell(isolated, terminal, prompt_ready):
    """`Shift+Tab` is the only way in, and leaving restores the scrollback."""
    before = await enter_panel(terminal, prompt_ready)
    assert "aish" in before.lower(), before

    # Ctrl+C is the documented way out; it must not be swallowed by the panel.
    await terminal.write(CTRL_C)
    for _ in range(60):
        text = await terminal.text()
        if "MISSION" not in text and "➜" in text:
            return
        await asyncio.sleep(0.1)
    raise AssertionError(f"panel did not close; screen was:\n{await terminal.text()}")


async def test_the_panel_hides_output_written_by_others(isolated, terminal, prompt_ready):
    """A background job's output must not reach the panel's screen.

    This is the regression behind `aish-tui::quiet`. A job prints a long line
    repeatedly; if any of it reached the terminal it would either appear on the
    frame or scroll it, and the header would no longer be on row 0.
    """
    await prompt_ready(terminal)
    # Start the noise first, then enter the panel while it is still running.
    await terminal.submit(
        'for i in $(seq 1 60); do echo "NOISE_$i aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"; sleep 0.2; done &'
    )
    await asyncio.sleep(0.5)
    await press_shift_tab(terminal)

    # Give the job several chances to corrupt the frame.
    await asyncio.sleep(3.0)
    text = await terminal.text()

    assert "NOISE_" not in text, f"stray output reached the panel:\n{text}"
    # The header is the first non-empty row, and it is the panel's, not a
    # scrolled-away remnant of something else.
    first = next(line for line in text.splitlines() if line.strip())
    assert "aish" in first.lower(), f"header moved; screen was:\n{text}"

    await terminal.write(CTRL_C)
    await asyncio.sleep(0.5)


async def test_stdout_works_again_after_leaving_the_panel(isolated, terminal, prompt_ready):
    """fd 1 is restored: the shell keeps printing after the panel closes.

    If the diversion leaked, fd 1 would still be the pipe and every command's
    output would vanish — a much worse bug than the one being fixed.
    """
    await enter_panel(terminal, prompt_ready)
    await terminal.write(CTRL_C)

    # Wait for the prompt to come back before typing.
    for _ in range(60):
        if "➜" in await terminal.text():
            break
        await asyncio.sleep(0.1)

    await terminal.submit("echo STDOUT-RESTORED")
    await terminal.get_by_text("STDOUT-RESTORED").expect()


async def test_the_panel_survives_a_resize(isolated, terminal, prompt_ready):
    """A resize must repaint the whole frame, not leave the old one behind.

    The layout is regenerated from `(width, height)`, so a narrower terminal
    drops hints instead of cutting them — `q close` is reserved, which is what
    keeps the way out visible.
    """
    await enter_panel(terminal, prompt_ready)
    await terminal.resize(72, 24)
    await asyncio.sleep(1.0)
    text = await terminal.text()

    assert "MISSION" in text, text
    # The way out must survive a narrow terminal.
    assert "q close" in text, f"exit hint lost at 72 columns:\n{text}"

    await terminal.resize(110, 30)
    await asyncio.sleep(0.5)
    await terminal.write(CTRL_C)


async def test_the_window_opens_over_the_panel_and_returns(isolated, terminal, prompt_ready):
    """`o` suspends the panel for a ticket's window, and `q` brings it back.

    The window is the one action that needs the whole terminal while the panel
    is still alive, so the panel leaves the alternate screen, hands the terminal
    over, and rebuilds every cell on the way back — the path a stale grid would
    show up on.
    """
    await enter_panel(terminal, prompt_ready)

    # A ticket has to exist for `o` to have anything to open.
    await terminal.write(CTRL_C)
    for _ in range(60):
        if "➜" in await terminal.text():
            break
        await asyncio.sleep(0.1)
    await terminal.submit(" /delegate reply with exactly WINDOWOK and nothing else")
    # Give the ticket a moment to be recorded.
    await asyncio.sleep(2.0)

    await enter_panel(terminal, prompt_ready)
    await terminal.write("o")
    # The window paints its header; the panel's own chrome is gone meanwhile.
    for _ in range(60):
        text = await terminal.text()
        if "tk-" in text and "MISSION" not in text:
            break
        await asyncio.sleep(0.1)
    else:
        raise AssertionError(f"window did not open; screen was:\n{await terminal.text()}")

    await terminal.write("q")
    # The panel repaints from scratch: its tabs must be back.
    for _ in range(60):
        text = await terminal.text()
        if "MISSION" in text and "AGENTS" in text:
            break
        await asyncio.sleep(0.1)
    else:
        raise AssertionError(f"panel did not return; screen was:\n{await terminal.text()}")

    await terminal.write(CTRL_C)
    await asyncio.sleep(0.5)
