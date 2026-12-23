# 全局 AI Agent 后端方案（issue #740）

状态：**实现方案 + P0 基础框架（统一协议、完整轨迹持久化、Worker 工具执行与统一控制面）**。

目标：把 AI 会话状态从每个 `aish` 终端进程迁移到一个每用户唯一的全局
`aish-agent` 后端，使 TUI、GUI、第三方前端可以从任意入口查看、续写、批准
同一会话；普通 shell 命令仍由本地 shell/PTY 直接执行。

本文同时定义 P0 验证范围与后续完整迁移边界。当前代码分布在
`crates/aish-agent`、`crates/aish-tools`（per-session working dir）、
`crates/aish-shell`（AgentBridge / resume 导入）与 `crates/aish-cli`
（`aish agent` 入口）。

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
  ├─ TurnExecutor（LlmExecutor 执行 Worker 工具循环；测试: scripted executor）
  └─ 未来：完整 AiHandler 交互链路 / 配置服务
```

### 2.1 socket 与单实例

- socket 默认：`$XDG_RUNTIME_DIR/aish/agent.sock`，回退
  `/tmp/aish-<uid>/aish/agent.sock`；目录 0700、socket 0600，并校验父目录
  属主与权限，沿用 `aish-pty` / `aish-supervisor` 的安全规则。
- 单实例锁：socket 同目录 `agent.lock`，进程生命周期持有 `flock(LOCK_EX)`。
  抢锁失败直接把已有 daemon 视为运行中；只有持锁者可以清理/绑定 socket。
- 数据库默认：`~/.local/share/aish/agent.db`；WAL、`busy_timeout`、0600。
- 后续：同 socket 协议可套 WebSocket/SSH 隧道复用远程接入；当前实现先只用
  Unix socket。

### 2.2 协议

信封：一行一个 JSON 对象。

- 请求：`{"id":"1","method":"session/list","params":{...}}`
- 响应：`{"id":"1","result":{...}}` 或 `{"id":"1","error":{"code":...,"message":...}}`
- 通知：`{"method":"session/event","params":{...}}`（无 `id`）

握手：`initialize` 必须最先调用，返回协议版本、服务版本与 capabilities。
当前实现的方法：

- `initialize`
- `session/create { cwd, model?, api_base?, title? }` 创建 daemon-owned 会话
  （`owner=daemon`）；未指定模型时使用 daemon 当前配置模型。
- `session/register { session_id?, cwd, model, api_base? }`
  - 交互式 shell 或第三方 GUI 注册/认领 `owner=external` 会话；已存在的
    daemon 会话无 active turn 时可被认领，有 active turn 时返回 conflict；
    同一 session 只允许一个在线 owner 连接，重复注册返回 conflict。
- `session/publish_event { session_id, kind, data }`
  - 仅 `owner=external` 会话的 owner 连接可用；非 owner / daemon 会话返回
    `ERR_UNAUTHORIZED` / `ERR_CONFLICT`；
  - 事件序列写入 `agent_events` 并广播；用户消息、assistant 消息以及
    `tool_started` / `tool_completed`（带 `tool_call_id`）同步写成规范
    `agent_messages` 行，供后续 `session/history` 使用。
- `session/delete_external { session_id }`：删除空的瞬时外部会话。
- `session/list`
- `session/update { session_id, title?, summary?, cwd?, model?, api_base? }`
  - 修改 cwd/model/api_base 时若 turn 活跃返回 conflict；变更在下一个 turn 生效。
- `session/delete { session_id }`
- `session/history { session_id, before_seq?, limit? }`
  - 按 `seq` 分页返回规范消息（user / assistant / tool，含 tool_calls 与
    tool_call_id、图片路径/内容 parts）；外部会话和 daemon 会话共用。
- `session/undo { session_id, keep_messages }`
  - 删除 `keep_messages` 之后的规范消息及对应事件，追加 `session_rewound`；
    turn 活跃时拒绝。
- `session/resume { session_id, after_seq? }`
  - 返回 session 信息、增量事件、pending requests、active turn；在同一把
    service 锁内完成快照读取、订阅注册与响应写回，避免乱序丢事件；
  - 订阅之后该连接持续收到 `session/event`。
- `session/prompt { session_id, input_id, text, expected_turn_id?, images? }`
  - `input_id` 幂等：同 id 同内容返回原受理结果，同 id 不同内容返回冲突；
  - `images` 为本地图片路径，daemon 校验可读、大小、扩展名并规范化为绝对路径；
  - 有 active turn 时入队并返回 `queued`；`expected_turn_id` 不匹配返回冲突；
  - owner 在线时 external session 的 prompt 转给 owner（`session/owner_prompt`），
    owner 离线时提升为 daemon-owned 执行。
- `session/inputs { session_id }` / `session/cancel_input { session_id, input_id }`
  - 查看队列与已结束输入；仅 queued 输入可取消，取消幂等返回 false。
- `session/interrupt { session_id, turn_id }`
  - daemon turn 走取消标志；external owner 在线时转发 `session/owner_interrupt`。
- `approval/reply { session_id, request_id, decision }`
  - `decision`: `approve` / `remember_session` / `reply_to_ai` / `deny`；
  - 仅 pending 可条件更新；第二份回复返回 conflict；外部 owner 在线时收到
    `session/owner_approval`；executor 等待上限 300s。
- `interaction/reply { session_id, request_id, response }`
  - 用于 GUI/第三方回答 `ask_user` 等交互请求；单胜者语义与 approval 相同；
    外部 owner 在线时收到 `session/owner_interaction`。
- 控制面：
  - `config/get` 返回脱敏配置（不回传 api_key，仅 `api_key_set`）；
  - `config/update` 支持 model / api_base / api_key / api / temperature /
    max_tokens（最小 16384，或 `max_tokens_clear`）；原子写回 default config，
    下一个 turn 重新加载生效；
  - `policy/get` 返回当前安全策略（规则、风险级别、校验问题）；
  - `skills/list`、`mcp/list`（不含 secret/headers）；
  - `memory/list`、`memory/delete { id }`；
  - `session/approvals/list { session_id }`、
    `session/approvals/clear { session_id }`：查看/清除按 session 记住的审批。

事件通知：

```json
{"method":"session/event","params":{
  "session_id":"...",
  "event":{"seq":7,"kind":"assistant_delta","data":{...},"created_at":"..."}
}}
```

事件 `kind`（`AgentEventKind` 枚举，wire 使用 snake_case）：

- `input_queued` / `input_cancelled`
- `user_message`
- `turn_started` / `turn_completed` / `turn_failed` / `turn_cancelled`
- `assistant_delta` / `assistant_message`
- `reasoning_start` / `reasoning_delta` / `reasoning_end`
- `tool_started` / `tool_completed`（含 `tool_call_id`、结构化 args、真实输出与
  duration_ms）
- `approval_requested` / `approval_resolved`
- `interaction_requested` / `interaction_resolved`
- `session_rewound`

`assistant_delta` 仅用于流式显示和重放；`agent_messages` 中持久化的完整轨迹
（含 reasoning、tool_calls、tool result、最终 assistant）才是下一轮模型上下文。

---

## 3. 状态模型（SQLite）

当前表：

```sql
CREATE TABLE agent_sessions (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  cwd TEXT NOT NULL,
  model TEXT NOT NULL,
  api_base TEXT,
  active_turn_id TEXT,
  owner TEXT NOT NULL DEFAULT 'daemon',
  title TEXT,
  summary TEXT
);

CREATE TABLE agent_events (
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL,
  data TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);

CREATE TABLE agent_messages (
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  payload TEXT NOT NULL,
  event_seq INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);

CREATE TABLE agent_inputs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  client_input_id TEXT NOT NULL,
  text TEXT NOT NULL,
  images TEXT NOT NULL DEFAULT '[]',
  state TEXT NOT NULL,
  admission_status TEXT NOT NULL,
  admitted_seq INTEGER NOT NULL,
  turn_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (session_id, client_input_id)
);

CREATE TABLE agent_requests (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  state TEXT NOT NULL,
  decision TEXT,
  response TEXT,
  resolved_by TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL
);
```

不变量：

- `agent_events` append-only，session 内 `seq` 连续单调；所有状态变更先写
  event，再广播通知。
- `agent_messages` 保存 provider-neutral 完整轨迹；历史消息只从该表加载，
  不从 delta 拼装；旧库启动时按事件回填。
- `resume` 从 DB 读历史，不依赖内存订阅状态；断线期间事件不丢。
- `agent_inputs` 的 `(session_id, client_input_id)` 唯一约束是幂等受理的
  数据库级保障；images 随输入持久化，重启/提升后仍可用。
- `agent_requests` 的 `state='pending'` 条件更新是审批/交互单胜者依据；
  重启后 pending 记录保留，可由客户端读取或关闭。
- 每连接 owner 租约在 `AgentService` 内存中维护；连接断开时外部会话的
  运行中 turn 标记为失败并广播终态事件。
- 动作副作用账本（执行前 intent / 执行后结果 / unknown 恢复）仍未实现，
  见第 5 节阶段 3。

---

## 4. P0 当前范围与实现

### 4.1 交互 shell 桥接（external session）

- `aish` / `aish resume` 启动前自动探测并拉起 daemon，设置
  `AISH_AGENT_ENABLED=1` / `AISH_AGENT_SOCKET`；失败静默，shell 走原路径。
- `AishShell` 可选创建后台 `AgentBridge` 线程：注册当前 `session_uuid`、cwd、
  model、api_base；把 `user_message` / `turn_started` / `assistant_message` /
  `assistant_delta` / 工具事件 / 终态事件 / 审批镜像到 daemon；delta 最多 50ms
  合并；RPC 失败静默，不阻塞终端。
- 交互终端仍是 external session 的 owner；其他客户端可 list/resume/watch 并
  通过 daemon 转发 prompt、审批、交互回复和 interrupt。
- 外部 owner 离线时，排队/新 prompt 可提升为 daemon-owned，由 daemon 执行并
  持久化完整轨迹。

### 4.2 daemon 组件

`crates/aish-agent`：

- `protocol`：JSON-RPC 信封、枚举、事件/请求结构、owner 通知。
- `store`：SQLite schema、迁移、session/event/input/request/message 读写、
  undo 与外部事件消息回填。
- `service`：连接订阅表、owner 租约、turn 队列与取消、approval/interaction
  等待与单胜者、控制面 RPC、断开清理。
- `daemon`：flock 单实例、Unix socket、连接读写循环、私有目录/权限校验。
- `client`：请求/响应关联、通知接收、全部 RPC 便捷方法。
- `event_map`：LLM 事件映射（reasoning、工具真实输出与 duration、审批
  payload 脱敏）。
- `image` / `message`：图片校验/data URL、规范消息与 provider 消息互转。
- `control`：配置脱敏读写、skills/MCP 只读列表、memory 列表/删除。
- `executor`：
  - `LlmExecutor` 使用 `LlmSession` 执行 `ToolProfile::Worker` 工具集
    （bash/文件/glob/grep/gated python/编辑/undo + memory/skill/agent/MCP 工具），
    并通过 slots 注册 daemon interaction 用的 `ask_user`；
    按 session 独立 working directory、snapshot store、approval memory；
  - 注入 project instructions、真实 cwd 环境块、技能目录、记忆召回与扫描；
  - `ask_user` 桥到 daemon interaction 请求；工具审批桥到 daemon approval，
    四档 decision 映射到 `ApprovalChoice`；
  - 应用 config 的 context budget/auto-compact policy；审计事件写入
    `session_db_path`（默认 session DB）；
  - 工具循环返回真实 `tool_calls` / tool result，service 统一补齐最终
    assistant 消息并持久化；状态/RPC 失败有限重试。
- `TurnExecutor` trait 支持测试 scripted executor，也暴露 session approval
  查询/清理与 config path。

CLI（最小验证入口）：

- `aish --agent-daemon --agent-socket <path>`（隐藏）
- `aish agent list`
- `aish agent new [--cwd <path>]`
- `aish agent resume <session> [--after <seq>]`
- `aish agent watch <session> [--after <seq>]`
- `aish agent prompt <session> <text>`
- `aish agent approve <session> <request> <approve|deny>`
- 子命令自动检测 socket，不存在时 detached 启动 daemon。

### 4.3 验收测试

集成测试（`crates/aish-agent/tests/agent_daemon.rs`）覆盖：

1. 两个客户端共享 live events；resume 不重新执行模型；`after_seq` 回放。
2. `input_id` 幂等与内容冲突；active turn 期间排队并按序提升。
3. 输入队列列表、取消、被取消输入不执行；`expected_turn_id` 冲突。
4. 审批广播、单胜者、超时结构化错误、evict/断开清理。
5. 外部 owner 连接绑定：非 owner 写事件/删除被拒绝；claim 活跃会话冲突。
6. 外部 shell 转发 prompt/approval/interrupt；owner 离线后提升为 daemon。
7. 完整轨迹持久化：reasoning、tool_call_id、tool args/output、usage、
   history 分页、undo、update/delete。
8. 图片附件校验、存储、事件与历史回放。
9. `ask_user` interaction 广播与单胜者回复。
10. 控制面：脱敏 config get、config update 校验与原子写回、skills/MCP 列表。
11. 外部 shell 工具事件生成规范 assistant/tool 历史消息。

---

## 5. 与现有 aish 的迁移边界

完整阶段（P0 之后）：

### 阶段 1：只读可见

- 现有 shell 的 AI 事件写入 agent daemon 或由 daemon 代理 `sessions.db`；
- GUI/TUI 通过 `session/list` + `session/resume` 只读查看当前 turn、工具、
  待审批；纯查看不调用模型、不执行命令。
- `sessions` 现有 UUID 沿用为 agent session ID。

### 阶段 2：AI 执行迁入 daemon

- 新会话默认在 daemon 执行 AI turn（daemon-owned session 已使用完整 Shell
  工具集、skills/MCP/memory/agent、上下文预算与审计）；外部 shell 仍保留
  本地执行路径；
- shell 仍保留本地 PTY 执行普通命令；AI 工具执行继续完善按 session 的
  cwd/env/workspace/权限快照与动态工作目录切换；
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

## 6. 明确不在 P0 内

- 不迁移 `AishShell`、`AiHandler` 的前端渲染、plan/supervisor 到 daemon；
  交互式 external session 仍由 shell 执行，跨入口接续通过转发实现。
- 动作副作用账本、崩溃后续跑、配置并发 revision 与远程接入按第 5 节阶段 3/4
  推进。
- 不修改现有 `sessions.db` 结构；P0 使用独立 `agent.db`。
