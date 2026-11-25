# Supervisor 界面重设计

状态：**设计 → 实施**。取代 `docs/tui-fullscreen.md` 的视觉层与 `docs/tui-motion.md` 的交互层；
`docs/supervisor-daemon.md`（进程模型）不受影响。

## 0. 为什么重做：审计结论

对现有面板做了完整 UX 审计（21 项痛点，实机 PTY 截屏确认），根因是**四个模型性错误**：

| # | 模型错误 | 用户看到的现象 |
|---|---|---|
| M1 | **选中是下标，行序每 tick 重排** | 光标"漂移绑架"：有票变 needs-you 插队后，`s`/`a`/`o` 打到另一张票 |
| M2 | **detail/elapsed 槽被误用**：报告摘要塞进 `elapsed` | ROLES 行显示 5 个乱码字符；AGENTS 表长摘要整行覆盖；无任何页面能读完整报告 |
| M3 | **FLOW 图吃 6 行/票且不可滚动** | 80×24 下 1 票就挤掉活窗口；2 票挤掉 detail；3 票只剩 1 行 |
| M4 | **状态三合一**：Ended/Idle→Done/Running，Stage::Person 全→Waits | 失败的票显示绿色 ✓；空闲票永远转 spinner；review 行 `a` 被拒 |

外加**使用旅程断裂**：`/delegate` 后提示符处零反馈（无 HUD、无通知），不开面板就什么都不知道；
daemon 模式下 worker 输出根本不过 IPC 线（活窗口恒 "no output yet"）。

## 1. 新信息架构

### 1.1 两个层面

```
层面 1：提示符 HUD（不开面板就能看）
  ◆ tk-delegate-3 fix the parser · 2 running · 1 needs you (a answer)
  ↑ 常驻在提示符上方一行，pass 后刷新；needs-you 时加 bell

层面 2：全屏面板（Shift+Tab）
  主列表为唯一中心：一张票 = 一行全宽摘要，选中行原地展开 detail
  FLOW 图降级为可选（Tab 切换的 overview 页），不再挤占主视图
```

### 1.2 面板结构（选定方案 B：三区仪表盘）

demo 评审后用户选定 **B 三区仪表盘**（`demo-dashboard`，实机渲染见下）：
TICKETS 主页改为固定三区——列表在上，detail 与实时输出在下并排；
OUTPUT/LOG/FLOW 三个次页不变（`Tab`/`1-4` 切换）。

```
┌ aish  auth-refresh                              ◆ 1 needs you · 12:07 ┐
│  1 TICKETS   2 OUTPUT   3 LOG   4 FLOW                               │
│                       Rotate tokens on every use                     │
├──────────────────────────────────────────────────────────────────────┤
│ ▌ ◆ rotate waits on you · Trust this folder?                         │
├──────────────────────────────────────────────────────────────────────┤
│ ─ TICKETS ────────────────────────────────────────────────────────── │
│ ▸ ●      tk-3 fix the parser                 aish   running    0:42  │
│   ◆      tk-1 rotate tokens                claude   waits·answer 1:03│
│   ✓      tk-2 write tests                    omp   done       12:00  │
│   ○      tk-4 migrate config                  —    queued        —    │
├──────────────────────────────────────────────────────────────────────┤
│ ─ DETAIL ──────────────────────────│─ OUTPUT · live ──────────────── │
│  worker    aish                    │ [worker] start: rotate tokens   │
│  question  Trust this folder?      │ read_file src/auth.rs           │
│  goal      Rotate tokens…          │   → 412 lines                   │
│  state     waits·answer            │ ▌                               │
├──────────────────────────────────────────────────────────────────────┤
│ ❯                                                       ctx 42%      │
│ ↑↓ select  a answer  s say  x stop  ⏎ detail  o output  ? help  q …  │
└──────────────────────────────────────────────────────────────────────┘
```

| 区 | 内容 | 说明 |
|---|---|---|
| **票列表**（上，55% 高） | 每票一行紧凑摘要：`▸ glyph id title worker state elapsed`，全部票始终可见，滚动 ↑↓/PgUp/PgDn | 状态一览不需要选中 |
| **DETAIL**（下左 45%） | 选中票的 worker/question/report/goal/after/state/elapsed 字段 | 原"选中行内联展开"改为固定区，`⏎` 不再改变布局 |
| **OUTPUT · live**（下右 55%） | 选中票的 worker 输出尾部 + 活动光标 | 不切页即看输出；`o` 仍可全屏接管（run_window） |

| 页 | 内容 | 变化 |
|---|---|---|
| **TICKETS**（主页） | 三区仪表盘（上列表 / 下 detail+output） | **重排**：inline detail → 固定 detail 区 |
| **OUTPUT** | 选中票的 worker 输出全宽（200 行环，PgUp/PgDn，跟随最新） | 不变 |
| **LOG** | 真事件流：dispatch/escalate/report/verify/answer，带时间戳 | 不变 |
| **FLOW** | 依赖图（Tab 第 4 页，纯预览） | 不变 |

AGENTS/TASKS 页删除（TASKS 是空壳，AGENTS 与 TICKETS 重复）。

### 1.3 每票一行的字段（全宽，不再 12 列）

`glyph id title worker state elapsed`——`id` 可见（打印的 tk-* 终于能对上），
`state` 用**五态**：`queued / running / waits·answer|review|blocked|failed / done / stopped`。

## 2. 交互逻辑

### 2.1 选中按 id，不按下标（修 M1）

`Workspace.selected_id: Option<String>`；快照重排后按 id 恢复选中；列表重排
（needs-you 优先）不再移动光标。`↑↓` 移动的是列表顺序中的位置，但锚点永远是 id。

### 2.2 状态五态 + 真实配色（修 M4）

| Stage | state | glyph | 色 |
|---|---|---|---|
| `Working{queued}` | queued | `○` | dim |
| `Working{queued:false}` | running | `●` | accent |
| `Person(Answer)` | waits·answer | `◆` | warn |
| `Person(Review)` | waits·review | `◆` | warn |
| `Person(Blocked/Failed)` | blocked/failed | `✗` | error |
| `Ended` + report ready | done | `✓` | ok |
| `Ended` 无 ready report | stopped | `■` | dim |
| `Idle` | idle | `○` | dim |

`a` 只对 `waits·answer` 有效；`r` 只对 `retryable`；`x` 只对未结束——键提示栏
按选中行实际可用键渲染（沿用现有 `draw_hints` 思路，但补上 `o`/`Enter`/`?`）。

### 2.3 键位（全部真实存在）

| 键 | 动作 | 变化 |
|---|---|---|
| `↑↓`/`jk` | 移动选中 | 锚定 id |
| `PgUp/PgDn` | 列表翻页 | **新增** |
| `Enter` | 保留键位（detail 已是固定区，不再切换布局） | 语义随布局 B 变化 |
| `o` | 切到 OUTPUT 页（不再全屏挂起） | **语义变更** |
| `a`/`s` | composer（waits·answer / 任意未结束） | 增加拦截语义 |
| `r`/`x` | retry / stop（stop 需 `x` 再按一次确认） | **新增确认** |
| `1-4`/`Tab` | TICKETS/OUTPUT/LOG/FLOW | 页数 4→4，内容重排 |
| `?` | 键位帮助浮层 | **新增** |
| `q`/`Ctrl+C` | 退出（composer 开时先关 composer） | 修 Ctrl+C 丢草稿 |
| `d` | 删除（假键） | **移除** |

### 2.4 通知与 HUD（修旅程断裂）

- **提示符 HUD**：REPL 迭代渲染提示符时，若 supervisor 有活跃票，在提示符上方
  打印一行状态（running/needs-you 计数 + 最老 needs-you 的短标题）。needs-you
  出现时响铃（`\x07`）。
- **面板内 toast**：动作结果（retry/stop/answer 的成功与拒绝）显示在 footer 上方
  4 秒 TTL，替代现在只进 LOG 的 notice。
- **退出面板时打印摘要**：一次 pass 后若有状态变化，在提示符处打印一行 diff。

### 2.5 daemon 输出过线（修 M2 的 daemon 半边）

- `ViewWire.row` 增加 `output_tail: Vec<String>`（最后 60 行，daemon 从
  supervisor-exec 的 WorkerOutput 全局环读取——环从 per-pass 一次性改为
  daemon 级共享）。
- `SupervisorClient::output_tail` 从死接口变成 OUTPUT 页数据源（两模式统一）。
- View 响应不再每次写库（persist 改回状态变更时）。

## 3. 实施拆分

| 阶段 | 内容 | 验证 |
|---|---|---|
| **R1** | 状态五态 + id 锚定选中 + TICKETS 全宽列表 + detail 内联 + overflow 滚动 + 键位修正（`d` 移除、`?`、PgUp/PgDn、Enter、`x` 确认、Ctrl+C 修） | golden 测试重写 + PTY 截屏 |
| **R2** | OUTPUT 页（200 行环 + 跟随 + PgUp/PgDn）+ `o` 语义变更 + LOG 事件流（dispatch/report/verify/answer 结构化事件） | PTY 集成 |
| **R3** | daemon 输出过线（ViewWire.output_tail + daemon 级输出环 + persist 去高频化） | daemon e2e 断言 output_tail |
| **R4** | 提示符 HUD + bell + toast + 退出摘要 | PTY 实测 HUD 行 |

R1 是地基（模型修复），R2-R4 可并行推进。每个阶段独立可回退。

## 4. 不做

- 鼠标支持（维持纯键盘）
- FLOW 编辑（图只读预览）
- 多面板并排（终端宽度有限，列表+detail 已覆盖对比需求）
- troupe 的 tmux 窗格模型（aish 是单进程，worker 无真 PTY attach）
