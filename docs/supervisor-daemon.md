# Supervisor Daemon 设计：与 aish PTY/REPL 进程隔离

状态：**设计**。上位文档：`docs/tui-superagent.md`（内核状态机，S0–S7 已实现）、
`docs/tui-motion.md`（视觉层）。本文档回答：怎么把 supervisor 从 shell 进程里搬出去，
变成常驻 daemon，同时保证 aish 原有 PTY/REPL 行为一分不变。

## 0. 需求与现状差距

需求（用户原话的工程化转述）：

| # | 需求 | 现状 | 差距 |
|---|---|---|---|
| R1 | supervisor 与 aish PTY/REPL 隔离（功能函数、调用 AI、上下文管理） | supervisor 全部活在 shell 进程内：`app.rs:1478-1490` 五个字段、`app.rs:4118-4139` 每 prompt 迭代跑一次 pass | pass 节奏绑在用户按键上；shell 退出 = supervisor 死；worker 与 REPL 抢同一个进程的 runtime |
| R2 | 独立的 agent 全量测试工具，覆盖实际应用场景 | 只有 `fullscreen_panel.rs`（PTY 面板）+ supervisor crate 单测 | 没有针对 daemon 化后端到端（socket→dispatch→worker→verify→恢复）的测试 harness |
| R3 | Linux 最根本的输入 UI / 信息纵览 / 监控 UI | 全屏面板已实现（Shift+Tab），数据源是进程内 `Arc` | 面板与 supervisor 同进程同生死；无法在 shell 重启后继续观察后台任务 |
| R4 | 定时任务 | `TriggerKind` 只有 4 种（`domain.rs:31-39`），无 Timer；`Trigger.at` 字段无任何读取点 | 无调度器、无持久化 timer 表 |
| R5 | 编排任务的 AI（大任务拆解成多工单） | 一次 `/delegate` = 一个 Ticket；无 ticket 间依赖 | `workspace.rs` 的 `prerequisites` 是 UI 层画 FLOW 边用的，domain 层没有 |

现状关键事实（设计方案依赖）：

- `aish-supervisor` 是**叶 crate**：依赖仅 `aish-core/parking_lot/rusqlite/serde_json/dirs/tracing`，
  连 aish-llm 都不依赖（`Cargo.toml:9-15`）。`Executor` trait（`runtime.rs:75-84`）是现成的接缝。
- `DetachedExecutor`（`app.rs:93-348`）**不借用 AishShell 任何字段**，自持
  `Arc<LlmSession>` + 工具集 + work_root + `EscalatingExecutor`；构造参数只有三个来源
  （`ai_handler.worker_session()`、`worker_tools_for_ui()/read_only_tools()`、`supervisor_work_root()`）。
- store 是整表 DELETE+重 INSERT 单事务（`store.rs:113-190`），effect 队列**纯内存**
  （`engine.rs:154-159`），重启恢复靠 `from_persisted` 重 enqueue（`lib.rs:540-556`）。
- 写入方目前有三处（/delegate、面板 persist、report hook），同进程内无竞争；
  **跨进程后必须收敛为单写者**。
- `AskUserTool` 绑定 shell 模块的 `run_ask_user_request`（`app.rs:2433`）——
  DetachedExecutor 工具闭包里唯一的 aish-shell 引用。

## 1. 进程模型

```
┌──────────────────────────┐        ┌───────────────────────────────────┐
│ aish（REPL 进程，不变）     │        │ aish --supervisor-daemon（新）      │
│                          │        │                                   │
│  PTY：普通命令 → aish-pty │        │  Supervisor + Runtime + Store      │
│  REPL：readline 主循环    │  IPC   │   （唯一状态机 + 唯一写者）           │
│  全屏面板（Shift+Tab）     │◀──────▶│  时钟驱动 pass（500ms tick）        │
│  /delegate、/schedule     │ socket │  WorkerFactory：                   │
│                          │        │   - 内置 LLM 循环（LlmSession）      │
│  SupervisorClient trait  │        │   - 外部 agent（claude/omp/…）      │
│   ├─ InProcess（回退）     │        │   - aish --exec（兜底子进程）        │
│   └─ DaemonClient（正常）  │        │  每 ticket 独立 PTY + 独立目录       │
└──────────────────────────┘        │  Timer 轮（定时任务）                │
                                    └───────────────────────────────────┘
```

核心决策：

1. **同一二进制、隐藏 flag 进入**（`--supervisor-daemon`），照抄 PTY daemon 先例
   （`main.rs:85-103` 的 flag 模式、`spawn_pty_daemon` `main.rs:1592-1695` 的
   spawn/exec/环境转发/process_group(0)）。
2. **shell 内保留 InProcess 路径作为回退**：daemon 启动失败（socket 连不上、spawn 失败）
   时，shell 行为与今天完全一致。`supervisor.mode: auto|daemon|local`（config 新键，
   默认 `auto` = 尝试 daemon、失败回退 local）。**这就是"保证原本 aish 的 PTY 功能正常"**
   的机制：daemon 是增强，不是替换；PTY daemon、REPL、readline 全部零改动。
3. **worker PTY 由 daemon 派生**：`PersistentPty::start`（`app.rs:112-124`）的父进程从
   shell 变成 daemon → 用户关掉 aish，已派发的任务继续跑；重开 aish attach 面板即可接管。
   这顺带实现了 run_window 注释（`app.rs:1909-1916`）预告的"worker 有真 PTY 后改
   attach + 字节中继"的前半句。
4. **supervisor.db 单写者 = daemon**。shell 侧 `persist_supervisor`（`app.rs:1602-1609`）
   与 Hooks 的 persist 在 daemon 模式下退化为 no-op；InProcess 模式维持现状。

## 2. Daemon 入口与生命周期（照抄 PTY daemon 先例）

| 件 | 复用先例 | 本设计的值 |
|---|---|---|
| flag | `pty_daemon`（`main.rs:86-87`，`hide=true`） | `supervisor_daemon: bool` + `supervisor_socket: Option<String>` |
| socket 目录 | `pty_socket_dir`（`aish-pty/src/daemon.rs:830-871`） | `$XDG_RUNTIME_DIR/aish/supervisor.sock`，回退 `/tmp/aish-<uid>/aish/`，0600，属主校验 |
| 元数据 sidecar | `write_session_file`（`daemon.rs:873-909`） | `~/.local/share/aish/supervisor-daemon.json`：`{socket_path, daemon_pid, started_at, owner_uid, version}`；发现时 `is_pid_alive`（`daemon.rs:1014-1021`）过滤死条目 |
| 配置/密钥转发 | `forward_pty_daemon_config`（`main.rs:1713-1740`） | `AISH_DAEMON_*` env，API key 不进 argv |
| 递归守卫 | `AISH_DAEMON_MODE` / `AISH_PTY_DAEMON=0`（`main.rs:1697-1700`） | `AISH_SUPERVISOR_DAEMON=1`：daemon 内再调 `aish --exec` 不再 spawn daemon |
| 生命周期 | `tty_watchdog::disarm()` + `process_group(0)` + stdio null（`main.rs:1632-1639`） | 同；daemon 比终端活得久 |
| 存活探测 | `check_daemon_alive`（connect 测试，`daemon.rs:1026-1028`） | 同 |
| 停止 | `kill_session` 控制帧（`daemon.rs:1095-1106`） | `Shutdown` 请求：排空 effect 队列 → save → exit 0；`aish supervisor stop` 同路径 |

启动方式两选一（同 PTY daemon 的双轨）：

- **按需 spawn**：shell 启动时发现无 daemon 且 `mode=auto` → exec
  `current_exe --supervisor-daemon --supervisor-socket <path>`，轮询 socket 就绪 ≤8s
  （`spawn_pty_daemon` `main.rs:1641-1653` 同款）。
- **systemd 用户单元**（可选，P2）：`aish-supervisor.service`（User 用户态，
  `Restart=on-failure`），socket 用普通 bind 非 socket-activation—— supervisor daemon
  不需要 root（对比沙箱 daemon 的 0666 + SO_PEERCRED：**不抄**，用户态 0600 足够）。

## 3. IPC 协议

传输：Unix stream socket。帧格式分两层，按需叠加：

- **控制面（v1 必需）**：newline-JSON 行协议，抄沙箱 IPC（`aish-security/src/sandbox/ipc/protocol.rs`：
  单行 JSON+`\n`、`id` 匹配、字节数上限、超时 clamp、`SandboxClient` 客户端形态）。
- **数据面（v2 可选）**：worker 输出实时流需要时升级为 PTY 帧协议
  `[type:1B][len:2B LE][payload]`（`aish-pty/src/daemon_protocol.rs:1-47`）。
  v1 用轮询：面板 500ms tick 本来就重拉 snapshot，`View` 响应里带上每个 ticket 的
  output 尾部（现 `WorkerOutput` 的 `VecDeque` 快照），够用且零新协议。

请求集（request → response）：

| 请求 | payload | 语义 | 对应现 API |
|---|---|---|---|
| `Delegate` | `{trigger}`（shell 侧算好 id/thread/text） | 受理新任务 | `supervisor.receive`（`lib.rs:171`） |
| `Answer` | `{ticket, text}` | 回答 worker 提问 | `supervisor.answer`（`lib.rs:354`） |
| `Say` | `{ticket, text}` | 追加消息 | `supervisor.say`（`lib.rs:247`） |
| `Retry` | `{ticket}` | 重试 | `supervisor.retry`（`lib.rs:384`） |
| `Stop` | `{ticket}` | 停止 | `supervisor.stop`（`lib.rs:412`） |
| `View` | `{}` | 只读投影 + output 尾部 | `supervisor.view()`（`lib.rs:441`） |
| `Schedule` | `{task, cron_or_every, thread}` | 注册定时任务（R4） | 新 |
| `Unschedule` | `{timer_id}` | 注销 | 新 |
| `Ping` | `{}` | 存活/版本 | 新 |
| `Shutdown` | `{}` | 排空+保存+退出 | 新 |

错误响应抄沙箱 `{id, ok:false, reason, error}`（`protocol.rs:38-47`）。
所有请求幂等：trigger/timer 用内容寻址 id，`receive` 的 `already_seen`（`lib.rs:204-206`）
直接复用。

## 4. 内核改造（aish-supervisor）

### 4.1 R4 定时任务

```rust
// domain.rs 新增
pub enum TriggerKind { UserAsk, TaskDone, AgentReport, UserAnswer, Timer }
pub struct TimerSpec { pub id: String, pub task: String, pub every: Every, pub thread: ThreadKey }
```

- **gate 扩展点**：`engine.rs:47-60` 的 `match trigger.kind` 是穷举匹配，加 `Timer`
  变体是编译器强制的修改点。授权语义：Timer 是用户显式注册的 → `Explicit/Direct`
  （与 UserAsk 同级），否则无 open ticket 的 thread 会被 `NoTicket` 拒绝
  （`engine.rs:48-56`），定时任务永远起不来。
- **幂等**：`ticket_id(trigger) = tk-{trigger.id}`（`lib.rs:601-603`）已内容寻址，
  timer fire 用 `timer-<task>-<due_slot>` 式 id，重复 fire 天然去重。
- **调度器在 daemon**：tokio interval 轮（500ms tick 与 pass 同拍），到期 →
  `supervisor.receive(Trigger{kind: Timer, ..})`。不放进 engine：engine 保持纯函数、
  无时钟（现 `Trigger.at` 死字段顺带激活，用于审计）。
- **持久化**：store 加 `timer(id PK, task, every_json, thread, next_due, created_at)`
  表（schema v2，启动时 load 进调度轮）。effect 队列维持内存态（现状），timer 表
  补上"重启后定时任务不丢"。

### 4.2 R5 DAG 编排

```rust
// domain.rs Ticket 增加
pub struct Ticket { .., pub prereqs: Vec<String> }   // 依赖的 ticket id
```

- **dispatch 门**：`Runtime::dispatch`（`runtime.rs:134-193`）Launch 分支加判——
  `prereqs` 中存在未 `ended` 的 ticket → 保持 `working/queued`，不消耗 worker slot
  （语义同 `Later`，不计失败）。
- **planner（编排 AI）**：挂在 `receive` 的 Accept 分支后（`lib.rs:216-232`）：
  - `Mandate.scope` 新增 `Plan(Vec<PlanStep>)`；planner 是**一次无工具 LLM 调用**
    （daemon 内，`max_turns: 1`，prompt 要求输出 JSON 步骤数组，每步
    `{title, prompt, depends_on[]}`）。
  - 何时调 planner：`is_hard`（`escalate.rs:56-66`）命中**且**用户没有显式说"只做这一步"
    时。保守取值：planner 失败/输出不可解析 → 回退单 Ticket（现状行为），绝不阻塞。
  - planner 本身也是一次 worker 调用，走同样的 EscalatingExecutor 阶梯——
    aish 拆不动的交给外部 agent 拆。
- **UI**：`workspace.rs` 的 `prerequisites`（FLOW 边）从 domain 的 `Ticket.prereqs`
  投影，替换现在 UI 层自维护的状态。解锁动画（`docs/tui-motion.md` P1）顺带获得
  真实数据源。

### 4.3 store schema v2

```
-- 现有 4 表不动（ticket/assignment/input/effect）
timer(id TEXT PK, task TEXT, every_json TEXT, thread TEXT, next_due INTEGER, created_at INTEGER)
```

`next_assignment`/`next_input` 的 load 丢失问题（`store.rs:203-210` 不读回，靠
Vec 长度重建）顺带修：SELECT 加这两列，`from_persisted` 取 max。

## 5. Worker 执行层搬家

### 5.1 新 crate `aish-supervisor-exec`

`DetachedExecutor` + 6 个自由函数（`record_output/first_line_of/needs_own_pty/
looks_like_unescaped_tool_call/truncate_for_report/sanitize_ticket`，`app.rs:59-399`）
+ `WorkerOutput` 类型移出 app.rs，落进新 crate：

```
aish-supervisor-exec
  deps: aish-supervisor, aish-llm, aish-pty, aish-tools, aish-core, tokio
  提供:
    DetachedExecutor          // 原样，构造参数改显式注入
    WorkerFactory trait       // daemon 与测试的接缝
    llm_session_from_config   // 从 app.rs:1074-1110 上移
```

依赖方向验证：`aish-shell` → `aish-supervisor-exec` → `aish-supervisor`（叶）。
aish-supervisor 本身**仍然不依赖 aish-llm**，Executor trait 契约不变。

```rust
pub trait WorkerFactory: Send + Sync {
    fn build(&self, ticket: &str, dir: &Path) -> Arc<dyn Executor>;
}
```

daemon 用真工厂（LlmSession + 全工具集）；**全量测试工具用假工厂**（脚本化 worker，
见 §8）——这是 R2 测试工具的架构基础。

### 5.2 AskUserTool 的跨进程语义

daemon 内 `run_ask_user_request`（写终端 TUI）不可用。替换为 IPC 回调实现：

worker 调 ask_user → 工具向 daemon 投 `Report{state: Waiting, question}` 并阻塞等
answer（带 budget 超时）→ 面板 500ms 轮询看到 `person/answer` → 用户 `a` 回答 →
`Answer` 请求 → daemon 唤醒工具，answer 作为工具结果返回 worker。

这比"从工具集剔除"正确：模型不会因为工具缺失而把提问当文本输出
（`looks_like_unescaped_tool_call` 是兜底不是正路）。InProcess 模式维持终端 TUI 实现。

### 5.3 上下文管理

- worker 上下文：`SpawnConfig { context_messages: vec![], system_message: Some(String::new()),
  prompt_context: MainChat }`（`app.rs:227-238`）原样保留——每个 worker turn 是
  干净子会话，daemon 不需要 ContextManager。
- planner 上下文：单 turn 无工具，输入 = 任务文本 + 目录树摘要（`glob` 顶层）。
- `llm_session_from_config`（`app.rs:1074-1110`）上移到 aish-supervisor-exec，
  daemon 与 shell 共用同一构建路径（模型、rotation、工具附录一致）。

## 6. Shell 侧改造

### 6.1 SupervisorClient trait（唯一的接缝抽象）

```rust
// aish-shell 内新模块 supervisor_client.rs
pub trait SupervisorClient: Send + Sync {
    fn delegate(&self, trigger: &Trigger) -> Result<(), ClientError>;
    fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError>;
    fn retry(&self, ticket: &str) -> Result<(), ClientError>;
    fn stop(&self, ticket: &str) -> Result<(), ClientError>;
    fn view(&self) -> Result<ViewSnapshot, ClientError>;   // view() + output 尾部
    fn schedule(&self, spec: &TimerSpec) -> Result<(), ClientError>;
}
```

两个实现：

- `InProcessClient`：包现有 `Arc<Supervisor>` + `Runtime` + `Store`，行为 = 今天
  （`pass_detached` 仍由 shell 的 prompt 迭代/面板 on_idle 驱动）。
- `DaemonClient`：Unix socket 客户端（抄 `SandboxClient` `client.rs:23-53` 形态）。

`run_fullscreen_mode` 的 Hooks 实现（`app.rs:1622-2019`）改为持
`Arc<dyn SupervisorClient>`：`snapshot()` 走 `view()`、`on_key/on_composer` 走对应
请求、`on_idle` **变 no-op**（daemon 模式 pass 由 daemon 时钟驱动；InProcess 模式
保留现 run_pass）。aish-tui 的 `AppHooks` trait 本身**零改动**（它已经是纯契约，
`aish-tui/src/app.rs:166-207`）。

### 6.2 /delegate 与 /schedule

- `/delegate`（`app.rs:1567-1581`）：`delegate_trigger`（`app.rs:424-445`，纯函数）
  保留在 shell 侧算 id/thread，然后 `client.delegate(&trigger)`。失败时（daemon 模式
  socket 断开）→ 自动重连一次 → 仍失败 → 降级提示 + 就地 InProcess 接管。
- `/schedule <every|cron> <task>`：新 slash 命令（readline.rs `SlashCommandMeta` 注册，
  抄 `/delegate` 的 keywords 模式），走 `client.schedule`。面板 TASKS 页加定时任务区。

### 6.3 启动装配（app.rs run()）

config 新键（`crates/aish-config/src/model.rs`，写法照 `pty_daemon_enabled`，
`model.rs:689-690`）：

```rust
/// Supervisor process mode. `auto` tries the resident daemon and falls back
/// to in-process (today's behavior) when the daemon cannot start.
#[serde(default)]            // Default = Auto
pub supervisor: SupervisorConfig,   // { mode: Auto|Daemon|Local }
```

同步更新 `CONFIGURATION.md`。

```
mode = config.supervisor.mode (auto|daemon|local)
if mode != local:
    if let Ok(client) = ensure_daemon():        // 发现→存活→按需 spawn（≤8s）
        self.supervisor_client = DaemonClient(client)
if still none:
    <现有装配路径原样：Store 恢复 3969-3988 + Runtime 3997-4012>
    self.supervisor_client = InProcessClient(..)
```

daemon 模式下 shell 不再打开 supervisor.db（单写者归 daemon）；
`AISH_SUPERVISOR_WORK_ROOT` 语义不变，daemon 读取（`app.rs:1588-1595` 逻辑上移）。

## 7. Daemon 主循环

```rust
// aish-cli 新模块 supervisor_daemon.rs
pub fn run_supervisor_daemon(socket: PathBuf) -> io::Result<()> {
    tty_watchdog::disarm();
    let config = load_config();                    // AISH_DAEMON_* env 转发
    let supervisor = restore_supervisor();         // store.load + from_persisted
    let store = Store::open(Location::default_file())?;
    let factory = RealWorkerFactory::new(config)?; // LlmSession + 工具 + probe
    let runtime = Runtime::new(supervisor).with_report_hook(save_hook(store));
    let timers = TimerWheel::from_store(&store);

    loop {
        timers.fire_due(|t| supervisor.receive(timer_trigger(t)));
        runtime.pass(factory.build);               // 同步 drain + 每 worker 线程
        supervisor.save(&store);                   // 单写者：状态变更即持久化
        serve_pending_requests(&listener, ..);     // 非阻塞 accept + 行协议
        thread::sleep(PASS_TICK);                  // 500ms
    }
}
```

- 每 worker 一个 `std::thread::spawn`（`runtime.rs:284` 现状），线程内
  `Handle::block_on`——daemon 自建 multi-thread tokio runtime（替代 shell 的
  `tokio_runtime_for_ui` 借用，`app.rs:4012`）。
- `serve_pending_requests`：每连接一线程（`daemon.rs:164-230` serve_connection 模式），
  读请求行 → `id` 匹配 → 分发到 supervisor 命令 → 写响应行。多客户端并发安全由
  Supervisor 的单写者互斥保证（`parking_lot` 内部锁）。
- 报告 hook：`on_report` → `supervisor.save(&store)`（`app.rs:3997-4007` 原逻辑），
  daemon 模式下这就是唯一的持久化触发点 + 主循环兜底 save。

## 8. R2：独立 agent 全量测试工具

### 8.1 三层测试栈

| 层 | 载体 | 覆盖 |
|---|---|---|
| T1 内核纯函数 | `aish-supervisor` 单测（现有 107 个基础上扩） | gate Timer 分支、prereq 门、timer 幂等、schema v2 往返 |
| T2 daemon 端到端 | `crates/aish-cli/tests/supervisor_daemon.rs`（新，cargo test） | 真 socket、真进程、**FakeWorkerFactory** |
| T3 实况场景 | `crates/aish-cli/tests/supervisor_live.rs`（`#[ignore]`，`AISH_LIVE_SUPERVISOR=1` 门控） | 真 LLM / 真外部 agent |

### 8.2 T2：FakeWorkerFactory（测试工具的核心）

```rust
struct ScriptedWorker { script: Vec<ScriptStep> }   // 测试专用 Executor
enum ScriptStep { Report(Report), Sleep(Duration), Ask(String), Panic, Hang }
```

`WorkerFactory` trait（§5.1）让 daemon 测试不依赖 LLM/外部 agent：测试里 spawn 真
daemon 进程（`current_exe --supervisor-daemon --supervisor-socket tmp.sock`），
env `AISH_SUPERVISOR_TEST_FACTORY=scripted` + 脚本文件路径 → daemon 用 ScriptedWorker
替身。验证场景（每个 = 一个 `#[test]`，全部走真 IPC）：

| 场景 | 断言 |
|---|---|
| delegate → worker Ready → view 可见 | ticket 状态机 `Working→Review`，worker 归属正确 |
| worker Ask → 客户端 Answer → 继续 | `person/answer` 出现且消失，IPC 阻塞工具被唤醒 |
| worker 失败 → escalate 下一档 | `attempted` 记录、最终 GiveUp 报告 |
| 外部 worker 声明 → verify 拒绝 | NOT VERIFIED → 当作失败继续升级（`verify.rs` 路径） |
| Stop → Cancel effect → worker 线程退出 | slot 释放，新任务可排 |
| **shell 退出任务不死** | 客户端进程 kill 后 worker 继续跑完，新客户端 view 读到 Ready |
| **daemon 重启恢复** | kill -9 daemon → 重启 → ticket/assignment/input 从 store 复原，未完成 effect 重 enqueue |
| 定时任务 | Schedule 1s 周期 → 到期自动建 Ticket → Unschedule 后不再 fire |
| 定时任务重启不丢 | 注册 → kill daemon → 重启 → timer 表恢复 → 到期 fire |
| DAG | planner 脚本（FakeFactory 返回计划）→ 3 ticket 依赖链 → 按序执行 → prereq 完成才 Launch |
| 多客户端并发 | 两个客户端同时 View/Answer，无交错损坏（行协议 id 匹配） |
| Shutdown | 排空 → save → exit 0 → socket 文件清理 |

### 8.3 T3：实况场景（真应用常见用例）

`#[ignore]` + 环境门控，CI 手动触发，覆盖用户真实用法：

1. **内置 worker 完成小任务**：delegate "在此目录创建 hello.txt 写入固定内容" →
   Ready → verify 直通（内置信任）→ 文件存在。
2. **外部 agent 接手难任务**：delegate 含 "refactor" 标记词的任务（有 claude/omp 时）
   → External 档被选中 → 只读 verify VERIFIED。
3. **无外部 agent 的兜底**：PATH 清空环境 → `aish --exec` 兜底档完成任务。
4. **定时任务实况**：every 5s 的"检查 git status 并汇报" → 两轮后 Unschedule。
5. **面板接管**：起 daemon → delegate → 新开 shell 进 panel → `a` 回答 worker 提问
   → worker 收到继续。

### 8.4 回归保障（PTY 功能不变）

- `fullscreen_panel.rs` 三个用例必须继续全绿（InProcess 回退路径与今天等价）。
- 新增 `pty_daemon_config.rs` 不动。
- `aish -c` / `aish resume` / PTY daemon 17 种帧协议：零改动，由现有测试覆盖。

## 9. 落地阶段

| 阶段 | 内容 | 验证 |
|---|---|---|
| **D0** | `aish-supervisor-exec` crate：DetachedExecutor + 辅助函数 + `llm_session_from_config` 上移；shell 改引用；`WorkerFactory` trait | `cargo test --workspace` 全绿（纯搬家） |
| **D1** | daemon 骨架：flag + socket + sidecar + 主循环（pass + serve + save）+ Ping/Shutdown | T2 前 2 个场景 |
| **D2** | IPC 全请求集 + `SupervisorClient` trait + `DaemonClient`；shell 装配 auto/local 回退 | T2 场景 1-7；`fullscreen_panel.rs` 全绿 |
| **D3** | 面板切 Client 数据源；`/delegate` 走 IPC；AskUserTool IPC 化 | T3 场景 5；面板 PTY 测试 |
| **D4** | Timer：domain 变体 + gate + 调度轮 + timer 表 + `/schedule` | T2 场景 8-9 |
| **D5** | DAG：prereqs + dispatch 门 + planner | T2 场景 10 |
| **D6** | T3 实况场景 + `scripts/supervisor-smoke.sh` | T3 全部 |
| **D7** | systemd 用户单元（可选）+ `CONFIGURATION.md`/文档更新 | `make ci-check` |

D0–D3 完成 = 隔离达成（R1/R3）；D4–D5 = 定时与编排（R4/R5）；D6 = 测试工具（R2）。
每阶段独立可回退：D2 的 auto/local 回退保证任何一步失败都不影响现有 PTY 功能。

## 10. 风险与取舍

| 风险 | 影响 | 缓解 |
|---|---|---|
| daemon 与 shell 的 config 漂移（模型/密钥改了，daemon 还用旧的） | 中 | shell 检测 config mtime 变化 → 提示重启 daemon；v1 不做热重载 |
| LlmSession 在 daemon 内构建与 shell 有差异（技能/记忆/MCP） | 中 | §5.3 共用 `llm_session_from_config`；D0 后加构建等价性测试（同 config 产出同工具集清单） |
| worker 输出轮询延迟（500ms）不如进程内即时 | 低 | 面板 tick 本来就是 500ms；v2 可升级帧协议推流 |
| `aish --exec` 兜底档在 daemon 内递归 spawn daemon | 中 | `AISH_SUPERVISOR_DAEMON=1` 守卫（§2） |
| store schema v2 迁移（旧库无 timer 表） | 低 | `CREATE TABLE IF NOT EXISTS`；现有 4 表不动 |
| FakeFactory env 只该在测试生效 | 中 | daemon 启动时校验：非 `cfg(debug_assertions)` 且 env 存在 → 拒绝启动该模式并告警 |
| 双写者残留（shell 降级瞬间） | 中 | daemon 模式下 shell 永不打开 store 文件（§6.3）；降级前先 Shutdown daemon |

## 11. 与现有文档/代码的关系

| 现有 | 处置 |
|---|---|
| `docs/tui-superagent.md` §3「2s ticker 常驻循环」 | 本设计以 daemon 时钟真正实现它；shell 内 InProcess 路径维持 prompt 迭代驱动 |
| `docs/tui-superagent.md` §7 trigger/receipt/kv 表 | receipt 继续不建（内容寻址幂等够用）；timer 表取代 kv 的位置 |
| `docs/tui-motion.md` | 零冲突；FLOW 解锁动画从 domain `prereqs` 获得真实数据 |
| `app.rs:4118-4120` 过时注释（"neither Send nor Sync"） | D0 搬家时删除 |
| `Location::default_file()` 不认 `session_db_path` | D4 顺带修：优先 config，缺省 `~/.local/share/aish/supervisor.db` |
| CLAUDE.md「全屏 TUI 未接线」 | 本分支已接线，D7 一并更新 |
