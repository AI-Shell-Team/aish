# Supervisor 指挥台定时实机测试报告

日期：2026-12-02。分支 `feat/fullscreen-tui`（含用户未提交改动，本报告的修复是在其上追加的）。
二进制：`target/release/aish`，sha256 `f034ea4d…`（修复前）→ 修复后重新构建（见 §8）。

## 0. 环境与可复制命令

```bash
cd /home/xzx/nfs/xzx/github/aish
cargo build --release                       # 验收项 1：退出码 0

# 单元 + 集成测试（验收项 3）
cargo test -p aish-cli --test supervisor_daemon --test supervisor_multi_turn \
    --test supervisor_explore --test fullscreen_panel
cargo test -p aish-supervisor               # 477 passed
cargo test -p aish-supervisor-exec
cargo test -p aish-shell --lib board_review board_brain

# 实机探针（真实 daemon / 真实 PTY / loopback mock provider，隔离 XDG sandbox）
.venv/bin/python reports/supervisor-evidence/scenario-20261201/ipc_lifecycle_probe.py
.venv/bin/python reports/supervisor-evidence/scenario-20261201/approval-harness.py \
    --binary target/release/aish
.venv/bin/python reports/supervisor-evidence/scenario1_hub_detail.py     # Agent Hub
.venv/bin/python reports/supervisor-evidence/scenario2_approval_auto.py  # AUTO+undo
.venv/bin/python reports/supervisor-evidence/scenario3_session_crud.py   # 会话 CRUD
.venv/bin/python reports/supervisor-evidence/scenario5_watch_exception.py# 监视项
bash reports/supervisor-evidence/harness/final_context_run.sh \
    target/release/aish /tmp/ctx-run-1202 reports/supervisor-evidence/final-context-run-1202.md
.venv/bin/python reports/supervisor-evidence/harness/mixed_turns_probe.py \
    --bin target/release/aish --out /tmp/ctx-mixed           # 18 轮混合场景（本次新增）

# 上下文口径独立复算
.venv/bin/python reports/supervisor-evidence/harness/caliber_audit.py --run /tmp/ctx-run-1202
```

隔离方式：所有探针自带 `HOME`/`AISH_CONFIG_DIR`/五个 `XDG_*`/`AISH_SUPERVISOR_WORK_ROOT` 的
一次性 sandbox；模型替换为 127.0.0.1 loopback OpenAI 兼容脚本；`PATH` 固定为「二进制目录 +
系统路径」，外部 agent（omp）不可达，因此默认 worker 全部落在 `aish --exec` 档
（`supervisor.db` 的 `assignment.worker` 全为 `aish-exec`）。

## 1. 多会话（创建/查询/停止/删除/隔离）— PASS

| 检查 | 结果 | 证据 |
|---|---|---|
| CreateSession 铸 id（内容寻址 `tk-s-…`） | ✅ | `ipc_lifecycle_probe.log`：`CreateSession accepted and minted a session id — tk-s-ca5716e25d64` |
| Sessions/View.hub 同一 id 命名空间 | ✅ | `View.hub carries the same session (one id namespace)` |
| 第一回合跑真 worker 并留结构化结果卡 | ✅ | card `{'did': ['indexed the release notes'], 'artifacts': [...], 'acceptance': [], 'open_questions': []}`，工单目录 `work/tk-delegate-s1/artifact.txt` 实写 `BUILD-OK` |
| 完成即 `waiting`（待验收）；此时 resume 被拒 | ✅ | `ResumeSession refused while the card awaits review — it is finished and waiting for acceptance, not for a resume` |
| Accept 后 resume 保 id；running 可见 | ✅ | `ResumeSession accepted after Accept and keeps the id` |
| StopSession 中途停（≤12s，15s 回合内） | ✅ | `a stopped session leaves running promptly — {'lifecycle': 'idle', 'waited_s': 0.3}` |
| 停止≠删除：仍列出、可再 resume | ✅ | `a stopped session is still resumable` + 新卡 `finished after the stop` |
| DeleteSession 硬删：无墓碑、双重删除拒绝、删除后 resume/stop 均 `no such ticket` | ✅ | `deleting twice is a refusal — no such ticket: tk-s-ca5716e25d64` |
| 删除运行中的会话先取消回合，迟到的 worker 写不回已删行 | ✅ | `the cancelled worker did not write the deleted row back — []` |
| 删除跨重启持久（scenario3） | ✅ | `the deleted session is still gone after the daemon restarts`（30/30 checks passed） |
| 并发隔离：3 会话并存各自目录/ticket id、slot 释放 | ✅ | `finished_turns_release_their_slots_so_later_tickets_still_run`；`mixed_turns` 产生 13 个独立 `work/tk-plan-*` 目录 |

多会话隔离的另一证据：`supervisor_multi_turn::an_accepted_plan_runs_each_step_as_its_own_session` —— 计划 2 步带 `waiting_on` 边，根会话先跑、依赖会话不存在/空闲，答案释放依赖；重放计划创建 0 张新票。

## 2. 审批通道 — PASS（含 2 处与文档的偏差，见 §7）

| 检查 | 结果 | 证据 |
|---|---|---|
| MEDIUM+策略命中 → 审批卡进 CHAT，会话行 `waiting`+`approval` | ✅ | approval-harness：`card {risk: medium, state: pending, why: 'sandbox marker deletion (M-900…)'}`、`sessions_parked [{'state':'waiting','approval':'bash rm -f …'}]` |
| 拒绝 → 工具不执行（marker 未删）、worker 收到 denied 结果、二次 Decide 拒绝 | ✅ | `marker untouched (tool did not run): ok`；`decision d-8c5879aac245 was already answered` |
| 批准 → 执行（marker 被删） | ✅ | `marker deleted by the approved tool: ok` |
| LOW/MEDIUM 自动裁决进 AUTO 栏（批准+范围外拒绝各一条，含理由） | ✅ | scenario2：`{'state':'approved','why':'…needs a decision (M-WORK…)'}` 与 `{'state':'denied','why':'不在任务范围'}`（42/42 checks passed） |
| 60 秒撤销窗口（`AUTO_UNDO_WINDOW_SECS=60`，lib.rs:266） | ✅ | 单测 `auto_undoable(&id, raised+60)` true / `+61` false；实机 `u inside the 60 s window turns the automatic decision back into a question` |
| 撤销语义：原记录留作审计、另立 `au-undo-…` pending 卡、CHAT 出 `↶` 行；**不**取消会话、**不**回滚动作 | ✅（文档已改，见 §7-D1） | `{'id':'au-undo-d-0a316c7a972a', 'why':'undo of au-d-0a316c7a972a'}`；`undo re-asks, it does not roll the tool back (the approved rm stays run)`；二次 `u` 不重复提问 |
| HIGH 必须人工：所有 autonomy 档 `auto_verdict_with(High)=None`；judge 只看非 HIGH | ✅ | decision.rs:414-421 `if risk == RiskTier::High { return None }`；approval_gate.rs:99 `if risk != RiskTier::High` 才咨询 judge；单测 `high_risk_is_never_decided_automatically_whatever_the_scope` |
| 无人/超时一律拒绝：`await_decision` 超时→`Denied`；无 sink→ Denied；通道断连/超时→ Denied+cancel 子进程 | ✅ | lib.rs:2374-2406（注释 "A timeout answers Denied"）；单测 `awaiting_past_the_timeout_answers_denied`；worker_channel.rs:667-695 |
| 审批等待时长 = `stall_timeout`（默认 300s），stop 会唤醒等待者 | ✅ | supervisor_daemon.rs:129-136 `timeout: config.supervisor.stall_timeout()`；lib.rs:2380-2395 |
| 未决卡跨 SIGKILL 重启保留、重启后可裁决 | ✅ | `ask: pending card after SIGKILL + restart`（before/after 同 id 同 pending）；`ask: restored card denied, marker untouched: ok` |
| AUTO 撤销窗口跨重启仍有效 | ✅ | `"undoable_after_restart": ["au-d-15083da0e82c", "au-d-82e590dca0d2"]` |
| `watch?` 卡：批准才安装（origin=proposed）、拒绝不采样且被记住、卡上 spec=生效 spec | ✅ | supervisor_daemon.rs 测试 `a_proposed_watch_needs_approval_and_only_then_appears_in_view` + explore 套件 7 项；AuditApproval §5 matches |

**HIGH 的已知边界（未改，见 §8 未修项）**：aish-security 对 HIGH bash 命令直接 `Block`（不会产生审批卡，行为是拒绝而非提问）；工具自确认且无 SecurityDecision 时（write_file/edit_file 的不可回滚覆写）按 `risk_tier` 映射为 MEDIUM，在 `autonomy: auto` 下可能被自动批准——这是分级来源的问题，不是审批门的问题；`python_exec`/`undo_edit` 无 preflight，完全绕过审批通道（工具层缺陷）。

## 3. 自主任务编排（议程/依赖/优先级/后续派生）— PASS（2 处偏差见 §7）

| 检查 | 结果 | 证据 |
|---|---|---|
| planner 回复解析：steps ≤16、id/dep/环校验整批拒绝 | ✅ | board_brain.rs:134 `MAX_STEPS=16`、:809-833 各字段上限；`a_cyclic_plan_is_refused_before_it_reaches_the_board` |
| 议程项带 prereqs+priority 落库；派发按 (priority, 创建序) 排序 | ✅ | lib.rs:1602-1690 accept_plan；lib.rs:1206-1290 next_effect |
| 前置结果卡只喂下游首回合（`[dependency result: …]`，≤2000 字符，不重复消费） | ✅ | `a_plan_runs_step_by_step_and_the_dependent_sees_the_upstream_card`（prompt 含 'Completed prerequisite results'、<4000 字节） |
| 依赖被卡的行（dependency_held）复核跳过 | ✅ | board_review.rs:189-203 + 测试 `a_dependency_held_row_is_not_an_exception_to_review` |
| 完成卡 → 自主复核轮（无工具 completion）→ accept 结束工单 / 交回同会话 | ✅ | 场景 C：1 次 planner → 4 worker + 4 review；X/R 场景同证 |
| 复核可追加后续工单（验收通过后 accept_plan） | ✅ | mixed_turns turn-13 让 planner 拆 3 步：turn-13~18 板面 agenda 段稳定 1432B，`kinds` 显示 review 轮派生后续 |
| 三层上限：`MAX_ROUNDS_PER_SESSION`=8、`MAX_ROUNDS_PER_TICKET`=2、`MAX_GENERATION`=2 | ✅ | board_review.rs:53/60/68 + `a_recursive_chain_stops_at_the_generation_cap` |
| 预算耗尽说一次 `▲ 复盘轮次已用尽（n/N）…` | ✅ | app.rs:3292-3304（`budget_reported` 去重） |
| 逐条验收：criterion 逐字比较、met=false 不结单 | ✅ | `enforce_acceptance` + 单测（paraphrase 拒绝、未核对拒绝）；本次**新增**多余条目拒绝（见 §8 修复 F2） |
| 定时任务：持久化、到期推进 `next_due=(slot+1)*every`、生成 `tk-timer-…` 工单 | ✅ | `scheduled_task_fires_and_creates_a_ticket`、`a_scheduled_timer_survives_a_daemon_restart`（SIGKILL 后仍触发） |
| planner 注册定时任务须消息含 recurrence 关键词（意图守卫） | ✅ | board_brain.rs:1006-1028 + `a_review_reports_a_schedule_it_did_not_register` |
| 幂等：复核事件 key=(ticket,kind,title,card) 内容寻址；重放计划 0 新票 | ✅ | board_review.rs:240-259；`replaying the plan creates 0 tickets and does not grow the board` |

**多轮后会不会自己给自己排新任务**：会（受控）。mixed_turns 的 turn-13 之后 agenda 段从 1315→1432B 增长后保持不变，说明复核派生的后续工单进入了议程且链条在 `MAX_GENERATION=2` 内停止；relay-cap 场景证明相邻回合续跑同一票（`relay-…` 输入）而不是无限开票。

## 4. Agent Hub — PASS

| 检查 | 结果 | 证据 |
|---|---|---|
| 名册列出会话+最近 3 次工具调用 | ✅ | scenario1：`the hub roster lists the session` + `carries the session's tool history`（`╰ bash · echo BUILD-OK… ✓`） |
| 详情页各分区齐全；Output 分区是 worker 真实输出（非任务回显） | ✅ | `the hub detail screen shows every inspector section`；`Output section is not just an echo`（`[worker] dispatch: aish-exec…`、`wrote artifact.txt listing two lines`） |
| 详情→Esc 回名册（光标/选中不丢）→Esc 回看板 | ✅ | `Esc returns from the detail to the roster, cursor intact`；`Esc again leaves the hub for the console` |
| 从列表切入详情再返回不丢状态 | ✅ | 返回后名册仍含 `❯ ◆ s1 …`（选中锚保留）；看板侧 AGENDA/SESSIONS 行与进入前一致（`✓ ① … done`） |
| 等待标签三态：`◆ 等审批`/`◆ 等回答`/`◆ 待验收`（state.rs:432-435） | ✅ | view.rs 单测 `a_review_row_does_not_read_as_an_approval_wait`；实机 roster 显示 `◆ 待验收` |
| 停止/删除二次确认、`r` 恢复 | ✅ | ipc_lifecycle_probe（IPC 层）+ scenario3（PTY 层 30/30） |

（scenario1 的 1 条 FAIL 是探针自身断言过时：等的是 `◆ 等审批` 而本场景实际状态是 `◆ 待验收`——产品代码的颜色/标签行为由 view.rs:2168-2194 与单测覆盖，非缺陷。）

## 5. 监视项（watch）— PASS

| 检查 | 结果 | 证据 |
|---|---|---|
| 默认 5 项进 View（disk/load/mem/units/cmdfail），history ≤8、origin=default | ✅ | `default_watches_are_sampled_with_their_kinds`；`default_specs` ids 逐字断言（supervisor_watch.rs:500-503） |
| work_root 存在时另加 workdisk（共 6） | ✅ | supervisor_watch.rs:75-82 |
| 越界 → CHAT 提醒 + 行尾动作标记，**不**自动建工单 | ✅ | supervisor_daemon.rs 集成（"阈值越界发 CHAT 提醒，不自动建工单"，tui-board-plan.md 工作树验证记录）；scenario5 观察到越界行 Error 色 + `▲` 通路 |
| 越界只报一次（跨越 transitions） | ✅ | `watch::breach_transitions` |
| 探索插件：4/10 失败率 → 1 张 `proposed_watch` 卡、不安装、批准才装、拒绝被记住 | ✅ | supervisor_explore 7/7 passed |
| 删掉的默认项重启不回来；配置点名的 id 清除删除记忆 | ✅ | `a_removed_shipped_signal_stays_removed_across_a_restart` |
| 命令失败率上报通路 | ✅ | `a_command_outcome_reaches_the_failure_watch`（3×RecordCommand → 100%） |

## 6. 上下文管理（本任务核心）— PASS

### 6.1 常量与机制核对（代码=文档）

| 常量 | 代码 | 值 |
|---|---|---|
| `CONTEXT_BUDGET` | board_brain.rs:163 | 16 000 B |
| `COMPRESS_AT_PERCENT` | :166 | 60 |
| `KEEP_RECENT_TURNS` | :189 | 2 |
| `MAX_FOLD_BYTES = MAX_RECENT_TURNS` | :174/:104 | 16 000 |
| `MAX_COMPRESSION_ROUNDS` | :182 | 4 |
| `MAX_SUMMARY`/`MAX_AGENDA`/`MAX_WATCH`/`MAX_INPUT`/`MAX_CONTEXT` | :106/:136/:138/:115/:157 | 4000/4000/2000/8000/40000 |
| `MAX_SESSIONS`/`MAX_SESSION_ROWS` | :144/:146 | 2400 B / 24 行 |
| memory 段 `CONTEXT_BLOCK_BYTES` | aish-supervisor/memory.rs:68 | 1500 |
| 结果卡 `CARD_TOKEN_BUDGET` | card.rs:19 | 400（`one_line`=200，did 行=100/行，≤4 行） |
| 接力 `RELAY_THRESHOLD_PERCENT`/`MAX_RELAYS_PER_TICKET` | card.rs:415/422 | 70 / 3 |
| 复核 `MAX_ROUNDS_PER_SESSION/TICKET/GENERATION` | board_review.rs:53/60/68 | 8 / 2 / 2 |

- **先归档后移出**：`commit_compression` 先 `archive.archive(summary, &turns)?` 再 `pop_front`（board_brain.rs:585→592）；归档失败 → 整轮作废、对话原样、请求照常规划（app.rs:3070-3119：失败分支 `installed=false`，不再链锁，直接 `start_planning`）。
- **只有成功安装才链锁下一轮**：app.rs:3111-3118。
- **worker 过程不进 supervisor 上下文（结构性保证）**：`Conversation::record` 只收 `you|sup`（board_brain.rs:421-424，worker 记录直接 return，测试钉死）；对 18 轮混合 run 的 26 个 planner + 8 review + 8 compress 请求体全文扫描 `TOOL RESULT`/`tool_call`/worker 产物路径 → **0 泄漏**；worker 请求 68 个中 0 个带 supervisor 记忆块。复核轮 `ReviewEvent` 无法从 `SessionRow` 构造（类型层面），工具名/参数/ctx% 没有 prompt 通路。

### 6.2 supervisor 对话（18 轮混合场景 `/tmp/ctx-mixed`）

轮次脚本：派活×3 → 进度查询×5 → 长回复 → 查询×3 → 自主 3 步编排 → 跟进×4 → 总结。
请求合计：planner 18 / worker 13 / review 8 / **compress 8**。

| 轮 | 板面 ctx% | planner 字节 | recent 段 | 压缩 |
|---|---|---|---|---|
| turn-1 | 27 | 3 029 | 0 | 0 |
| turn-2 | 54 | 7 623 | 4 326 | 0 |
| turn-3 | 81 | 12 128 | 8 651 | 0 |
| turn-4 | **54** | 7 983 | 4 342 | **1** |
| turn-5 | 81 | 12 478 | 8 657 | 0 |
| turn-6 | **54** | 8 337 | 4 342 | **1** |
| turn-7 | 81 | 12 832 | 8 657 | 0 |
| turn-8 | **54** | 8 691 | 4 342 | **1** |
| turn-9 | 80 | 13 208 | 8 657 | 0 |
| turn-10 | **54** | 9 069 | 4 379 | **1** |
| turn-11 | 80 | 13 503 | 8 651 | 0 |
| turn-12 | **53** | 9 374 | 4 364 | **1** |
| turn-13 | 80 | 13 831 | 8 636 | 0 |
| turn-14 | **54** | 9 711 | 4 387 | **1** |
| turn-15 | 80 | 13 979 | 8 653 | 0 |
| turn-16 | **53** | 9 682 | 4 358 | **1** |
| turn-17 | 80 | 13 950 | 8 624 | 0 |
| turn-18 | **53** | 9 693 | 4 358 | **1** |

结论：**不无限增长**。对话字节在 60% 阈值被压缩拦腰：recent 段在 8 600~8 650B（≈80%）触发压缩后回落到 ≈4 350B（≈54%），锯齿稳定；agenda/sessions 段各自顶到预算后不再涨（1 432/500B）；planner 请求体在 9.7~14KB 区间，远低于 `MAX_CONTEXT`=40 000 的硬错误线。

归档侧：`supervisor_dialogue` 表 8 轮 / 40 行**原文**（speaker+content 全在），每轮 summary 33B；压缩 8 次 = 归档 8 次，先写后删的顺序由 `commit_compression` 与 36 个 board_brain 单测覆盖。

### 6.3 补充场景（`final_context_run.sh`，exit 0，二进制 sha 前后一致）

| 场景 | 观测 |
|---|---|
| A 多轮派活 | planner 3002→4359B 线性 +137B/轮，板面 0→4%：增长只来自总控对话本身 |
| B 多轮查询 | 只注入 agenda/sessions **摘要行**（106-116B/37-40B），不带结果卡全文 |
| C 自主编排 | planner 1 次、review 4 次：复核「再派」不经过总控对话，ctx 峰值 1% |
| D 长任务+8 次读屏 | 轮询期间非 worker 请求 0 个：读屏不写对话、不发起模型调用 |
| X 压缩 | 79% → 压缩 1 次（9 231B）→ recent 回落 4 339B；归档 1 轮 4 行 |
| R 接力（window 6000） | tb4 5530（92%）→ 同票 seq+1 回合，输入以 `A previous session worked on this task` 开头（`card::relay_input`），messages 重置为 2 |
| T worker 自裁剪（window 8000） | 46 请求 messages 平台在 23~24 条（不裁剪应到 92）；代价：第 13 个请求起任务陈述被裁（34/46 无 user 消息），工具调用/结果成对保留 |
| relay-cap（window 1200） | 接力 3 次后 `blocked`：`context still at 100% after 3 handoffs; the task does not fit one window`——上限生效，不无限换窗口 |

口径复算 `caliber_audit.py`：tb4 逐请求 0 mismatch（worst Δ0），totals match true。

**worker 70% 交接的机制偏差（文档已改，§7-D2）**：阈值检查发生在**回合结束时**（executor lib.rs:1432-1477/1855-1903），不是回合中；「交接摘要」= worker 收尾文本经 ≤400 token 卡渲染，不是让 worker 再写一份专门摘要。

## 7. 文档与实现不一致清单（本次核对后的全部条目）

| # | 文档 | 实现 | 处置 |
|---|---|---|---|
| D1 | tui-board.md §1.1：撤销=「取消该会话并回滚快照」 | `undo_auto` 只是把裁决交回人工（原 AUTO 记录留作审计、新立 pending 卡）；无快照回滚、不取消会话 | **已改文档**（描述真实语义） |
| D2 | tui-board.md §1.2：≥70% 时「supervisor 让它写交接摘要」 | 执行器回合末检查 `relay_due`；摘要=收尾文本的 ≤400 token 卡渲染 | **已改文档** |
| D3 | tui-board.md §1.5：模型只能删「Sessions 里列出来的 id」 | 机械保证只有字符合法检查 + `UnknownTicket`；「只删列表内 id」是 prompt 约定 | **已改文档**（注明两层） |
| D4 | tui-board.md §1.2 预算注释：段落和 34 000 / 余量 6 000 | 漏了 sessions 2 400 与 memory 1 500，实际 37 900 / 余量 2 100 | **已改注释**（board_brain.rs:154-157） |
| D5 | tui-board.md §1.4 复核验收「条数不符…一律不结束」 | 多余 acceptance 条目被**静默忽略**（只迭代 event.acceptance） | **已修代码**（F2）+ 单测 |
| D6 | tui-board.md §1.4 静默条件：planner/压缩/另一复核轮/待规划请求时不启动复核 | 复核侧有静默闸，但**用户 submit 不避让复核轮**：`submit` 只挡 planning/compressing | **已修代码**（F1） |
| D7 | tui-board.md §1.4 定时任务意图守卫措辞（“被意图守卫拒绝”） | 守卫是**消息关键词**级，不是请求类型级；复核轮里 `schedule` 关键词命中时 `parse_reply_allowing` 会产出 `ScheduleRequest`，而 apply 不消费 → 静默丢弃（已有测试钉住 `refused` 行为路径，但依赖 `schedule_intent_clear` 不命中） | 未改（低危：apply 不消费 → 不会注册；**缺一行显式说明**属文档精度问题） |
| D8 | AuditOrchestration Q5：代际上限只在面板内存（重启清零，两个面板各自预算） | 属实（`ReviewLedger` 不持久化） | 未改（设计取舍：跨重启的自派工单链由内容寻址 id + MAX_GENERATION 内存上限共同约束；持久化 ledger 是后续项） |

## 8. 修复清单（文件 + 一句话）

| # | 文件 | 修复 |
|---|---|---|
| F1 | `crates/aish-shell/src/app.rs`（`Hooks::submit`） | submit 在 `reviewing.is_some()` 时拒绝提交，杜绝「同一段对话上两个模型调用」（§1.4 静默条件的用户侧缺口） |
| F2 | `crates/aish-shell/src/board_review.rs`（`enforce_acceptance`） | 复核回执条数多于工单验收标准时拒绝结单（补齐文档「条数不符」分支）+ 扩展单测断言 |
| F3 | `crates/aish-shell/src/board_brain.rs` | 修正 `MAX_CONTEXT` 注释的段落预算算术（37 900/2 100，补 sessions+memory） |
| F4 | `docs/tui-board.md` | D1/D2/D3 三处描述改为与实现一致 |
| F5 | `reports/supervisor-evidence/harness/mixed_turns_probe.py`（新增） | 18 轮混合场景探针（派活/查询/审批/自主编排/总结，逐轮上下文表） |

测试结果：
- `cargo test -p aish-cli --test supervisor_daemon --test supervisor_multi_turn --test supervisor_explore --test fullscreen_panel`：**18+7+7+4 = 36 passed, 0 failed**
- `cargo test -p aish-shell --lib board_review`：36 passed（含扩展后的验收条数测试）
- `cargo test -p aish-supervisor`：477 passed；`cargo test -p aish-supervisor-exec`：全绿
- `cargo fmt --all -- --check`：通过；`cargo clippy -p aish-shell -p aish-tui -p aish-supervisor -p aish-supervisor-exec --all-targets -- -D warnings`：0 warning

## 9. 未修复项与原因

| 项 | 原因 | 后续方案 |
|---|---|---|
| `python_exec`/`undo_edit` 无 preflight，绕过审批通道 | 工具层默认 Allow 是 `aish-llm::types::Tool` 的 trait 默认；给 `python_exec` 加确认会改变**所有**调用方（REPL 交互面板）的行为，超出 supervisor 测试任务的边界 | 给 PythonTool 加 `preflight`（对非只读操作 Confirm 或 Block），并补 worker 侧集成测试 |
| 工具自确认（`security: None`）在 `auto` 档按 MEDIUM 自动批准 | `risk_tier` 把无 decision 的 Confirm 映射为 MEDIUM 是**有意的**（注释：工具自己要求确认=它判定不安全，但 LOW 会漏掉这类调用）；把默认改成 HIGH 会卡死普通覆写流程 | 引入「无 decision 的 Confirm 至少 MEDIUM 且不可自动批准」的第三档，或在工具侧补全 SecurityDecision |
| aish-security 对 HIGH bash 直接 Block（不产生审批卡） | 这是 shell 安全层的既有语义（HIGH=默认阻止），supervisor 只能看到 Block 结果 | 如需「HIGH 转人工审批」语义，改动点在 risk.rs 的映射，属独立任务 |
| 外部 agent（claude/codex/omp）无审批回传通道 | 外部 CLI 的权限在 argv 预授权（Consent），aish 看不到其工具调用 | 依赖外部 agent 自身的审批流；aish 侧只能在派发前按 autonomy 降 Consent 档 |
| 复核 ledger/代际不持久化（D8） | 持久化 schema 变更（store.rs `Persisted` + 迁移）影响面大；内容寻址 ticket id + `MAX_GENERATION` 已把单面板会话内的链条关死 | 把 `ReviewLedger` 的 seen/generation 并入 `Persisted`（第 2 期） |
| scenario1 探针的 `◆ 等审批` 断言过时 | 探针脚本期待旧标签；产品行为正确（`待验收`）且被 view.rs 单测覆盖 | 探针改断言 `◆ 待验收`（本次未动既有证据脚本） |

## 10. 验收对照

1. `cargo build --release` 退出码 0 ✅（修复后再次构建通过）。
2. 本报告存在，含环境命令/逐项结论+输出片段/上下文数据表/不一致清单/修复清单 ✅。
3. supervisor/tui 四个测试套件全绿，命令与结果见 §8 ✅。
4. 修复提交 `db682dd fix(supervisor): close the review-round submit race and enforce acceptance count`；`git status --short` 不含对用户原有改动的 revert——用户未提交改动全部保留。注意：`board_brain.rs`/`board_review.rs`/`tui-board.md` 此前是**未跟踪**文件，提交后它们的全部内容（用户工作 + 本次修复）入库；`app.rs` 的提交增量包含用户工作树上已有的未暂存改动 + 本次 3 处修复（submit 闸、验收条数、注释），后续所有未提交文件保持原样。
