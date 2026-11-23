"""Panel layout under a real terminal: resize, scroll, and teardown.

`PanelRuntime` draws into a `Viewport::Fixed` anchored at an absolute row. It
re-fits that anchor on `Event::Resize` and erases the panel on exit. Both paths
are layout bugs waiting to happen — a stale anchor leaves the panel drawn over
unrelated output, an unclipped erase wipes rows that no longer exist — and
neither is reachable from a unit test.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import pathlib

import pytest

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from conftest import BASE_CONFIG  # noqa: E402

PANEL_TITLE = "活跃 PTY 会话"


@pytest.fixture
def panel_session(isolated) -> pathlib.Path:
    """Register a live PTY session so `/live_sessions` opens a populated panel.

    The row only needs a live `daemon_pid`; discovery is a plain JSON read, so
    this process's own pid stands in for the daemon.
    """
    sessions = isolated.session_dir()
    sessions.mkdir(parents=True, exist_ok=True)
    (sessions / "fixture-session-0001.json").write_text(
        json.dumps(
            {
                "session_uuid": "fixture-session-0001",
                "socket_path": str(isolated.runtime_dir / "fixture.sock"),
                "daemon_pid": os.getpid(),
                "child_pid": os.getpid(),
                "started_at": 0,
                "owner_uid": os.getuid(),
                "cwd": "/tmp",
                "model": "probe-model",
                "api_base": "http://127.0.0.1:9/v1",
                "name": None,
                "controller": None,
                "controller_stale": False,
            }
        )
    )
    (isolated.config_home / "aish" / "config.yaml").write_text(BASE_CONFIG)
    return sessions


async def open_panel(terminal, slow_type) -> None:
    """Type `/live_sessions` and accept it through the popup.

    The popup owns Enter, so the sequence is: type, Space (dismiss the
    completion into the line), Enter (execute).
    """
    await slow_type(terminal, "/live_sessions")
    await asyncio.sleep(0.6)
    await terminal.press("Space")
    await asyncio.sleep(0.5)
    await terminal.press("Enter")
    await asyncio.sleep(3.0)


@pytest.mark.asyncio
async def test_panel_renders_session_rows(terminal, prompt_ready, slow_type, panel_session):
    await prompt_ready(terminal)
    await open_panel(terminal, slow_type)

    text = await terminal.text()
    assert PANEL_TITLE in text
    assert "fixture-" in text
    assert "创建新会话" in text


@pytest.mark.asyncio
async def test_panel_survives_a_resize(terminal, prompt_ready, slow_type, panel_session):
    """A window change must re-fit the fixed viewport, not leave it stale."""
    await prompt_ready(terminal)
    await open_panel(terminal, slow_type)
    assert PANEL_TITLE in await terminal.text()

    await terminal.resize(60, 20)
    await asyncio.sleep(1.5)

    text = await terminal.text()
    assert PANEL_TITLE in text, "panel disappeared after resize"
    assert len(text.splitlines()) <= 20, "screen kept the old geometry"


@pytest.mark.asyncio
async def test_escape_erases_the_panel(terminal, prompt_ready, slow_type, panel_session):
    await prompt_ready(terminal)
    await open_panel(terminal, slow_type)
    assert PANEL_TITLE in await terminal.text()

    await terminal.press("Escape")
    await asyncio.sleep(1.0)

    assert PANEL_TITLE not in await terminal.text(), "panel rows were left behind"


@pytest.mark.asyncio
async def test_panel_returns_control_to_the_shell(terminal, prompt_ready, slow_type, panel_session):
    """Regression: the panel hides the cursor; exit must restore it and the loop."""
    await prompt_ready(terminal)
    await open_panel(terminal, slow_type)
    assert (await terminal.get_cursor())["visible"] is False

    await terminal.press("Escape")
    await asyncio.sleep(1.0)

    assert (await terminal.get_cursor())["visible"] is True
    await terminal.submit("echo POST-PANEL")
    await terminal.get_by_text("POST-PANEL").expect()
