#!/usr/bin/env python3
"""tmux end-to-end test: two third-party clients drive one tool-calling turn.

The orchestrator starts a mock LLM/SearxNG provider and a real `aish --agent-daemon`,
then opens two tmux windows. Both windows run standalone Python clients that only
speak the newline-delimited JSON-RPC Unix-socket protocol:

- client A submits the prompt and watches the event stream;
- client B subscribes first, watches the same stream, and approves tool prompts.

The provider scripts a full Worker tool loop. The test asserts both clients see the
same tool lifecycle events, approvals are answered by the second client, all 12 tool
calls succeed, and the workspace side effects reached disk.

Usage:
    AISH_BIN=target/debug/aish python3 tests/agent_tmux_multi_client_demo.py
"""

from __future__ import annotations

import json
import os
import pathlib
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

TESTS_DIR = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(TESTS_DIR))
import agent_third_party_client_demo as base  # noqa: E402

CLIENT_SCRIPT = r'''#!/usr/bin/env python3
import argparse
import collections
import json
import os
import socket
import sys
import time


class RpcError(Exception):
    pass


class Rpc:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(path)
        self.reader = self.sock.makefile("rb")
        self.writer = self.sock.makefile("wb")
        self.next_id = 1
        self.inbox = collections.deque()

    def send(self, method, params=None):
        rid = str(self.next_id)
        self.next_id += 1
        msg = {"id": rid, "method": method, "params": params or {}}
        self.writer.write((json.dumps(msg) + "\n").encode())
        self.writer.flush()
        return rid

    def recv_raw(self, timeout):
        self.sock.settimeout(timeout)
        line = self.reader.readline()
        if not line:
            raise RuntimeError("daemon closed connection")
        return json.loads(line)

    def call(self, method, params=None, timeout=90.0):
        rid = self.send(method, params)
        deadline = time.time() + timeout
        while True:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError(f"timeout waiting for {method}")
            msg = self.recv_raw(left)
            if msg.get("id") == rid:
                if "error" in msg:
                    err = msg["error"]
                    raise RpcError(f"{err.get('code')}: {err.get('message')}")
                return msg.get("result", {})
            if "method" in msg:
                self.inbox.append(msg)

    def next_event(self, session_id, timeout=90.0):
        deadline = time.time() + timeout
        while True:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError("timeout waiting for session event")
            if self.inbox:
                msg = self.inbox.popleft()
            else:
                msg = self.recv_raw(left)
            if msg.get("method") != "session/event":
                continue
            params = msg.get("params") or {}
            if params.get("session_id") == session_id:
                return params["event"]


def log(text):
    print(text, flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--role", choices=["A", "B"], required=True)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--session", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--ready", required=True)
    parser.add_argument("--prompt", default="")
    args = parser.parse_args()

    rpc = Rpc(args.socket)
    init = rpc.call("initialize", {"client_name": f"tmux-client-{args.role}", "client_version": "1.0"})
    log(f"[{args.role}] initialized protocol={init['protocol_version']}")
    rpc.call("session/resume", {"session_id": args.session})
    log(f"[{args.role}] subscribed session={args.session}")

    events = []
    approvals = []
    assistant = None
    turn_id = None

    if args.role == "B":
        with open(args.ready, "w") as fh:
            fh.write("ready")
        log("[B] ready for events")
    else:
        deadline = time.time() + 30
        while not os.path.exists(args.ready):
            if time.time() > deadline:
                raise TimeoutError("client B never became ready")
            time.sleep(0.05)
        res = rpc.call(
            "session/prompt",
            {"session_id": args.session, "input_id": "tmux-tools-1", "text": args.prompt},
        )
        turn_id = res.get("turn_id")
        log(f"[A] prompt admitted status={res.get('status')} turn={turn_id}")

    deadline = time.time() + 120
    while True:
        left = deadline - time.time()
        if left <= 0:
            raise TimeoutError("client event loop timed out")
        event = rpc.next_event(args.session, left)
        events.append(event)
        kind = event["kind"]
        data = event.get("data", {})
        if kind == "turn_started":
            turn_id = data.get("turn_id")
            log(f"[{args.role}] event turn_started {turn_id}")
        elif kind == "tool_started":
            log(f"[{args.role}] event tool_started {data.get('tool')} args={data.get('args_preview', '')[:80]}")
        elif kind == "tool_completed":
            log(f"[{args.role}] event tool_completed {data.get('tool')} ok={data.get('ok')}")
        elif kind == "approval_requested":
            req = data["request"]
            log(f"[{args.role}] approval_requested {req.get('id')} tool={req.get('payload', {}).get('tool')}")
            if args.role == "B":
                approvals.append(req)
                reply = rpc.call(
                    "approval/reply",
                    {
                        "session_id": args.session,
                        "request_id": req["id"],
                        "decision": "approve",
                    },
                )
                log(f"[B] approval sent {req.get('id')} -> {reply.get('decision')}")
        elif kind == "approval_resolved":
            log(f"[{args.role}] event approval_resolved {data.get('request_id')} {data.get('decision')}")
        elif kind == "assistant_message":
            assistant = data.get("text")
            log(f"[{args.role}] event assistant_message {assistant}")
        elif kind in ("turn_completed", "turn_failed", "turn_cancelled"):
            log(f"[{args.role}] event {kind} {data.get('turn_id')}")
            if kind == "turn_completed" and (turn_id is None or data.get("turn_id") == turn_id):
                break
            if kind != "turn_completed":
                raise RuntimeError(f"turn ended as {kind}: {data}")

    summary = {
        "role": args.role,
        "turn_id": turn_id,
        "assistant": assistant,
        "approvals": [req.get("id") for req in approvals],
        "approved_tools": [req.get("payload", {}).get("tool") for req in approvals],
        "events": events,
    }
    with open(args.out, "w") as fh:
        json.dump(summary, fh)
    log(f"CLIENT_{args.role}_DONE assistant={assistant} events={len(events)} approvals={len(approvals)}")


if __name__ == "__main__":
    main()
'''


def wait_for_file(path: pathlib.Path, timeout: float = 60.0) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if path.exists():
            return
        time.sleep(0.1)
    raise TimeoutError(f"client did not finish: {path}")


def tmux(*args: str) -> str:
    result = subprocess.run(["tmux", *args], capture_output=True, text=True)
    if result.returncode != 0:
        raise RuntimeError(f"tmux {' '.join(args)} failed: {result.stderr}")
    return result.stdout


def event_signature(event: dict) -> tuple:
    kind = event.get("kind")
    data = event.get("data") or {}
    return (
        kind,
        data.get("tool"),
        data.get("ok"),
        data.get("turn_id"),
        data.get("text"),
        data.get("request", {}).get("payload", {}).get("tool")
        if isinstance(data.get("request"), dict)
        else None,
    )


def run_tmux_demo() -> None:
    aish = base.find_aish_binary()
    root = pathlib.Path(tempfile.mkdtemp(prefix="aish-tmux-multi-"))
    os.chmod(root, 0o700)
    tmux_name = f"aish-agent-e2e-{os.getpid()}"
    daemon = None
    log_file = None
    try:
        run_dir = root / "run"
        socket_dir = run_dir / "aish"
        data_dir = root / "data"
        config_dir = root / "config" / "aish"
        work_dir = root / "work"
        out_dir = root / "client-out"
        for directory in (run_dir, socket_dir, data_dir, config_dir, work_dir, out_dir):
            directory.mkdir(parents=True, exist_ok=True)
        os.chmod(run_dir, 0o700)
        os.chmod(socket_dir, 0o700)

        base.REQUEST_COUNT = 0
        base.REQUEST_BODIES.clear()
        provider = ThreadingHTTPServer(("127.0.0.1", 0), base.MockProvider)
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
        for key in ("AISH_AGENT_ENABLED", "AISH_AGENT_SOCKET", "BRAVE_API_KEY", "TAVILY_API_KEY"):
            env.pop(key, None)

        socket_path = socket_dir / "agent.sock"
        log_path = root / "daemon.log"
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
        base.wait_for_daemon(socket_path, daemon)

        seed = base.RpcClient(socket_path)
        seed.initialize()
        session = seed.call("session/create", {"cwd": str(work_dir), "model": "demo-model"})
        session_id = session["id"]
        seed.close()

        client_script = root / "third_party_client.py"
        client_script.write_text(CLIENT_SCRIPT)
        ready_file = out_dir / "b.ready"
        a_out = out_dir / "a.json"
        b_out = out_dir / "b.json"

        def client_command(role: str, out: pathlib.Path) -> str:
            return " ".join(
                [
                    shlex.quote(sys.executable),
                    shlex.quote(str(client_script)),
                    "--role",
                    role,
                    "--socket",
                    shlex.quote(str(socket_path)),
                    "--session",
                    shlex.quote(session_id),
                    "--out",
                    shlex.quote(str(out)),
                    "--ready",
                    shlex.quote(str(ready_file)),
                    "--prompt",
                    shlex.quote("tool demo via tmux multi-client"),
                ]
            )

        # Keep the tmux server alive and preserve finished panes for capture.
        tmux(
            "new-session",
            "-d",
            "-s",
            tmux_name,
            "-x",
            "200",
            "-y",
            "50",
            "-n",
            "keepalive",
            "-c",
            str(root),
            "sleep 300",
        )
        tmux("set-option", "-w", "-t", f"{tmux_name}:keepalive", "remain-on-exit", "on")
        # Create both independent tmux clients in separate windows.
        tmux(
            "new-window",
            "-t",
            tmux_name,
            "-n",
            "client-b",
            "-c",
            str(root),
            client_command("B", b_out),
        )
        tmux("set-option", "-w", "-t", f"{tmux_name}:client-b", "remain-on-exit", "on")
        tmux(
            "new-window",
            "-t",
            tmux_name,
            "-n",
            "client-a",
            "-c",
            str(root),
            client_command("A", a_out),
        )
        tmux("set-option", "-w", "-t", f"{tmux_name}:client-a", "remain-on-exit", "on")

        wait_for_file(ready_file, 30)
        wait_for_file(a_out, 120)
        wait_for_file(b_out, 30)

        summary_a = json.loads(a_out.read_text())
        summary_b = json.loads(b_out.read_text())

        pane_a = tmux("capture-pane", "-p", "-t", f"{tmux_name}:client-a")
        pane_b = tmux("capture-pane", "-p", "-t", f"{tmux_name}:client-b")
        print("--- tmux client-b pane ---")
        print("\n".join(pane_b.splitlines()[-25:]))
        print("--- tmux client-a pane ---")
        print("\n".join(pane_a.splitlines()[-25:]))

        assert "CLIENT_A_DONE" in pane_a, pane_a
        assert "CLIENT_B_DONE" in pane_b, pane_b
        assert summary_a["assistant"] == "ALL_TOOLS_OK", summary_a
        assert summary_b["assistant"] == "ALL_TOOLS_OK", summary_b
        assert summary_a["turn_id"] == summary_b["turn_id"]
        assert summary_a["approvals"] == [], "prompter client must not answer approvals"
        assert summary_b["approvals"], "approver client must answer approvals"

        events_a = summary_a["events"]
        events_b = summary_b["events"]
        assert [event_signature(e) for e in events_a] == [
            event_signature(e) for e in events_b
        ], "both clients must see the same ordered event stream"

        completed = [
            event["data"]
            for event in events_a
            if event["kind"] == "tool_completed"
        ]
        assert len(completed) == len(base.TOOL_SCRIPT), len(completed)
        assert all(item.get("ok") is True for item in completed), completed
        completed_tools = [item["tool"] for item in completed]
        expected_tools = {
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
        }
        assert set(completed_tools) == expected_tools, completed_tools
        assert completed_tools.count("memory") == 2
        previews = {item["tool"]: item.get("output_preview", "") for item in completed}
        assert "alpha" in previews["read_file"], previews
        assert "bash-ok" in previews["bash"], previews
        assert "python-ok" in previews["python_exec"], previews
        assert "Aish Demo Search" in previews["WebSearch"], previews
        assert "WEBFETCH_SECONDARY_ANSWER" in previews["WebFetch"], previews
        assert "third-party-tool-demo-memory" in previews["memory"], previews
        assert (work_dir / "demo.txt").read_text() == "alpha\nbeta\n"
        assert set(summary_b["approved_tools"]) >= {"python_exec", "memory", "WebFetch"}, summary_b
        print(
            "TMUX_MULTI_CLIENT_E2E_OK:",
            "clients=2",
            f"tool_calls={len(completed)}",
            f"approvals={len(summary_b['approvals'])}",
            "tools=" + ",".join(completed_tools),
        )
    finally:
        subprocess.run(["tmux", "kill-session", "-t", tmux_name], capture_output=True)
        if daemon is not None:
            try:
                daemon.terminate()
                daemon.wait(timeout=3)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                try:
                    daemon.kill()
                except ProcessLookupError:
                    pass
        if log_file is not None:
            log_file.close()
        if "provider" in locals():
            provider.shutdown()
            provider.server_close()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    try:
        run_tmux_demo()
    except Exception as error:
        print(f"TMUX_MULTI_CLIENT_E2E_FAILED: {error}", file=sys.stderr)
        # Keep tmux panes available on failure for inspection.
        raise
