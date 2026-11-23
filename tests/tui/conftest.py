"""Shared fixtures for the tui-test driven interactive (CUI) suite.

These tests drive the *real* `aish` binary through a PTY and assert on the
rendered cell grid, so they cover what unit tests cannot: startup, prompt
rendering, slash-command popups, panel animations and cursor state.

Requirements:
    * `tui-test` Python binding (`uv pip install tui-test`), plus
      `pytest-asyncio` and `pytest-timeout`.
    * A built `aish` binary. `AISH_BIN` overrides the default
      `target/debug/aish`, falling back to `target/release/aish`.

Run with:
    AISH_BIN=target/debug/aish .venv/bin/python -m pytest tests/tui -q
"""

from __future__ import annotations

import asyncio
import os
import shutil
import subprocess
import uuid
from pathlib import Path

import pytest
import pytest_asyncio

import tui_test
from tui_test import TuiTest

pytest_plugins = ("pytest_asyncio",)

# aish renders a shimmer sweep by colour, and theme.rs disables *all* colour
# when NO_COLOR is set in the environment. The child inherits this process's
# environment (tui-test only adds on top of it), so the variable must be gone
# before the subprocess starts or every cell reports the default colour.
os.environ.pop("NO_COLOR", None)

REPO_ROOT = Path(__file__).resolve().parents[2]

# Every command aish runs normally finishes in well under a second; a hung
# shell must fail the test rather than burn the CI budget.
pytestmark = pytest.mark.timeout(120)


def _resolve_binary() -> Path:
    override = os.environ.get("AISH_BIN")
    candidates = (
        [Path(override)] if override else []
    ) + [REPO_ROOT / "target" / "debug" / "aish", REPO_ROOT / "target" / "release" / "aish"]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    pytest.skip(
        "no aish binary: build it (cargo build) or set AISH_BIN to an executable path"
    )


AISH_BIN = _resolve_binary()


def _detect_front_end(binary: Path) -> str:
    """Report which front end a build selects by default.

    `feat/bg-task` made the dual-channel REPL the default and kept the
    rustyline loop behind `--legacy-ui`; older builds have neither the flag nor
    the v2 renderer. The two front ends render differently (the v2 prompt is
    pinned to the last row, the slash menu needs Tab), so a test that pins
    either interaction must know which one it is driving.
    """
    try:
        help_text = subprocess.run(
            [str(binary), "--help"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        ).stdout
    except (OSError, subprocess.SubprocessError):  # pragma: no cover - build missing
        return "legacy"
    return "v2" if "--legacy-ui" in help_text else "legacy"


FRONT_END = _detect_front_end(AISH_BIN)

# Tests that pin one front end's interaction model opt in with
# `@pytest.mark.front_end("v2")` / `("legacy")`; tests that hold for both are
# left unmarked. The marker is enforced in `pytest_collection_modifyitems` so a
# new build cannot silently turn a legacy assertion into a v2 failure.
FRONT_END_MARKER = "front_end"


def pytest_configure(config) -> None:
    """Register the front-end marker so `-W error` runs stay clean."""
    config.addinivalue_line(
        "markers",
        f"{FRONT_END_MARKER}(name): pin a test to a shell front end "
        '("v2" or "legacy"); the other build skips it',
    )


def pytest_collection_modifyitems(config, items) -> None:
    keep = []
    for item in items:
        marker = item.get_closest_marker(FRONT_END_MARKER)
        if marker is None or marker.args[0] == FRONT_END:
            keep.append(item)
        else:
            item.add_marker(
                pytest.mark.skip(
                    reason=f"{marker.args[0]}-only interaction; this build is {FRONT_END}"
                )
            )
            keep.append(item)
    items[:] = keep


# `probe-model` is served by config only; the endpoint is deliberately
# unroutable so a test can never reach a real provider. `check_update_on_startup`
# keeps a stale-version HTTP call out of the run.
BASE_CONFIG = """\
model: probe-model
api_key: probe-key
api_base: http://127.0.0.1:9/v1
check_update_on_startup: false
"""


class IsolatedRoot:
    """Per-test XDG sandbox so a run never touches the developer's real state.

    aish resolves its config, session database, skills cache and PTY session
    registry through XDG, so redirecting all four (plus XDG_RUNTIME_DIR, where
    the daemon sockets live) is what keeps concurrent runs and the user's shell
    from interfering with each other.
    """

    def __init__(self, base: Path) -> None:
        self.base = base
        self.config_home = base / "config"
        self.data_home = base / "data"
        self.state_home = base / "state"
        self.cache_home = base / "cache"
        self.runtime_dir = base / "run"
        for directory in (
            self.config_home / "aish",
            self.data_home,
            self.state_home,
            self.cache_home,
            self.runtime_dir,
        ):
            directory.mkdir(parents=True, exist_ok=True)
        # The PTY daemon refuses to start when its socket directory is
        # group/world accessible, and aish then silently falls back to the
        # standalone shell — every session test would still pass but cover the
        # wrong code path. `mkdir` applies the umask, so tighten it explicitly.
        self.runtime_dir.chmod(0o700)

    def write_config(self, extra: str = "") -> Path:
        path = self.config_home / "aish" / "config.yaml"
        path.write_text(BASE_CONFIG + extra)
        return path

    def env(self, **overrides: str) -> dict[str, str]:
        env = {
            "XDG_CONFIG_HOME": str(self.config_home),
            "XDG_DATA_HOME": str(self.data_home),
            "XDG_STATE_HOME": str(self.state_home),
            "XDG_CACHE_HOME": str(self.cache_home),
            "XDG_RUNTIME_DIR": str(self.runtime_dir),
            "TERM": "xterm-256color",
        }
        env.update(overrides)
        return env

    def session_dir(self) -> Path:
        return self.data_home / "aish" / "pty-sessions"


@pytest.fixture(scope="session", autouse=True)
def _require_binding() -> None:
    version = getattr(tui_test, "__version__", None) or "0.1.1"
    if not shutil.which("tui-test") and version is None:  # pragma: no cover
        pytest.skip("tui-test binding is not installed")


@pytest.fixture
def isolated(tmp_path: Path) -> IsolatedRoot:
    # A `tmp_path` child is named after the test, and pytest appends `0`, `1`…
    # for duplicates; together with the 32-hex sandbox id that pushes the PTY
    # socket path (`$XDG_RUNTIME_DIR/aish/pty-XXXXXXXX.sock`) past the 108-byte
    # `sun_path` limit, so the daemon cannot bind and every session silently
    # falls back to the standalone shell. A fixed-length short root keeps the
    # whole path well under the limit; `tmp_path` still owns cleanup.
    root = IsolatedRoot(tmp_path.parent / ("aish-tui-" + uuid.uuid4().hex[:12]))
    root.write_config()
    return root


@pytest_asyncio.fixture
async def terminal(isolated: IsolatedRoot):
    """A live aish session on an 80x30 PTY inside the sandbox.

    `wait_ready=False` because aish does not emit shell-integration prompt
    markers; the caller waits for a visible cue (the prompt glyph) instead.
    """
    async with TuiTest.ephemeral() as session:
        await session.run(str(AISH_BIN), env=isolated.env(), wait_ready=False)
        yield session


@pytest.fixture
def prompt_ready():
    """Await the first prompt.

    aish prints a banner before the prompt; asserting on the prompt glyph is
    what distinguishes "started" from "still initialising".
    """

    async def _wait(session: TuiTest) -> None:
        await session.get_by_text("➜").expect()

    return _wait


@pytest.fixture
def slow_type():
    """Type one character at a time.

    aish opens the slash-command popup as soon as the line starts with `/`,
    and a burst of keystrokes is swallowed by the popup redraw. Typing at
    human speed is what makes the popup observable.
    """

    async def _type(session: TuiTest, text: str, delay: float = 0.1) -> None:
        for char in text:
            await session.type(char)
            await asyncio.sleep(delay)

    return _type
