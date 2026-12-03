# Supervisor Live Trace：agent hub 实时过程与富文本渲染方案

状态：**实施方案**（待执行）。本文是「让 Agent Hub 像 omp 原生 TUI 一样实时展示
worker 的 thinking、工具调用与结果，并以 markdown 渲染」的分析与分阶段计划。
按本文实施时，每个阶段有独立的验收标准；阶段之间无强依赖，但建议按 S1 → S4 顺序。

执行约定（与仓库现有规则一致）：

- 注释、标识符、日志、错误信息一律英文。
- 复用既有约定：`build_tools` 单一入口、`WorkerEvent` 单一通道、`aish-md-table` 唯一表格渲染。
- 新增 wire 字段一律 `#[serde(default)]`，旧客户端/旧 daemon 不受影响。
- 每个 stage 完成后跑 `cargo test --workspace`，不得引入回归。

---

## 0. 背景：现在为什么看不到过程

数据链路（当前实际行为，全部已核实到行号）：

```mermaid
flowchart LR
    M[模型] -->|stream=false| S[LlmSession]
    S -->|GenerationStart/End<br/>ToolStart/End| EV[LlmEvent]
    EV -->|worker_event_line| L["仅 4 种行<br/>→ name …<br/>✓ name preview<br/>[thinking]"]
    L -->|record_output<br/>strip ANSI<br/>drop blank lines| RING["VecDeque&lt;String&gt;<br/>200 行/票"]
    RING -->|View: 60 行/票| WIRE[ViewWire]
    WIRE -->|400ms 采样| TUI["TUI OUTPUT_TAIL=40<br/>RowKind 仅 3 种"]
    EXT[omp / codex] -->|stdout → 文件| WAIT[进程退出后才读]
    WAIT --> RING
```

### 0.1 四处丢失点（逐条实证）

| # | 位置 | 事实 | 后果 |
|---|---|---|---|
| 1 | `crates/aish-llm/src/agents/tool_loop.rs:146-152` | `chat_completion_raw(..., false, ...)`，**stream 硬编码 false**；收到 `LlmResponse::Stream` 会直接 fatal（`requires non-streaming responses`） | worker 回合没有 `ContentDelta` / `ReasoningDelta`；面板上的「thinking」只是 `GenerationStart` 产生的一个字面量 `[thinking]`（`aish-supervisor-exec/src/lib.rs:779`） |
| 2 | `crates/aish-supervisor-exec/src/lib.rs:747-782` | `worker_event_line` 全事件词汇只映射 4 种行；`ReasoningDelta => None`；`ToolExecutionStart` 只取 `tool_name`，**丢弃 `tool_args`** | thinking 正文零可见；工具行是 `→ bash …`，无命令、无参数 |
| 3 | `crates/aish-llm/src/session.rs:1784-1813` | `output_preview` **仅对 bash 生成** | 非 bash 工具结束行是 `✓ read_file ` 后面空白 |
| 4 | `crates/aish-supervisor/src/agents.rs:738-739, 807-828` | 外部 agent stdout/stderr 重定向到 `dir/.aish-<agent>.log`，`try_wait` 50ms 轮询，**退出后**才 `read_to_string`，读完即删文件 | omp/codex 运行期间 OUTPUT 面板只有一行 `[worker] dispatch: omp (…)`；10 分钟预算内零可见 |

### 0.2 「不美观、无 markdown」的根因

| 位置 | 事实 |
|---|---|
| `crates/aish-supervisor-exec/src/lib.rs:216-232` | `record_output` 去 ANSI 且**丢弃全部空行** → 代码块、段落、列表的结构性空白被破坏 |
| `crates/aish-tui/src/hub.rs:459-468`（`RowKind`）+ `view.rs:2661-2663`（tone 映射） | `RowKind` 仅 Heading/Body/Dim/Blank 四种；Tone 有 10 色（`render.rs:34-53`）但 inspector 只映射 3 种；`InspectorRow{text, kind, indent}` 是纯字符串，无行内样式 |
| `crates/aish-tui/src/view.rs:133-145`（`wrap_paragraph`） | `split_whitespace` 贪心换行 → 代码块缩进、表格对齐在换行时被破坏 |
| `crates/aish-tui/Cargo.toml` | 仅依赖 `aish-i18n / crossterm / unicode-width / tracing`；**无 markdown 能力**。`md_render`（pulldown-cmark → richrs Segments）在 `aish-shell`，且 `aish-shell` 依赖 `aish-tui`，不能反向引用 |
| `crates/aish-tui/src/app.rs:25`（SLOW_TICK=500ms）+ `crates/aish-shell/src/supervisor_client.rs:454`（REFRESH_INTERVAL=400ms） | 刷新最坏 ~0.9s 一跳；且 output tail 只在 detail 打开时（`hub.output_id` 非空）才轮询 |
| `crates/aish-supervisor/src/daemon.rs:34-38` + `crates/aish-tui/src/hub.rs:62` | wire 60 行/票、200 行总计；TUI 只取 40 行 |

### 0.3 外部 agent 本身有能力给出原生粒度（已实测，2026-12-02）

| agent | 命令 | 实测事件流 |
|---|---|---|
| omp v18.8.3 | `omp -p --no-session --mode json --approval-mode <mode> …` | JSONL：`session` / `agent_start` / `turn_start` / `message_start`/`message_update`（`assistantMessageEvent`: `thinking_start`/`thinking_delta`/`thinking_end`、`text_delta`、`toolcall_start`/`toolcall_delta`/`toolcall_end`（含完整 toolCall.name+arguments+intent））/ `tool_execution_start`（toolName、args、intent）/ `tool_execution_end`（result.content、details、isError）/ `message_end`（usage）/ `turn_end` / `agent_end`。实测 thinking 增量 10–50ms 一批，实时到达 |
| codex | `codex exec --json --skip-git-repo-check -s <mode> -C <dir> …` | JSONL：`thread.started` / `turn.started` / `item.completed` / `error` / `turn.failed`。事件字段需在有 API key 的机器上补验 |
| claude | `-p --output-format stream-json --verbose` | `[INFERENCE]`：本机未安装，按官方文档假设，实机确认后再适配 |
| opencode / pi | 不适配 | `Agent::support()` 恒 false，永不派发 |

omp 另有 `--mode rpc` / `--mode rpc-ui`（自有协议，含 `extension_ui_request`），信息最全但需要实现其握手协议；**本期不采用**，`--mode json` 已覆盖全部所需信息（thinking、toolcall、tool 结果、usage）。

---

## 1. 目标形态

Agent Hub 的 Detail / inspector OUTPUT 区呈现为一个**实时 transcript**：

1. thinking 以独立灰色块实时滚动（可折叠为最近 N 行）；
2. 每次工具调用是一张小卡：`→ bash · ls -la src/`（accent 色），下方缩进显示结果首部（等宽、暗色），失败整卡 error 色；
3. assistant 正文以 markdown 渲染（标题、加粗/斜体/行内代码、列表、围栏代码块、管道表格），宽度自适应面板；
4. 面板打开期间 ~100ms 跟随刷新；未打开时不产生额外流量；
5. 全程不回退现有行为：`WorkerOutput` 纯文本行仍存在（HUD/日志用），`ViewWire.output_tail` 字段保留。

非目标：不实现 omp 的 `--mode rpc` 协议；不把 omp 的 TUI 嵌进 aish；不改外部 agent 本身。

---

## 2. 分层设计

### L1 事件保真（worker 侧产出流式事件）

**改动点**

1. `crates/aish-llm/src/agents/tool_loop.rs`
   - `ToolLoopConfig` 增加 `pub stream: bool`（`Default` 为 `false`，不改变现有调用方）。
   - `chat_completion_raw(..., self.stream, ...)`；`stream == true` 时消费 `LlmResponse::Stream`，在 SSE 循环里发 `ContentDelta` / `ReasoningDelta`（发射代码复用 `session.rs:1427-1461` 的形状），结束时发 `GenerationEnd` 并把累积文本/usage 汇入 `LoopOutcome`。
   - 流式失败（transport error）→ 回退一次非流式请求再解析；两次都失败才 `Fatal`。
2. `crates/aish-llm/src/session.rs:1784`
   - 去掉 `if tool_call.name == "bash"`，所有工具统一生成 `output_preview`（前 512 B，安全 UTF-8 边界截断）与 `output_total_lines`。注意 `ToolResult` 可能已被 offload（`meta.offload.stdout_path`），沿用现有 256KB 全量读取逻辑。
3. `crates/aish-supervisor-exec/src/lib.rs:747-782`（`worker_event_line`）
   - `ToolExecutionStart` → `format!("→ {name} · {target} …")`（target 复用 `tool_target(args)`，该函数已存在）。
   - `ToolExecutionEnd` → `✓/✗ {name} · {target}` + 首行 preview。
   - 新增 `ReasoningDelta` / `ContentDelta` 分支：返回 `None`（正文走 L2 的块通道，不走行 ring），避免旧 ring 被逐 token 打爆。
   - `GenerationStart` 的 `[thinking]` 行保留。

**验收**

- `cargo test -p aish-llm`：新增测试——流式 tool loop 在 mock SSE 下产生 ContentDelta 序列并以完整 tool_calls 结束；非流式路径回归不变。
- 手测：`aish --exec` 跑一条多工具任务（读文件→改文件→bash），确认事件流按时间到达（可在 `worker_channel` 加 `tracing::debug!`）。

### L2 结构化输出块（传输与存储）

**数据模型**（`crates/aish-core/src/types.rs`，与 `WorkerOutput` 并列）

```rust
pub const WORKER_BLOCK_LINES: usize = 400; // 每票块数上限

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockKind {
    Text,        // assistant 正文（markdown）
    Thinking,    // reasoning（灰显）
    ToolCall,    // 工具开始；text = 参数摘要
    ToolResult,  // 工具结束；ok = Some(bool)；text = 结果首部
    Status,      // 系统行（dispatch/question/handoff），等价于现在的 [worker] 行
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputBlock {
    pub kind: BlockKind,
    pub text: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default)]
    pub at: u64,
}

pub type WorkerBlocks = Arc<Mutex<HashMap<String, VecDeque<OutputBlock>>>>;
```

**通道**（`crates/aish-supervisor/src/worker_channel.rs`）

- `WorkerEvent` 增加两个变体（`#[serde(default)]` 字段、未知 kind 容忍已有——`worker_channel.rs:407` 对解析失败 warn+continue）：

```rust
/// One finished block (tool call, tool result, status line, closed text block).
Block { block: OutputBlock },
/// Coalesced in-progress text for `Text`/`Thinking` blocks. `replace` names
/// the block being extended; the host keeps it as the ring's last entry.
Delta { kind: BlockKind, replace: bool, text: String },
```

- `WorkerClient` 增加 `block(&OutputBlock)` 与 `delta(kind, replace, text)`；发送侧合并策略（child 内）：
  - text/thinking delta 攒到 **100ms 或 240 字节** flush 一次（omp 用 150ms）；
  - `tool_execution_start`/`tool_execution_end` / 段落结束 / generation 结束 → 立即 flush 并关闭进行中的块。
- host 侧 `TurnHost` 增加 `block()` / `delta()`：写入共享 `WorkerBlocks`（新字段挂到 `DaemonState`，与 `output` 并列）；`delta(replace=true)` 更新 ring 末块而不是追加。

**wire**（`crates/aish-supervisor/src/daemon.rs`）

- `TicketRowWire` 增加 `#[serde(default)] pub blocks_tail: Vec<OutputBlock>`；`OUTPUT_TAIL_PER_TICKET` 语义保留给 `output_tail`（兼容），`blocks_tail` 单独按块数预算（120 块/票、400 块总计）。
- 旧客户端忽略新字段；新客户端忽略旧字段即可。

**进程内 worker**（`aish-supervisor-exec/src/lib.rs`）

- `DetachedExecutor` 增加 `blocks: WorkerBlocks`；`worker_event_line` 之外，event callback 里直接把 reasoning/text 增量与工具事件写 `WorkerBlocks`（同一个 event callback，两路都写：行 ring 给 HUD/日志，块 ring 给面板）。
- shell 侧（`app.rs` 的两处 `DetachedExecutor::new`）把 `self.worker_blocks`（新建，与 `worker_output` 同生命周期）传入；daemon 侧 `supervisor_daemon.rs` 在 `daemon_tool_sets` 旁构造一次共享。

**验收**

- `worker_channel` 序列化往返测试：新旧两版枚举互解（旧枚举解码新 JSON → 解析失败 warn，不 panic）。
- `daemon.rs` 测试：`view_blocks_tail` 有界、按票。
- 端到端（scripted worker）：`--supervisor-script` 假 worker 发 `block`/`delta`，断言 View 里出现对应块。

### L3 外部 agent 实时化

**改动点**（`crates/aish-supervisor/src/agents.rs` + 新模块 `crates/aish-supervisor/src/agent_stream.rs`）

1. `Agent` 增加 `stream_argv(program: &Path, prompt: &str, dir: &Path, consent: Consent) -> Option<Vec<String>>`：
   - `Omp` → 现有 argv + `--mode json`；
   - `Codex` → `exec --json --skip-git-repo-check -C <dir> -s <mode> -- <prompt>`；
   - `Claude` → `-p --output-format stream-json --verbose --permission-mode <mode> -- <prompt>`（`[INFERENCE]`，实机确认）；
   - 其余 → `None`（走现状）。
2. `invoke_cancellable` 重构为 `invoke_streaming`：
   - `stdout(Stdio::piped())`，起 reader 线程逐行读；`stderr` 仍进 `.aish-<agent>.log`（诊断）。
   - stdout 每行同时 tee 进该文件（保底原文）并交给解析器。
   - 解析器（新 `agent_stream.rs`）输出 `OutputBlock`：omp JSONL 映射见 §0.3 表；codex JSONL 映射 `item.completed`（`item.type` 分支）；无法解析的行降级为 `Status` 块（保底可见）。
   - 最终答案：适配器给出 `final_text`（omp 用 `turn_end`/`agent_end` 的 message；codex 用最后 assistant item），**不再走 `answer_of` 的文本启发式**；解析失败（0 个事件）→ 回退现状：把已 tee 的文件按 `clean()`+`answer_of()` 处理。
   - 取消/超时路径不变：`kill_group` + `Failure::Cancelled/Timeout`。
3. `escalate.rs::run_external_cancellable` 增加回调参数 `on_block: &dyn Fn(OutputBlock)`（或把 `WorkerBlocks` 传进来），dispatch 前照旧写 `[worker] dispatch` Status 块。
4. `deliver_external` 不变（仍走 review），但其 summary 来源不变；session 行的 tools 对外部 agent 依旧为空——**可选增强**：解析到 `tool_execution_start` 时也写 `turn.edit` 的 `record_tool(name, target, at)`，让 SESSIONS 列对外部 agent 也活起来。列为 S3 的加分项，不阻塞。

**风险**

- JSONL 行可能超行缓冲（omp 无此问题，实测每行一条完整 JSON）；reader 用 `BufRead::read_until(b'\n')` 而非 `lines()`，防超长行 panic。
- stderr 与 stdout 分离后，`Failure::Exited.stderr` 的来源改为 stderr 文件——`diagnostic()` 逻辑不变。
- codex 事件字段未经真 key 验证；适配器对未知 `type` 一律降级为 Status 行，并在注释里标注「字段待真机校准」。

**验收**

- 单测：预录 omp JSONL 样本（从实测拷贝）喂解析器，断言块序列（thinking→toolcall→result→final）。
- 集成：PATH 指向 stub `omp`（shell 脚本打印预录 JSONL 后 sleep），`run_external_cancellable` 期间轮询 `WorkerBlocks` 断言块增量到达。
- 回归：stub 打印非 JSON 文本 → 降级路径产出与现状等价的 report。

### L4 渲染（markdown + 分色 + 节奏）

**1. 抽共享渲染 crate（解决 aish-tui 不能用 md_render 的依赖方向问题）**

- 新建 `crates/aish-md-render`（workspace member；deps：`pulldown-cmark`、`aish-md-table`、`richrs`、`unicode-width`）。
- 把 `aish-shell/src/md_render.rs` 的 `Renderer` 移入，**输出改为中性类型**，去掉对 richrs 的硬绑定：

```rust
pub enum MdStyle { Plain, Bold, Italic, Code, CodeBlock, Heading(u8), Quote, Link(String) }
pub struct MdSpan { pub text: String, pub style: MdStyle }
pub struct MdLine { pub spans: Vec<MdSpan>, pub indent: u16 }
pub fn render_blocks(text: &str, width: usize) -> Vec<MdLine>;
```

- `aish-shell` 侧保留 `md_render::render(text,width) -> richrs Segments` 作为薄适配（MdSpan → richrs Segment），**不建立第二套 markdown 语义**。
- `aish-tui` 依赖 `aish-md-render`：`MdStyle` → `Tone` 映射（Heading→Accent+bold、Code→Coral、CodeBlock→Dim、Quote→Chrome、Link→Accent 下划线省略、Plain→Bright）。`CellStyle` 需增加 `italic: bool`（`screen.rs:375`），`render.rs` 的 SGR 输出补 `3`/`23`。
- `Screen` 增加 `put_spans(&mut self, x, y, spans: &[(String, CellStyle)])`：循环 `put` 并按 `visible_width` 推进 x，右侧裁剪语义与 `put` 一致。

**2. `InspectorRow` 升级为富行**（`crates/aish-tui/src/hub.rs`）

```rust
pub enum RowKind { Heading, Body, Dim, Blank,          // 既有，行为不变
                   Thinking, Tool, ToolResult, Code, } // 新增
pub struct InspectorRow {
    pub spans: Vec<MdSpan>,   // 替代 text: String（text 字段删除，构造点全部更新）
    pub kind: RowKind,
    pub indent: u16,
}
```

- `lay_out`（hub.rs:677）换行用 `aish_md_table::wrap_spans`（保留 span 样式跨行），Blank 行短路逻辑不变；代码块行用 `view::wrap` 的硬切兜底。
- tone 映射（view.rs:2661）：Heading→Cyan、Thinking→Dim、Tool→Accent、ToolResult→按 ok Ok/Error、Code→Coral、Body→Bright、Dim→Dim。
- `hub::inspector` 的 OUTPUT 段改为按 `BlockKind` 生成行：
  - `Thinking` → RowKind::Thinking，**只保留最近 6 行**，之前以 `… N earlier` 一行代替；
  - `ToolCall` → `RowKind::Tool`，一行 `→ {tool} · {text}`；
  - `ToolResult` → `RowKind::ToolResult`，首部 3 行缩进 2，余量 `… {n} more lines`；
  - `Text` → `render_blocks(text, width)` 展开，markdown 表格交给 `aish_md_table::render`（其 Segments 再转 MdSpan）；
  - `Status` → RowKind::Dim，保留现有 `[worker] …` 原文。

**3. 刷新节奏**

- `aish-tui/src/app.rs`：SLOW_TICK 500ms 保持（snapshot 用）；新增 **OUTPUT_TICK = 100ms**，仅当 `hub.output_id` 非空且该会话 `state == Running` 时读 `hooks.output_blocks(id)`（本地：mutex+copy，零成本；daemon：复用 cached wire，不产生额外 socket 往返），变化才置 dirty。
- daemon 侧无需改采样频率：块已随 400ms 的 `View` 一起来；100ms 只是本地重绘节拍。

**4. 兼容与回退**

- `aish-shell` 对 `output_tail`（行）的读取保留：HUD、日志、`Ctrl+O` expand 面板继续用行文本。
- 块 ring 未填充（旧 daemon / 未升级 worker）→ inspector OUTPUT 段回退到现有 `output_tail` 渲染，逐行 Dim，行为与今天一致。

---

## 3. 落地顺序

| 阶段 | 内容 | 触及 crate | 可见效果 | 验收 |
|---|---|---|---|---|
| S1 | L1 全部 + `record_output` 保空行 | aish-llm, aish-supervisor-exec | 工具行带参数；所有工具结果有首行；`[thinking]` 不再是唯一信号 | `cargo test -p aish-llm -p aish-supervisor-exec`；`aish --exec` 手跑多工具任务，OUTPUT 逐步出现 `→ bash · …`、`✓ grep · …` |
| S2 | L2 块模型 + channel `Block`/`Delta` + wire `blocks_tail` | aish-core, aish-supervisor, aish-supervisor-exec, aish-cli, aish-shell | 面板拿到结构化块；daemon/客户端协议兼容 | 往返序列化测试；`--supervisor-script` 端到端断言 View 块；`cargo test --workspace` |
| S3 | L3 omp/codex 流式适配器 | aish-supervisor | 派发到 omp/codex 时，运行中即可见其 thinking、toolcall、结果 | 预录 JSONL 单测 + stub agent 集成测试 + 真 omp 手测一次 |
| S4 | L4 md 渲染 + 富行 + 节奏 | aish-md-render(新), aish-tui, aish-shell | hub OUTPUT 呈现 markdown，分色分块，100ms 跟手 | `aish-tui` golden 测试更新/新增；实机 hub 打开对照 |

执行提示：

- S1、S2 之间可以并行开发（S2 不依赖流式开关），但联调按 S1→S2。
- S3 的 codex 适配器先按公开 JSONL 形状实现并留 TODO，拿到真 key 的机器上校准字段后再标完成。
- S4 的 `InspectorRow.spans` 重构会触碰 `view.rs`/`hub.rs` 既有 golden 断言，预计需同步更新 6–10 个测试的期望文本。

## 4. 明确不做

- 不实现 omp `--mode rpc` 协议握手（`--mode json` 已覆盖全部所需信息）。
- 不把外部 agent 的 TUI 嵌入 aish（omp 拒绝被无终端驱动，`Agent::support()` 已挡）。
- 不改变安全语义：外部 agent 仍走 `Consent`（`Workspace`/`ReadOnly`），JSON 模式不新增权限；解析失败一律降级，不静默吞错。
- 不为本功能提高 `PROTOCOL_VERSION`：全部新增字段走 `#[serde(default)]`，未知名的容错路径已存在。
