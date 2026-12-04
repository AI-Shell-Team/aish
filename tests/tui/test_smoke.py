"""Startup and plain-command smoke tests against the real binary."""

from __future__ import annotations

import pytest


@pytest.mark.asyncio
async def test_prompt_and_banner_render(terminal, prompt_ready):
    await prompt_ready(terminal)
    text = await terminal.text()
    assert "AI Shell" in text
    assert "probe-model" in text


@pytest.mark.asyncio
async def test_command_output_reaches_the_screen(terminal, prompt_ready):
    await prompt_ready(terminal)
    await terminal.submit("echo CUI-OK")
    await terminal.get_by_text("CUI-OK").expect()
