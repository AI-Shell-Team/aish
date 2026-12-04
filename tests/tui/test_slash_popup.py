"""Slash-command popup behaviour, driven through a real PTY.

The popup is drawn by `aish_ui` inside a `Viewport::Fixed`, so its layout and
filtering can only be verified against the rendered screen: a unit test on the
panel state never proves that the popup reaches the terminal, nor that typing
filters it.
"""

from __future__ import annotations

import asyncio

import pytest


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_slash_popup_lists_commands(terminal, prompt_ready, slow_type):
    await prompt_ready(terminal)
    await slow_type(terminal, "/")
    await asyncio.sleep(0.8)

    text = await terminal.text()
    # Grouped headings plus individual commands; both come from the catalogue.
    assert "显示帮助信息" in text
    assert "/diagnose" in text


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_typing_filters_the_popup(terminal, prompt_ready, slow_type):
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.8)

    text = await terminal.text()
    assert "显示或切换 AI 模型" in text
    # A command outside the query must be filtered out of the list.
    assert "显示帮助信息" not in text


@pytest.mark.asyncio
async def test_popup_keeps_the_typed_line(terminal, prompt_ready, slow_type):
    """The popup is a completion overlay, not a modal: the typed text survives."""
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.8)

    assert "/model" in await terminal.text()


@pytest.mark.asyncio
@pytest.mark.front_end("legacy")
async def test_escape_dismisses_the_popup(terminal, prompt_ready, slow_type):
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.8)
    assert "显示或切换 AI 模型" in await terminal.text()

    await terminal.press("Escape")
    await asyncio.sleep(0.8)

    assert "显示或切换 AI 模型" not in await terminal.text()


@pytest.mark.asyncio
async def test_shell_still_accepts_commands_after_a_popup(terminal, prompt_ready, slow_type):
    """Regression: a dismissed popup must not leave the shell wedged."""
    await prompt_ready(terminal)
    await slow_type(terminal, "/model")
    await asyncio.sleep(0.8)
    await terminal.press("Escape")
    await asyncio.sleep(0.6)
    await terminal.press("C-u")
    await asyncio.sleep(0.4)

    await terminal.submit("echo AFTER-POPUP")
    await terminal.get_by_text("AFTER-POPUP").expect()
