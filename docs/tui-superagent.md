# TUI Superagent / Supervisor 设计

状态：**设计**（未实现）。取代 `docs/tui-fullscreen.md` 中「FLOW 画布 + 静态四页」的临时方案。
参考实现：
- `/home/xzx/nfs/xzx/github/aish/dsh-superagent-prototype`（架构与状态机，TypeScript）
- `/home/xzx/nfs/xzx/github/aish/troupe`（面板布局与视觉语言，TypeScript）

## 0. 为什么需要重做

前一版全屏方案只回答了「怎么画」：四个 tab、一份 `SupervisorSnapshot`、`AgentLine` 六个字段。它没有回答「supervisor 如何组织工作」，于是画出来的东西没有可操作性——agent 列表是只读的，没有授权、没有派工、没有等待人的语义、没有失败恢复。

dsh-superagent 给出的是**另一层东西**：一套把「一段授权工作」从受理推进到结束的状态机，以及保证它崩溃后可恢复的持久化边界。TUI 只是这套状态机的视图与操作面。

因此本文档的重心是**状态机**，UI 是它的投影。

## 1. 三层结构

```
┌────────────────────────────────────────────────────────────┐
│  视图层  aish-tui                                          │
│  四页投影 + 键盘操作 + 40ms 动画                            │
│  只读 ViewModel，只发 Command                               │
└────────────────────────┬───────────────────────────────────┘
                         │ Command（不可变意图）
                         │ ViewModel（不可变快照）
┌────────────────────────▼───────────────────────────────────┐
│  领域层  aish-supervisor                                    │
│  Engine：唯一写入者，同步事务                                │
│  Trigger → Eval → Mandate → Ticket → Assignment            │
│  纯函数：stage / gate / canRetry / waitsForPerson            │
└────────────────────────┬───────────────────────────────────┘
                         │ Effect（持久化队列）
┌────────────────────────▼───────────────────────────────────┐
│  执行层  aish-llm / aish-pty / aish-supervisor::agents      │
│  worker 阶梯：aish 子会话 → 本机已安装的编码 agent           │
│  （claude / codex / omp / opencode / pi）→ aish --exec      │
│  每个 Ticket 一个独立 PTY + 一个目录                        │
└────────────────────────┬───────────────────────────────────┘
                         │ Report（结构化）或 Claim（外部 agent 的散文）
┌────────────────────────▼───────────────────────────────────┐
│  校验层  aish-supervisor::verify                            │
│  内置 aish 回合：直接采信（工具就是它自己跑的）               │
│  外部 agent：另起一个只读回合核对声明与目录，再决定           │
└────────────────────────────────────────────────────────────┘
```

**单向数据流**：Command 进、Effect 出、ViewModel 上浮。视图层永不直接改状态，领域层永不直接画屏。

**分派与校验分离**：supervisor 不自己完成任务。它挑一个 worker（`escalate::plan`）、
把活交出去，再按 `verify::trust` 决定是否需要独立核对。见 §5.4 与 §6b。

## 2. 领域模型（照搬 dsh，按 aish 裁剪）

### 2.1 实体

| 实体 | 关键字段 | 状态 | 在 aish 的角色 |
|---|---|---|---|
| **Trigger** | `id`（内容寻址）、`kind`、`actor`、`human`、`text`、`at`、`thread` | 无状态，`disposition` 记录去向 | 一次输入事件：用户提问、后台任务完成、子代理回报、定时检查 |
| **Thread** | `key`、`pending[]`、`evaluating?`、`subscriptions[]` | 派生：`evaluating / queued / subscribed / dormant` | 一串相关 Trigger 的一致性边界；**同一时刻最多一个 Eval** |
| **Eval** | `id`、`triggerIds[]`、`strength`、`deadline`、`pausedAt?` | 进行中 → Decision；超时重排 ≤2 次后 `unavailable` | 判断「这批 Trigger 是否该起活」 |
| **Decision** | `kind`、`reason[]`、`strength`、`ticketId?` | `accept / ignore / stop / unavailable` | 判定结果与审计 |
| **Mandate** | `strength`、`policyVersion`、`basis`、`scope` | 不可变；仅人 stop 或 policy 失效可撤 | **为什么这段活可以做、能做多远** |
| **Ticket** | `id`、`title`、`mandate`、`stage`、`inputs[]`、`assignments[]` | 见 §2.2 | 一个授权工作单元 |
| **Assignment** | `id`、`state`、`report?` | `pending / running / ended` | Ticket ↔ worker 会话的绑定 |
| **Report** | `state`、`summary`、`question?` | `progress / waiting / ready / blocked / failed / dropped` | worker 回传的结构化事实 |

### 2.2 Ticket stage（纯函数，首中即止）

照搬 `dsh/stage.ts` 的判定顺序：

| 顺序 | Stage | 条件 | 面板标签 | 谁能推进 |
|---|---|---|---|---|
| 1 | `ended` | `ended == true` | — | — |
| 2 | `person/delivery` | 输入投递失败，重试中 | 输入未送达 | 自动重试 |
| 3 | `person/answer` | 有开放 `attention` | **等你回答** | 人 |
| 4 | `person/review` | 最新 Report 是 `ready` | **等你审阅** | 人 |
| 5 | `person/blocked` | Report `blocked`/`failed` 且此后无人发言 | **卡住 / 失败** | 人 |
| 6 | `working/queued` | 无 Assignment 或 pending | 排队中 | slot 释放 |
| 7 | `idle` | Report `waiting` 或 Assignment 已结束 | 等 Trigger | Trigger |
| 8 | `working` | 其余 | 工作中 | worker |

**关键不变量**：只有结构化 `attention` 才能进入 `person/answer`。禁止从自由文本推断「在等人」——这是 dsh 明确拒绝的概念，也是面板安静的前提。

```mermaid
stateDiagram-v2
    [*] --> Queued: accept → Ticket + Assignment(pending)
    Queued --> Working: slot 获取成功
    Working --> Answer: report(question)
    Working --> Review: report(ready)
    Working --> Blocked: report(blocked/failed)
    Blocked --> Working: 人的新消息 / retry
    Answer --> Working: 人的回答
    Review --> Ended: 人确认
    Working --> Idle: report(waiting)
    Idle --> Working: 订阅线程新 Trigger
    Ended --> Idle: 人消息 resume（Mandate 重验）
```

### 2.3 与 aish 现有能力的映射

| dsh 概念 | aish 实现 | 状态 |
|---|---|---|
| Main Session（orchestrator） | 主 `LlmSession`；`/delegate` 是唯一入口 | 已有 |
| Executor Session（worker） | 内置 `aish_llm::spawn`；外部 CLI 走 `agents::invoke` | 已有 |
| 能力/角色路由 | `escalate::choose` / `escalate`：难任务与失败升级 | 已有（dsh 本身没有，是本实现的补充） |
| worker 目录隔离 | `ticket_dir()` + 每 Ticket 一个独立 PTY | 已有 |
| worker slot | `MAX_WORKERS`（`assignment_started`）+ `Later` 不消耗预算 | 已有 |
| Report | `Report { state, summary, question }`，`assignment.worker` 记录执行者 | 已有 |
| 结果校验 | `verify`：外部 agent 的声明必须由独立只读回合确认 | 已有（dsh 只有 review 标签） |
| Channel 回写 | 面板的 notice/log 区 | 已有（无外部 Channel） |
| Policy / Gate | `engine::gate` + `admission` 最小版 | 部分 |
| SQLite store | `store.rs`：ticket / assignment / input / effect | 已有 |

## 3. 控制循环

照搬 dsh 的 **pass 心跳 + 串行 pump**：

```mermaid
sequenceDiagram
    participant T as 2s ticker
    participant P as Pass (串行 pump)
    participant E as Effect 队列
    participant G as Engine
    participant W as worker

    T->>P: request()
    Note over P: 并发请求合并为一次后续 pass
    P->>E: kick() 派发到期 effect
    E->>W: launch / deliver
    P->>G: evaluate_due()
    G->>G: 过期 Eval → 重排或 unavailable
    G->>G: pending Thread → start Eval
    G->>E: 事务内 enqueue(effect)
    W-->>G: report / turn_end
```

**pass 不是工作单元**，是调度心跳。它只做三件事：
1. 派发到期 effect；
2. 让过期 Eval 重排或判 `unavailable`；
3. 为有 pending Trigger 的 Thread 启动 Eval。

**在新 TUI 里**，pass 由两处驱动：2s 定时器，以及每次用户按键后的 `request()`（保证操作立刻反映）。

## 4. 授权模型（最小可用版）

dsh 的 gate 有 4 种途径（addressed / admission / followup / bot）。aish 是单人本地 shell，不是多人 IM，**只保留两条**：

```
gate(trigger):
  # 用户直接输入的问题 → 显式授权
  if trigger.human and trigger.kind == UserAsk:
      return ADMITTED(explicit, via=direct)

  # 系统事件（后台任务完成、子代理回报）→ 仅在已有 Ticket 时视为 followup
  if trigger.kind in {TaskDone, AgentReport}:
      if thread.has_open_ticket:
          return ADMITTED(inferred, via=followup)
      return NOT_ADMITTED(no_ticket)

  # 其余一律不自动起活
  return NOT_ADMITTED(not_a_request)
```

**强度语义**（照搬）：
- `explicit`：用户明确要求 → 可做大改动、可越界。
- `inferred`：系统推断（续做已有工单）→ 只做小改动，超范围必须 `report dropped` 交回人。

**恢复时重验**：`ended` 的 Ticket 收到新消息要 resume，必须重新 `revalidate(mandate)`——policy 版本变了就不能凭旧授权复活。

## 5. 并发与隔离

### 5.1 worker slot

```rust
// 照搬 dsh 的 dsh.ts:WorkerSlots：人消息可用额外 1 个 slot
fn can_start(&self, by: WakeSource) -> bool {
    let limit = self.max_workers + if by == WakeSource::Person { 1 } else { 0 };
    self.used() < limit
}
```

不变量：**新工作永远不能挡住人继续已有工单**。

### 5.2 每 Ticket 一个会话 + 一个目录

```rust
struct TicketExecution {
    session: LlmSession,   // create_subsession()，独立上下文与取消令牌
    dir: PathBuf,          // <work_root>/<ticket_short_id>
    jobs: Vec<JobHandle>,  // 后台任务
}
```

`aish-llm::spawn` 已是 `async` 且每次 `create_subsession()`，天然支持并发——这是整件事可行的前提。当前 `AgentTool` 串行只是工具层的等待策略，`Ticket` 层可以直接并发跑多个。

### 5.4 worker 阶梯（谁来做这件事）

supervisor 只分派，不自己完成。谁是 worker 由 `escalate::plan` 决定：

| 档位 | worker | 何时选它 |
|---|---|---|
| 1 | 内置 aish 回合（`aish_llm::spawn`） | 默认。普通任务走这里，最便宜、无需外部依赖 |
| 2 | 本机已安装的编码 agent | 任务文本命中「难」标记（refactor / migrate / across the codebase…），或第 1 档失败 |
| 3 | `aish --exec`（子进程） | 前两档都没有可用者。**新装系统只有 aish 时，这一档保证仍有人干活** |

第 2 档按固定顺序探测 `PATH`：`claude` → `codex` → `omp` → `opencode` → `pi`。
全都是**无头**调用（`claude -p`、`codex exec`、`omp -p`、`opencode run`、`pi -p`）——
交互式 TUI 会抢走终端，那正是面板存在的意义所在。

一台机器上什么都没装是完全正常的情况：探测不到就跳过，最后一档总是 `aish --exec`。
所以「没有 codex」不是错误状态，而是缺省状态。

升级是**自动**的：某个 agent 起不来（没装 / 未登录 / 超时 / 无输出）时，
`DetachedExecutor` 在一次 `run` 内就继续走下一档，不需要用户点 retry。
每个 Ticket 记下已经试过的 agent（`attempted`），升级永不重复同一个。

`aish --exec` 因此必须真的能干活：它携带完整工具集（`worker_tools`），
并且绝不把「模型把工具调用当文本输出」这种空转让给调用方——
`looks_like_unescaped_tool_call` 会认出来并让它以非 0 退出。

### 5.3 后台任务

照搬「turn 结束但仍有后台任务时保持 worker slot、不报 waiting」：

- turn 结束且 `jobs` 非空 → 仍占 slot，stage 保持 `working`；
- 后台任务完成 → 唤醒同一 slot 继续；
- 30 分钟上限：杀 shell job、报 `waiting`。

## 6. 失败与重试

| 分类 | 判定 | 处理 |
|---|---|---|
| transient | 网络类（timeout / reset / 5xx） | 指数退避 2s→60s，最多 3 次 |
| Later | 无 slot / 暂停 | 延迟但不计失败次数 |
| permanent | 其余 | 立即 `report failed`，转 `person/failed` |
| Eval 超时 | deadline 到期 | 重排 ≤2 次，之后 `unavailable`（可 dismiss） |

health：每个 effect kind 连续 3 次失败 → 面板报错（照搬 `FAILURES_BEFORE_ERROR`）。

## 6b. 校验（检查另一半）

分派的另一半是检查。`Report` 有两种可信度，由 `verify::trust` 区分：

- **内置 aish 回合**：直接采信。工具就是它在这个进程里跑的，transcript 就是记录。
  再查一遍等于让同一个模型自我认证，什么都证明不了，还要多花一整个回合。
- **外部 agent**：它交回的是**散文**。「我创建了 `src/api/refresh.ts`」这句话，
  在文件存在与不存在时长得一模一样，读是读不出区别的。

所以外部 agent 报 `ready` 时，另起一个只读回合核对：把声明和目录给它，要求首行
只回 `VERIFIED` 或 `NOT VERIFIED`。三条约束，每一条都是为了让这个检查真的能证伪：

1. **只给只读工具**（`read_file` / `glob` / `grep`）。能写的检查者会顺手补上缺口，
   而补过的缺口就不再是「worker 做过这件事」的证据了。
2. **只认首行**。判词必须在第一行，所以一段啰嗦但里面碰巧出现 "VERIFIED" 的回答
   不会被判成通过；空回答、读不懂的回答一律算**未通过**——不可读的检查不是通过。
3. **`NOT VERIFIED` 先于 `VERIFIED` 匹配**，因为前者包含后者。

未通过的外部结果不会报给用户当完成，而是当作该 worker 的失败继续升级。
「清了但没确认」因此变成 `person/failed` 并附上检查者给的理由，而不是一个漂亮的 `ready`。

## 7. 持久化

最小集（照搬 dsh 的「先存后做」）：

```sql
ticket(id, title, mandate_json, stage, ended, created_at, updated_at)
assignment(id, ticket_id, state, report_json, started_at, ended_at)
input(ticket_id, seq, kind, payload_json, delivered_at, read_at)
effect(seq, kind, payload_json, attempts, due_at, generation, error)
trigger(id PRIMARY KEY, payload_json, disposition_json)   -- 内容寻址，幂等
receipt(id PRIMARY KEY, state)                            -- outbox 幂等
kv(key PRIMARY KEY, value)
```

**为什么需要 effect 队列**：领域事务里不能做 IO。命令在事务内 `enqueue(effect)`，提交后才执行。崩溃后重启，未完成的 effect 仍在表里，这是「已决定要做的动作绝不丢失」的唯一实现方式。

**为什么需要 receipt**：同一回复/派工永不二次执行。`INSERT OR IGNORE` + 内容寻址 id 即幂等。

## 8. TUI 投影（四标签，troupe 外观）

数据全部来自 `Supervisor::view()` 的只读投影，不 fold 历史。`draw()` 是
`(Workspace, Palette, W, H)` 的纯函数，所以布局可以在没有终端的情况下用金标准测试。

外观照 `troupe`：

```
 row0  aish  <mission>  ·  <stage>            ◆ N needs you  ·  HH:MM
 row1   1 MISSION   2 AGENTS   3 TASKS   4 LOG
 row2                                          <goal 右对齐>
 row3  ──────────────────────────  chrome 满宽横线
 row4  ▌ ◆ <name> waits on you · <question>              o Open window
 row5  (空行)
 body  左列 27 列（含 │ 分隔）          右列自 29 列起
       ─ ROLES ─ / ─ STAGES ─ / ─ ACTIVITY ─   ─ FLOW ─ + 选中工单的 detail + live window
 foot  ❯ <草稿>                                       ctx N%
       ↑↓ select  a answer  s say  r retry  x stop  Tab tabs  1-4 tab  q close
```

- **左列**：ROLES 按依赖深度优先排列（`▸` 选中、`└` 有前置、状态字形、耗时）；
  STAGES 用 `✓ ● ◆ ◇ ○` 表并右对齐进度；ACTIVITY 是时间戳 + 文本。
- **右列**：FLOW 是真图——26 格圆角框、`┬/│/├─▶` 连线、前置未完成时用虚线 `╎`；
  下面是选中工单的 detail 字段块与它的 live window 方框。
- **调色板**：12 色（`bright accent accentBright chrome warn ok error dim coral
  cyan violet pink`），24-bit，**不使用 Nerd Font 字形**，只有制表符与几何符号。
- **状态词**：`planned / working / idle / waits on you / done / blocked / failed`
  （`AgentState::phrase()`），不是内部枚举名。

键位：

| 键 | 动作 | 条件 |
|---|---|---|
| `j/k` `↑↓` | 移动选中 | 全部 |
| `1-4` / `Tab` | 切标签 | 全部 |
| `a` | 回答（打开输入行） | 仅选中行 `waits on you` |
| `s` | 对选中工单发消息 | 有选中行 |
| `r` | retry | 仅 `canRetry` |
| `x` | 停止工单 | 非 `done` 行 |
| `Esc` | 关闭输入行 | 输入行打开时 |
| `q` / `Ctrl+C` | 退出全屏 | 全部（`q close` 永远优先保留） |

**提示栏只显示「当前选中行真正可用」的键**：在没有问题的行上显示 `a answer`
会让人以为按键坏了，而不是以为它不适用。窄终端先从最不重要的提示开始丢，
`q close` 最先保留——出口不能被截掉。

### 8.1 输出隔离（全屏期间不许别人写屏）

面板占用终端时，其它代码仍在写 fd 1：worker 的 tracing 行、spinner、
工具里的 `print!`。直接写会落在画面上，而**长到能触发滚屏的写入无法靠重绘修复**——
滚的是画面本身，重绘只会把它画在错误的位置。

所以 `aish-tui::quiet` 在面板存续期间把 fd 1 移到一个**有人排空的管道**上
（没人读的管道写满会永久阻塞写入者），面板自己通过一份真实终端的副本绘制；
退出时按所有路径（含出错路径）恢复 fd 1。管道里吞掉的内容不再显示，
但会被计数，以便告诉用户「有输出被抑制」而不是假装什么都没发生。

## 8b. 常驻调度 + 多子代理 + 对话（新增需求）

前三节描述的是「被动监督一个正在跑的回合」。实际要的是一个**常驻调度器**：它不等用户输入，自己维持多路子代理在跑，用户随时能看、能插话、能叫停。

### 8b.1 三条新增不变量

| # | 不变量 | 违反后的症状 |
|---|---|---|
| 1 | **常驻循环必须存在**：无输入时 pass 仍按 tick 推进 | 子代理完成了没人处理，ticket 永久卡在 `Working` |
| 2 | **每个并发子代理独占一个 worker 会话**：`create_subsession()` 返回 own 值，move 进任务 | 共享会话导致上下文串味、取消互相牵连 |
| 3 | **对话不是新 Ticket**：对某个 worker 说话 = 向该 Ticket 投递 Input | 每次追问都新建工单，历史碎片化 |

### 8b.2 常驻循环

```
            ┌──────────── 2s ticker ────────────┐
            │                                    │
            ▼                                    │
   ┌────────────────┐   effect 非空    ┌─────────┴────────┐
   │  Pass (串行)    │ ───────────────▶ │  Effect runner    │
   │                 │                  │  Launch/Deliver/  │
   │  1. 派发 effect  │ ◀─────────────── │  Cancel           │
   │  2. Eval 超时重排 │   完成/失败       └─────────┬────────┘
   │  3. 启动 pending  │                            │
   └────────┬────────┘                             ▼
            │                             ┌──────────────────┐
            └────────────────────────────▶│ worker task      │
                                          │ (own LlmSession) │
                                          │ spawn → report   │
                                          └──────────────────┘
```

关键点：**pass 与 worker 是异步的两层**。pass 只决定「谁该跑」，worker 在自己的 tokio 任务里跑并回传 `report`。

### 8b.3 worker 生命周期

```rust
struct WorkerHandle {
    ticket_id: String,
    cancel: Arc<CancellationToken>,
    join: JoinHandle<()>,
}
```

- `Launch` effect → `parent.create_subsession()` → move 进 `tokio::spawn`；
- worker 内部调 `spawn(...)`，把 `SpawnResult` 转成 `Report` 回传 supervisor；
- `Cancel` effect → `cancel.cancel()`，等 join，回传 `Report{failed,"cancelled"}`；
- worker 结束必然释放 slot，**panic 也要释放**（用 guard）。

### 8b.4 对话模型

| 用户动作 | 领域操作 | 效果 |
|---|---|---|
| 在主提示符输入 | `receive(Trigger::UserAsk)` | 新建 Ticket + Launch |
| 在面板里对某个 worker 说话 | `receive(Trigger::UserAnswer{thread=ticket.thread})` | 追加 Input + Deliver |
| 面板里 `a` 回答提问 | `answer(ticket_id, text)` | 清 attention + Deliver |
| 面板里 `s` 停止 | `stop(ticket_id)` | Cancel + Ended |

「对话」不等于「新任务」——同一个 Ticket 的 thread 上所有消息都走 `Deliver`，worker 的 `LlmSession` 保留自己的上下文。

### 8b.5 多子代理显示

面板的 `AGENTS` 页列出每个 worker：ticket 标题、agent 类型、已耗时、当前工具、最后一行输出。数据来自 worker 回传的 `Report` + supervisor 的 `TicketRow`，不额外开数据通道。

### 8b.6 对落地阶段的修正

原 S2 只说「接 create_subsession」，不够。修正为：

| 阶段 | 内容 |
|---|---|
| **S2a** | 常驻 pass 循环（2s tick + on-demand），effect runner 空实现（只打日志） |
| **S2b** | worker 真实执行：Launch → subsession → spawn → report 回传；Cancel |
| **S2c** | 主提示符接线：AI 分支的提问调 `supervisor.receive()` |
| **S2d** | 面板对话：`a` 回答 / `s` 停止 / 对选中 worker 追加消息 |

## 9. 落地阶段

| 阶段 | 内容 | 状态 |
|---|---|---|
| **S0** | 领域类型 + `ticket_stage`/`can_retry` 纯函数（无 IO、无 UI） | 完成 |
| **S1** | Engine 同步事务 + effect 队列 + `Later` 不计失败 | 完成 |
| **S2** | 真跑 worker（内置 `aish_llm::spawn`）+ slot 闸门 + 每 Ticket 独立 PTY | 完成 |
| **S3** | TUI 投影到 `screen`/`workspace`，troupe 外观；操作发 Command | 完成 |
| **S4** | SQLite 持久化 + 重启恢复 | 完成 |
| **S5** | worker 阶梯：探测外部 agent、自动升级、`aish --exec` 兜底 | 完成 |
| **S6** | 结果校验：外部 agent 的声明必须由只读回合确认 | 完成 |
| **S7** | fd 隔离：全屏期间 stray 输出不进画面 | 完成 |

**验证方式**：S0/S1/S5/S6 用纯单测钉死（无 IO，无模型）；S2/S4 用真实
`crates/aish-cli/tests/fullscreen_panel.rs`（`libc::openpty` 自建 PTY，不依赖 tmux 或外部 Python 绑定）；
S3 用金标准行断言（纯函数，无终端）。

## 10. 明确不做

| 不做 | 理由 |
|---|---|
| GitHub / Feishu Source | aish 是本地 shell；Trigger 只有用户输入、后台任务、子代理 |
| 多人授权名单、admission 表 | 单人本地环境无此概念 |
| PR 跟随与合并闭环（`follows`） | 无 PR 概念 |
| prompt 版本修订与 `mayRead` | dsh 为解决 harness 模型演进而设，aish 不需 |
| React 面板 / HTTP 路由 | TUI 自绘 |
| dsh 的后台 job kill 机制细节 | aish 有自己的进程模型，只保留「后台任务占 slot、完成唤醒」的概念 |

## 11. 与现有代码的关系

| 现有 | 处置 |
|---|---|
| `crates/aish-tui/src/{render,screen,workspace,app}.rs` | 保留；`workspace.rs` 重写为 troupe 布局，`quiet.rs` 新增 |
| `workspace.rs` 的 `Workspace { agents, stages, log, tasks, prerequisites, reviews, window }` | 由 `Hooks::snapshot` 从 `Supervisor::view()` 投影 |
| `crates/aish-supervisor` | 新建：domain / engine / stage / runtime / store / agents / escalate / verify |
| `workspace-demo` | 保留为布局预览工具（无终端也可一眼看布局） |
| `readline.rs` 的 Shift+Tab | 与 plan 模式解绑，改为「PTY ↔ 全屏」切换；plan 模式保留在 F2 |
| `crates/aish-cli/src/main.rs` | 新增 `--exec`：aish 作为被调用 worker 的无头入口 |
| `animation.rs` | 非终端时动画静默，否则 `\r` 重绘会污染被捕获的输出 |
| `docs/tui-fullscreen.md` | 保留为视觉层参考；本文档是它的架构上位 |

## 12. 已决定与仍未做

已定（本实现的取舍）：

1. **Ticket 粒度**：一次 `/delegate` = 一个 Ticket。AI 交互路径保持单次前台回合，
   不自动开 Ticket——否则同一件活会跑两遍。
2. **worker 目录隔离**：独立目录（`<work_root>/<ticket>`）+ 每 Ticket 一个独立 PTY。
   未做 `git worktree`：它需要仓库上下文，而 Ticket 不一定在仓库里。
3. **持久化位置**：`$XDG_DATA_HOME/aish/supervisor.db`（`AISH_SUPERVISOR_WORK_ROOT`
   可覆盖工作根）。
4. **「难」的判定**：任务文本的标记词（`escalate::is_hard`），保守取值——
   误判成难只是浪费一个外部 agent，误判成不难只是多一次重试。
5. **检查的代价**：只对**外部 agent** 做独立校验。对内置回合再查一遍的收益是零，
   成本是一整个模型回合。

仍未做：

- 外部 agent 的结果校验目前只有「存在性」粒度：检查者去目录里找声明提到的产物。
  它不会跑测试、不会判断「改得对不对」。
- 没有 PR 跟随、没有 Channel 回写、没有多人授权——见 §10。
- 面板的 `s` 在 `person/review` 行上语义与 `a` 重叠（当前 review 行只能用 `s` 或 `a`）。
- worker 的 `git worktree` 隔离（见上）。
