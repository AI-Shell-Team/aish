# Worker 工具集改造方案（ToolProfile::Worker）

> 范围：`crates/aish-tools`（`build.rs` / `ToolSlots`）、`aish-supervisor-exec`（worker 工具装配）、
> `aish-shell`（本地 supervisor 执行器）。目标是把 worker 从"去掉终端工具的 shell AI"
> 改成**有界的执行者**：只读探测 + 调用外部编码智能体（omp / codex / aish exec）+ 求助。
>
> 本文只做审计与设计，不含行为改动；所有行号来自当前工作区（HEAD `16b9da1` + 未提交修复）。

---

## 1. 当前 `ToolProfile::Worker` 到底装了什么

`build_tools()`（`crates/aish-tools/src/build.rs:112`）先给 `Check` 提前返回只读三件套
（`build.rs:117-124`），其余 profile 走同一条长路径，`Shell` 只额外追加
`ask_user` / `enter_plan_mode` / `exit_plan_mode`（`build.rs:170-179`），
`Worker` 只额外追加 `memory`（`build.rs:185-191`）。

因此 **`Worker` = `Shell` − 终端问答 − plan 模式 + memory**，实测清单：

| # | 工具名 | 能力 | 装配位置 |
|---|---|---|---|
| 1 | `bash` | 在 PTY / `$SHELL -c` 下执行任意命令，默认超时 3600s | `build.rs:129-142` |
| 2 | `read_file` | 读文件（≤256 KiB 直读，超限按 offset/limit 分段） | `build.rs:145-147` |
| 3 | `write_file` | 创建/覆盖文件（≤256 KiB，覆盖前快照供 `/undo`） | `build.rs:148-150` |
| 4 | `edit_file` | 精确串替换编辑，带陈旧内容校验 | `build.rs:151-153` |
| 5 | `undo_edit` | 回滚本进程内的写快照 | `build.rs:154` |
| 6 | `python_exec` | `python3 -c` 执行任意代码（独立进程组，可取消） | `build.rs:156` |
| 7 | `glob` | 文件名模式匹配 | `build.rs:157` |
| 8 | `grep` | 内容检索（ripgrep 语义） | `build.rs:158` |
| 9 | `WebFetch` | 抓取 URL 正文（未预置白名单的 host 走 Confirm） | `build.rs:159-165` |
| 10 | `WebSearch` | 多 provider 网络搜索（输出 4 KiB 封顶） | `build.rs:166-168` |
| 11 | `memory` | `MEMORY.md` 的 search/list/store/forget | `build.rs:185-191` |
| 12 | `ask_supervisor` | 向人提问并结束本回合（**不在 `build_tools` 里**，由执行器每回合注册） | `aish-supervisor-exec/src/lib.rs:1489`、`process_worker.rs:1106` |

对照 `ToolProfile::Shell` 的完整集合（`aish-shell/src/app.rs:5582-5794`，含
`AskUserTool`、`EnterPlanModeTool`、`ExitPlanModeTool`、`SkillTool`、`AgentTool`、
`skill_search/install/trust`、MCP 网关、`host_note`），可以确认：

- worker 没有任何"只能看"的能力边界，`bash` + `python_exec` + 两个写工具就是完整的读写执行权。
- worker **没有**任何外部智能体调用工具：全仓库 `aish-tools` 中不存在 `omp` / `codex` /
  `claude` 的工具定义（`grep -w 'omp|codex' crates/aish-tools/src` 仅命中 web 适配器的注释），
  唯一的 `AgentTool` 是**内置子 agent**（`explore`/`plan`/`general-purpose`/`troubleshoot`，
  见 `aish-llm/src/agents/registry.rs:43-121`），跑的是同一个 aish 模型循环，不是外部 CLI。
- worker **完全没有**会话级只读约束：`ToolExecutionPolicy { enforce_read_only_bash }`
  在 `aish-supervisor-exec` 与 `aish-cli/src/supervisor_daemon.rs` 中从未被设置
  （grep 无命中），`create_subsession()` 继承的永远是 `false`（`aish-llm/src/session.rs:2234`），
  而 `BashTool::preflight_with_context` 正是靠这个标志调用
  `preflight_enforce`（`bash/bash.rs:719-725`，`bash/read_only.rs:62-77`）。

---

## 2. 问题诊断

### P1（结构性）`Worker` 是"没有终端的 shell"，不是 supervisor 的执行者

用户的模型是「总控（编排）→ 调用工具（aish exec 单次调用 / omp 编码智能体 / codex）→
只看结果」。当前模型是「总控 → 派给一个"缩小版 shell AI" → 它自己 bash/write/python 干完」。
于是 worker 的上下文里全是工具输出、试错和临时文件，正是用户说的
"别让下游工具无限膨胀自己的上下文"要避免的事。

**现场证据**：`tk-plan-2fa1dd8b82f1` 的输入是"探测 OpenMP 手段"，worker 执行了
mkdir / gcc 试编译 / ldconfig / importlib 五组命令，把 14 595 字节的逐字原始输出写进
`~/.local/share/aish/work/tk-plan-2fa1dd8b82f1/report.md`。
这不是 worker 犯错：**没有别的表达方式**——它不能把"这件事该交给 omp"说出去，
只能自己顶上去做。

### P2（能力缺口）worker 无法在回合中途委派

委派只发生在**派发时**，而且只读工单文本：`escalate::requested_agent(task)`
（`aish-supervisor/src/escalate.rs:112`）用 `use/using/via/let/ask/delegate/hand`
+ 中文 `用/交给/让/通过` 这些线索词匹配 agent 名（`escalate.rs:86-93`），
命中才在 `choose_consenting` 里优先返回该 agent（`escalate.rs:271-289`）。

一旦 planner 把 "omp" 读成 OpenMP（运行中的 daemon 二进制是 15:11 构建，
`board_brain.rs` 的澄清句是 16:28 才改的，二进制里 `strings` 搜不到
"never the OpenMP"），步骤提示词里就没有委派子句，派发落到 `aish --exec`；
而 worker 侧又没有委派工具，闭环就断在这里。

### P3（安全）"去掉 write_file"并不等于只读

`bash` 的写重定向、`python_exec`、`git push` 都还能写。worker 的 `bash` 走
`security_preflight_with_policy`（`bash/bash.rs:203-223`）按风险分层，默认
`supervisor.autonomy: auto` 下 LOW/MEDIUM 自动批准（`aish-supervisor/src/decision.rs:412-432`、
`452-471`），所以 `echo x > f`、`curl -o f` 这类都能过；只有 HIGH 才拦人。

`python_exec` 更彻底：它**没有 `preflight`**（`python/python.rs:125` 直接
`execute` → `run_python`，`python.rs:158` 取 `current_dir` 后 `Command::new("python3")`），
完全绕过安全策略与只读分类。任何"只读 worker"的配置只要留着它，边界就是假的。

`read_only::classify` 本身是**黑名单**（`bash/read_only.rs:250-254`：
`rm/mv/cp/chmod/chown/mkdir/touch/tee/truncate/install/ln/apt/yum/dnf/pip/npm/cargo/vim/vi/nano/reboot/shutdown/kill/pkill/killall`），
外加 `systemctl/service` 子命令、`find -exec`、`curl -X/-d/-o`、`sed -i` 的定点检查
（`read_only.rs:259-284`）。由此可读出两个结论：
- `git push`、`git commit`、`npm publish`（`npm` 在名单里，但 `git` 不在）会被判为 **ReadOnly**；
- 任何未知二进制（`aish`、`omp` 本身）也一律 ReadOnly。

所以"readonly bash"只能作为**第一道闸**，必须叠加 `autonomy` 与 approval gate 才成立。

### P4（死重量）四个工具在 worker 回合里没有意义

| 工具 | 为什么在 worker 里是死重量 |
|---|---|
| `undo_edit` | 快照存于 `ToolSlots::snapshots_or_default()` 的进程内 `SnapshotStore`（`build.rs:101-105`），worker 回合结束即丢弃；`/undo` 是 shell 的 UX，worker 没有 `/undo` |
| `WebFetch` | 未预置 host 走 `Confirm`（`web_fetch/web_fetch.rs:120-170`），`PreflightSecurityContext::fallback` 不带 decision → `risk_tier` 判 Medium（`aish-supervisor-exec/src/lib.rs:323-331`）；`auto` 模式下 Medium 只在 mandate 判定"越界"时才拒绝（`decision.rs:452-472`），与工单无关的 URL 往往直接放行。等于一个几乎无审的网络出口 |
| `memory`（store/forget） | 唯一带写副作用的"记忆"动作；worker 该把结论交给上层，而不是往 `MEMORY.md` 里写 |
| `python_exec` | 见 P3：无策略、无确认、任意代码 |

### P5（验收不可满足）卡片容量与"内联完整输出"互相矛盾

- 结果卡上限 `MAX_BODY_BYTES = 12 * 1024`（`aish-supervisor/src/card.rs:96`），
  复核读的卡片上限同样是 12 KiB（`aish-shell/src/board_review.rs:78`）。
- 单个工具结果上限 `MAX_TOOL_RESULT_BYTES = 4 * 1024`（`aish-llm/src/types.rs:435`），
  bash 大输出会 offload。

而 `tk-plan-2fa1dd8b82f1` 的验收条件是"五组命令的完整原始输出 + return_code 全部内联"。
一个诚实的 worker 只能二选一：把 14 KB 塞进卡（被截断）或写 `report.md`（被判"未内联"）。
**现场结果就是后者**：复核输入 seq1 的原话是
"不予通过：报告只声明 report.md 已写入并给出文件路径，卡片内没有任何一组命令的原始输出…"。

> **对上游假设的更正**：库里的 `tk-plan-2fa1dd8b82f1` **不是"worker 成功但工单无结果"**。
> `assignment` 第 0 行是 `state=ended, report_state=ready, worker=aish`，`ticket.card` 也有
> `{"body":"did: Done. report.md now contains only output I actually captured…"}`。
> supervisor 确实收到了结果，随后复核拒绝并下发返工（input seq1），
> **是返工那一轮（`assignment.seq=1, state=interrupted, worker=""`）断了**。
> 另一张 `tk-plan-8bfa4efe02ec`（attempts=1）与 fallback 票同样是"派发后 assignment 变
> interrupted、没有下一次 assignment"。这条链的机制（daemon 重启 / watchdog 300s
> `reap_stalled`，见 `aish-supervisor/src/watchdog.rs:191-266`、
> `aish-supervisor/src/lib.rs:2935-2945` 的 `from_persisted` 标记）不在本文范围，
> 需要 FlowTracer 的结论；本文只指出：**工具层没有给 worker 提供"少写、会委派"的出路，
> 反而在鼓励它把上下文灌满。**

---

## 3. 目标工具集

分两档，由执行器按"本机有没有可委派的 agent"确定性选择（不是让模型自己挑）。

### 3.1 `WorkerProbe`（默认）——只读探测 + 委派 + 求助

| 工具 | 说明 |
|---|---|
| `read_file` | 读探测目标 |
| `glob` | 找文件 |
| `grep` | 找内容 |
| `bash` | **仅只读命令**：`enforce_read_only_bash = true`，非只读直接 `PreflightResult::Block`（`bash/read_only.rs:62-77`） |
| `external_agent` | **新增**。把一段完整任务交给 `omp` / `codex` / `claude` / `opencode` / `pi` / `aish`，返回其最终答复 |
| `ask_supervisor` | 每回合注册，已有（`aish-tools/src/ask_supervisor.rs`） |

**移除**：`write_file`、`edit_file`、`undo_edit`、`python_exec`、`WebFetch`、`memory`、`WebSearch`。

> `WebSearch` 是可选的第三档（`WorkerProbeNet`）：只读、查询长度受限、输出 4 KiB 封顶
> （`web_search/web_search.rs:22-28`、`178-196`），不属于"读写"风险，但也确实不属于
> 用户点名的"read + bash readonly + 外部智能体"。默认关，配置开启。

### 3.2 `Worker`（full，保留现状）——本机没有任何可委派对象时的兜底

工具集合**保持不变**（当前 12 项）。它存在的唯一理由：新装机器上只有 aish，
`aish --exec` 必须能真的产出文件，否则整条阶梯没有落脚点
（`escalate.rs:250-268` 的注释与 `aish-cli/tests/supervisor_multi_turn.rs:1397`
的 A10 测试都建立在这个前提上）。`enforce_read_only_bash` 保持 `false`。

### 3.3 选择规则（确定性、可测）

```rust
// aish-supervisor-exec/src/lib.rs
pub fn worker_profile_for(config: &ConfigModel, installed: &[Availability]) -> ToolProfile {
    use aish_tools::build::ToolProfile;
    // 显式 full：运维者要求 worker 自己干
    if config.supervisor.worker_scope == WorkerScope::Full {
        return ToolProfile::Worker;
    }
    // 没有可委派对象：只能自己干，否则整条阶梯退化成"只会提问"
    let delegable = installed
        .iter()
        .any(|one| one.usable() && one.agent.support(consent_of(config)));
    if !delegable {
        return ToolProfile::Worker;
    }
    ToolProfile::WorkerProbe
}
```

`installed` 来自 daemon 已有的探针结果（`EscalatingExecutor::probe`，每进程一次，
`escalate.rs:627-631`），child 侧用 `aish_supervisor::agents::probe()` 一次
（纯 `PATH` 扫描，不启动进程，`agents.rs:511-518`）。

---

## 4. 需要新增的工具：`external_agent`

### 4.1 为什么必须新增

现状下"用 omp"只在派发阶段被理解（`requested_agent`），worker 侧无法二次委派。
而派发阶段依赖两件事同时成立：planner 在步骤提示词里**逐字保留**委派子句
（`Supervisor::accept_plan` 的 `inject_delegation`，`aish-supervisor/src/lib.rs:3163-3173`），
且 `requested_agent` 能匹配到。任一环节失手（本次事故：模型把 omp 当 OpenMP），
工单就永久落在错误的执行者身上，且没有任何补救路径。工具补齐后，worker 至少还能
`ask_supervisor` 或自己改派。

### 4.2 放在哪一层（避免依赖倒挂）

`aish-tools` **不依赖** `aish-supervisor`（当前 `Cargo.toml` 只有 config/core/i18n/llm/
memory/pty/security/skills）。把 `Agent`/`Consent`/argv 表搬进 tools 会制造第二套约定，
所以沿用仓库已有的**回调注入**惯例（`ToolSlots::ask_user` 是
`Arc<dyn Fn(&AskUserRequest) -> io::Result<AskUserResponse>>`，`build.rs:61`；
`ToolSlots::memory` 是 `MemoryWiring`，`build.rs:65-74`）：

```rust
// crates/aish-tools/src/external_agent/mod.rs
pub struct ExternalAgentRequest<'a> {
    /// 模型写下的名字，如 "omp"；运行期解析成具体 agent 并校验可用性
    pub agent: &'a str,
    /// 交给该 agent 的完整任务描述（worker 负责写清楚，不再二次拆解）
    pub prompt: &'a str,
    /// 工作目录：ticket 目录（per-turn 固定）
    pub working_dir: &'a std::path::Path,
}

/// 返回该 agent 的最终答复；错误是给人看的一句话。
pub type ExternalAgentRuntime =
    Arc<dyn Fn(&ExternalAgentRequest<'_>) -> Result<String, String> + Send + Sync>;

pub struct ExternalAgentTool {
    /// 本机可用的 agent 名，用于描述与参数校验（探测结果快照，每进程一次）
    catalog: Vec<String>,
    /// 执行体由 supervisor-exec 提供（它同时持有 argv 表、consent、取消与输出环）
    run: ExternalAgentRuntime,
}
```

工具本体只做三件事：校验参数、校验名字在 `catalog` 内、调用 `run` 并包装成 `ToolResult`。
**注册方式与 `ask_supervisor` 完全一致**（每回合 `register_shared_tool`，不进
`build_tools`）：它需要每回合的 ticket 目录、取消令牌与输出环，而 `build_tools` 是
每进程/每 pass 构建一次。两个执行器的注册点：
`aish-supervisor-exec/src/lib.rs:1489`、`aish-supervisor-exec/src/process_worker.rs:1106`。

### 4.3 执行体（`aish-supervisor-exec` 侧，复用已验证的 argv）

```rust
fn external_agent_runtime(
    ticket_dir: PathBuf,
    installed: Vec<Availability>,
    consent: Consent,
    cancel: CancelToken,
    output: WorkerOutput,
) -> ExternalAgentRuntime {
    Arc::new(move |req| {
        let agent = resolve_agent(req.agent)?;      // 名字 → Agent，大小写/别名归一
        let entry = installed.iter().find(|a| a.agent == agent)
            .ok_or_else(|| format!("{} is not installed on this machine", agent.label()))?;
        if !entry.usable() {
            return Err(format!("{} cannot run here ({})", agent.label(), entry.readiness.label()));
        }
        let program = entry.path.clone()
            .or_else(|| Agent::self_executable().filter(|_| agent == Agent::AishExec))
            .ok_or("no program for this agent")?;
        // 复用 agents.rs 的 argv 表与 JSON 流（omp --mode json / codex --json / claude stream-json）
        aish_supervisor::agents::invoke_streaming(
            &program, agent, req.prompt, req.working_dir,
            AGENT_TOOL_BUDGET, consent,
            &StreamSink {
                cancel: Some(&cancel),
                keep_line: Arc::new(|_| true),
                on_event: &|event| record_agent_event(&output, agent, event),
            },
        )
        .map_err(|failure| format!("{} {}", agent.label(), failure))
    })
}
```

要点：
- **argv 与 consent 不重写**：`Agent::argv`（`agents.rs:149-226`）已按各自 `--help` 校准
  （omp 的 `--approval-mode always-ask|write`、codex 的 `-s read-only|workspace-write`、
  claude 的 `--permission-mode plan|acceptEdits`），`Consent::from_autonomy`
  （`agents.rs:348-357`）把 `supervisor.autonomy` 翻译成外部进程能表达的权限。
- **取消要真生效**：`invoke_streaming` 的 `StreamSink::cancel` 已有轮询杀进程组
  （`agents.rs:890-905` 起）。
- **预算**：复用 `escalate::DEFAULT_BUDGET = 600s`（`escalate.rs:37`）；工具调用是回合内的
  一次阻塞等待，必须有自己的上限，不能借用 `supervisor.max_turns`。
- **流式可见**：`on_event` 把 `AgentEvent` 写入 ticket 的输出环，面板能看到 omp 在动，
  而不是一条冻结的行——这正是 `agent_stream.rs` 模块文档里记录的缺陷。

### 4.4 描述（给模型的路由信息放这里，不放提示词）

参照 `bash/prompt.rs` 与 `agent_tool/prompt.rs` 的做法，路由规则写在 tool description，
并用 lint 测试锁住（`aish-tools/tests/tool_routing_lint.rs` 已有先例）：

```text
Hand a complete task to an external coding agent and return its answer.
Use this when the work needs a real coding agent (multi-file edits, refactors, builds that
must actually run) or when the person named one. Do not use it for a single read or a
one-line check: use read_file / grep / glob for those.
Agents available on this machine: {catalog}. A name outside that list is refused.
```

---

## 5. 改造步骤（按可独立合并的顺序）

### Step 1 — 新增 `ToolProfile::WorkerProbe`（纯增量，不动现有行为）

```rust
// crates/aish-tools/src/build.rs
pub enum ToolProfile {
    Shell,
    Worker,        // full：现状，保留
    WorkerProbe,   // 新增：只读探测 + 委派
    Check,
}

pub fn build_tools(config: &ConfigModel, slots: &ToolSlots, profile: ToolProfile) -> Vec<Box<dyn Tool>> {
    if profile == ToolProfile::Check {
        return vec![ /* read_file, glob, grep */ ];   // 不变
    }

    let mut bash = BashTool::new();
    /* cancel / pty / policy / vault 槽位装配不变 */

    if profile == ToolProfile::WorkerProbe {
        // bash 只读由会话策略强制（见 Step 3），这里给的是同一份 policy 槽
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(bash)];
        tools.push(Box::new(crate::fs::ReadFileTool::new()));
        tools.push(Box::new(crate::glob_tool::GlobTool::new()));
        tools.push(Box::new(crate::grep_tool::GrepTool::new()));
        if slots.worker_web_search {                       // 可选第三档，默认 false
            tools.push(Box::new(crate::web_search::WebSearchTool::from_config(
                &WebSearchConfig::from_env(),
            )));
        }
        return tools;                                      // 没有 write/edit/undo/python/web_fetch/memory
    }

    /* 以下为 Shell / Worker 的现有长路径，一字不改 */
}
```

配套：
- `ToolSlots` 增加 `pub worker_web_search: bool`（默认 `false`），与
  `ask_user`/`memory` 一样由调用方填。
- 新增测试（替代/补强 `worker_profile_can_edit_files_and_shell_out`）：

```rust
#[test]
fn probe_profile_cannot_write_or_run_arbitrary_code() {
    let names = names(&build_tools(&config(), &ToolSlots::default(), ToolProfile::WorkerProbe));
    for absent in ["write_file", "edit_file", "undo_edit", "python_exec", "WebFetch", "memory"] {
        assert!(!names.iter().any(|n| n == absent), "{absent} must not reach a probe worker");
    }
    for present in ["bash", "read_file", "glob", "grep"] {
        assert!(names.iter().any(|n| n == present), "{present} missing");
    }
}
```

> 现有 `worker_profile_can_edit_files_and_shell_out`（`build.rs:232`）、
> `worker_profile_without_snapshots_still_has_an_undo_store`（`build.rs:259`）、
> `aish-cli/src/supervisor_daemon.rs:1094 daemon_workers_get_real_tools` 断言的是
> **`ToolProfile::Worker`（full）**，Step 1 不需要改它们。只有真正把默认切成
> `WorkerProbe` 之后（Step 4）才需要把它们改成显式测 `Worker`。

### Step 2 — `external_agent` 工具本体（`aish-tools`）

`crates/aish-tools/src/external_agent/{mod.rs,external_agent.rs,prompt.rs}`，按
`ask_supervisor.rs` 的单文件形态实现：

```rust
impl Tool for ExternalAgentTool {
    fn name(&self) -> &str { "external_agent" }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent":  { "type": "string", "enum": self.catalog },
                "prompt": { "type": "string", "description": "The complete task, including the working directory and what counts as done." }
            },
            "required": ["agent", "prompt"]
        })
    }

    fn execute(&self, args: serde_json::Value) -> ToolResult {
        let agent  = args.get("agent").and_then(|v| v.as_str()).ok_or_else(|| ToolResult::error("external_agent requires `agent`"))?;
        let prompt = args.get("prompt").and_then(|v| v.as_str()).map(str::trim).filter(|p| !p.is_empty())
            .ok_or_else(|| ToolResult::error("external_agent requires `prompt`"))?;
        if !self.catalog.iter().any(|n| n.eq_ignore_ascii_case(agent)) {
            return ToolResult::error(format!("unknown or unavailable agent `{agent}`; available: {}", self.catalog.join(", ")));
        }
        match (self.run)(&ExternalAgentRequest { agent, prompt, working_dir: &self.working_dir }) {
            Ok(answer) if !answer.trim().is_empty() => ToolResult::success(bound(answer)),
            Ok(_) => ToolResult::error(format!("{agent} answered with nothing")),
            Err(why) => ToolResult::error(why),
        }
    }
}
```

`bound()` 用 `aish_llm::MAX_TOOL_RESULT_BYTES`（4 KiB）裁剪——外部 agent 的答复可能几千行，
这是 worker 上下文不被撑爆的唯一保证。

导出（`crates/aish-tools/src/lib.rs`）：

```rust
pub mod external_agent {
    mod external_agent;
    mod prompt;
    pub use self::external_agent::{ExternalAgentRequest, ExternalAgentRuntime, ExternalAgentTool};
}
pub use external_agent::{ExternalAgentRequest, ExternalAgentRuntime, ExternalAgentTool};
```

### Step 3 — 只读 bash 真的生效（三处执行策略）

```rust
// aish-supervisor-exec/src/process_worker.rs:1003 之后
let mut session = base.create_subsession();
if profile == ToolProfile::WorkerProbe {
    session.set_tool_execution_policy(aish_llm::ToolExecutionPolicy {
        enforce_read_only_bash: true,
    });
}

// aish-supervisor-exec/src/lib.rs:1391 的 spawn 闭包内（register_shared_tool 之前）
if probe_turn {
    sub.set_tool_execution_policy(aish_llm::ToolExecutionPolicy { enforce_read_only_bash: true });
}

// aish-shell/src/ai_handler.rs:585 run_worker_turn（独立 `aish --exec` 路径）
if probe_turn {
    sub.set_tool_execution_policy(aish_llm::ToolExecutionPolicy { enforce_read_only_bash: true });
}
```

机制已就绪：`BashTool::preflight_with_context` 读 `ctx.policy.enforce_read_only_bash`
（`bash/bash.rs:719-725`），`ToolContext::for_session` 从会话取策略
（`aish-llm/src/tool_context.rs:18-24`），`create_subsession` 会继承
（`session.rs:2234`）。

**同时必须收口 `read_only::classify` 的 `git` 缺口**（见 P3）：在
`bash/read_only.rs:250` 的黑名单之外，增加一个"版本控制写操作"分支：

```rust
if base == "git" {
    const WRITE_SUB: &[&str] = &[
        "push", "commit", "merge", "rebase", "reset", "checkout", "switch",
        "cherry-pick", "revert", "tag", "remote", "submodule", "clean", "stash",
    ];
    if tokens.get(1).map(|t| t.as_str()).is_some_and(|sub| WRITE_SUB.contains(&sub)) {
        return Some(format!("git {sub}: mutates the repository"));
    }
}
```

（`classify` 已有 `tokens`，`read_only.rs:236-249`；`git status/log/diff/show` 仍然放行。）

### Step 4 — 执行器选择 profile（默认 `WorkerProbe`）

```rust
// aish-config/src/model.rs — SupervisorConfig 新增
/// How much a worker may do itself.
/// `probe` (default): read-only tools plus external_agent; writes go through a delegating agent.
/// `full`: the legacy worker set (bash/python/write/edit). Needed when nothing can be delegated.
#[serde(default)]
pub worker_scope: WorkerScope,   // Probe | Full
```

调用点（两条路径各自一行）：

```rust
// aish-cli/src/supervisor_daemon.rs:330 附近
let profile = aish_supervisor_exec::worker_profile_for(&pass_config, &pass_installed);
let (tools, check_tools) = daemon_tool_sets(&pass_config, pass_memory_wiring.clone(), profile);

// aish-supervisor-exec/src/lib.rs:1491 附近（每回合注册 external_agent + ask_supervisor）
sub.register_shared_tool(Arc::new(aish_tools::ExternalAgentTool::new(
    catalog.clone(),
    external_agent_runtime(dir.clone(), installed.clone(), consent, cancel.clone(), output.clone()),
)));
sub.register_shared_tool(Arc::new(AskSupervisorTool::new(questions.clone())));
```

`process_worker.rs:1106` 同理（child 侧 `installed` 用
`aish_supervisor::agents::probe()`；`consent` 由 CLI 传来的 `autonomy` 推出，
child 自己读 config 也可）。

### Step 5 — 文档与配置

- `CONFIGURATION.md` 增加 `supervisor.worker_scope`。
- `docs/supervisor-requirements.md` 的 F6 表加一行"worker 工具档位"。
- `docs/tui-superagent.md:217` 那句"`aish --exec` 因此必须真的能干活：它携带完整工具集"
  需要限定为 "full 档"。

---

## 6. 会失败的既有测试与改法

| 测试 | 断言 | 改法 |
|---|---|---|
| `build.rs:232 worker_profile_can_edit_files_and_shell_out` | `Worker` 有 write/edit | 保留，注释改为"full 档的兜底能力" |
| `build.rs:259 worker_profile_without_snapshots_still_has_an_undo_store` | `Worker` 有 `undo_edit` | 同上；新增 probe 档的反向断言 |
| `aish-cli/src/supervisor_daemon.rs:1094 daemon_workers_get_real_tools` | daemon worker 有 write/edit | 拆成两条：`Worker` 档有；`WorkerProbe` 档没有 |
| `aish-cli/tests/supervisor_multi_turn.rs:1397 the_default_worker_writes_a_file_and_reports_it` | 默认档 `write_file` 真写盘 | 该测试的 PATH 无外部 agent，选择规则会落到 `Worker`，**应当继续通过**——这是规则正确性的回归证明，不要改 |
| `aish-supervisor-exec/src/process_worker.rs:1434 exec_worker_slots_wire_memory_and_skip_the_terminal_question_box` | worker 有 `memory` | probe 档不再有 `memory`；测试改用 `ToolProfile::Worker`，另加 probe 档断言"无 memory、有 ask_supervisor + external_agent" |

---

## 7. 风险与开放问题

1. **`external_agent` 是回合内阻塞**：一个 600 s 的 omp 运行期间 worker 的
   `generation` 没有活动。看门狗（`stall_timeout` 默认 300 s，`model.rs:524`）会把工单
   reap 掉。所以工具必须在运行期间持续写 output/blocks（`on_event` 已有），
   否则默认配置下一定会被误杀。这是 Step 2 的硬约束，不是优化。
2. **嵌套委派**：`omp` 内部也可能调 aish。`process_worker` 已用
   `AISH_SUPERVISOR_WORKER=1` 与 `AISH_PTY_DAEMON=0`（`process_worker.rs:298-304`）
   防递归起 supervisor；`external_agent` 不需要额外防护，但要在文档里写明。
3. **`WorkerProbe` + `autonomy: off`**：`Consent::ReadOnly` 会让 omp 用 `always-ask`，
   在 print 模式没人可问 → 写入被拒。结果是"探测能跑、修改跑不了"，与 `off` 的语义一致，
   不需要特判。
4. **`read_only` 仍是黑名单**：`git push` 补上后，未知二进制仍可能写盘。真正的边界是
   沙箱（`aish-security` 的 daemon/worker）与 approval gate；本文只保证"去掉显式写工具 +
   拦住最常见的写命令"，不宣称形式化只读。
5. **`python_exec` 无 preflight** 是独立缺陷，建议单独修（给它加
   `security_preflight` 或至少纳入 `enforce_read_only`），但不在本次 worker 档位改造内。
6. **probe 档不能再 `mkdir`**：`mkdir`/`touch`/`cp`/`mv` 都在只读黑名单里
   （`read_only.rs:250-254`），所以"创建目录"必须由被委派的 agent 做。planner 的验收模板
   要相应改写：不要让探测步骤"建目录并 ls"，而要让执行步骤"在目标目录创建文件"（由
   omp 完成），探测步骤只 `ls` / `test -d`。这是 `board_brain.rs` 计划模板与
   `card::rework_input` 文案需要跟进的一点，否则新档位会撞上旧模板。
