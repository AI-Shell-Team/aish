"""Animation assertions: shimmer sweeps, cursor hiding, and frame stability.

aish animates two ways:

* `SearchSelectPanel` (the `/model` and `/live_sessions` pickers) redraws on a
  33 ms `tick_interval` and sweeps a colour band across the current row.
* `SharedAnimation` (the "thinking" spinner) hides the cursor, rewrites one
  line in place, then restores the cursor.

Both are invisible to a text-only assertion: the characters never change, only
the cell styles and the cursor. These tests sample the cell grid over time and
assert on the *transition*, which is what a user actually perceives. They also
pin the contrast — a static popup must record exactly one style frame — so a
regression that stops redrawing (or one that redraws forever) fails.

Snapshot (`expect_snapshot`) is deliberately not used here: sampling is
phase-random, so a byte-exact screen capture of a running animation is flaky by
construction.
"""

from __future__ import annotations

import asyncio

import pytest

# Sample cadence: faster than the 33 ms tick so a sweep is always observed
# mid-flight, and short enough to keep each test well under a second.
SAMPLE_INTERVAL = 0.04
SAMPLE_COUNT = 20


async def sample_style_frames(terminal, count: int = SAMPLE_COUNT) -> set:
    """Collect the visible (char, fg, bold) grid over `count` samples."""
    frames = set()
    for _ in range(count):
        cells = await terminal.cells(0, 0, 80, 30)
        frames.add(
            tuple((c.char, c.fg, c.bold) for c in cells if c.char.strip())
        )
        await asyncio.sleep(SAMPLE_INTERVAL)
    return frames


@pytest.mark.asyncio
async def test_static_popup_renders_one_frame(terminal, prompt_ready, slow_type):
    """A panel with no shimmer configured must not redraw.

    This is the control: the slash popup has no `with_shimmer`, so its style
    grid is constant. If it ever changes, the shell is redrawing without cause.
    """
    await prompt_ready(terminal)
    await slow_type(terminal, "/")
    await asyncio.sleep(0.9)

    frames = await sample_style_frames(terminal)
    assert len(frames) == 1, f"static popup redrew {len(frames)} times"


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_model_picker_shimmers(terminal, prompt_ready, slow_type):
    """The `/model` picker sweeps a colour band over the current row."""
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.6)
    # First Enter completes the line, second opens the picker.
    await terminal.press("Enter")
    await asyncio.sleep(0.8)
    await terminal.press("Enter")
    await asyncio.sleep(2.0)
    assert "切换模型 / 账户" in await terminal.text(), "model picker did not open"

    frames = await sample_style_frames(terminal)
    assert len(frames) >= 5, (
        f"shimmer did not animate: only {len(frames)} distinct style frames"
    )


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_model_picker_hides_cursor_while_open(terminal, prompt_ready, slow_type):
    """The animated panel owns the cursor and hides it, then restores it."""
    await prompt_ready(terminal)
    assert (await terminal.get_cursor())["visible"] is True

    await slow_type(terminal, "/model")
    await asyncio.sleep(0.6)
    await terminal.press("Enter")
    await asyncio.sleep(0.8)
    await terminal.press("Enter")
    await asyncio.sleep(2.0)

    assert (await terminal.get_cursor())["visible"] is False, (
        "panel should hide the cursor while drawing"
    )

    await terminal.press("Escape")
    await asyncio.sleep(1.0)
    assert (await terminal.get_cursor())["visible"] is True, (
        "cursor was not restored after the panel closed"
    )


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_shimmer_band_moves_across_cells(terminal, prompt_ready, slow_type):
    """Per-cell colours change over time — the band really sweeps.

    A frame-hash assertion alone would also pass for a panel that redraws
    different *text*. Requiring the same characters to carry different colours
    proves the animation is style-only, which is what the shimmer is.
    """
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.6)
    await terminal.press("Enter")
    await asyncio.sleep(0.8)
    await terminal.press("Enter")
    await asyncio.sleep(2.0)

    colors_by_cell: dict[tuple[int, int], set[str]] = {}
    for _ in range(SAMPLE_COUNT):
        cells = await terminal.cells(0, 0, 80, 30)
        for cell in cells:
            if cell.char.strip():
                colors_by_cell.setdefault((cell.x, cell.y), set()).add(cell.fg)
        await asyncio.sleep(SAMPLE_INTERVAL)

    animated = {pos: fgs for pos, fgs in colors_by_cell.items() if len(fgs) > 1}
    assert len(animated) >= 5, (
        f"only {len(animated)} cells changed colour; the sweep is not rendering"
    )


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_wait_idle_times_out_while_animating(terminal, prompt_ready, slow_type):
    """`wait_idle` documents "screen stopped changing"; an animated panel never does.

    Asserting the failure keeps the semantics honest: if the shell ever went
    quiet while a shimmer was configured, this test would report the regression
    instead of silently passing.
    """
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.6)
    await terminal.press("Enter")
    await asyncio.sleep(0.8)
    await terminal.press("Enter")
    await asyncio.sleep(2.0)

    with pytest.raises(Exception) as excinfo:
        await terminal.wait_idle(timeout=1500)
    assert "kept changing" in str(excinfo.value) or "idle" in str(excinfo.value)
