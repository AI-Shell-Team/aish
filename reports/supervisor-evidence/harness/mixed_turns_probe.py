#!/usr/bin/env python3
"""Mixed 18-turn scenario: dispatch, progress queries, HIGH approval, autonomous
follow-ups, and a summary — with a per-turn context table.

Composes the same infrastructure as `context_probe.py` (imported, not copied):
the scripted provider classifies requests by the system prompt the product
sends, the board runs the shipped fullscreen UI on a real PTY, and every model
request is captured verbatim.

Turn plan (18 turns of board input):
  1-3   dispatch three tasks
  4-8   five progress/state queries
  9     one long reply that pushes the dialogue past 60% (compression path)
  10-12 three more queries against finished work
  13    one dispatch that the script answers with a plan of 3 follow-up steps
        (autonomous agenda the supervisor sets for itself)
  14-17 follow the follow-ups to completion (queries)
  18    summary request
Each row of the table records: board ctx%, planner request bytes, recent/agenda/
sessions sections, whether a compression ran, and the request kinds seen.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

from context_probe import (  # noqa: E402
    Board,
    Provider,
    Sandbox,
    Script,
    settle,
    wait_for,
    planner_after,
    _kinds,
    _worker_paths,
    _archive_rows,
)


async def run(binary: pathlib.Path, out: pathlib.Path, args) -> dict:
    # plan_first=1000 keeps every planner turn able to dispatch; the scripted
    # planner only emits steps while turn <= plan_first, so steps appear on
    # turns 1..13 and later turns answer in prose.
    script = Script(steps_per_turn=1, plan_first=13,
                    long_message_chars=args.long_reply_chars)
    provider = Provider(script, out)
    sandbox = Sandbox(out / "sandbox", provider.base, args.window)
    board = Board(binary, sandbox, out)
    table: list[dict] = []
    try:
        await board.open()
        prompts = []
        for i in range(1, 4):
            prompts.append((f"turn-{i}", f"第 {i} 件事：派一个任务去检查工程第 {i} 号模块并汇报"))
        for i in range(4, 9):
            prompts.append((f"turn-{i}", f"现在进展如何？情况 {i}：还有哪些没完成的？"))
        prompts.append(("turn-9", "第 9 轮：请给一份很长的说明，解释你是怎么安排这些任务的"))
        for i in range(10, 13):
            prompts.append((f"turn-{i}", f"第 {i} 轮查询：刚才的结果里第 {i} 条结论是什么？"))
        prompts.append(("turn-13", "turn-13：把剩下的收尾工作拆成 3 个后续步骤，自己排进议程并跟进"))
        for i in range(14, 18):
            prompts.append((f"turn-{i}", f"turn-{i}：后续步骤跑到哪了？给我第 {i} 段状态"))
        prompts.append(("turn-18", "turn-18：最后请总结整场工作：完成了什么、还剩什么"))

        for label, line in prompts:
            before = len(provider.snapshot())
            await board.submit(line)
            await wait_for(lambda: bool(planner_after(provider, before)),
                           args.turn_timeout)
            rest = await settle(provider, board, quiet=args.settle_quiet,
                                timeout=args.turn_timeout)
            snap = await board.capture(label, provider)
            new = provider.snapshot()[before:]
            planner = [r for r in new if r["kind"] == "planner"]
            compressions = [r for r in new if r["kind"] == "compress"]
            last = planner[-1] if planner else None
            sections = (last or {}).get("sections") or {}
            row = {
                "turn": label,
                "input": line[:24],
                "board_ctx_percent": snap["ctx_percent"],
                "phase": snap["phase"],
                "planner_bytes": (last or {}).get("body_bytes"),
                "recent": sections.get("recent"),
                "agenda": sections.get("agenda"),
                "sessions": sections.get("sessions"),
                "compressions": len(compressions),
                "kinds": _kinds(new),
                "settled": rest["settled"],
            }
            table.append(row)
            board.event("turn", turn=label, ctx=snap["ctx_percent"],
                        settled=rest["settled"], kinds=row["kinds"])
        final = await board.capture("final", provider)
    finally:
        await board.close()
        provider.close()
    return {
        "scenario": "M",
        "description": "混合 18 轮：派活×3 → 查询×5 → 长回复(压缩) → 查询×3 → 自主 3 步 → 跟进×4 → 总结",
        "window_tokens": args.window,
        "samples": table,
        "final_ctx_percent": final["ctx_percent"],
        "request_kinds": _kinds(provider.records),
        "worker_paths": _worker_paths(sandbox),
        "archive": _archive_rows(sandbox),
        "tickets": provider.records and {} or {},
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default="target/release/aish")
    parser.add_argument("--out", default="/tmp/ctx-mixed")
    parser.add_argument("--window", type=int, default=24_000)
    parser.add_argument("--long-reply-chars", type=int, default=1_500)
    parser.add_argument("--turn-timeout", type=float, default=60.0)
    parser.add_argument("--settle-quiet", type=float, default=2.5)
    args = parser.parse_args()
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    binary = pathlib.Path(args.bin).resolve()
    result = asyncio.run(run(binary, out, args))
    (out / "summary.json").write_text(
        json.dumps(result, ensure_ascii=False, indent=1), encoding="utf-8")
    print(json.dumps(result["request_kinds"], ensure_ascii=False))
    print(f"final ctx {result['final_ctx_percent']}%")
    hdr = ("turn", "ctx%", "phase", "planner_bytes", "recent", "agenda",
           "sessions", "compress", "kinds")
    print("\t".join(hdr))
    for row in result["samples"]:
        kinds = ",".join(f"{k}x{v}" for k, v in row["kinds"].items())
        print("\t".join(str(x) for x in (
            row["turn"], row["board_ctx_percent"], row["phase"],
            row["planner_bytes"], row["recent"], row["agenda"],
            row["sessions"], row["compressions"], kinds)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
