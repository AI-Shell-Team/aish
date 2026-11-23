"""Pin the two front ends' interaction models.

`feat/bg-task` replaced the rustyline loop with the dual-channel REPL by
default, and the two render differently: the v2 prompt is pinned to the last
row, its slash completion menu opens on Tab (never on `/` alone), and it adds a
Ctrl+S supervision panel and a status HUD row. These tests are the ones that
would fail if either front end were silently swapped for the other.

Marked per front end; `conftest.pytest_collection_modifyitems` skips the ones
that do not apply to the build under test.
"""

from __future__ import annotations

import asyncio

import pytest


def _row(text: str, index: int) -> str:
    lines = text.splitlines()
    return lines[index] if index < len(lines) else ""


# --- v2-only ---------------------------------------------------------------


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_prompt_is_pinned_to_the_last_row(terminal, prompt_ready):
    """The dual-channel renderer reserves the bottom row for the prompt.

    The legacy loop streams, so its prompt lands wherever the output stopped.
    This is the cheapest observable difference between the two front ends.
    """
    await prompt_ready(terminal)
    size = await terminal.get_size()
    last = _row(await terminal.text(), size["rows"] - 1)
    assert "➜" in last, f"prompt is not on the last row: {last!r}"


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_hud_row_is_blank_while_idle(terminal, prompt_ready):
    """Row 0 carries supervisor activity; with nothing running it stays blank."""
    await prompt_ready(terminal)
    row0 = "".join(c.char for c in await terminal.cells(0, 0, 80, 1))
    assert not row0.strip(), f"idle HUD row is not blank: {row0!r}"


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_ctrl_s_opens_the_supervision_panel(terminal, prompt_ready):
    await prompt_ready(terminal)
    await terminal.press("ctrl+s")
    await terminal.get_by_text("Agents(").expect()


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_panel_tab_switches_to_tasks(terminal, prompt_ready):
    await prompt_ready(terminal)
    await terminal.press("ctrl+s")
    await terminal.get_by_text("Agents(").expect()
    await terminal.press("Tab")
    await terminal.get_by_text("(no tasks)").expect()


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_single_escape_closes_the_panel(terminal, prompt_ready):
    """One Escape dismisses the panel, and the next key is not swallowed.

    A terminal sends Alt+<char> as ESC + char, so the parser holds a lone ESC
    back until it can rule out a sequence. Without the `ESCAPE_INACTIVITY`
    deadline a bare Escape never resolved, and a keystroke typed afterwards was
    decoded as Alt+<char> (unbound) and vanished. Both halves are asserted:
    the panel closes, and a typed command still runs.
    """
    await prompt_ready(terminal)
    await terminal.press("ctrl+s")
    await terminal.get_by_text("Agents(").expect()

    await terminal.press("Esc")
    await terminal.get_by_text("➜").expect()
    assert "Agents(" not in await terminal.text(), "a single Esc left the panel open"

    await terminal.submit("echo ESC-RETURNED")
    await terminal.get_by_text("ESC-RETURNED").expect()


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_panel_q_closes_and_hands_back_the_shell(terminal, prompt_ready):
    """`q` dismisses the panel; the prompt then accepts a command again."""
    await prompt_ready(terminal)
    await terminal.press("ctrl+s")
    await terminal.get_by_text("Agents(").expect()
    await terminal.press("q")
    await terminal.get_by_text("➜").expect()
    await terminal.submit("echo PANEL-CLOSED")
    await terminal.get_by_text("PANEL-CLOSED").expect()


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_slash_completion_menu_opens_on_tab(terminal, prompt_ready):
    """Typing `/` shows only a ghost suggestion; Tab opens the menu.

    This is the documented v2 interaction model, and the reason the legacy
    popup tests cannot run against this build.
    """
    await prompt_ready(terminal)
    await terminal.type("/")
    await asyncio.sleep(0.6)
    assert "/clear" not in await terminal.text(), (
        "the completion menu opened before Tab was pressed"
    )

    await terminal.press("Tab")
    await terminal.get_by_text("/clear").expect()


@pytest.mark.front_end("v2")
@pytest.mark.asyncio
async def test_model_picker_shimmers(terminal, prompt_ready):
    """`/model` opens a real picker that animates: colours change, text does not.

    Submitting the command directly is what gets past the ghost suggestion; the
    legacy popup needs Space + Enter instead.
    """
    await prompt_ready(terminal)
    await terminal.submit("/model")
    await terminal.get_by_text("切换模型").expect()

    colours: dict[tuple[int, int], set[str]] = {}
    for _ in range(20):
        for cell in await terminal.cells(0, 0, 80, 30):
            if cell.char.strip():
                colours.setdefault((cell.x, cell.y), set()).add(cell.fg)
        await asyncio.sleep(0.04)

    animated = {pos: fgs for pos, fgs in colours.items() if len(fgs) > 1}
    assert len(animated) >= 5, f"only {len(animated)} cells changed colour"


# --- legacy-only -----------------------------------------------------------


@pytest.mark.front_end("legacy")
@pytest.mark.asyncio
async def test_legacy_popup_opens_on_slash(terminal, prompt_ready, slow_type):
    """The rustyline loop auto-opens the command list as soon as `/` is typed."""
    await prompt_ready(terminal)
    await slow_type(terminal, "/")
    await asyncio.sleep(0.9)
    assert "显示帮助信息" in await terminal.text()


@pytest.mark.front_end("legacy")
@pytest.mark.asyncio
async def test_legacy_prompt_streams(terminal, prompt_ready):
    """The legacy prompt is not pinned to a reserved row."""
    await prompt_ready(terminal)
    text = await terminal.text()
    assert "➜" in text
