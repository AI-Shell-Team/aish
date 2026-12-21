# 全局 AI Agent 后端方案（issue #740）

状态：**实现方案 + MVP 验证**。

目标：把 AI 会话状态从每个 `aish` 终端进程迁移到一个每用户唯一的全局
`aish-agent` 后端，使 TUI、GUI、第三方前端可以从任意入口查看、续写、批准
同一会话；普通 shell 命令仍由本地 shell/PTY 直接执行。

本文同时定义 MVP 验证范围与后续完整迁移边界。MVP 代码位于 `crates/aish-agent`。

---

## 1. 结论与参考

参考实现：

- opencode v2：全局 daemon 注册表（`server.json` + 健康/版本检查）、
  `Server`/客户端分离、持久 Session 事件与 `after` 游标。
- codex app-server：Unix socket 上的 JSON-RPC、`ConnectionId` + 每 thread
  订阅、`thread/resume` 快照并原子接流、server request 重放与截止
  `serverRequest/resolved`。

aish 采用两者组合：

1. **单写者 daemon**：每个用户一个 `aish-agent` daemon，独占 AI 状态。
2. **持久事件日志**：每个 session 单调 `seq`，客户端用 `after_seq` 增量回放；
   不依赖仅内存的 live 通知。
3. **per-session 订阅**：`session -> connection set`，多个客户端同时看同一
   active turn。
4. **显式 turn 与输入台账**：输入有客户端 `input_id` 去重、存在排队顺序；
   同一 session 同时只有一个 active turn。
5. **审批/提问单胜者**：条件更新 + 事件广播；第一份回复生效，后续回复返回冲突。
6. **语义事件而非终端输出**：客户端渲染 user / assistant delta / approval /
   turn 状态，不共享 PTY 屏幕。

---

## 2. 进程与传输

```text
aish TUI / CLI / GUI / 第三方前端
        │  newline-delimited JSON-RPC 2.0 over Unix socket
        ▼
aish-agent daemon（每用户唯一）
  ├─ AgentStore（SQLite，唯一写者）
  ├─ AgentService（订阅、turn 队列、审批）
  ├─ TurnExecutor（MVP: LlmSession 无工具 chat；测试: scripted executor）
  └─ 未来：完整 AiHandler / 工具执行 / 配置服务
```

### 2.1 socket 与单实例

- socket 默认：`$XDG_RUNTIME_DIR/aish/agent.sock`，回退
  `/tmp/aish-<uid>/aish/agent.sock`；目录 0700、socket 0600，并校验父目录
  属主与权限，沿用 `aish-pty` / `aish-supervisor` 的安全规则。
- 单实例锁：socket 同目录 `agent.lock`，进程生命周期持有 `flock(LOCK_EX)`。
  抢锁失败直接把已有 daemon 视为运行中；只有持锁者可以清理/绑定 socket。
- 数据库默认：`~/.local/share/aish/agent.db`；WAL、`busy_timeout`、0600。
- 后续：同 socket 协议可套 WebSocket/SSH 隧道复用远程接入；本地 MVP 先只用
  Unix socket。

### 2.2 协议

信封：一行一个 JSON 对象。

- 请求：`{"id":"1","method":"session/list","params":{...}}`
- 响应：`{"id":"1","result":{...}}` 或 `{"id":"1","error":{"code":...,"message":...}}`
- 通知：`{"method":"session/event","params":{...}}`（无 `id`）

握手：`initialize` 必须最先调用，返回协议版本、服务版本与 capabilities。
MVP 方法：

- `initialize`
- `session/create { cwd }` 创建由 daemon 执行 turn 的会话（`owner=daemon`）；
- `session/register { session_id?, cwd, model, api_base }`
  - 由交互式 aish shell 注册自己的会话（`owner=external`），沿用
    `sessions.db`/PTY session UUID，便于按同一 id 在终端与前端之间关联；
  - 已存在且 `owner=daemon` 的 id 返回冲突，不劫持 daemon 会话。
- `session/publish_event { session_id, kind, data }`
  - 仅 `owner=external` 会话可用；shell 镜像 `user_message` / `turn_started` /
    `assistant_delta` / `assistant_message` / `tool_started` / `tool_completed` /
    `turn_completed|failed|cancelled` 等事件；
  - 仅 `owner=daemon` 会话允许 `session/prompt` 与 `approval/reply`，避免外部
    客户端与正在运行的交互终端争抢同一轮执行。
- `session/delete_external { session_id }`：删除空的瞬时外部会话（standalone
  resume 切换前创建的临时 session）。
- `session/resume` 返回的 `SessionInfo.owner` 区分 `daemon` 与 `external`。
- `session/list`
- `session/resume { session_id, after_seq? }`
  - 返回 session 信息、`events`（seq > `after_seq`，未提供则全量）、
    `pending_requests`、`active_turn_id`；
  - 在同一把 service 锁内完成“读快照 + 注册订阅 + 写回响应”，避免响应和
    后续 live 事件乱序；
  - 订阅之后该连接持续收到 `session/event`。
- `session/prompt { session_id, input_id, text, expected_turn_id? }`
  - `input_id` 由客户端生成，用于幂等：同 id 同文本返回原受理结果，同 id
    不同文本返回冲突；
  - 无 active turn：立即创建 turn 并执行；
  - 有 active turn：入队（返回 `queued`）；提供 `expected_turn_id` 且不匹配则
    返回冲突；
  - 前一个 turn 结束后按 `admitted_seq` 顺序提升下一个输入。
- `session/interrupt { session_id, turn_id }`
- `approval/reply { session_id, request_id, decision }`
  - `decision`: `approve` / `deny`；
  - 仅 `pending` 状态可被条件更新；第二个回复返回 `conflict`。

事件通知：

```json
{"method":"session/event","params":{
  "session_id":"...",
  "event":{"seq":7,"kind":"assistant_delta","data":{...},"created_at":"..."}
}}
```

事件 `kind`：

- `input_queued`
- `user_message`
- `turn_started`
- `assistant_delta`
- `assistant_message`
- `turn_completed`
- `turn_failed`
- `turn_cancelled`
- `approval_requested`
- `approval_resolved`

`user_message`/`assistant_message` 才是会话历史；`assistant_delta` 仅用于流式
显示和重放，不做下一轮模型上下文来源。

---

## 3. 状态模型（SQLite）

MVP 表：

```sql
CREATE TABLE agent_sessions (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  cwd TEXT NOT NULL,
  model TEXT NOT NULL,
  api_base TEXT,
  active_turn_id TEXT
);

CREATE TABLE agent_events (
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL,
  data TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);

CREATE TABLE agent_inputs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  client_input_id TEXT NOT NULL,
  text TEXT NOT NULL,
  state TEXT NOT NULL,          -- queued / running / done / failed / cancelled
  admission_status TEXT NOT NULL, -- started / queued
  admitted_seq INTEGER NOT NULL,
  turn_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (session_id, client_input_id)
);

CREATE TABLE agent_requests (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  kind TEXT NOT NULL,           -- approval / question
  payload TEXT NOT NULL,
  state TEXT NOT NULL,          -- pending / resolved / cancelled
  decision TEXT,
  resolved_by TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL
);
```

不变量：

- `agent_events` append-only，session 内 `seq` 连续单调；所有状态变更先写
  event，再广播通知。
- resume 从 DB 读历史，不依赖内存订阅状态；断线期间事件不丢。
- `agent_inputs` 的 `(session_id, client_input_id)` 唯一约束是幂等受理的
  数据库级保障。
- `agent_requests` 的 `state='pending'` 条件更新是审批单胜者依据；进程重启后
  pending 记录仍在，可由客户端读取。
- MVP 的执行账本只覆盖 request 决议；副作用动作账本（`executing/executed/
  unknown`、幂等 key、崩溃后先核实再续跑）在完整阶段加入，见第 6 节。

---

## 4. MVP 范围

MVP 要验证的核心假设：**多个独立进程可以连接同一个 AI 后端，看到并续写同
一个会话，断线重连不丢事件，重复输入/重复审批不产生第二次效果。**

### 4.1 已接入的基础框架

- `aish` / `aish resume` 启动前由 CLI 自动探测并拉起全局 agent daemon，设置
  `AISH_AGENT_ENABLED=1` / `AISH_AGENT_SOCKET`；失败完全静默，shell 继续走原路径。
- `AishShell` 可选地创建后台 `AgentBridge` 线程（仅在 `AISH_AGENT_ENABLED=1`
  时启用，测试/嵌入模式不启动）：
  - `AishShell::new` / `resume_session_with_options` 注册当前
    `session_uuid`、cwd、model、api_base；
  - `AiHandler::handle_question` 在 turn 开始/结束时镜像
    `user_message`、`turn_started`、`assistant_message`、
    `turn_completed|failed|cancelled`；
  - 现有 LLM event callback 在终端动画提前返回之前镜像 `assistant_delta`、
    `tool_started`、`tool_completed`；
  - 后台线程对 delta 做最多 50ms 合并，避免每 token 一次 RPC/磁盘写入；
  - 所有 RPC 失败都被丢弃，不阻塞、不改变终端输出。
- 现有交互终端仍是 external session 的 owner（执行 LLM、工具、审批面板）；
  其它客户端可以 `aish agent list` / `resume` / `watch` 实时查看真实 shell
  会话，并读取持久历史。daemon 拒绝直接对 external session 发 prompt/审批，
  避免与终端争抢或破坏现有体验。

### 4.2 完整 MVP 组件

`crates/aish-agent`：

- `protocol`：JSON-RPC 信封、请求/响应/通知类型、事件模型。
- `store`：SQLite schema、session/event/input/request 读写。
- `service`：连接订阅表、turn 队列、运行 turn、审批等待与单胜者。
- `daemon`：flock 单实例、Unix socket、连接读写循环。
- `client`：连接、请求/响应关联、通知接收、`initialize` 与各 RPC 便捷方法。
- `executor`：
  - `LlmExecutor`：使用 `aish-llm::LlmSession` 做最小真实 chat turn（无工具，
    静态 system prompt），把 `ContentDelta` 转成 `assistant_delta` 事件；
  - `TurnExecutor` trait 允许测试注入 scripted executor，验证并发、审批、
    取消等确定性行为（不进入生产 CLI）。

CLI（最小手动验证入口）：

- `aish --agent-daemon --agent-socket <path>`：隐藏 daemon 入口。
- `aish agent list`
- `aish agent new [--cwd <path>]`
- `aish agent resume <session> [--after <seq>]`
- `aish agent watch <session> [--after <seq>]`
- `aish agent prompt <session> <text>`
- `aish agent approve <session> <request> <approve|deny>`
- 子命令自动检测 socket；不存在时 detached 启动 daemon。

MVP 不替换交互式 shell 的 AI 执行路径，仅以后台镜像接入全局 daemon；后续按第
5 节分阶段迁移 `AishShell` / `AiHandler` 的执行面与交互转发。

### 4.3 验收测试

集成测试（`crates/aish-agent/tests/`）至少覆盖：

1. 同一 daemon 的两个客户端订阅同一 session；客户端 A 发 prompt，两个客户端
   都收到同样的 `user_message` / `assistant_delta` / `assistant_message`。
2. 重复提交同一 `input_id` 不创建第二个 turn；同 `input_id` 不同文本返回冲突。
3. active turn 期间第二个 prompt 入队；turn 1 完成后按顺序自动开始 turn 2。
4. active turn 中途新客户端 `session/resume`：返回已完成事件 + 当前 turn 状态，
   随后收到剩余 delta 与完成事件，序号连续。
5. 断线重连：客户端断开期间产生的 delta/完成事件可在 resume 的 `after_seq`
   回放中取回。
6. 审批：两个订阅客户端都收到 `approval_requested`；A 回复 approve 后两个
   客户端都收到 `approval_resolved`；B 再回复返回冲突；executor 只收到一次
   决定并只执行一次。
7. 单实例：同一 socket 第二个 daemon 启动失败/返回已运行，不替换 socket。
8. 外部 shell 会话：注册后可被第二客户端 resume/订阅并看到镜像事件；daemon
   拒绝外部客户端 prompt/审批；daemon 会话拒绝外部事件写入；瞬时外部会话可删除。

---

## 5. 与现有 aish 的迁移边界

完整阶段（MVP 之后）：

### 阶段 1：只读可见

- 现有 shell 的 AI 事件写入 agent daemon 或由 daemon 代理 `sessions.db`；
- GUI/TUI 通过 `session/list` + `session/resume` 只读查看当前 turn、工具、
  待审批；纯查看不调用模型、不执行命令。
- `sessions` 现有 UUID 沿用为 agent session ID。

### 阶段 2：AI 执行迁入 daemon

- 新会话默认在 daemon 执行 AI turn；
- shell 仍保留本地 PTY 执行普通命令；AI 工具执行改为 daemon 持有按 session
  的 cwd/env/workspace/权限快照的执行器；
- `/resume` 改为 `session/resume` + 订阅，不再直接切 `sessions.state`；
- `AishShell` 的 `AiHandler` 拆出前端渲染与审批面板，通过 RPC 调用。

### 阶段 3：持久恢复与配置并发

- 完整工具循环/action 账本：执行前写 intent，执行后写真实结果；重启后对
  `executing` 的副作用动作标记 `unknown`，先核实再决定是否继续；
- 配置读写由 daemon 串行化并返回冲突/revision，避免两端同时保存互相覆盖；
- daemon 优雅退出、运行中 turn 中断与恢复策略。

### 阶段 4：远程与权限隔离

- 复用现有 SSH 通道或 WebSocket transport；
- 每用户独立 socket/DB；session owner 校验；第三方前端 client capability/token；
- 稳定协议 schema 导出给 GUI/SDK。

---

## 6. 明确不在 MVP 内

- 不迁移 `AishShell`、`AiHandler` 的工具执行、审批面板、plan/supervisor 到
  daemon；它们仍属于交互 shell，跨入口接续 external session 的 prompt/审批转发
  与 daemon 化执行是阶段 2 的工作。
- 不实现远程 TCP/WebSocket/SSH 接入；MVP 只验证本机同用户 Unix socket。
- 不实现工具执行与动作副作用账本；MVP 审批仅验证请求单胜者、广播与回放。
- 不实现崩溃后自动续跑/未知结果核实；MVP 只保证 pending 请求记录持久化。
- 不修改现有 `sessions.db` 结构；MVP 使用独立 `agent.db`，阶段 1 再决定合并
  或迁移策略。
