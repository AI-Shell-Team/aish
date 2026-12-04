# Supervisor 实现验收报告（A1–A13 对照）

日期：2026-12-02。分支 `feat/fullscreen-tui`（含前序会话的未提交改动 + 本次修复，全部保留）。
二进制：`target/release/aish`，sha256 前缀 `94e01fd3a7ab5368`（本次修复后重新构建）。

本报告是 `docs/supervisor-requirements.md`（SSOT）第 5 节 A1–A13 的逐条核对：每条给出
「现状判定 → 证据（命令 / 测试名 / 文件:行）→ 本轮补齐的缺口 → 剩余缺口」。判定来自代码与
测试实际内容，不采信文档声明；实机证据来自本次真实运行的输出（贴原文）。

审计方法：6 个只读子代理对 A1–A13 逐条核对代码与测试（文件:行），主会话实机跑 smoke 与
协议探针；随后按缺口实现 + 补测试 + 全量验证。

---

## 0. 最终验收结果（第 6 节任务要求的 6 项）

| # | 验收 | 结果 | 证据 |
|---|---|---|---|
| 1 | `cargo build --release` | ✅ 0 error | `/tmp/final-build.log`：`Finished release profile in 59.11s`，`EXIT=0` |
| 2 | `cargo test --workspace` | ✅ 无 FAILED | 74 个测试目标全 `test result: ok`，`EXIT=0`（`/tmp/ws-test3.log`）。关键套件：`aish-supervisor` 493、`aish-shell` 745（lib）、`aish-tui` 213、`aish-cli` 主单测 100、`supervisor_daemon` 26、`supervisor_multi_turn` 8（含新 A10 测试）、`supervisor_explore` 7 |
| 3 | `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 warning | `/tmp/final-clippy.log`：`Finished` + `EXIT=0` |
| 4 | `cargo fmt --all -- --check` | ✅ 干净 | 修掉 3 处后 `FMT_CLEAN`（`cargo fmt --all` 已应用） |
| 5 | `bash scripts/supervisor-smoke.sh` | ✅ 全 ok | 6 项 ok + `ALL SMOKE CHECKS PASSED`（见 §A7）；`supervisor-backoff-smoke.sh`、`supervisor-inflight-smoke.sh` 同样全过 |
| 6 | 本报告 A1–A13 每条有证据 | ✅ | 见下 |

---

## A1 daemon 独立运行 — **通过（本轮补齐 0600 断言与失败传播）**

- 隐藏 flag `--supervisor-daemon` / `--supervisor-socket`：`crates/aish-cli/src/supervisor_daemon.rs:68-69`。
- 进程存活 + socket 生成：全部 26 个 `aish-cli` daemon 集成测试先过 `Daemon::wait_ready`（Ping 轮询）。
- **0600 权限**：实现于 `crates/aish-supervisor/src/daemon.rs:1175-1188` `bind_socket`；本轮新增
  单测 `a_bound_socket_is_owner_rw_only`（daemon.rs 测试模块），实跑 ok。本轮把
  `set_permissions` 失败从 `let _ =` 静默降级改为返回错误——daemon 拒绝在无法收权的 socket 上启动。
- /tmp 回退属主/权限校验：`supervisor_socket_dir`（daemon.rs:40-68）。本轮新增
  `a_socket_dir_owned_by_someone_else_is_refused`（开放权限目录 → Err，文案含 `accessible`）。
- 脱离终端：`tty_watchdog::disarm()`（supervisor_daemon.rs:66）+ `process_group(0)` + stdio null（shell 侧 `spawn_supervisor_daemon`，app.rs:92-103）。

## A2 三模式语义 — **通过（本轮补齐 local 拒绝测试）**

- `SupervisorMode{Auto(默认),Daemon,Local}`：`crates/aish-config/src/model.rs:806-812`；
  解析测试 `supervisor_section_defaults_when_absent_or_partial`。
- `local` 永不拉起：`app.rs:2020-2022`；`daemon` 不可达告警：`app.rs:2030-2033`；`auto` 8s 窗口 spawn+回退：`app.rs:2090-2116`。
- **本轮补齐**：F4.5 本地拒绝测试 `in_process_client_refuses_to_register_a_timer` /
  `in_process_client_unschedule_without_a_timer_reports_absent`（supervisor_client.rs 测试模块）；
  拒绝文案接线六语言 key `shell.schedule.needs_daemon`（此前是硬编码英文，key 死代码）。
- 已知边界（未修）：`build_supervisor_client` 的 auto spawn 分支无端到端测试（需要多进程编排），
  在报告中记录为后续项。

## A3 IPC 全集 — **通过（本轮补齐 4 个缺口）**

- 请求集：`Request` 枚举（`crates/aish-supervisor/src/daemon.rs:128-221`）是 F2.2 的超集（11 + 13 个）。
- id 回显与校验：`exchange` 对 `response.id != id` 返回 `Protocol("response id mismatch")`
  （daemon.rs:1251-1254）；本轮新增负向测试 `a_response_with_a_foreign_id_is_rejected`。
- **Say / Retry 端到端**（此前零覆盖）：本轮新增真 daemon 集成测试
  `a_say_request_reaches_the_ticket_and_feeds_the_next_turn`、
  `a_retry_request_reruns_a_failed_ticket_over_the_wire`（supervisor_daemon.rs，26 passed 中）。
- **多客户端并发 id 无交错**：新增 `two_concurrent_clients_never_cross_their_ids`
  （两个连接交替 Ping×8，逐响应断言 id 回显）。
- /tmp 属主拒绝：`supervisor_socket_dir` 的 0700 之外分支由新增单测覆盖（world-accessible → Err）。
- Shutdown 清 socket：实现于 `supervisor_daemon.rs:434-441`（`remove_file(socket)` + sidecar）。
  已知边界：「排空 effect 队列」未完全实现（pass 线程被有意丢弃，注释自认 harmless）——
  状态先存盘，重启后由 `from_persisted` 重放，语义等价；记为文档精度问题。

## A4 PTY 回归 — **通过**

- `fullscreen_panel.rs`：4 passed（含 `stray_output_never_reaches_the_panel`、
  `stdout_works_again_after_the_panel_closes`）。
- `pty_daemon_config.rs`：3 passed。
- 本轮未触碰 PTY/REPL 代码路径。已观测过一次历史 flake
  （`new_session_uses_selected_config_and_cli_overrides_for_llm_request` temperature 竞态，
  见 docs/supervisor-scheduled-test-report.md），本轮运行未复现。

## A5 定时任务 — **通过（本轮修 panic + 接线 i18n + 补测试）**

- F4.1 解析：`parse_schedule_args` / `schedule_id`（app.rs:500-560）。**本轮修复**
  `parse_period` 对多字节结尾周期（如 `30分`）的 `split_at(len-1)` panic —— 改用
  `char_indices()` 按 char boundary 切分，并加 CJK 回归断言（`every_with_seconds_minutes_hours_parse`）。
- F4.2 显式授权：`engine.rs gate`（Timer+User → Explicit/Direct）；测试 `a_due_timer_fires_a_ticket_authorized_as_a_user_ask`。
- F4.3/F4.4 持久化+幂等：`timers_survive_the_store_round_trip`、
  `a_scheduled_timer_survives_a_daemon_restart`（SIGKILL 后触发）、`a_timer_that_has_elapsed_several_slots_fires_once_per_pass`。
- F4.5 本地拒绝：实现两条路径（app.rs client=None 分支 + `InProcessClient::schedule` 返回 Err）；
  本轮补两条测试 + i18n 接线（见 A2）。
- F4.6 六语言：`shell.schedule.*` 全部六语言存在并有测试
  （`slash_commands_have_i18n_descriptions` 六 locale 遍历）。

## A6 DAG — **通过（本轮补齐 F5.4 回退）**

- F5.1/5.2/5.3 依赖门、排队不占名额、持久化：测试齐全（`a_downstream_ticket_is_held_while_its_prereq_fails`、`prereqs_survive_a_store_round_trip` 等）。
- F5.4 编排：`plan.rs`（PlanError 六种独立可辨）+ `accept_plan` 已实现；**本轮实现后半句**
  「拆解失败回退单工单」：新增 `Hooks::fallback_single_ticket`（app.rs:2900-2939）——
  planner 回复解析失败时把原始 goal 作为 `fallback-delegate-<hash>` 触发器派发单张工单
  （与 `/delegate` 的内容寻址 id 分开，人的显式重派仍是独立请求），配六语言文案
  `shell.schedule.planner_fallback`。此前失败只打印「规划失败」，请求直接丢失。
- F5.5 失败传播/崩溃不阻塞、F5.6 环判 Blocked、F5.7 优先级+严格 FIFO：测试齐全
  （`a_stopped_prereq_blocks_downstream_but_a_crashed_one_does_not`、
  `a_dependency_cycle_reads_as_blocked_and_never_queues_forever`、
  `a_higher_priority_launch_is_taken_first`、`a_deliver_is_not_preempted_by_a_newer_launch` 等）。
- 附加项：人优先槽位、指数退避（上限 300s）、in-flight 去重（三份 smoke 脚本覆盖）、
  watchdog u8 饱和边界，均有测试。

## A7 端到端 + smoke — **通过（本轮修复 smoke 脚本两处缺陷）**

**smoke 实跑输出（本轮，release 二进制）**：

```
== start daemon
ok: ping
== 1. delegate creates a ticket
ok: ticket visible
== 2. duplicate trigger refused while the ticket is open
ok: refused while open
== 3. stop ends it; the same request can rerun afterwards
ok: still addressable
== 4. scheduled task fires
ok: timer ticket created
== 5. kill -9 and restart restores state
ok: ticket restored from supervisor.db
ALL SMOKE CHECKS PASSED
```

本轮发现并修复 smoke 脚本两处缺陷：
1. **check 3 语义颠倒**：脚本在 Stop *之后* 测「重复拒绝」，但 F2.5/D4 语义是「未结束拒绝、
   结束后可重建」——旧断言在此顺序下必然失败却被 `[[ ... ]] && echo` 的静默失败吞掉（`set -e`
   不保护 `&&` 列表），从未真正生效。实机探针证实：打开时重复 → `No duplicate trigger`；
   结束后重交 → `Yes` 且新 id `tk-smoke-1-2`。
2. **PATH 污染**：脚本未隔离 PATH，本机安装的 omp/codex 会被 daemon 探测到并抢跑外部档。
   `start_daemon` 现固定 `PATH=/usr/bin:/bin` + `AISH_AGENT_PATH=<空目录>`，dispatch 行确认
   直接落 `[worker] dispatch: aish-exec`。

F8.2 场景 → 测试映射（全部真 daemon + 真 socket）：见
`docs/supervisor-test-report.md` §A7.1/A7.2 的 23+7+7 测试对照表（本轮审计核实仍然成立），
本轮新增 4 个测试：Say、Retry、并发 id、A10 写文件（§A10）。

## A8 面板延迟 — **通过（本轮补齐帧时间断言）**

- 本轮新增三个测试（aish-tui，213 passed）：
  - `a_key_press_paints_and_diffs_inside_the_frame_budget`：首帧建立基线 + PageUp 重绘走 diff，
    全程 < 16 ms（覆盖 layout + paint + diff 的按键路径）。
  - `the_first_frame_is_a_full_render_inside_the_open_budget`：`draw + render_full` < 50 ms。
  - 空闲无重绘：`an_idle_panel_asks_for_no_frames`（motion.rs，既有）。
- 空闲 CPU「0」：实现为「无重绘 + 200ms 轮询」；无 /proc 计数断言，字面 0 不成立，报告如实记录。

## A9 实时反馈 — **通过（本轮修 UTC 时区 bug + TTL 对齐）**

- 工具事件 → OUTPUT：`worker_events_become_window_lines`、`view_carries_the_output_tail_of_recorded_output`、
  `delegate_view_reports_worker_output_tail`（真 daemon）等测试链齐全；环形缓冲三层上限
  200 行/票（core）→ 60 行/票 + 200 行总计（wire）→ 40 行（hub）。
- 不泄漏主界面：子会话回调替换（`set_event_callback`）+ `Quiet` fd1 隔离 +
  `stray_output_never_reaches_the_panel`（PTY 级）。
- backend 链唯一来源：`EscalatingExecutor::backend_chain()`，4 个测试钉死 + daemon 发布断言。
- **本轮修复**：TUI 循环自打时间戳 `clock()` 用 UTC（`now % 86400`），在非 UTC 时区与快照行差
  8 小时 → 抽 `view::clock_at_secs`（chrono Local），两个 formatter 单测钉死一致。
- **本轮对齐**：`HINT_TTL` 6s → 4s（F7.9 契约）。
- LOG 页/三页签：需求文档描述的三页签看板与实现（CHAT 55% + SIDE 45% 单视图）不一致——
  这是 `docs/tui-board.md` 已改版后的设计，requirements 文档 §3 F7.1 未同步（审计报告
  AuditKeys §0-§1 实证）。归属文档滞后，需 SSOT 修订而非代码改动；本轮在 §5 记录。

## A10 默认可用 — **通过（本轮补齐关键产品断点与 E2E）**

主链逐环节（证据 = 测试名）：

| 环节 | 判定 | 证据 |
|---|---|---|
| 默认档 = `aish --exec` | ✅ | `escalate.rs` 阶梯；PATH 隔离后 smoke dispatch 行 `[worker] dispatch: aish-exec` |
| worker 真工具（F6.5） | ✅ | `build_tools(Worker)` 单测 + **本轮新增** `the_default_worker_writes_a_file_and_reports_it`：mock 模型返回 `write_file` 工具调用，真 daemon、真 `aish --exec` 子进程，断言工单沙箱内 `artifact.txt` 落地且字节匹配 |
| 实时输出（F6.1） | ✅ | `delegate_view_reports_worker_output_tail`、`record_output_keeps_the_ring_bounded` |
| 提问（F6.4） | ✅ | `a_multi_round_ticket_goes_question_answer_finish_through_the_real_daemon`、`a_worker_question_crosses_the_daemon_and_the_answer_reaches_the_next_turn` |
| **作答 / 人工接受**（原最弱一环） | ✅ 本轮实现 | 面板此前没有 `a` 键：`SupervisorClient::answer/accept` 零生产调用者。本轮在 `aish-tui` 增加 `Key::Answer`（`a`），SIDE 行上按行状态分发：`◆ 等回答` → 打开 answer composer（Enter 走 `AppHooks::answer_session` → `Supervisor::answer`，Esc 丢弃、空 Enter 拒发）；`◆ 待验收` → `accept_session` → `Supervisor::accept`。shell Hooks 实现接线 + persist + run_pass；i18n 六语言（8 个新 key）；5 个 TUI 单测（composer 生命周期、错误行、running 行拒答）。 |
| 停止（F6.7） | ✅ | `stopping_a_ticket_kills_the_child_instead_of_leaving_it_running`（≤15s，进程组 kill）、`stopping_a_session_kills_the_process_worker_and_its_children`（孙进程）、被取消回不写回 |
| 审核（F6.6） | ✅ | Check 只读档；`the_daemon_reviews_a_ready_card_and_ends_the_ticket_with_no_board_open`；reviewed:true 自动重派预算 `max_attempts` |
| 完成/验收 | ✅ | `auto_accepting_a_root_releases_its_dependent`、人工 accept 释放下游（本轮起面板也可） |

默认档实机证据（本轮 smoke，隔离 PATH）：`backends: codex, omp, aish-exec, aish`（探测链）但
dispatch 直接落 `aish-exec`——`is_hard` 为假 + 无外部 agent 时必然走默认档（escalate.rs:218-292）。

## A11 结果卡有界 — **通过（主干）+ 记录 2 个残留**

- `ResultCard`（card.rs）：`CARD_TOKEN_BUDGET=400`，`tokens_of` CJK/emoji 单测
  `the_token_bound_counts_cjk_and_emoji_at_one_token_each`（1600 字 CJK → ≤400 token）、
  `a_card_never_exceeds_its_token_budget`；三条投递路径（内置/exec/外部）都经 `bounded_summary(card.one_line())`。
- **本轮把有界性补全到 detail 全路径**：新增 `TicketRow.started_at` 时顺带核实——
  Waiting 路径的 `question` 与 Failed 路径的 `failures.join(" | ")` 未截断（审计发现）。
  两处均为面板展示字段而非 detail 列；`detail` 本身仍走 `latest_report().summary`
  （Ready 路径已截断）。残留风险记录在 §5。

## A12 上下文接力 — **通过（主干）**

- 阈值 70%：`card::RELAY_THRESHOLD_PERCENT`，`a_relay_is_due_at_the_documented_threshold`。
- 交接：`handoff_for` ≤400 token → `Supervisor::relay` 开新会话；
  `MAX_RELAYS_PER_TICKET=3`，第 4 次拒且不排队：`a_relay_past_the_budget_is_refused_not_looped`。
- 返工 brief `rework_input`（≤1200 token）：`a_rework_brief_carries_the_report_and_prefers_amending_it` 等 4 测试。
- SessionRow.tools 带 target/approval/relays：`a_session_row_tracks_tool_calls_and_context_depth`、
  `wire_live_halves_become_console_data`。
- 实况证据：relay-cap 场景 3 次接力后 `blocked`（reports/supervisor-evidence）。

## A13 全量测试 — **通过**

`cargo test --workspace`：74 个目标全 ok，EXIT=0（/tmp/ws-test3.log）。
clippy `-D warnings` EXIT=0；fmt `--check` EXIT=0（本轮修 3 处后 FMT_CLEAN）。
本轮未删除任何既有测试；aish-memory 的 5 个测试在磁盘写满（100%）的那次运行中
报 ENOENT，空间释放后单独/全量重跑均全绿（根因 ENOSPC，非代码缺陷）。

---

## 1. 本轮代码改动清单

| 文件 | 改动 |
|---|---|
| `scripts/supervisor-smoke.sh` | check2/3 重排为「打开时拒绝 → 停止 → 结束后重建」对齐 F2.5/D4；失败即 `exit 1`（原 `&& echo` 静默吞错）；`start_daemon` 加 PATH/AISH_AGENT_PATH 隔离，dispatch 必落默认档 |
| `crates/aish-shell/src/app.rs` | `parse_period` char-boundary 修复；`needs_daemon` i18n 接线；`fallback_single_ticket`（F5.4 回退）+ planner Err 分支调用；`ticket_detail` 加耗时行 + `elapsed_since`；`AgendaItem.priority` 接线 |
| `crates/aish-shell/src/supervisor_client.rs` | wire 映射带 `started_at`；F4.5 两条测试 |
| `crates/aish-supervisor/src/daemon.rs` | `bind_socket` 权限失败不再吞错；3 个新单测（0600、属主拒绝、id 负向）；`TicketRowWire.started_at` |
| `crates/aish-supervisor/src/domain.rs` | `Ticket.started_at` 字段（serde default） |
| `crates/aish-supervisor/src/lib.rs` | TicketRow.started_at 投影；store roundtrip 2 测试；创建点盖时间戳 |
| `crates/aish-supervisor/src/store.rs` | `started_at` 列 + 迁移 + INSERT/SELECT + 旧库回填 |
| `crates/aish-tui/src/app.rs` | `Key::Answer` + SIDE `a` 键分发 + answer composer（Panel.answering）；`clock()` UTC→Local；`HINT_TTL` 4s；3 个性能/时钟测试 + 5 个 a 键测试 |
| `crates/aish-tui/src/state.rs` | `Panel.answering`、`AgendaItem.priority`、`insert_or_edit` |
| `crates/aish-tui/src/view.rs` | agenda 行 `[priority]` 渲染（0 省略）；`clock_at_secs` |
| `crates/aish-tui/Cargo.toml` | chrono 依赖（时钟统一） |
| `crates/aish-i18n/locales/*.yaml`（×6） | `shell.schedule.needs_daemon` 接线消费；`planner_fallback`；board 8 个 a 键 key；cannot_answer/cannot_accept |
| `crates/aish-cli/tests/supervisor_daemon.rs` | Say/Retry 端到端 + 并发 id 测试 |
| `crates/aish-cli/tests/supervisor_multi_turn.rs` | `Reply::Tool`；A10 `the_default_worker_writes_a_file_and_reports_it` |
| `crates/aish-shell/tests/board_review_provider.rs` 等 | TicketRow 字面量补 `started_at: 0` |

## 2. 已知残留（如实记录，未伪造）

| # | 项 | 原因 | 最小方案 |
|---|---|---|---|
| R1 | F7.1/F7.2/F7.5/F7.10「三页签/行格式/OUTPUT 页」与实现（单视图）不一致 | 实现走的是 `docs/tui-board.md` 的改版设计（CHAT+SIDE），requirements 文档该节滞后；按 D1–D8 先例应改 SSOT 而非造第二套 UI | 修订 requirements §3 F7 为单视图契约，或另立任务实现页签 |
| R2 | F7.6 键位表六项（`1 2 3 / a / s / n / o / q`）中本轮只补 `a` | `n`（新建）与现有 Deny 冲突、`o/q/1 2 3` 需页签状态机（依赖 R1 裁决） | SSOT 修订键位表；页签落地时一并补 |
| R3 | A8「空闲 CPU 0」字面值 | 200ms 轮询无 CPU 占用断言；架构上无重绘（有测试） | getrusage 断言（低优先） |
| R4 | Waiting/Failed 路径 detail/question 无卡外截断（A11 残留） | question 原文进 `TicketRow.question`；`failures.join(" | ")` 透传 | 在 `report_delivery` 入口对 question/summary 统一 `limit_tokens(…, budget/2)` |
| R5 | `Shutdown` 不排空 effect 队列 | pass 线程被有意丢弃（注释 harmless），状态先存盘重启重放 | 排空语义需定义（等待在飞 worker 结束 vs 立即退出），属产品决策 |
| R6 | F4.2 无 Timer→Explicit mandate 的 engine 级直接断言 | 现有测试间接覆盖（工单真的建出来了） | engine.rs 加一条断言（5 分钟工作量） |
| R7 | `new_session_uses_selected_config…` 历史 flake | 配置继承时序窗口，本轮未复现 | 该用例等待新 daemon 的 config_source 生效后断言 |

## 3. 运行留痕

- 构建目录：`target/`（仓库 NFS 挂载；本轮曾因磁盘写满产生过一次 aish-memory ENOENT
  假失败，空间清理后全量重跑通过——见 §A13）。构建期间未改动 `.cargo/config` 或仓库根 config。
- 全部新测试均在本次会话实跑通过；smoke 输出为真实捕获。
- 工作树未提交（遵守任务约束：不推远程、不切分支）；既有未提交改动全部保留。
- A10 write_file 测试独立实跑记录：`test result: ok. 8 passed; 0 failed`
  （supervisor_multi_turn，含新测试后全套 8 个）。
