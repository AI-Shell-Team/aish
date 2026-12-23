#!/usr/bin/env python3
"""Demo test: a third-party client talks to the aish agent daemon over JSON-RPC.

The client in this file uses only Python's standard library and the public
newline-delimited JSON-RPC protocol on the daemon Unix socket. It does not call
`aish agent` commands and does not import Rust bindings.

Basic flow verified:
- unauthorized requests are rejected before initialize;
- initialize reports protocol/capabilities;
- session/create, session/list, and session/resume work;
- two independent clients subscribe to the same session and see live events;
- prompt execution streams deltas and terminal events;
- duplicate input ids are idempotent, conflicting reuse is rejected;
- prompts queue behind an active turn and run in admission order;
- session/interrupt cancels an active turn;
- reconnect with after_seq replays missed events without running the model;
- a full tool loop exercises every daemon Worker tool, including approval
  prompts, real file edits/undo, bash, python, glob, grep, WebSearch, live WebFetch,
  and memory store/search.

Usage:
    AISH_BIN=target/debug/aish python3 tests/agent_third_party_client_demo.py
"""

from __future__ import annotations

import collections
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ANSWER = "hello from mock provider"
DAEMON_LOGS: list[str] = []
REQUEST_COUNT = 0
REQUEST_BODIES: list[dict] = []
REQUEST_LOCK = threading.Lock()

TOOL_SCRIPT = [
    {"tool": "write_file", "args": {"path": "demo.txt", "content": "alpha\nbeta\n"}},
    {"tool": "read_file", "args": {"path": "demo.txt"}},
    {
        "tool": "edit_file",
        "args": {"path": "demo.txt", "old_string": "alpha", "new_string": "ALPHA"},
    },
    {"tool": "undo_edit", "args": {"path": "demo.txt"}},
    {"tool": "glob", "args": {"pattern": "*.txt"}},
    {"tool": "grep", "args": {"pattern": "alpha", "include": "*.txt"}},
    {"tool": "bash", "args": {"command": "printf 'bash-ok'"}},
    {"tool": "python_exec", "args": {"code": "print('python-ok')"}},
    {"tool": "WebSearch", "args": {"query": "aish demo"}},
    {"tool": "WebFetch", "args": {"url": "https://example.com/", "prompt": "What is the page title?"}},
    {
        "tool": "memory",
        "args": {
            "action": "store",
            "content": "third-party-tool-demo-memory",
            "category": "pattern",
            "scope": "project",
            "reason": "demo",
        },
    },
    {"tool": "memory", "args": {"action": "search", "query": "third-party-tool-demo-memory"}},
]


class RpcError(Exception):
    def __init__(self, code: int, message: str):
        super().__init__(f"rpc error {code}: {message}")
        self.code = code
        self.message = message


class RpcClient:
    """Minimal newline-delimited JSON-RPC client over one Unix socket."""

    def __init__(self, socket_path: pathlib.Path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(str(socket_path))
        self.reader = self.sock.makefile("rb")
        self.writer = self.sock.makefile("wb")
        self.next_id = 1
        self.inbox: collections.deque[dict] = collections.deque()

    def close(self) -> None:
        for handle in (self.reader, self.writer, self.sock):
            try:
                handle.close()
            except OSError:
                pass

    def _send(self, message: dict) -> None:
        self.writer.write((json.dumps(message) + "\n").encode())
        self.writer.flush()

    def _recv_raw(self, timeout: float) -> dict:
        self.sock.settimeout(timeout)
        line = self.reader.readline()
        if not line:
            raise RuntimeError("agent daemon closed the connection")
        return json.loads(line)

    def _recv(self, timeout: float) -> dict:
        if self.inbox:
            return self.inbox.popleft()
        return self._recv_raw(timeout)

    def call(self, method: str, params: dict | None = None, timeout: float = 20.0) -> dict:
        request_id = str(self.next_id)
        self.next_id += 1
        self._send({"id": request_id, "method": method, "params": params or {}})
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise TimeoutError(f"timed out waiting for {method}")
            message = self._recv_raw(remaining)
            if message.get("id") == request_id:
                if "error" in message:
                    error = message["error"]
                    raise RpcError(int(error["code"]), str(error["message"]))
                return message.get("result", {})
            if "method" in message:
                self.inbox.append(message)

    def initialize(self) -> dict:
        return self.call(
            "initialize",
            {"client_name": "third-party-demo", "client_version": "1.0"},
        )

    def next_event(self, session_id: str, timeout: float = 20.0) -> dict:
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise TimeoutError(f"timed out waiting for event in {session_id}")
            message = self._recv(remaining)
            if message.get("method") != "session/event":
                continue
            params = message.get("params") or {}
            if params.get("session_id") == session_id:
                return params["event"]


def collect_until(
    client: RpcClient,
    session_id: str,
    predicate,
    timeout: float = 20.0,
) -> list[dict]:
    events: list[dict] = []
    deadline = time.time() + timeout
    while True:
        remaining = deadline - time.time()
        if remaining <= 0:
            raise TimeoutError(f"timed out collecting events for {session_id}")
        event = client.next_event(session_id, remaining)
        events.append(event)
        if predicate(events, event):
            return events


def last_user_text(request_body: dict) -> str:
    messages = request_body.get("messages") or []
    for message in reversed(messages):
        if message.get("role") != "user":
            continue
        content = message.get("content", "")
        if isinstance(content, list):
            return " ".join(
                part.get("text", "")
                for part in content
                if isinstance(part, dict) and part.get("type") == "text"
            )
        return str(content)
    return ""


class MockProvider(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args) -> None:
        pass

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/searx/search":
            payload = {
                "results": [
                    {
                        "title": "Aish Demo Search",
                        "url": "https://example.com/aish",
                        "content": "demo search snippet",
                    }
                ]
            }
            encoded = json.dumps(payload).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)
            return
        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_POST(self) -> None:
        global REQUEST_COUNT
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        try:
            body = json.loads(raw)
        except json.JSONDecodeError:
            body = {}
        with REQUEST_LOCK:
            REQUEST_COUNT += 1
            REQUEST_BODIES.append(body)
        text = last_user_text(body)
        if "interrupt me" in text:
            time.sleep(4.0)
        elif "slow queue" in text:
            time.sleep(1.0)

        try:
            if not body.get("stream", True):
                answer = (
                    "WEBFETCH_SECONDARY_ANSWER"
                    if text.startswith("Web page content:")
                    else ANSWER
                )
                self._send_json(body, answer)
                return
            if "tool demo" in text:
                tool_messages = [
                    message
                    for message in body.get("messages", [])
                    if message.get("role") == "tool"
                ]
                step = len(tool_messages)
                if step < len(TOOL_SCRIPT):
                    self._send_tool_call(body, step, TOOL_SCRIPT[step])
                    return
                self._send_stream_text(body, "ALL_TOOLS_OK")
                return
            self._send_stream_text(body, ANSWER)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _send_json(self, body: dict, answer: str) -> None:
        payload = {
            "id": "demo",
            "object": "chat.completion",
            "created": int(time.time()),
            "model": body.get("model", "demo-model"),
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": answer},
                    "finish_reason": "stop",
                }
            ],
            "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14},
        }
        encoded = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def _send_stream_text(self, body: dict, answer: str) -> None:
        model = body.get("model", "demo-model")
        first = {
            "id": "demo",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "delta": {"role": "assistant", "content": answer[:10]},
                    "finish_reason": None,
                }
            ],
        }
        second = {
            "id": "demo",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "delta": {"content": answer[10:]},
                    "finish_reason": None,
                }
            ],
        }
        finish = {
            "id": "demo",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14},
        }
        self._send_sse([first, second, finish])

    def _send_tool_call(self, body: dict, step: int, spec: dict) -> None:
        model = body.get("model", "demo-model")
        call = {
            "index": 0,
            "id": f"call_{step + 1}",
            "type": "function",
            "function": {
                "name": spec["tool"],
                "arguments": json.dumps(spec["args"]),
            },
        }
        chunk = {
            "id": "demo",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "delta": {"role": "assistant", "tool_calls": [call]},
                    "finish_reason": None,
                }
            ],
        }
        finish = {
            "id": "demo",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        }
        self._send_sse([chunk, finish])

    def _send_sse(self, chunks: list[dict]) -> None:
        out = "".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks)
        out += "data: [DONE]\n\n"
        encoded = out.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def find_aish_binary() -> pathlib.Path:
    explicit = os.environ.get("AISH_BIN")
    if explicit:
        path = pathlib.Path(explicit)
        if path.is_file():
            return path.resolve()
        raise RuntimeError(f"AISH_BIN does not exist: {explicit}")
    root = pathlib.Path(__file__).resolve().parent.parent
    candidate = root / "target" / "debug" / "aish"
    if candidate.is_file():
        return candidate
    raise RuntimeError("aish binary not found; build it or set AISH_BIN")


def wait_for_daemon(socket_path: pathlib.Path, process: subprocess.Popen) -> None:
    deadline = time.time() + 10
    while time.time() < deadline:
        if process.poll() is not None:
            detail = ""
            if DAEMON_LOGS:
                try:
                    detail = pathlib.Path(DAEMON_LOGS[0]).read_text(errors="replace")[-1000:]
                except OSError:
                    pass
            raise RuntimeError(f"agent daemon exited early ({process.returncode}): {detail}")
        if socket_path.exists():
            try:
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                probe.connect(str(socket_path))
                probe.close()
                return
            except OSError:
                pass
        time.sleep(0.05)
    raise TimeoutError(f"agent daemon did not open {socket_path}")


def run_demo() -> None:
    global REQUEST_COUNT
    aish = find_aish_binary()
    root = pathlib.Path(tempfile.mkdtemp(prefix="aish-third-party-"))
    os.chmod(root, 0o700)
    try:
        run_dir = root / "run"
        socket_dir = run_dir / "aish"
        data_dir = root / "data"
        config_dir = root / "config" / "aish"
        for directory in (run_dir, socket_dir, data_dir, config_dir):
            directory.mkdir(parents=True, exist_ok=True)
        os.chmod(run_dir, 0o700)
        os.chmod(socket_dir, 0o700)

        provider = ThreadingHTTPServer(("127.0.0.1", 0), MockProvider)
        provider.daemon_threads = True
        provider_port = provider.server_address[1]
        threading.Thread(target=provider.serve_forever, daemon=True).start()

        config = config_dir / "config.yaml"
        config.write_text(
            f"""model: demo-model
api_key: demo-key
api_base: http://127.0.0.1:{provider_port}/v1
check_update_on_startup: false
inline_completion:
  enabled: false
pty_daemon_enabled: false
supervisor:
  enabled: false
"""
        )
        env = os.environ.copy()
        env.update(
            {
                "XDG_RUNTIME_DIR": str(run_dir),
                "XDG_DATA_HOME": str(data_dir),
                "XDG_CONFIG_HOME": str(root / "config"),
                "AISH_CONFIG_DIR": str(config_dir),
                "SEARXNG_ENDPOINT": f"http://127.0.0.1:{provider_port}/searx",
                "AISH_WEB_SEARCH_TIMEOUT_SECS": "5",
            }
        )
        env.pop("AISH_AGENT_ENABLED", None)
        env.pop("AISH_AGENT_SOCKET", None)
        env.pop("BRAVE_API_KEY", None)
        env.pop("TAVILY_API_KEY", None)

        socket_path = socket_dir / "agent.sock"
        log_path = root / "daemon.log"
        DAEMON_LOGS.append(str(log_path))
        log_file = open(log_path, "wb")
        daemon = subprocess.Popen(
            [
                str(aish),
                "--config",
                str(config),
                "--agent-daemon",
                "--agent-socket",
                str(socket_path),
            ],
            cwd=root,
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
        )
        try:
            wait_for_daemon(socket_path, daemon)

            # 1. Unauthorized request before initialize.
            raw = RpcClient(socket_path)
            try:
                raw.call("session/list")
                raise AssertionError("uninitialized request should fail")
            except RpcError as error:
                assert error.code == -32001, error
            finally:
                raw.close()
            print("[ok] uninitialized request rejected")

            # 2. Two independent clients initialize and share a session.
            client_a = RpcClient(socket_path)
            client_b = RpcClient(socket_path)
            init = client_a.initialize()
            client_b.initialize()
            assert init["protocol_version"] == 1, init
            for capability in ("sessions", "events", "approvals", "resume_after_seq", "idempotent_inputs"):
                assert capability in init["capabilities"], init
            print(f"[ok] initialize protocol={init['protocol_version']} capabilities={init['capabilities']}")

            session = client_a.call(
                "session/create", {"cwd": str(root), "model": "demo-model"}
            )
            session_id = session["id"]
            assert session["owner"] == "daemon", session
            listed = client_a.call("session/list")
            assert any(item["id"] == session_id for item in listed["sessions"]), listed
            print(f"[ok] session/create + session/list: {session_id}")

            client_a.call("session/resume", {"session_id": session_id})
            snapshot_b = client_b.call("session/resume", {"session_id": session_id})
            assert snapshot_b["session"]["id"] == session_id
            assert snapshot_b["last_seq"] == 0, snapshot_b

            prompt_1 = client_a.call(
                "session/prompt",
                {"session_id": session_id, "input_id": "demo-1", "text": "hello demo"},
            )
            assert prompt_1["status"] == "started", prompt_1
            turn_1 = prompt_1["turn_id"]
            events_a = collect_until(
                client_a,
                session_id,
                lambda _events, event: event["kind"] == "turn_completed",
            )
            events_b = collect_until(
                client_b,
                session_id,
                lambda _events, event: event["kind"] == "turn_completed",
            )
            for events in (events_a, events_b):
                kinds = [event["kind"] for event in events]
                assert kinds[0] == "user_message", kinds
                assert "turn_started" in kinds, kinds
                assert "assistant_delta" in kinds, kinds
                assert "assistant_message" in kinds, kinds
                assert "turn_completed" in kinds, kinds
                assistant = next(event for event in events if event["kind"] == "assistant_message")
                assert assistant["data"]["text"] == ANSWER, assistant
            print("[ok] two clients received live user/delta/assistant/completed events")

            # 3. Input idempotency and conflict.
            duplicate = client_a.call(
                "session/prompt",
                {"session_id": session_id, "input_id": "demo-1", "text": "hello demo"},
            )
            assert duplicate["turn_id"] == turn_1, duplicate
            try:
                client_a.call(
                    "session/prompt",
                    {"session_id": session_id, "input_id": "demo-1", "text": "different"},
                )
                raise AssertionError("conflicting reuse should fail")
            except RpcError as error:
                assert error.code == -32010, error
            print("[ok] duplicate input id is idempotent; conflicting reuse rejected")

            # 4. Queue behind an active turn, then run in admission order.
            queue_session = client_a.call("session/create", {"cwd": str(root)})["id"]
            client_a.call("session/resume", {"session_id": queue_session})
            first = client_a.call(
                "session/prompt",
                {"session_id": queue_session, "input_id": "q-1", "text": "slow queue"},
            )
            second = client_a.call(
                "session/prompt",
                {"session_id": queue_session, "input_id": "q-2", "text": "queued follow-up"},
            )
            assert first["status"] == "started", first
            assert second["status"] == "queued", second
            queue_events = collect_until(
                client_a,
                queue_session,
                lambda events, event: event["kind"] == "turn_completed"
                and sum(1 for item in events if item["kind"] == "turn_completed") == 2,
            )
            completed_turns = [
                event["data"]["turn_id"]
                for event in queue_events
                if event["kind"] == "turn_completed"
            ]
            assert completed_turns[0] == first["turn_id"], completed_turns
            assert completed_turns[1] != first["turn_id"], completed_turns
            assert any(
                event["kind"] == "user_message"
                and event["data"]["text"] == "queued follow-up"
                and event["data"]["turn_id"] == completed_turns[1]
                for event in queue_events
            ), queue_events
            print("[ok] active-turn queue runs queued prompt in order")

            # 5. Interrupt an active turn.
            interrupt_session = client_a.call("session/create", {"cwd": str(root)})["id"]
            client_a.call("session/resume", {"session_id": interrupt_session})
            running = client_a.call(
                "session/prompt",
                {"session_id": interrupt_session, "input_id": "i-1", "text": "interrupt me"},
            )
            assert running["status"] == "started", running
            collect_until(
                client_a,
                interrupt_session,
                lambda _events, event: event["kind"] == "turn_started",
            )
            interrupted = client_a.call(
                "session/interrupt",
                {"session_id": interrupt_session, "turn_id": running["turn_id"]},
            )
            assert interrupted["interrupted"], interrupted
            collect_until(
                client_a,
                interrupt_session,
                lambda _events, event: event["kind"] == "turn_cancelled",
            )
            snapshot = client_a.call("session/resume", {"session_id": interrupt_session})
            assert snapshot["session"]["active_turn_id"] is None, snapshot
            print("[ok] session/interrupt cancels an active turn")

            # 6. Disconnect, let events accumulate, then resume with after_seq.
            last_seq_before = events_b[-1]["seq"]
            client_b.close()
            prompt_offline = client_a.call(
                "session/prompt",
                {"session_id": session_id, "input_id": "demo-2", "text": "while offline"},
            )
            assert prompt_offline["status"] == "started", prompt_offline
            collect_until(
                client_a,
                session_id,
                lambda _events, event: event["kind"] == "turn_completed"
                and event["data"]["turn_id"] == prompt_offline["turn_id"],
            )
            before_resume = REQUEST_COUNT
            reconnected = RpcClient(socket_path)
            reconnected.initialize()
            replay = reconnected.call(
                "session/resume", {"session_id": session_id, "after_seq": last_seq_before}
            )
            assert REQUEST_COUNT == before_resume, "resume must not run the model"
            seqs = [event["seq"] for event in replay["events"]]
            assert seqs and all(seq > last_seq_before for seq in seqs), seqs
            assert any(
                event["kind"] == "assistant_message"
                and event["data"]["text"] == ANSWER
                for event in replay["events"]
            ), replay["events"]
            reconnected.close()
            print("[ok] reconnect after_seq replays missed events without another model call")

            # 7. Full daemon Worker tool loop. The mock provider issues one tool
            # call per model round; the client approves gated tools over RPC.
            work_dir = root / "work"
            work_dir.mkdir()
            tool_session = client_a.call(
                "session/create", {"cwd": str(work_dir), "model": "demo-model"}
            )["id"]
            client_a.call("session/resume", {"session_id": tool_session})
            REQUEST_BODIES.clear()
            tool_prompt = client_a.call(
                "session/prompt",
                {"session_id": tool_session, "input_id": "tools-1", "text": "tool demo"},
            )
            assert tool_prompt["status"] == "started", tool_prompt
            tool_events: list[dict] = []
            approval_requests: list[dict] = []
            deadline = time.time() + 60
            while True:
                remaining = deadline - time.time()
                if remaining <= 0:
                    raise TimeoutError("timed out waiting for tool demo turn")
                event = client_a.next_event(tool_session, remaining)
                tool_events.append(event)
                if event["kind"] == "approval_requested":
                    request = event["data"]["request"]
                    approval_requests.append(request)
                    client_a.call(
                        "approval/reply",
                        {
                            "session_id": tool_session,
                            "request_id": request["id"],
                            "decision": "approve",
                        },
                    )
                if event["kind"] == "turn_completed":
                    break
            assert len(approval_requests) >= 2, approval_requests
            approved_tools = {
                request.get("payload", {}).get("tool") for request in approval_requests
            }
            assert "python_exec" in approved_tools, approved_tools
            assert "memory" in approved_tools, approved_tools

            completed = [
                event["data"]
                for event in tool_events
                if event["kind"] == "tool_completed"
            ]
            completed_ok = [
                item["tool"] for item in completed if item.get("ok") is True
            ]
            for expected in [
                "write_file",
                "read_file",
                "edit_file",
                "undo_edit",
                "glob",
                "grep",
                "bash",
                "python_exec",
                "WebSearch",
                "WebFetch",
                "memory",
            ]:
                assert expected in completed_ok, (expected, completed_ok, completed)
            started = [
                event["data"]["tool"]
                for event in tool_events
                if event["kind"] == "tool_started"
            ]
            assert "python_exec" in started and "WebSearch" in started, started
            final_answer = next(
                event["data"]["text"]
                for event in tool_events
                if event["kind"] == "assistant_message"
            )
            assert final_answer == "ALL_TOOLS_OK", final_answer

            # Verify actual side effects and tool results received by the model.
            assert (work_dir / "demo.txt").read_text() == "alpha\nbeta\n"
            offered_tools = None
            for body in REQUEST_BODIES:
                names = {
                    tool.get("function", {}).get("name")
                    for tool in body.get("tools", [])
                    if isinstance(tool, dict)
                }
                if "WriteFileTool" not in names and body.get("tools"):
                    offered_tools = names
                    break
            assert offered_tools == {
                "bash",
                "read_file",
                "write_file",
                "edit_file",
                "undo_edit",
                "python_exec",
                "glob",
                "grep",
                "WebFetch",
                "WebSearch",
                "memory",
                "ask_user",
                "skill",
                "skill_search",
                "skill_install",
                "skill_trust",
                "Agent",
            }, offered_tools
            final_request = None
            for body in reversed(REQUEST_BODIES):
                messages = body.get("messages") or []
                if sum(1 for message in messages if message.get("role") == "tool") == len(TOOL_SCRIPT):
                    final_request = messages
                    break
            assert final_request is not None, "final tool request not captured"
            tool_results = [
                str(message.get("content", ""))
                for message in final_request
                if message.get("role") == "tool"
            ]
            assert len(tool_results) == len(TOOL_SCRIPT), len(tool_results)
            assert "alpha" in tool_results[1], tool_results[1]
            assert "demo.txt" in tool_results[4], tool_results[4]
            assert "alpha" in tool_results[5], tool_results[5]
            assert "bash-ok" in tool_results[6], tool_results[6]
            assert "python-ok" in tool_results[7], tool_results[7]
            assert "Aish Demo Search" in tool_results[8], tool_results[8]
            assert "WEBFETCH_SECONDARY_ANSWER" in tool_results[9], tool_results[9]
            assert "https://example.com" in tool_results[9], tool_results[9]
            assert "third-party-tool-demo-memory" in tool_results[11], tool_results[11]
            print(
                "[ok] full Worker tool loop: "
                + ", ".join(sorted(set(completed_ok)))
            )

            client_a.close()
            print("THIRD_PARTY_DEMO_OK")
        finally:
            provider.shutdown()
            provider.server_close()
            try:
                daemon.terminate()
                daemon.wait(timeout=3)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                try:
                    daemon.kill()
                except ProcessLookupError:
                    pass
            log_file.close()
            DAEMON_LOGS.clear()
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    try:
        run_demo()
    except Exception as error:
        print(f"THIRD_PARTY_DEMO_FAILED: {error}", file=sys.stderr)
        raise
