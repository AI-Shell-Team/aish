# Supervisor 主动式演进实现计划

状态：草案（实现前评审）

范围：`crates/aish-supervisor`、`crates/aish-cli`、`crates/aish-shell`、`crates/aish-config` 中与 supervisor 相关的代码。

核心约束：**aish 现有功能与默认行为不变**。主动式能力通过新配置分模式启用，现有 watch / explore / timer / auto review / 审批 / prompt 契约全部保留。

> 默认行为更新：主线默认开启自决策（`supervisor.proactive.mode: active`、`slow_judge.enabled: true`、`categories.watch.enabled: true`、`categories.timer.enabled: true`）；`allow_auto_ticket` 仍默认 `false`，其他类别仍显式 opt-in。需要回退时显式配置 `mode: legacy` 或关闭对应 `enabled`。

---

## 1. 目标与非目标

### 1.1 目标

1. 在 supervisor 内增加统一的**主动决策平面**：
   - 归一化信号 → cheap gate → 可选 slow judge → 决策 → 执行 → 日志。
2. 复用现有执行骨架，不新建第二套任务系统：
   - `Supervisor command` → `Effect queue` → `Runtime` → `Ticket / Worker` → `Approval`。
3. 主动动作默认受限于低风险层级：
   - `observe` / `notify` / `ask` 优先；
   - `act`（自动开单）按类别显式 opt-in；
   - 不可逆/危险动作仍走现有 HIGH 审批门。
4. 支持三种运行模式：
   - `legacy`（默认）：现有行为完全不变；
   - `shadow`：只计算并记录“如果主动会做什么”，不产生副作用；
   - `active`：按配置类别执行 `observe / notify / ask / act`。
5. 所有决策可审计，包括 `silent`（决定不行动）。
6. 引入反馈闭环：用户对通知/卡片/建议的反馈影响冷却、频率和后续判断。

### 1.2 非目标

- 不改变现有 `/delegate`、`/schedule`、看板、卡片、review、memory 的默认语义。
- 不把 supervisor 变成常驻 LLM loop；daemon 常驻，LLM 仅做短生命周期、无执行工具的边界判断/起草。
- 不允许 supervisor/planner 直接注册执行类工具（shell/read/write/bash 等）。
- 不允许模型自主创建用户可见的 `TimerSpec`（现有 `schedule` 只能响应用户显式意图）。
- 不改变 worker 的验收契约、上下文压缩规则、结果卡格式。
- 不在第一阶段重做 TUI；UI 仅做必要展示和反馈入口。
- 不把 worker 的 transcript / 原始输出塞进 supervisor 上下文或主动决策证据。

---

## 2. 必须保持的不变量

来自 `AGENTS.md`、`docs/zh/agent-context-format.md` 及现有测试：

1. **默认主动自决策**
   - `supervisor.proactive.mode` 默认 `active`，`slow_judge.enabled` 默认 `true`，`categories.watch.enabled` 默认 `true`；`allow_auto_ticket` 仍默认 `false`，其他类别仍 opt-in。
   - `mode: legacy` 是完整旧行为回退开关；`active` 下 `categories.<x>.enabled: false` 表示该类别被抑制、不产生通知/卡片/工单。
   - 新增 serde 字段全部 `#[serde(default)]`，旧配置/旧 `supervisor.db` 可加载。

2. **单写者与 effect 队列**
   - 所有状态推进只经由 `Supervisor` 命令。
   - 副作用只经由 `EffectQueue`，主动动作不得直接改 Ticket 或 worker 状态。

3. **控制面低权限**
   - planner / reviewer / proactive planner 均无执行工具。
   - 只允许通过控制面 tool 返回决策对象。
   - 工具 schema 是字段名、枚举、数组上限的唯一权威。

4. **上下文格式**
   - system 静态，不含时间戳、随机值、每轮变化计数。
   - 历史 user 只放用户输入；state 只在当前 turn 尾部。
   - 历史 append-only，回放真实 wire。
   - tool call / tool result 的 id 必须配对，结果必须是应用后的真实结果。
   - 人类可读 `message` 只保留在 tool call arguments 中一份。
   - 任何新 LLM 角色必须遵守 `docs/zh/agent-context-format.md` §4 与 §9。

5. **审批与授权**
   - 主动决策不能绕过 `ApprovalSink` / `auto_verdict` / HIGH 人工审批。
   - 主动工单的 mandate 只能是 `Inferred`（不得扩大范围）。
   - watch 提议、定时任务、破坏性动作保持现有授权规则。

6. **主动闭环安全**
   - 信号 ID、决策 ID、主动工单 ID 全部内容寻址/幂等。
   - 去重、冷却、频率、静默时段、预算、因果链深度持久化。
   - 默认沉默；通知默认聚合/降频。
   - 主动工单完成后不得无条件再次触发自身。

7. **可观测**
   - 每个被评估的信号都有一条决策记录，包括被 gate 拒绝和 silent。
   - 记录拒绝原因、预算/限额命中情况、是否调用了 slow judge。

---

## 3. 总体设计

### 3.1 数据流

```text
现有信号源 / 未来事件源
  ├─ WatchBreach / WatchTrend
  ├─ TimerFailure / TimerMuted
  ├─ ExploreCandidate
  ├─ ReviewVerdict（仅记录，现有 review 执行路径不变）
  └─ External / 用户规则事件（后续）
        │
        ▼
ProactiveSignal（归一化、幂等、有界 typed evidence）
        │
        ▼
Cheap Gate（纯函数，同步、无 IO、无模型）
  mode / opt-in / depth 上限 / 风险 / 去重 / 冷却 /
  频率 / 静默时段 / 预算 / 未决卡 / 已有工单合并 / 因果链
        │
        ├── 拒绝 → ProactiveLog(silent, reason)
        │
        └── 候选且需要慢判断 → Slow Judge（可选，单飞、无工具 LLM）
                                   │
                                   ▼
                          ProactiveDecision
                                   │
        ┌──────────────────────────┴───────────────────────────┐
        │                                                      │
   observe → ProactiveLog                                notify → Notice
   ask     → Decision card（ProactiveAction）             act    → TriggerKind::Proactive
                                                                       → Ticket → Worker → Approval
```

### 3.2 模式语义

| 模式 | 现有路径 | 新决策平面 | 副作用 |
|---|---|---|---|
| `legacy` | 原样运行 | 不运行/不记录 | 与当前完全一致 |
| `shadow` | 原样运行 | 运行并记录会做什么 | 无新增副作用 |
| `active` | 不运行（仅 `mode: legacy` 保留旧路径） | 接管已启用类别；未启用类别被抑制并记录 | 按 depth 产生 notice/card/ticket |

关键规则：**同一类别、同一信号只允许一条执行路径**。`active` 下 watch/explore 统一走主动平面或直接抑制，daemon 中旧的直接回调必须关闭，避免重复通知/重复卡片；需要完整旧行为时显式使用 `mode: legacy`。

### 3.3 depth 与现有原语映射

| depth | 语义 | 现有原语 |
|---|---|---|
| `observe` | 只记录，不打扰 | `ProactiveLog` |
| `notify` | 发一条 supervisor 声音 | `Supervisor::note_board` / `note_ticket` → `Notice` |
| `ask` | 生成待审批卡片 | `Supervisor::request_decision` → `DecisionRecord` |
| `act` | 直接创建主动工单 | `Supervisor::receive_proactive` → `Ticket` → `Runtime` |
| 内部 `recheck`（Phase 5） | 稍后再评估同一信号 | `ProactiveFollowup`（独立于用户 `TimerSpec`） |

---

## 4. 数据模型

新增模块：`crates/aish-supervisor/src/proactive.rs`。

### 4.1 核心类型

```rust
pub enum ProactiveMode { Legacy, Shadow, Active }

pub enum ProactiveCategory { Watch, Explore, Review, Timer }

pub enum ProactiveDepth { Observe, Notify, Ask, Act }

pub enum ProactiveVerdict { Silent, Wait, Act }

pub struct ProactiveSignal {
    pub id: String,           // 内容寻址：source + subject + observation identity
    pub category: ProactiveCategory,
    pub source: SignalSource, // WatchBreach / TimerFailure / ReviewVerdict / ...
    pub subject: String,      // watch id / timer id / ticket id
    pub observed_at: u64,
    pub evidence: SignalEvidence, // 有界 typed 数据，禁止原始 worker 输出
}

pub struct ProactiveDecision {
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub verdict: ProactiveVerdict,
    pub depth: ProactiveDepth,
    pub reason: String,
    pub evidence: Vec<String>,
    pub dedupe_key: String,
    pub next_check_at: u64,
    pub expires_at: u64,
    pub suppressed_by: Option<SuppressionReason>,
}
```

`SignalEvidence` 使用枚举而非自由文本，第一阶段只覆盖现有信号：

- `Watch { id, name, value, limit, above_is_bad }`
- `Timer { timer_id, failures, muted }`
- `Explore { watch_id, name, kind, current_limit, proposed_limit }`
- `Review { ticket, verdict, reviewed }`

### 4.2 策略与状态

```rust
pub struct ProactivePolicy {
    pub mode: ProactiveMode,
    pub categories: BTreeMap<ProactiveCategory, CategoryPolicy>,
    pub quiet_hours: Option<QuietHours>,
    pub max_open_cards: usize,
    pub slow_judge: SlowJudgePolicy,
}

pub struct CategoryPolicy {
    pub enabled: bool,
    pub max_depth: ProactiveDepth,
    pub cooldown_secs: u64,
    pub hourly_cap: u32,
    pub daily_cap: u32,
    pub allow_auto_ticket: bool,
}
```

持久化运行时状态：

```rust
pub struct ProactiveState {
    pub seen_signals: Vec<String>,            // 有界去重环
    pub last_action_at: BTreeMap<String, u64>, // dedupe_key -> 最近动作时间
    pub hourly_counts: BTreeMap<String, u32>,
    pub daily_counts: BTreeMap<String, u32>,
    pub feedback: BTreeMap<String, FeedbackSummary>,
    pub pending_digest: Vec<PendingNotice>,
    pub followups: Vec<ProactiveFollowup>,     // Phase 5
    pub last_evaluated_at: u64,
}
```

日志条目：

```rust
pub struct ProactiveLogEntry {
    pub seq: u64,
    pub signal_id: String,
    pub category: ProactiveCategory,
    pub decision: ProactiveDecision,
    pub action: Option<ProactiveAction>,
    pub outcome: ProactiveOutcome, // Logged / Notice(id) / Card(id) / Ticket(id) / Refused(reason)
    pub created_at: u64,
}
```

### 4.3 执行动作

```rust
pub enum ProactiveAction {
    Notify { message: String },
    ProposeWatch { spec: WatchSpec, why: String },
    OpenTicket {
        title: String,
        task: String,
        acceptance: Vec<String>,
        origin: ProactiveOrigin,
    },
}
```

说明：

- `ProposeWatch` 继续映射到现有 `DecisionKind::ProposedWatch`，保持现有卡片字段与审批逻辑。
- 其他动作映射到新增 `DecisionKind::ProactiveAction`，payload 存在 decision 记录的可选字段中。
- `OpenTicket` 必须经 `Supervisor::receive_proactive`，不允许直接构造 Ticket。

### 4.4 主动工单与触发

- `domain.rs` 新增：
  - `TriggerKind::Proactive`
  - `Basis::Proactive`（或保留 `Basis::Direct` + `Strength::Inferred`；推荐新增 `Basis::Proactive`，语义明确）
  - `Ticket.origin: Option<ProactiveOrigin>`，带 `#[serde(default)]`
  - `ProactiveOrigin { signal_id, category, chain_depth }`
- 新增独立入口 `Supervisor::receive_proactive(...)`，不改变现有 `engine::gate` 对 `UserAsk/Timer/TaskDone/AgentReport/UserAnswer` 的语义。
- 主动工单 `mandate.strength = Strength::Inferred`，`allows_breadth() == false`。
- 主动工单 ID 内容寻址：`tk-proactive-{signal_id}-{action_hash}`；重复投递幂等。
- 因果链上限：`chain_depth` 默认 1；ctx 深度达到上限后，由主动工单派生的完成信号只能 `observe`/`notify`，不得再 `act`。

### 4.5 配置

新增 `SupervisorProactiveConfig`，放入 `SupervisorConfig`：

```yaml
supervisor:
  proactive:
    mode: active            # active 默认开启；legacy | shadow | active
    max_open_cards: 1
    quiet_hours:
      start: "22:00"
      end: "08:00"
      timezone: local
    categories:
      watch:
        enabled: true
        max_depth: notify
        cooldown_secs: 300
        hourly_cap: 4
        daily_cap: 20
        allow_auto_ticket: false
      explore:
        enabled: false
        max_depth: ask
        cooldown_secs: 600
        hourly_cap: 2
        daily_cap: 10
        allow_auto_ticket: false
      timer:
        enabled: true
        max_depth: notify
        cooldown_secs: 300
        hourly_cap: 4
        daily_cap: 20
        allow_auto_ticket: false
      review:
        enabled: false
        max_depth: observe   # review 的现有执行路径保持不变，只记录信号
        cooldown_secs: 0
        hourly_cap: 0
        daily_cap: 0
        allow_auto_ticket: false
    slow_judge:
      enabled: true
      budget_per_hour: 10
      temperature: 0.2
      max_tokens: 4096
```

默认 `mode: active`、`slow_judge.enabled: true`、`watch.enabled: true`、`timer.enabled: true`（定时任务失败/跳过触发都会进入主动平面，证据携带任务文本）；其他类别保持显式 opt-in，`allow_auto_ticket` 仍默认 `false`。显式 `mode: legacy` 可回退到原 reactive 路径。

---

## 5. 持久化与协议

### 5.1 `store.rs`

新增表（`init_schema` 使用 `CREATE TABLE IF NOT EXISTS`，无需 `ALTER`）：

```sql
CREATE TABLE IF NOT EXISTS proactive_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS proactive_state (
    id TEXT PRIMARY KEY,
    payload TEXT NOT NULL
);
```

- `Persisted` 新增：
  - `proactive_state: ProactiveState`（`#[serde(default)]`）
  - `proactive_log: Vec<ProactiveLogEntry>`（`#[serde(default)]`）
- `Store::save` / `load` / `read_into` 读写两张表；日志保留上限 `PROACTIVE_LOG_KEEP = 500`，超出按 seq 丢弃最旧。
- `export()` 输出；`from_persisted()` 恢复；`supervisor_daemon.rs` 的 `worth_restoring` 必须包含 `proactive_state` 非空判断。
- 日志 payload 必须经过与现有 notice/card 相同的拼接/脱敏边界；禁止写入 worker transcript 原话。

### 5.2 `daemon.rs` 协议

- `Request` 新增（带 `#[serde(default)]` 兼容旧客户端）：
  - `Proactive { enabled: bool }`：运行时暂停/恢复（只能缩小 config，类似 `Explore`）；
  - `ProactiveFeedback { decision: String, kind: ProactiveFeedbackKind }`（Phase 5）。
- `ViewWire` 新增只读字段（全部 `serde(default)`）：
  - `proactive: ProactiveWire`：mode、categories 摘要、最近决策计数、预算消耗；
  - `proactive_log: Vec<ProactiveLogEntryWire>`（可截断，默认只返回最近 50 条）；
- `PROTOCOL_VERSION` 仅在 wire 行为不兼容时升级；新增带默认值的字段保持 v2 兼容，若 `Request::Proactive` 上线且需要区分旧 daemon，再升到 v3。

### 5.3 `memory.rs`

- 反馈与分类计数放在 `ProactiveState`，不污染现有 4 类 memory。
- 用户明确表达的主动规则（例如“以后磁盘超 90 再提醒我”）仍走现有 `SupervisorMemory` 的 `Preference` 类，经 `requested_facts` 提取；planner 不能自行写入 memory。
- 只有后续引入长期承诺/目标时，才评估新增 `MemoryKind::Commitment`；本计划第一阶段不新增 kind。

---

## 6. 核心流程设计

### 6.1 Signal 产生

第一阶段只接入现有信号源：

1. **WatchBreach**：`supervisor_daemon.rs` 的采样回调中，`apply_watch_samples` 返回的 `WatchBreach` 除了走旧通知路径，还在 `shadow/active` 模式下调用 `supervisor.observe_proactive_signal(...)`。
2. **ExploreCandidate**：`Supervisor::explore` 产出候选时生成 `SignalEvidence::Explore`；`shadow` 记录，`active` 由统一 gate 决定是否 `ask`。
3. **TimerFailure**：`record_timer_outcome` / `note_timer_failure` 处生成 `SignalEvidence::Timer`；`legacy` 保持 notice 与暂停逻辑。
4. **ReviewVerdict**：`DaemonReview` 的 settle 结果仅记录为 `observe` 信号用于审计，不重复执行 `board_review::apply` 的动作。

实现上建议先在 `Supervisor` 增加：

```rust
pub fn observe_proactive_signal(&self, signal: ProactiveSignal) -> Option<ProactiveDecision>
```

- `legacy`：立即返回 `None`，不写任何状态；
- `shadow`：执行 cheap gate + 记录日志，返回 decision 但不执行；
- `active`：由 daemon/当前调用方在 gate 后执行对应动作。

为避免 daemon 中逻辑分裂，第二阶段将把现有直接动作包装为 `apply_proactive_decision`，legacy 走旧路径，active 走新统一路径。

### 6.2 Cheap Gate

纯函数放在 `proactive.rs`，按固定顺序检查：

1. `mode != Active`：shadow/legacy 分支；
2. `category.enabled`；
3. `signal.id` 是否在 `seen_signals`（去重窗口）；
4. `dedupe_key` 是否处于 cooldown；
5. 类别/全局频率上限（hour / day）；
6. 静默时段（按本地时区）；
7. 未决卡数量 >= `max_open_cards`；
8. 已有未结束 ticket 匹配同一 subject/theme（合并或抑制）；
9. 因果链深度达到上限（禁止再 `act`）；
10. 预算（slow judge 调用次数/小时）；
11. 决定 depth 是否超过类别 `max_depth`；
12. 生成 `ProactiveDecision` 或 `Suppressed` 原因。

所有拒绝也写入 `ProactiveLog`。

### 6.3 Slow Judge（可选）

- 仅当 cheap gate 返回 `CandidateNeedsSlowJudge` 且 `slow_judge.enabled`；
- 复用 `DaemonReview` 的宿主模式：
  - 单飞（同一时间最多一个在飞请求）；
  - tokio 中执行，不阻塞 500ms pass 线程；
  - 失败退避 30s；
  - 每次调用扣减预算，重启后预算由 `ProactiveState` 恢复；
- 输入：当前 turn 尾部 `<state>` + `<signal>`；
- 输出经严格校验后再进入 `ProactiveDecision`，非法输出按 `silent` 处理并记录原因；
- 成本敏感门控参数可在第二阶段由 config 暴露，初始默认保守阈值。

### 6.4 动作执行

新增 `Supervisor::apply_proactive_decision(&self, decision: &ProactiveDecision) -> ProactiveOutcome`：

- `Observe`：只写日志；
- `Notify`：`note_board` / `note_ticket`，notice id 内容寻址；
- `Ask`：
  - `ProposeWatch` 复用 `propose_watch`（保持现有 decision id/spec/why 行为）；
  - 其他 `ProactiveAction` 使用 `NewDecision { kind: ProactiveAction, ... }` 生成卡；
  - 批准后在 `decide_with_scope` 中调用 `apply_proactive_action`；
  - 拒绝记录 feedback / refusal，不产生动作；
- `Act`：仅当 `allow_auto_ticket` 且策略允许时调用 `receive_proactive`。

### 6.5 主动工单入口

`Supervisor::receive_proactive`：

- 输入：`signal_id`、`category`、`title`、`task`、`acceptance`、`origin`；
- 检查：
  - `proactive.mode == Active` 且类别允许 `act`；
  - `chain_depth < max_chain_depth`；
  - 同一 signal/action 已有 ticket 则返回 `Duplicate`；
  - 同 subject 的未结束 ticket 存在时，不新建，选择合并/忽略并记录原因；
  - 预算/频率未超；
- 创建 Ticket：
  - `id = tk-proactive-{signal_id}-{action_hash}`；
  - `mandate = Mandate { strength: Inferred, basis: Proactive, scope: task }`；
  - 首输入 `TicketInput.trigger_id = proactive-{signal_id}`；
  - 排队 `Launch`；
- 不走 `engine::gate` 的 UserAsk 规则，避免改变现有授权语义。

### 6.6 反馈与节流

- `ProactiveFeedbackKind`：`Useful`, `NotUseful`, `NotNow`, `MuteCategory`。
- `NotNow`：只增加 short cooldown，不改变类别策略；
- `NotUseful`：增加 cooldown 并降低该类别的自适应上限；
- 连续 N 次忽略/拒绝：类别进入临时降频（不自动永久关闭）；
- `MuteCategory`：写入持久化运行时开关，覆盖 config，直到用户重新开启；
- `Useful` / 批准：重置连续失败计数。

---

## 7. 新 LLM 角色：Proactive Planner

新增 `crates/aish-shell/src/board_proactive.rs`，由 daemon 调用；不放在 `aish-supervisor`（leaf crate 不依赖 LLM）。

### 7.1 角色边界

- 无执行工具；基础 session 必须 `tool_specs().is_empty()`；
- 仅提供控制面 tool `proactive_reply`；
- 只读 signal、state、策略摘要、监督者 memory、最近决策/通知摘要；
- 不看 worker tool call/output；
- 不直接写 memory，不直接安装 watch，不直接创建 timer。

### 7.2 消息结构

严格遵循 `docs/zh/agent-context-format.md`：

```text
system(PROACTIVE_SYSTEM)
history（仅历史决策的 user/assistant/tool 记录，不含 state）
current user:
  <state> ... 当前观察、策略、预算、去重/冷却摘要 ... </state>
  <signal> ... 当前信号与证据 ... </signal>
```

- `PROACTIVE_SYSTEM` 为静态常量：角色、默认沉默、证据要求、schema/上限说明、禁止动作；
- tool schema 承担字段名、枚举、长度上限；
- 若未来保留对话历史，历史 user 只保留用户原话，禁止写入 state；
- 输出示例字段：
  - `decision`: `silent | wait | act`
  - `depth`: `observe | notify | ask | act`
  - `rationale`: 有界字符串
  - `evidence`: 直接引用 signal/state 中已有证据
  - `dedupe_key`
  - `expires_at` / `next_check_at`
  - `message`
  - `task` / `acceptance`（仅 `act`/`ask` 开单时）
- 规则约束：
  - 证据不足必须 `silent`；
  - 不得虚构监控项、路径、定时任务；
  - 不得超出类别 `max_depth`；
  - 提议任务的 acceptance 必须是可验证 outcome；
  - 任务 prompt 必须自包含，不复用未提供的上下文。

### 7.3 文档更新

修改/新增该角色时，必须同步更新 `docs/zh/agent-context-format.md`：

- 在适用范围加入 proactive planner；
- 在检查清单补充 proactive 请求体断言项；
- 保持不变量不变；若故意改变不变量，先改文档再改实现。

---

## 8. 分阶段任务清单

### Phase 0：基线与契约确认

- [ ] P0.1 固定现有主动行为测试基线，确认以下现有测试全部通过：
  - `supervisor_daemon` / `supervisor_explore` / `supervisor_multi_turn`
  - `board_review_provider` / `board_brain` 单测
- [ ] P0.2 评审本计划；确认默认 `mode: active` + `slow_judge.enabled: true` + `watch.enabled: true`、主动 `act` 需 opt-in、内部 recheck 不是用户 timer。

### Phase 1：核心类型 + 配置 + 持久化 + Shadow

- [ ] P1.1 新增 `crates/aish-supervisor/src/proactive.rs`：
  - `ProactiveMode/Category/Depth/Verdict/Signal/Decision/Policy/State/LogEntry/SuppressionReason`
  - signal 内容寻址函数、序列化 round-trip、默认值；
  - 单测：同输入 ID 稳定、不同 evidence 不同 ID、空/界外字段拒绝。
- [ ] P1.2 `domain.rs` 增加后续需要但可先只定义的类型？不，P1 只做 proactive 模块类型，避免提前改 domain。
- [ ] P1.3 `aish-config/src/model.rs`：
  - 新增 `SupervisorProactiveConfig`、`CategoryPolicy`、`QuietHours`、`SlowJudgePolicy`；
  - 加入 `SupervisorConfig`；
  - 单测：旧配置加载得到 `mode=legacy`，未知字段兼容，默认值不改变现有配置解析。
- [ ] P1.4 `store.rs`：
  - `Persisted` 新增 `proactive_state` / `proactive_log`（`serde(default)`）；
  - `init_schema` 新增 `proactive_log` / `proactive_state` 表；
  - `save/load/read_into/export/from_persisted` 读写；
  - 单测：旧库迁移、round-trip、日志上限裁剪、空状态不改变已有 store 输出。
- [ ] P1.5 `supervisor_daemon.rs`：
  - `worth_restoring` 纳入 proactive 状态；
  - 启动恢复后 proactive 状态可用。
- [ ] P1.6 `lib.rs` / daemon 接入 shadow：
  - `State` 新增 `proactive: ProactiveState`；
  - 新增 `Supervisor::observe_proactive_signal`；
  - `supervisor_daemon.rs` 在 watch breach、timer failure、review verdict、explore 候选处生成 signal；
  - `mode=legacy` 不记录；`mode=shadow` 只写 `ProactiveLog`；
  - 单测/集成测试：shadow 下没有新增 notice/card/ticket，日志有记录。

**Phase 1 验收**：现有测试全部通过；新增 shadow 测试证明无副作用；旧 config/store 可升级。

### Phase 2：Cheap Gate + 现有主动链路统一

- [ ] P2.1 `proactive.rs` 实现 `evaluate(signal, policy, state, now)`：
  - 规则顺序与 `SuppressionReason`；
  - 去重、cooldown、hour/day cap、quiet hours、max_open_cards、open ticket merge、chain depth、budget、depth cap；
  - 单元测试覆盖每条规则、优先级、边界时间/时区。
- [ ] P2.2 `ProactiveState` 更新与持久化：
  - seen signals 有界环、last_action_at、计数、反馈摘要；
  - 重启后冷却/计数/去重仍有效。
- [ ] P2.3 动作执行适配：
  - `apply_proactive_decision` 支持 `Notify` / `Ask(ProposedWatch)`；
  - `Notify` 使用现有 notice 路径与 id 去重；
  - `ProposedWatch` 复用现有 `propose_watch` / `ExploredMemory`，保证 legacy 输出字节/ID/卡片一致。
- [ ] P2.4 daemon pass 接入：
  - `active` 模式下，已启用类别走统一 gate；未启用类别被抑制并记录（`legacy` 保留旧路径）；
  - watch/explore 同一信号不得双路径执行；
  - 新增集成测试：
    - legacy 输出与基线一致；
    - active watch notify 与旧 notice 内容/去重一致；
    - active explore ask 产生同样的 proposed_watch 卡；
    - quiet hours / cap / cooldown 命中时只记录 silent。

**Phase 2 验收**：legacy 行为完全不变；active 的 notify/ask 只产生旧原语；重复 tick/重启不重复动作。

### Phase 3：主动工单与决策卡泛化

- [ ] P3.1 `domain.rs`：
  - `TriggerKind::Proactive`；
  - `Basis::Proactive`（或明确选择 `Direct + Inferred` 并记录理由）；
  - `ProactiveOrigin { signal_id, category, chain_depth }`；
  - `Ticket.origin: Option<ProactiveOrigin>`（`serde(default)`）；
  - 单测旧 ticket 反序列化默认 `None`。
- [ ] P3.2 `engine.rs` / `lib.rs`：
  - 新增 `receive_proactive(...)`，校验 strategy/budget/dedupe/open-ticket；
  - 创建 `Inferred` mandate 的 ticket，`Launch` effect；
  - 主动 trigger ID 与 ticket ID 内容寻址；
  - 单测：重复 signal 幂等、同 subject 未结束 ticket 抑制、因果链超限拒绝、mandate 不可扩宽。
- [ ] P3.3 `decision.rs`：
  - 新增 `DecisionKind::ProactiveAction` 与 payload（`action: Option<ProactiveAction>`）；
  - `NewDecision` / `DecisionRecord` / `DecisionWire` 兼容新增字段；
  - `decide_with_scope` 对 `ProactiveAction`：
    - approve：执行 Notify/OpenTicket/ProposeWatch（或复用专用路径）；
    - deny：记录 refusal/feedback，不改状态；
  - 单测：approve 后才创建 ticket；deny 无副作用；scope/grant 语义不变；HIGH 不可自动批准。
- [ ] P3.4 `ViewWire` / TUI 基础展示：
  - `DecisionWire` 可携带 `ProactiveAction` 摘要；
  - 看板卡片复用现有 decision 卡渲染，最小展示 `why/evidence/depth`；
  - 不新增独立页面。

**Phase 3 验收**：主动工单只能由显式 opt-in 的 `act` 或批准卡片产生；不绕过审批；重启不丢/不重放。

### Phase 4：Proactive Planner（慢判断）

- [ ] P4.1 先更新 `docs/zh/agent-context-format.md`：
  - 纳入 proactive planner；
  - 增加请求体断言要求。
- [ ] P4.2 新增 `crates/aish-shell/src/board_proactive.rs`：
  - `PROACTIVE_SYSTEM` 静态常量；
  - `proactive_tool()` 控制面 schema（与 `supervisor_reply`/`review_reply` 同级约束）；
  - `proactive_messages` / `proactive_state` 组装（固定 section 顺序与预算降级）；
  - 严格解析/校验输出；
  - 不允许注册执行工具。
- [ ] P4.3 `supervisor_daemon.rs` 新增 `DaemonProactive`：
  - 单飞 slow judge；
  - 失败退避 30s；
  - 预算扣减与恢复；
  - 仅在 cheap gate 标记需要慢判断时调用；
  - 通过 `ProactiveSink` 把结果交给 `Supervisor::apply_proactive_decision`；
  - 不阻塞 pass 线程。
- [ ] P4.4 新增 `crates/aish-shell/tests/board_proactive_provider.rs`，至少断言：
  - 角色顺序：`system → history → current user`；
  - `<state>` / `<signal>` 只在当前 user 尾部，历史 user 无 state；
  - 只出现 `proactive_reply` 工具，不出现 `bash_exec` 等执行工具；
  - tool call/result id 配对；
  - tool result 是应用后的真实结果，不是预先通用 ack；
  - 人类可读消息只出现一份（tool args 内）；
  - temperature / max tokens / 预算；
  - 解析失败、超长、非法 depth/枚举被拒绝。
- [ ] P4.5 集成测试：慢判断只在候选时触发；失败不回退成默认 act；预算耗尽停止调用；重启不重复消费已处理 signal。

**Phase 4 验收**：proactive planner 请求体完全符合文档契约；无执行能力；失败 fail-closed 到 silent。

### Phase 5：反馈、记忆、降频与内部 recheck

- [ ] P5.1 `ProactiveFeedback`：
  - `Useful / NotUseful / NotNow / MuteCategory`；
  - `Supervisor::record_proactive_feedback`；
  - 更新 `ProactiveState` 冷却/自适应上限/持久化 mute；
  - 单测：NotNow 只 snooze；Mute 持久生效；Useful 重置连续失败。
- [ ] P5.2 协议与 UI：
  - `Request::ProactiveFeedback` / `SupervisorClient` 方法；
  - 卡片/通知入口提供反馈（可先只在决策卡与 notice 行提供最小操作）；
  - 不破坏现有 decide keys 行为。
- [ ] P5.3 记忆集成：
  - 用户显式主动规则经现有 `requested_facts` 进入 `MemoryKind::Preference`；
  - 主动决策只读取相关 memory，不写 worker 文本；
  - TTL/上限/脱敏测试覆盖。
- [ ] P5.4 投递分层：
  - `Immediate` / `Digest`（聚合到下一次 tick 或下一次交互前）；
  - 静默时段/连续忽略时进入 digest 而非立即通知；
  - 持久化 pending digest，重启不丢。
- [ ] P5.5 内部 `ProactiveFollowup`（与用户 timer 完全分离）：
  - 字段：id、source_signal_id、due_at、max_checks、attempts、expires_at；
  - daemon tick 处理到期 followup；
  - 上限与过期强制；
  - 单测/集成测试：`/schedule` 仍只能用户显式创建；planner 不能创建 `TimerSpec`；主动 followup 不会出现在用户 schedule 列。
- [ ] P5.6 自适应频率：
  - 连续忽略 N 次增大 cooldown/降低 cap；
  - 成功/批准恢复；
  - 所有变化持久化。

**Phase 5 验收**：反馈直接影响后续行为；重启保持；用户 timer 语义不变。

### Phase 6：指标、评测与灰度

- [ ] P6.1 `ProactiveMetrics` 从 log 聚合：
  - signals、suppressed（按原因）、notify/ask/act、approve/deny、mute、slow judge 调用数/失败数；
  - 通过 `ViewWire` 或 daemon 日志暴露，不改变现有字段语义。
- [ ] P6.2 评测数据集/固定样例：
  - “时刻-决策”样例，包含应 silent 的负样本；
  - 使用固定 signal/state 与预期 decision，单测 gate 和 planner 解析；
  - 至少覆盖：无证据、冷却中、静默时段、预算耗尽、重复信号、已有 open ticket。
- [ ] P6.3 灰度与回滚文档：
  - 默认 `mode: active` + `slow_judge.enabled: true` + 仅 `watch` 类别默认启用；
  - 可先 `shadow` 观察日志，再按类别打开其他类别；
  - 回滚只需 `mode: legacy` / `enabled: false`；
  - 记录一次完整升级/降级演练（shadow → active → legacy，重启后状态一致）。
- [ ] P6.4 最终验证命令：
  - `cargo test -p aish-supervisor --lib`
  - `cargo test -p aish-config --lib`
  - `cargo test -p aish-shell --lib`
  - `cargo test -p aish-shell --test board_review_provider`
  - `cargo test -p aish-shell --test board_proactive_provider`
  - `cargo test -p aish-supervisor-exec --lib`
  - `cargo test -p aish-cli --test supervisor_daemon`
  - `cargo test -p aish-cli --test supervisor_multi_turn`
  - `cargo test -p aish-cli --test supervisor_explore`
  - `cargo check -p aish-cli --all-targets`
  - `cargo fmt --all -- --check`

---

## 9. 文件改动地图

| 文件 | 改动 |
|---|---|
| `crates/aish-supervisor/src/proactive.rs`（新） | 主动类型、gate、ID、策略/状态/日志逻辑与单测 |
| `crates/aish-supervisor/src/domain.rs` | `TriggerKind::Proactive`、`Basis::Proactive`、`Ticket.origin`、`ProactiveOrigin` |
| `crates/aish-supervisor/src/lib.rs` | `State.proactive`、`observe_proactive_signal`、`receive_proactive`、`apply_proactive_decision`、`record_proactive_feedback`、export/from_persisted |
| `crates/aish-supervisor/src/engine.rs` | 主动 effect/入口策略；不改变现有 `gate` 语义 |
| `crates/aish-supervisor/src/decision.rs` | `ProactiveAction` payload、`DecisionKind::ProactiveAction`、`NewDecision` 扩展 |
| `crates/aish-supervisor/src/store.rs` | `Persisted`、schema、migrate、save/load 支持 proactive 表 |
| `crates/aish-supervisor/src/daemon.rs` | `Request::Proactive` / `ProactiveFeedback`、`ViewWire.proactive*`、协议兼容 |
| `crates/aish-supervisor/src/explore.rs` | 复用候选生成；可添加 signal 适配函数，不改变既有提案语义 |
| `crates/aish-supervisor/src/watch.rs` | breach 作为 signal 输入；保持 `breach_transitions` 现有语义 |
| `crates/aish-supervisor/src/memory.rs` | 显式主动偏好复用 `Preference`；必要时后续扩展 |
| `crates/aish-cli/src/supervisor_daemon.rs` | pass loop 接入 proactive engine；shadow/active 分支；`DaemonProactive`；`worth_restoring` 修复；旧回调接线 |
| `crates/aish-config/src/model.rs` | `SupervisorProactiveConfig` 与 serde defaults |
| `crates/aish-shell/src/board_proactive.rs`（新） | proactive planner prompt、schema、消息组装、解析 |
| `crates/aish-shell/src/board_review.rs` | 复用宿主模式参考；不改变 review 契约 |
| `crates/aish-shell/src/board_brain.rs` | 如需要，复用 `planner_state` 风格；不向 planner 注入主动 state 除非新增明确 section |
| `crates/aish-shell/src/supervisor_client.rs` | `SupervisorClient` 新增 proactive 反馈/控制方法（可选） |
| `crates/aish-shell/src/app.rs` | 卡片/notice 反馈入口；`ProactiveAction` 卡片展示；保持现有快捷键语义 |
| `crates/aish-shell/tests/board_proactive_provider.rs`（新） | proactive LLM 请求体与解析测试 |
| `crates/aish-cli/tests/supervisor_daemon.rs` | shadow/active 集成测试、重启/预算/审批测试 |
| `crates/aish-cli/tests/supervisor_explore.rs` | legacy 行为回归 + active explore 路径测试 |
| `docs/zh/agent-context-format.md` | 纳入 proactive planner 与检查清单（Phase 4 前完成） |

---

## 10. 测试矩阵

### 10.1 单元测试（`aish-supervisor`）

- **ID/幂等**：同 signal 多次 observe 只生成一条决策；重启后重复 signal 命中去重；
- **Gate 顺序**：每条 SuppressionReason 的优先级；单条规则命中与多条同时命中；边界时间/quiet hours 跨午夜；
- **频率/预算**：hour/day cap、cooldown、max_open_cards、slow judge budget；
- **合并/因果链**：同 subject 已有 open ticket 不重复开单；chain depth 上限阻断再 `act`；
- **授权**：主动 ticket mandate 为 `Inferred`；`allows_breadth()` false；HIGH 审批不受影响；
- **动作**：approve 后才产生 task/watch/notice；deny 无副作用；deny 记录 rejection；重复批准被拒；
- **持久化**：旧 store/config 加载；proactive state/log round-trip；日志裁剪；重启恢复 cooldown/预算/反馈。

### 10.2 集成测试（`aish-cli` / daemon）

- legacy 模式：现有 `supervisor_daemon`、`supervisor_explore`、`supervisor_multi_turn` 全量通过且输出不变；
- shadow 模式：信号产生日志，但无新 notice/card/ticket/watch；
- active 模式：
  - watch breach notify 与旧路径等价；
  - explore ask 产生同样 ProposedWatch 卡并在批准后安装；
  - `act` 需 opt-in，产生主动 ticket 并走 normal dispatch/approval；
  - 拒绝/静默时段/冷却/预算命中时无副作用；
- 重启：shadow 状态、cooldown、预算、mute、pending digest、followup 跨重启保持；
- 慢判断：单飞、超时/失败回退 silent、预算耗尽不调用、模型失败不产生动作。

### 10.3 Prompt/请求体测试

按 `docs/zh/agent-context-format.md` 要求，在 `board_proactive_provider.rs` 断言：

- 角色顺序；
- 历史 user 不含观察；
- `<state>`/`<signal>` 只在当前 turn 尾部；
- tool call/result id 配对；
- tool result 是应用后的真实结果；
- 人类消息没有重复；
- 请求中无执行工具（bash_exec/read/write 等）；
- 无 `sessions`/`schedule` 等越权字段（除非 schema 明确允许）；
- 非法 depth/decision/超长/缺字段被拒绝。

---

## 11. 风险与回滚

| 风险 | 缓解 |
|---|---|
| 默认行为变化 | 默认 `active` + `slow_judge.enabled: true` + `watch.enabled: true`；显式 `legacy` 可回退；影子模式先验证；新增 serde defaults |
| 通知洪水 | 默认 `watch` 仅 notify；其他类别 opt-in；频率/冷却/静默时段/digest；连续忽略降频 |
| 模型成本/延迟 | cheap gate 先行；单飞；预算持久化；失败退避；不阻塞 pass 线程 |
| 重复动作/重启问题 | 内容寻址 ID；seen/cooldown/budget 持久化；修复 `worth_restoring`；幂等 effect |
| 越权 | 控制面无执行工具；Inferred mandate；HIGH 人工；不绕过审批；不自动建 timer |
| Worker 内容泄漏 | 只用 bounded evidence/card/report summary；不写 transcript；沿用脱敏 |
| 自触发循环 | 因果链深度；signal 内容寻址去重；同一 subject open ticket 合并/抑制；主动 ticket 完成信号默认只 observe |
| wire 不兼容 | 新字段全部 `serde(default)`；旧客户端不解析新字段；必要时升级协议版本 |
| store 变大/保存变慢 | 日志/状态有界裁剪；`PROACTIVE_LOG_KEEP=500`；后续如仍高再考虑增量表/限频 |

回滚策略：

- 运行时：`supervisor.proactive.mode` 改回 `legacy`；daemon 重启或按 daemon 配置生效。
- 配置：关闭对应 category `enabled: false`；保留日志/状态数据不影响 legacy。
- 代码级：新增字段/表均为 additive；旧版本二进制可忽略新表/新字段（旧 DB 不读取它们）。

---

## 12. 预期交付顺序

1. Phase 1：可在 shadow 下看到现有主动源的“会做什么”日志；
2. Phase 2：现有 watch/explore 可由配置切换到统一主动 gate（notify/ask）；
3. Phase 3：支持主动工单与泛化决策卡（先 ask，后 opt-in act）；
4. Phase 4：慢判断/起草接入，保持无工具、单飞、预算受限；
5. Phase 5：反馈、降频、digest、内部 recheck；
6. Phase 6：指标、评测、灰度与回滚演练。

每个 Phase 结束都必须满足：现有回归测试通过、新增测试覆盖该阶段边界、更新对应文档（尤其是 Agent 上下文格式与配置说明）。

---

## 13. 补充实现（2026-12-17）

- **监控自定义与排版**：`supervisor.watch.items` 支持 `kind: command`（`command`、
  `interval_secs` 5..=86400、可选 `unit` / `above_is_bad` / `priority`）；planner 可用有序
  `watches` 一次提议最多 6 项，`priority` 越高越靠前，watch 面板按该顺序自主排版。命令
  探针只有显式配置或人工批准后运行，超时 2s，输出首 token 必须是有限数值；explore 不对
  `command` 自动收紧阈值。
- **supervisor 记忆与总结**：`MemoryKind` 新增 `focus`（关注的项目/主机/服务/skill/持续检查），
  无过期；planner 的 `remember` 与 slow judge 的 `remember` 最多 4 条、单条 640 字，经脱敏
  后写入 `SUPERVISOR_MEMORY.md`；prompt 中每行带来源标记（如 `- [focus] (person) ...`），
  proactive 决策读取 memory 时优先保留提及当前 watch subject 的条目。daemon 每次读 prompt
  前 reload，review 接受后写入 task 摘要，解决跨进程陈旧。用户显式“关注/盯住/监控（带具体
  目标）”等，即使模型轮失败也会先落一条 focus；marker 之后剩余内容不足 3 个字母/数字/汉字
  的纯语气句（如“监控一下”）不保存。
- **主动决策与直接执行**：slow judge 可在 ask/act 深度提出 `watch`（审批卡）或 `command`
  （ask 建审批卡，act 按策略直接执行）；直接命令通过 `proactive-command-` ticket 标记，
  runtime 在 `run_direct_command` 中经 `aish_security` 低风险检查后 fork `/bin/sh -c`，不调用
  aish-exec/LLM 或复盘；安全策略加载失败时 direct command 与 command probe 均 fail-closed。
  定时器 `TimerKind::Command` 同样走该 direct-command 路径并以命令本身作为 ticket 标题，成功
  且无验收条件时自动收尾，CHAT 直接给出命令首行输出。watch 的 `act`/`command` 绑定只接受
  `(person)` 来源 memory 行；慢判断结算时 watch 已删除、已恢复或定义变更均按 stale 拒绝；
  删除 watch 后在途 probe 样本不会使其复活；command probe 在后台线程执行，结果在下一次采样
  按 cadence 合并，不阻塞 daemon pass 线程。
- **CHAT 结果呈现**：接受行与交付行改用 `ResultCard::chat_headline`（跳过 tool noise、把
  report 路径/ack 后的实质行提到前面）；`report.md`/`report.txt` 仅作为详情证据，不再进入
  CHAT 的“产物”子句；通过多个验收条件时只发一条 `· 验收 N/N 项通过`，逐条证据留在卡片/详情。
- **定时任务自主决策**：`timer` 类别默认启用（notify、允许人工/策略上限，默认不自动开工单）；
  定时任务失败、被疲劳暂停以及因工单等待/重试被跳过的 fire 都进入主动决策平面，证据包含
  `timer_id`、任务文本、连续失败次数和暂停状态，slow judge 可据此决定沉默、提醒或建议排查；
  老信号 JSON 缺任务文本时按空串兼容。跳过提示每个失败周期只发一条（到疲劳上限仍发暂停
  提示）；同一 signal id 在 slow judge 待决时按 duplicate 抑制，不重复占队列或消耗小时
  预算；watch 恢复后再次越界的新 signal id 仍会进入评估。
- **验证**：相关单测覆盖自定义探针（后台执行、截断输出拒绝）、proactive 审批、direct command
  的授权绑定/安全策略 fail-closed、focus memory 来源标记与无目标拒绝、headline 与 artifact
  过滤；client/daemon 集成测试覆盖 watch 采样、定时任务与 proactive 信号链路。
