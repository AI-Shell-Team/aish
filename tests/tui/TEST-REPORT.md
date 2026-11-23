# aish 前端对比测试报告

`aish` (main) vs `aish-bg-task` (`feat/bg-task`) 的基本功能与交互行为对比。

| 项 | 值 |
| --- | --- |
| 日期 | 2026-11-20 |
| 旧构建 | `/home/xzx/nfs/xzx/github/aish/target/release/aish`（`d0accf4`，main） |
| 新构建 | `/home/xzx/nfs/xzx/github/aish-bg-task/target/release/aish`（`0e1ef8b`，`feat/bg-task`） |
| 驱动 | `microsoft/tui-test` 0.1.1 Python 绑定 + pytest 9.0.2，真实 PTY |
| 隔离 | `XDG_CONFIG/DATA/STATE/CACHE/RUNTIME` 全部重定向到临时目录 |

## 0. 结论

新架构**基本功能无回归**，有一个真实缺陷，以及一个有意的交互模型变更。

> 测试期间上游连续合入 `232c73d`（PTY 输出走 sink）和 `0e1ef8b`（修复孤立 Escape），本报告结论基于 `0e1ef8b`。首轮在 `04eec18` 上发现的 Esc 缺陷已由 `0e1ef8b` 修复，并已补上回归测试。

| | 旧 `aish` | 新 `aish-bg-task` |
| --- | --- | --- |
| 前端 | rustyline legacy | 双通道 REPL（默认）+ `--legacy-ui` 回退 |
| 二进制大小 | 37,654,952 B | 38,038,888 B |
| 套件结果 | **20 passed, 8 skipped**（1:22） | **19 passed, 9 skipped**（0:58） |

跳过的是前端专属用例，由 `@pytest.mark.front_end("v2"/"legacy")` 自动分流；标记依据是二进制 `--help` 是否含 `--legacy-ui`。

## 1. 基本功能矩阵（19 项）

每一项都在两个二进制上各跑一次，同一套断言。

| 用例 | 旧 | 新 | 备注 |
| --- | :---: | :---: | --- |
| `echo` 回显 | ✅ | ✅ | |
| `cd` + `pwd` | ✅ | ✅ | |
| `export` 传递到子进程 | ✅ | ✅ | |
| 退出码渲染 | ✅ | ✅ | |
| 历史 `Up` 召回 | ✅ | ✅ | |
| `Ctrl-C` 放弃当前行 | ✅ | ✅ | |
| `Ctrl-D` 退出 | ✅ | ✅ | 两者 `exit_code` 均为 `None`（无 OSC 133） |
| slash 弹窗列出命令 | ✅ | ❌ | 见缺陷 1 |
| 输入过滤弹窗 | ✅ | ❌ | 见缺陷 1 |
| `Esc` 关闭弹窗 | ✅ | ✅ | |
| `exit` 命令 | ✅ | ✅ | |
| CJK 往返 | ✅ | ✅ | |
| `resize 120×40` | ✅ | ✅ | |
| 超长行 | ✅ | ✅ | |
| `Ctrl+S` 监督面板 | ❌ | ✅ | 新增能力 |
| 面板 `Tab` 切页 | ❌ | ✅ | 新增能力 |
| 面板 `Esc` 关闭 | ✅ | ✅ | 修复于 `0e1ef8b` |
| 面板 `q` 关闭 | ✅ | ✅ | |
| HUD 行 | 空 | 空 | 空闲时隐藏，符合设计 |

## 2. 已修复：单个 `Esc` 无法关闭监督面板

首轮测试在 `04eec18` 上发现，上游 `0e1ef8b` 已修复。

`crates/aish-tui/src/panel.rs` 把 `KeyCode::Esc` 映射到 `InputHandled::Cancel`，但裸 `0x1b` 不会被解析器立即吐出——`InputParser::flush()` 只在 EOF 分支被调用（`crates/aish-tui/src/repl.rs` 的 `Ok(0)` 臂）。孤立的 Escape 停在缓冲区里等下一个字节。

`04eec18` 实测（面板打开后）：

| 操作 | 面板关闭 | 说明 |
| --- | :---: | --- |
| `Esc` | ❌ | 停在解析器缓冲区 |
| `Esc` `Esc` | ✅ | 第二个字节让第一个得到解析 |
| `Esc` `x` | ❌ | 被合并成 Alt-x，编辑器未绑定，两个键都消失 |
| `q` | ✅ | 走 `KeyCode::Char('q')` 分支 |

修复引入 `ESCAPE_INACTIVITY`（50 ms）：读循环用 `reader_ready()` 轮询，超时后 `flush()` 把挂起字节结算为 Escape。取 50 ms 的理由是低于人类连打速度、高于任何真实转义序列长度。

`0e1ef8b` 上复测：

| 操作 | 面板关闭 |
| --- | :---: |
| `Esc` | ✅ |
| `Esc` `Esc` | ✅ |
| `Esc` 然后字母 `x` | ✅ |
| `q` | ✅ |

回归测试 `test_single_escape_closes_the_panel` 断言两件事：面板关闭，且随后输入的命令仍能执行（原缺陷的后半段是"下一个键被吞掉"）。

## 3. 未修复：补全菜单只列三个演示词

`crates/aish-tui/src/shell_repl.rs:79` 硬编码：

```rust
let sources: Vec<Box<dyn CompletionSource>> = vec![Box::new(WordListSource::new(demo_words()))];
```

`demo_words()`（`crates/aish-tui/src/repl.rs:1036`）只含 `/help` `/exit` `/clear`，再加 `PATH` 里的可执行文件名。真实的 `/diagnose`、`/status`、`/live_sessions` 全部缺席；未知 `/foo` 会落到 `demo_submit` 的 "unknown command" 分支。

对比实测。旧版（输入 `/` 后等 1.5 秒，无需按键）：

```
◆ aish ~/n/x/g/aish ⎇ main ●➜ /
── 诊断
▸ /diagnose  诊断上次失败的命令 — 没有可诊断的失败命令
  /doctor  运行系统诊断
  /help  显示帮助信息
```

新版（输入 `/` 按 Tab 后）：

```
◆ aish ~/n/x/g/aish ⎇ main ●➜ /
  /clear
  /exit
  /help
```

逐项核对（新版菜单全文）：

| 命令 | 在菜单中 |
| --- | :---: |
| `/clear` | ✅ |
| `/exit` | ✅ |
| `/help` | ✅ |
| `/model` | ❌ |
| `/diagnose` | ❌ |
| `/status` | ❌ |
| `/live_sessions` | ❌ |

注意 `/model` 等命令**本身是可用的**——`run_shell_repl` 的 `on_submit` 已正确接到 `shell.process_line`，`submit("/model")` 能打开真实的带 shimmer 的 picker。缺的只是补全候选来源。

## 4. 有意的交互模型变更（非缺陷）

| | 旧 | 新 |
| --- | --- | --- |
| 提示符位置 | 随输出流式 | **固定在视口最后一行** |
| slash 菜单 | 输入 `/` 即弹 | ghost 提示，**Tab 才展开** |
| `/model` 进入方式 | `Space` + `Enter` 穿过弹窗 | `submit("/model")` 直达 |

`/model` 的 shimmer 在新版仍是真动画（20 次采样得到 20 个样式帧、11 个变色单元格）；旧版 `/model` 只是静态文本弹窗，0 个变色单元格。

HUD 行（row 0）在两个版本的空闲态都是空白的。新版只在 supervisor 报告有 running agent/task 时才画摘要，`SupervisorSnapshot::hud_summary()` 对空闲返回空串。

## 5. 顺带修复的测试基础设施缺陷

原 `conftest.py` 用 `tmp_path / uuid.uuid4().hex` 作沙箱根。`tmp_path` 子目录名含测试函数名（pytest 还为重名追加 `0`、`1`…），再加 32 位 uuid，PTY socket 路径达 **119 字节**：

```
/tmp/pytest-of-xzx/pytest-41/test_prompt_and_banner_render0/aaaaaaaa…(32)/run/aish/pty-12345678.sock
```

超过 Linux `sun_path` 的 108 字节上限。daemon 无法 bind，aish 打印 `[aish] PTY daemon failed: … Falling back to standalone shell.` 后静默降级——**所有用例都还在跑**，只是覆盖了错误的代码路径。

修复：沙箱根改为固定长度 `tmp_path.parent / ("aish-tui-" + uuid4().hex[:12])`，并对 `XDG_RUNTIME_DIR` 显式 `chmod(0o700)`（daemon 拒绝 group/world 可访问的 socket 目录）。

这个缺陷是"两边都通过"结论不可信的直接原因，必须先修掉才能测到真实路径。

## 6. 验证强度

8 个 v2 前端契约用例逐个做判别性验证：破坏断言 → 确认失败 → 还原 → `diff` 确认字节一致。

| # | 用例 | 破坏方式 | 结果 |
| --- | --- | --- | --- |
| 1 | `test_prompt_is_pinned_to_the_last_row` | 改 `assert "➜" in last` | 失败 0.89s |
| 2 | `test_hud_row_is_blank_while_idle` | 反转空白断言 | 失败 0.89s |
| 3 | `test_ctrl_s_opens_the_supervision_panel` | 改定位文本 | 失败 5.99s |
| 4 | `test_panel_tab_switches_to_tasks` | 改定位文本 | 失败 6.05s |
| 5 | `test_single_escape_closes_the_panel` | 反转 `not in` 断言 | 失败 0.94s |
| 6 | `test_panel_q_closes_and_hands_back_the_shell` | 改定位文本 | 失败 6.05s |
| 7 | `test_slash_completion_menu_opens_on_tab` | 改定位文本 | 失败 6.68s |
| 8 | `test_model_picker_shimmers` | 阈值 5 → 999 | 失败 2.65s |

还原后 `diff -q` 报告 identical。

稳定性：`test_v2_repl.py` 用 `0e1ef8b` 连跑，`8 passed, 2 skipped in 8.84s`。

一处已观察到的偶发：`test_ctrl_s_opens_the_supervision_panel` 在全量运行（28 个用例并发 PTY）时曾报 `session exited before '➜' became visible`，单跑 3 次均通过。属启动期资源竞争，不影响本报告的矩阵结论，但接入 CI 前值得加一次重试或串行化。

## 7. 复现命令

```bash
cd /home/xzx/nfs/xzx/github/aish

# 旧二进制
AISH_BIN=target/release/aish \
  env -u NO_COLOR .venv/bin/python -m pytest tests/tui -q -p no:cacheprovider

# 新二进制
AISH_BIN=/home/xzx/nfs/xzx/github/aish-bg-task/target/release/aish \
  env -u NO_COLOR .venv/bin/python -m pytest tests/tui -q -p no:cacheprovider
```

`env -u NO_COLOR` 不能省：`crates/aish-shell/src/theme.rs` 在 `NO_COLOR` 存在时关闭全部颜色，shimmer 断言会以错误的理由通过。

## 8. 套件构成

```
tests/tui/
├── conftest.py            # isolated / terminal / prompt_ready / slow_type + 前端分流
├── README.md              # 套件说明
├── test_smoke.py          # 2   启动横幅、提示符、命令回显
├── test_spinner.py        # 2   `;` AI 轮次 spinner（回环端点，不出网）
├── test_panel_layout.py   # 4   /live_sessions 面板：渲染、resize、Esc、交还控制权
├── test_slash_popup.py    # 5   slash 弹窗（legacy only）
├── test_animation.py      # 5   shimmer / 光标（4 个 legacy only）
└── test_v2_repl.py        # 10  前端契约：提示符行、空闲 HUD、Ctrl+S 面板、单 Esc、Tab 菜单、/model shimmer
```

双前端的判别维度：

| | legacy (rustyline) | v2 (dual-channel) |
| --- | --- | --- |
| 提示符 | 随输出流式 | 固定在最后一行 |
| slash 菜单 | 输入 `/` 即弹 | ghost 提示，Tab 展开 |
| `/model` | Space + Enter 穿弹窗 | `submit("/model")` 直达 |
| 监督面板 | — | Ctrl+S（`q` / 单 `Esc` 关闭） |
| 状态 HUD | — | row 0，空闲时空白 |

未打标记的用例必须对两个前端都成立。这样换默认前端时会体现为 skip，而不是静默通过。
