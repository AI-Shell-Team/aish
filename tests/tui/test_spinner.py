"""The "thinking" spinner: a background thread that owns the cursor.

`SharedAnimation` hides the cursor, rewrites a single line in place (via
`\\r\\x1b[K`), and restores the cursor when the turn ends. From the outside only
two things are observable, and both are what a user perceives:

* the same line keeps changing while the model is working,
* the cursor is hidden for the duration and visible again afterwards.

A text assertion cannot see either: the label is redrawn in place, so the
scrollback never accumulates frames.
"""

from __future__ import annotations

import asyncio
import json
import pathlib
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest

import sys
sys.path.insert(0, str(__import__("pathlib").Path(__file__).parent))
from conftest import BASE_CONFIG

# Delay the chat completion so the spinner has time to render several frames.
REPLY_DELAY_SECONDS = 3.0


@pytest.fixture
def slow_endpoint(isolated) -> str:
    """A loopback OpenAI-compatible endpoint that answers slowly.

    The config is rewritten so `api_base` points here; the model catalogue is
    served from `/models`, and chat completions stall for
    `REPLY_DELAY_SECONDS` so the spinner is observable.
    """

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802 - http.server API
            body = json.dumps({"data": [{"id": "probe-model"}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self) -> None:  # noqa: N802 - http.server API
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            time.sleep(REPLY_DELAY_SECONDS)
            body = json.dumps(
                {
                    "id": "chatcmpl-probe",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "probe-model",
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 1,
                        "total_tokens": 2,
                    },
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args) -> None:
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()

    (isolated.config_home / "aish" / "config.yaml").write_text(
        BASE_CONFIG.replace(
            "api_base: http://127.0.0.1:9/v1",
            f"api_base: http://127.0.0.1:{port}/v1",
        )
    )
    yield f"http://127.0.0.1:{port}/v1"
    server.shutdown()


@pytest.mark.asyncio
async def test_spinner_redraws_in_place(terminal, prompt_ready, slow_endpoint):
    await prompt_ready(terminal)
    # `;` prefix puts aish in AI mode; the reply is delayed by the fixture.
    await terminal.submit("; what is 1+1")

    frames = set()
    for _ in range(20):
        cells = await terminal.cells(0, 0, 80, 30)
        frames.add(tuple((c.char, c.fg) for c in cells if c.char.strip()))
        await asyncio.sleep(0.06)

    assert len(frames) >= 5, (
        f"spinner did not redraw: {len(frames)} distinct frames while waiting"
    )


@pytest.mark.asyncio
async def test_spinner_hides_and_restores_cursor(terminal, prompt_ready, slow_endpoint):
    await prompt_ready(terminal)
    assert (await terminal.get_cursor())["visible"] is True

    await terminal.submit("; what is 1+1")
    await asyncio.sleep(0.8)

    assert (await terminal.get_cursor())["visible"] is False, (
        "spinner should hide the cursor while animating"
    )

    # The reply arrives after REPLY_DELAY_SECONDS; the animation stops with it.
    await terminal.wait_idle(timeout=15_000)
    await asyncio.sleep(0.5)
    assert (await terminal.get_cursor())["visible"] is True, (
        "cursor was not restored after the turn finished"
    )
