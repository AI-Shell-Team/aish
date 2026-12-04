# TUI 动效层设计（Motion Layer）

状态：**设计**。上位文档 `docs/tui-superagent.md`（内核与调度，已实现）；本文档只覆盖
视觉层：帧驱动、动效架构、效果清单、效果数据管道。

与前一版的关系：`docs/tui-fullscreen.md` 把「布局照 troupe 重写」当作目标，布局已经
对齐（四页 + 左右分栏 + FLOW），动效基础件也已落地（`7edc157`：盲文 spinner、选中行
呼吸、`animated()` 双速轮询）。本方案**收回布局对齐这个方向**：布局保持现状，不再向
troupe 靠拢（不加第五页、不改分栏结构）。从 troupe 只移植两样东西——**动效架构**
（画与动分离 + 帧驱动）和**动效本身**（效果清单）；已落地的 spinner/呼吸从布局代码
内联迁入 Motion 架构，行为不变、架构归位。

## 0. 定位与边界

```
┌────────────────────────────────────────────────────────────┐
│  aish-supervisor   内核（唯一状态机，S0–S7 已完成，不动）      │
│  Engine 单写者 · effect 队列 · escalate 阶梯 · verify 校验    │
│  runtime 驻留 pass · store 持久化                            │
└────────────────────────┬───────────────────────────────────┘
                         │ Supervisor::view() 只读投影
                         │ Command（answer/say/retry/stop/receive）
┌────────────────────────▼───────────────────────────────────┐
│  aish-tui  视图层（本方案的范围）                             │
│  draw() 布局纯函数（保持现有布局） → Scene 槽位登记           │
│  Motion 按 now 重着色（新） ← 40ms 帧驱动 + moving() 停帧     │
│  Screen 逐格 diff + DEC 2026 + quiet fd 隔离（已有）          │
└────────────────────────────────────────────────────────────┘
```

不变量（沿 `tui-superagent.md` §1，重申为本方案的约束）：

1. **视图层永不直接改状态**：TUI 只发 Command，`Supervisor` 是唯一写入者
   （`aish-supervisor/src/lib.rs` 单写者模型）。动效层更不可能碰状态——它只改像素。
2. **布局是纯函数**：`draw(workspace, palette, w, h)` 不读时钟、不读文件。动效引入的
   全部时间参数走 Motion 层，draw 依旧可在无终端环境下金标准测试。
3. **调度频率与帧率解耦**：500ms 慢 tick 仍是快照拉取 + `pass_detached` 推进；
   40ms 帧只重着色，不改变 supervisor 的推进节奏
   （`app.rs` 中 `elapsed_since_shell` 与帧计数本就分开持有，改造时保持）。

## 1. 现状盘点

已有（保留，不重做）：

| 件 | 位置 | 说明 |
|---|---|---|
| 布局纯函数 + golden 测试 | `workspace.rs:812 draw()`，89 个单测 | `(Workspace, Palette, W, H) → Screen` |
| 逐格 diff + 同步块 | `screen.rs`（GAP≤4 合并）、`app.rs write_diff` | 与 troupe `screen.ts` 同手法 |
| 双速轮询 | `app.rs:55 TICK=500ms`、`:62 FRAME=40ms` | `animated()` 时用 FRAME |
| 盲文 spinner | `workspace.rs:383 SPINNER`、`:464 spinner()` | 80ms/步、`index` 错相（`7edc157`） |
| 选中行呼吸 | `workspace.rs:492 selection_pulse()` | 45%..100% accent 混色 |
| fd 隔离 | `quiet.rs` | 全屏期间 fd 1 进 drain 管道 |
| 真实 PTY 集成测试 | `crates/aish-cli/tests/fullscreen_panel.rs` | 进出无残留、杂音不进画面 |

工作区未提交（并发会话进行中，收编进 M1）：`workspace.rs` 的 `selection_ring()`
（选中框 5 色环，200ms/步）及两个新测试。落地时按 §2 的 Scene 契约改写为 Ring 槽位。

缺（对照 troupe，本方案要补的）：

| # | 缺口 | troupe 对应 |
|---|---|---|
| G1 | 无 Scene：draw 不知道「哪里能动」，spinner/呼吸/环内联在布局代码里 | `draw.ts` 返回 `scene`，`motion.ts` 统一消费 |
| G2 | 停帧判据粗：`animated()`（`workspace.rs:454`）只看「有 Running agent」；waits 呼吸、新事件洗色不驱动帧；Running 但全静止时白转 25fps | `Motion::moving(now)` 纯函数（`motion.ts:509`） |
| G3 | 无 shimmer / decay 余辉 / sparkline / 包流 / 解锁前沿 / 入场动画 | `motion.ts` 全套 |
| G4 | 帧与输入不合并：连发按键每键一帧 | `panel.ts:122` 作业队列排空后合并一帧 |
| G5 | 无动效开关：golden 测试无法禁用动画 | `--no-anim` / `NO_COLOR`（`panel.ts:100`） |
| G6 | 效果数据缺 tok/s：`SpawnResult`（`spawn.rs:47`）不带 per-worker 用量，usage 合并进父会话（`spawn.rs:117-120`） | troupe 从 transcript 差分（`usage.ts`） |

## 2. 架构：画与动分离

照搬 troupe 的核心手法，落到 Rust：

```
draw(workspace, palette, w, h) -> (Screen 填充, Drawn{scene, …})
      │  布局 + 登记「效果槽位」：坐标 + 种类 + seed，不含时间
      ▼
Motion::decorate(screen, scene, model, now)
      │  now 的纯函数：只改 Cell.fg/bg/ch，永不改布局
      ▼
app 帧循环：moving(now) ? 40ms : 500ms；base.clone() → decorate → diff(shown)
```

| 层 | 文件 | 职责 | 禁止 |
|---|---|---|---|
| draw | `workspace.rs` | 布局 + 槽位登记 | 读时钟 |
| Scene | `workspace.rs`（扩展 `Drawn`，`:634` 现在只有 `overflow`） | 槽位坐标/种类/seed | 算颜色 |
| Motion | `motion.rs`（新） | `now` 的纯函数，改色/改字 | 改布局、碰 workspace |
| app | `app.rs` | 帧驱动、moving 判定、输入合并、base/shown 双缓冲 | — |

Scene 结构（只登记，不绘制）：

```rust
pub struct Scene {
    pub spins: Vec<Slot>,        // spinner 落点（角色字形、detail 头）
    pub shimmers: Vec<Slot>,     // 扫光（working 角色名、activity 行）
    pub breathes: Vec<Breath>,   // 呼吸（waits 行、gate、盒边框、选中框）
    pub arrivals: Vec<Arrival>,  // 到场余辉（新 log 行、状态变更边框）
    pub sparks: Vec<Spark>,      // tok/s 曲线（detail spare 行、AGENTS 页）
    pub flows: Vec<Flow>,        // 包流路径（FLOW 依赖边、主干）
    pub unlocks: Vec<Unlock>,    // 依赖解锁前沿（前置 done 的边）
    pub ring: Option<Ring>,      // 选中框渐变描边
    pub live: Option<Point>,     // LOG 页 LIVE 点
}
// Slot { points: Vec<(u16,u16)>, seed: u64, tone: Tone }
```

`seed` 来自 ticket id 的 hash（对应 troupe `seedOf(name)`），让多个 worker 的同种
效果相位错开、互不同步。

Motion 跨帧记忆（照搬 `motion.ts:76-100`，全部可注入 `now` 做确定性测试）：

| 字段 | 用途 |
|---|---|
| `rates: Map<name, {at, rates[64]}>` | tokens 差分出 tok/s，≥1s 才取一次样本 |
| `states: Map<name, {state, at}>` | 状态首次出现记 `at=-∞`（面板打开前就在该状态的不播到场动画） |
| `arrived: Vec<(key, at)>` | 每条 log 第一次被看到的时刻，已有条目算旧的 |
| `level/phase: Map<name, f32>` | tok/s 两级平滑：`level` 指数逼近（τ=0.6s），`phase += dt*(4+22*level)` 是包流位移 |
| `intro: Option<(start, end)>` | 开场动画起止 |

数学工具（照搬 `motion.ts:30-67`）：`levelOf(r)=r/(r+40)`、`mix` 线性 RGB、
`breath=0.5+0.5*sin(2πt/period+seed)`、`decay(age,τ)=exp(-age/τ)`（6τ 截断）、
`hash` 伪随机。`dt` clamp 到 0.1s，长时间挂起后不跳变。

## 3. 帧驱动改造（G1/G2/G4）

`app.rs` 主循环改为双缓冲：

```rust
// per frame:
let mut frame = base.clone();          // base = last draw() 的静态网格
motion.decorate(&mut frame, &scene, now);
write_diff(&mut stdout, frame.diff(&shown))?;
shown = frame;
```

`draw()` 只在数据变化时重跑（快照合并、按键改状态、composer 输入、resize），
不再每帧全量重排——现在 composer 每键一次 `draw()` 的行为保留（打字本就低频）。

`moving(now)` 判据（表驱动，照搬 `motion.ts:509-517`，任一为真即出帧）：

| 条件 | 来源 |
|---|---|
| 有 spinner 在转 | 存在 Running 角色 |
| intro 未结束 | `motion.intro` |
| 渐变描边在转 | `ring` 开启且选中未变 |
| 页面效果活跃 | LIVE 点、未衰减完的 arrival |
| 有未答 gate / waits 行 | `Workspace` 投影 |
| 最新 activity < 4s | `states` 记忆 |
| 状态变更 < 3s | `states` 记忆 |

全部静止 → 帧循环归零，回到 500ms 慢 tick，CPU 空闲。

输入合并：按键解析进作业队列，队列排空后才渲染一帧——连发按键只产一帧
（`panel.ts:122-133` 手法）。单独 `Esc` 40ms 去抖（composer 关闭语义不变）。

慢 tick 语义不变：`elapsed_since_shell >= TICK` 才调 `hooks.on_idle()`（快照 +
`pass_detached`）。帧率永远不改变调度频率。

## 4. 效果清单（移植范围与参数）

参数照抄 troupe（`motion.ts`），落点映射到 aish 的语义。

### P0 — 核心生命感（M2）

| 效果 | 手法 | aish 落点 |
|---|---|---|
| spinner | 盲文 10 帧，80ms/帧，`seed*3` 错相 | 角色字形、detail 头（**已有**，`7edc157`，迁入 Motion） |
| breath 呼吸 | `0.5+0.5*sin(2πt/P+seed*2.1)`，只改 fg/bg | waits 行 `▌`（1.4s）、gate `◆`（1.4s）、选中框（2.2s）、working 盒边框（2.8s）；选中行呼吸**已有**（`selection_pulse`），迁移统一 |
| 渐变环 | 5 色环 `[accent, cyan, accentBright, ok, accent]` 沿框周行走 | 选中盒边框（工作区已有单色步进版 `selection_ring`，M1 升级为逐格连续渐变） |
| shimmer 扫光 | 18 格/s，光带半宽 3.2 格，`fg=mix(原色, strong, a*0.9)`，`seed*0.7` 错相 | working 角色名、detail 的 activity 行 |
| decay 到场余辉 | `exp(-age/τ)` | 新 log 行洗 accentBright（τ=0.6）；状态变更边框闪（τ=0.35/0.4）；LOG 新事件底洗 0.8s 线性淡出 |
| moving 停帧 + 输入合并 | §3 | 前提件 |

### P1 — 数据驱动（M4，依赖 M3 数据管道）

| 效果 | 手法 | aish 落点 |
|---|---|---|
| sparkline tok/s | 盲文单格双列点阵，64 样本，`fg=mix(chrome, ok, max*1.15)` | detail spare 行（≤32 格 + `N tok/s`）、AGENTS 页 tokens 行 |
| level/phase 平滑 + 包流 | 沿路径放包：间距 6 格，`hash>0.2+0.8*level` 留白（越忙越密），速度 `4+22*level` 格/s，包尾 `1.5+2*level`，头部重线字（`─→━`） | FLOW 依赖边、左栏到右栏主干 |
| 依赖解锁前沿 | 前置 done 后绿前沿 0.8s 走完整条边，落线转重线+绿 | FLOW 的 `prerequisites` 边 |

### P2 — 锦上添花（M5，可裁剪）

| 效果 | 手法 | aish 落点 |
|---|---|---|
| 选中框旋转渐变描边 | 5 色环上线性混色，0.18 圈/s（一圈约 5.6s） | 选中角色盒 |
| 地面抖动微粒 | FLOW 空格 4×4 Bayer 有序抖动，ASCII ramp `' ·:-=+*#'`，光场来自包头 + 完成环波 | FLOW 画布空白区 |
| 开场 intro | 盒按依赖拓扑序到达（前驱到达+0.6s），描线发光 τ=0.12，屏幕 0.35s 从纸色淡入 | 进面板一次 |
| 纸色探测 | OSC 10/11 查询终端前景/背景，`strong()` 依亮度选方向 | 进面板时一次；失败静默降级 |

### 明确不移植

| 不移植 | 理由 |
|---|---|
| 鼠标 SGR（`?1000h/?1006h`） | aish 面板保持纯键盘；鼠标协议会改变终端行为面 |
| bracketed paste | 已有（crossterm `Event::Paste` 已接） |
| word-level diff / minimap | `d diff` 动作未实现且属功能层；无 DIFF 页 |
| LOG 页滚动跟随/暂停 | 有价值但属交互功能层，不塞进动效方案；单独排期 |
| 25fps 常驻渲染 | aish 用 moving() 停帧，语义等价、CPU 更低 |
| OSC 纸色探测降级 | 见 P2：保留探测，但 troupe 的 `strong()` 双向亮度逻辑简化为固定深底假设（aish palette 本就按深底设计） |

## 5. 效果数据管道：tok/s 从哪来（G6）

troupe 从 transcript 文件差分。aish 的两类 worker 数据源不同：

| worker | 数据源 | 手法 |
|---|---|---|
| `Agent::Aish`（内置子会话） | 子会话的 `TokenStats`（`usage.rs:71`：`total_input/total_output/last_prompt_tokens`） | `spawn.rs:117-120` 已把子会话 usage 合并进父会话；在 report hook 处**同时**记录 per-ticket 的累积值随 `Report` 上浮，`TicketRow` 增加 `tokens` 字段 |
| 外部 agent（claude/codex/omp/…） | `.aish-<agent>.log` 文件大小差分 | 字节/s 作 activity 代理，只用于 `level` 归一（观感），**不显示假 token 数字**——外部 worker 的 sparkline 显示 log-activity 曲线或不画 |

要点：

- `Delivery { report, worker }`（`runtime.rs:64`）已是 2s 级回流（pass tick），
  **不新增数据通道**。稀疏采样靠 `level/phase` 缓动「编」成连续活动感——
  这正是 troupe 的做法（2s 轮询 + 25fps 插值）。
- `AgentLine`（`workspace.rs:205`）增加 `rate: Option<f32>`（归一化 0..=1），
  Motion 只认归一值，不关心来源是 token 还是字节。

## 6. 开关与测试（G5）

- 开关：`AISH_NO_ANIM=1` ∨ `NO_COLOR` ∨ config `tui.animations: false`（默认开）
  → `Motion` 整体跳过 `decorate`，draw 照旧 → golden 与现有 81 个测试不受动画影响。
- 测试矩阵：

| 层 | 测试 | 手法 |
|---|---|---|
| draw | 现有 golden 行断言 | 不变，M0 后必须仍全绿 |
| Scene | 槽位登记正确（坐标/seed） | 纯函数断言 |
| Motion | 效果数学 | 固定 `now` 断言 decorate 后的 cell（照搬 troupe `tests/screen.node.mjs`：`sample()` 与 `diff()` 直接断字符串） |
| moving() | 判据表 | 表驱动：每种条件单独为真/全假 |
| app | 开关两态 | PTY 集成测试各跑一遍进出无残留 |
| 数据 | per-ticket tokens 上浮 | Report 字段单测 |

## 7. 落地阶段

| 阶段 | 内容 | 验证 |
|---|---|---|
| **M0** | `Drawn` 扩展为 Scene；draw() 在现有 spinner/呼吸/选中环处登记槽位（视觉不变，纯重构） | golden 全绿 |
| **M1** | `motion.rs`：数学工具 + Memory + `moving()`；app 双缓冲帧循环 + 输入合并 + 停帧；spinner/呼吸/环迁入 Motion | 单测；空闲 CPU≈0（无 Running/waits 时回到 500ms） |
| **M2** | P0 新效果接线：shimmer/decay 余辉 | 单测 + `workspace-demo` 目视 |
| **M3** | 数据管道：per-ticket tokens（内置 usage 差分 / 外部 log 差分）→ `AgentLine.rate` | Report 字段单测 |
| **M4** | P1 效果：sparkline + 包流 + 解锁前沿 | 单测 + demo |
| **M5** | P2 效果 + 开关（`AISH_NO_ANIM`/`NO_COLOR`/config）+ 纸色探测 | PTY 两态测试 |

M0–M2 完成即达到「动起来」的最低目标；M3–M4 是 troupe 观感的主要来源；M5 可选。
每阶段独立可回退（Motion 是附加层，关掉即回到静态面板）。

## 8. 风险与取舍

| 风险 | 影响 | 缓解 |
|---|---|---|
| moving() 漏判「在动」→ 画面冻结；多判 → 空转 | 中 | 判据表驱动 + 单测钉死每种条件 |
| 帧循环意外加快调度 | 高 | `elapsed_since_shell` 分离持有是现有注释明言的约束（`app.rs:189-193`），M1 保持并加断言 |
| 110×30 每帧 `base.clone()` | 低 | ~3300 个 `Cell` 的拷贝，微秒级；troupe 同手法（`motion.ts:157`） |
| 24-bit 色在老终端 | 低（现状） | 现有 palette 已是 24-bit 无降级，不新增风险；`NO_COLOR` 时动效整体关 |
| 外部 worker log 差分噪声 | 低 | 只用于 level 归一，不显示假数字 |
| 动效代码侵入布局 | 中（troupe 靠 Scene 规避） | M0 先立 Scene 契约再迁效果；draw 内禁止出现 `now`/`frame` 之外的动画参数，审查靠 golden |

## 9. 与现有文档/代码的关系

| 现有 | 处置 |
|---|---|
| `docs/tui-superagent.md` | 内核与调度上位文档，本文档是其视觉层续篇；S0–S7 不动 |
| `docs/tui-fullscreen.md` §13.1「动效只做了一部分」 | 本方案即其落地计划；布局对齐目标（§4）由本方案收回 |
| `7edc157` 已落地的 spinner/呼吸/双速轮询 | 行为保留；spinner/呼吸 M1 迁入 Motion，`Workspace.frame` 退役（Motion 用 `now`） |
| 工作区未提交的 `selection_ring()` | M1 收编为 Ring 槽位，升级为逐格连续渐变 |
| `animated()`（`workspace.rs:454`） | 被 `moving(now)` 取代 |
| `aish-supervisor` | 零改动（M3 只在 report hook 读 usage，不改 Engine） |
