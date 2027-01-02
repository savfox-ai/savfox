# 多 Agent 系统

Savfox 支持多 agent 架构。主 agent 可以把子任务分派给不同角色的子 agent，每个 agent 都有独立的线程、配置和上下文。

## Agent 角色

角色定义位于 `crates/core/src/agent/role.rs`。每个角色会通过 `AgentProfile` 覆盖部分默认配置。

| 角色 | 说明 |
|------|------|
| `default` | 继承父 agent 配置 |
| `explorer` | 面向代码库问答的快速 agent |
| `worker` | 执行实现任务的 agent |
| `orchestrator` | 仅协调的 agent（规划中） |

### AgentProfile 常见字段

| 字段 | 说明 |
|------|------|
| `base_instructions` | 覆盖系统提示词 |
| `model` | 覆盖模型 |
| `reasoning_effort` | 覆盖推理强度 |
| `read_only` | 是否强制只读 |
| `description` | 对外展示的角色描述 |

## Explorer

`explorer` 主要用于代码库问题探索：

- 使用更快的模型配置
- 通常采用中等推理强度
- 适合并行运行多个独立问题
- 更偏向“给出可信结论”，而不是直接实现改动

## Worker

`worker` 主要用于执行工作：

- 实现功能
- 修复缺陷
- 拆分大重构任务
- 通常需要明确文件所有权，减少并发冲突

## 子 Agent 启动流程

子 agent 由 `ThreadManager` 拉起。大致流程如下：

1. 父 agent 请求创建新线程
2. `AgentRole::apply_to_config()` 根据角色修改子线程配置
3. 子线程以独立上下文启动

常见覆盖包括：

- 替换模型
- 替换基础指令
- 调整推理强度
- 强制只读 sandbox

## 深度限制

为了避免无限递归创建 agent，系统使用 `MAX_THREAD_SPAWN_DEPTH` 控制最大派生深度。

## 生命周期状态

agent 状态通常体现为：

```text
Idle --> Thinking --> Executing --> Idle
                 \--> Error
```

这些状态可通过协议事件或 gateway 侧接口观察。

## 控制接口

每个 agent 线程都通过统一控制接口进行管理，包括：

- 启动/停止
- 中断当前任务
- 注入新输入
- 查询状态

## External Agent Runtime

设置页区分 **Native Agent**（Savfox 内置引擎）和 **External Agent**（Codex、Antigravity CLI 或 Claude）。
为保持协议兼容，外部 Agent 仍使用 `kind = "terminal"` 和 `terminal` 配置分支。
选择 Codex App Server 后，页面隐藏通用 I/O 协议、stdin 模板、终端执行、审批桥接
和交互终端启动控件。Savfox 自动管理 app-server 命令和 stdio 连接；额外 CLI 参数
及环境变量放在 **Advanced Codex settings** 折叠区中。保存此模式时会移除遗留的
stdin/协议配置，并保持审批桥接关闭。页面说明认证、模型和沙箱沿用本机 Codex
配置，目前不支持交互审批。

Gateway agent 可以通过顶层 `terminal` 分支作为 Terminal Agent 运行。
Terminal Agent 必须声明 `kind = "terminal"`，并且
`terminal.runtime = "codex"`、`"agy"` 或 `"claude"`。这是一等运行时路径，适合接入
由 vendor CLI 自己承载登录态、配额提示、上下文管理、插件和交互式行为的工具。

当前 terminal runtime 保留 one-shot 流程：Savfox 启动配置中的命令，把 prompt
渲染到参数或 stdin，捕获 stdout/stderr，把 user/assistant 交换写入 session
rollout，然后把捕获结果作为回复返回。`agent.terminal.launch` 仍然用于人工可控
的交互式场景，例如登录、使用 TUI、或直接接管复杂 agent 会话。

### 原生托管终端

Sessions 提供 **Send to terminal** 直接输入，可在聊天执行期间回复 CLI 自身的交互提示。
**Interrupt** 发送 Ctrl+C，**Complete turn** 完成本轮等待，**Close terminal** 关闭进程。
重连或聊天超时后，使用 **Refresh terminal output** 读取当前 Agent/session 保留的终端输出。

`terminal.mode = "managed_pty"` 已接入共享 PTY：Windows 使用 ConPTY，
Linux/macOS 使用 Unix PTY。启动 `interactive_command`（缺省回退到 `command`）
及 `interactive_args`（缺省为空），不复用 one-shot 的 `args`。
同一个 `(agent_id, session_id)` 在多轮聊天之间复用进程。
`agent.terminal.pty.start/write/read/resize/close/list` 也使用这套后端。
metadata 返回 `native_pty: true`、`conpty`/`unix_pty`、PID、退出码和
`turn_pending`。stdout/stderr 合并为带 ANSI 控制序列的终端流，尚不是厂商事件解析器。

托管聊天默认以 bracketed paste 加 Enter 提交上下文。显式 `stdin` 模板用于
按行交互的程序，例如 `"stdin": "{{user_prompt}}"`。
只有输出独立一行 `::savfox-complete`、通过 `pty.write` 发送
`kind: "manual_complete"` 或进程退出，才会结束本轮。
Codex/Claude 不会自动发送 Savfox 标记；Agent 就绪后可点击 Sessions 的
**Complete turn**。停止按钮发送 Ctrl+C，**Close terminal** 关闭进程并释放会话。
这些操作沿用终端 Admin 权限；厂商审批和自动状态识别仍是独立能力。

`timeout_secs` 只限制聊天等待，不会因等待超时杀掉托管进程；超时后需要手动完成
或关闭旧会话，才可提交下一轮。托管聊天拒绝 `per_turn` 会话/清理策略，工作树会
保留，避免删除运行中进程的目录。改变启动命令、参数、cwd 或 env 需要先关闭旧会话。

浏览器或 WebSocket 断开后进程继续运行，可使用相同键重连，并通过
`since_sequence` 获取最近的内存 transcript（每会话最多约 2 MiB）。
`text`/`control_sequence` 保留输入内容，`line`/`newline` 发送终端 Enter（CR），
resize 会调整真实 PTY。Gateway 退出会关闭托管终端；重启后尚不恢复旧进程或
厂商原生会话。空闲回收不会终止仍处于 pending 状态的托管聊天轮次。

Windows 可直接启动原生程序和 PowerShell 脚本。npm 包装器优先使用相邻的 `.ps1`，
通过 PowerShell `-File` 传参，避免误执行同名 Unix 脚本；仅提供 batch 的程序需要
显式配置 `cmd.exe` 及其参数。

one-shot 路径现在统一经过 Terminal Supervisor。Supervisor 会校验解析后的 cwd、
启动进程、写入 stdin、限量读取 stdout/stderr、杀掉超时进程，并把 `spawn` 失败、
`invalid cwd`、`timeout`、非零退出码、输出读取失败归一到 terminal metadata 和
用户可读错误里。stdout 和 stderr 每路最多保留 1 MiB；被截断的输出会在日志和返回
metadata 中带上 truncation marker。

Terminal agent 执行的是本地原生命令。Savfox 能记录进程 metadata、日志、health
结果和 stream event，但命令运行后，vendor CLI 自己的审批、插件动作、文件写入和
网络请求不会再由 Savfox 逐项拦截。这个 runtime 应用于可信 CLI，并且要明确选择
cwd。下面的权限和 workspace 字段会把这个边界显式写进配置，但当前 one-shot
runtime 仍然启动的是 native terminal 进程。one-shot 后端现在已执行 `shared`、
`worktree` 和 `patch_only` workspace mode；`read_only` 当前会作为声明被接受，
但 runtime 会明确返回平台能力不足，直到后续 sandbox 切片接入。
workspace 隔离能降低多个 agent 误写同一 repo 的风险，但不能单独替代 native
terminal 的权限边界。

`terminal` 分支包含 runtime 判别字段和执行参数：

| 字段 | 说明 |
|------|------|
| `runtime` | Terminal runtime，当前支持 `codex`、`agy` 或 `claude` |
| `enabled` | Terminal Agent 必须为 `true` |
| `mode` | 运行模式：`app_server`（Codex）、`agy_stream`、`claude_stream`、`one_shot`、`managed_pty`、`interactive_launch` |
| `session_scope` | 终端状态按 turn、session、agent 或 manual 作用域隔离 |
| `io_protocol` | 输出解释方式，例如 plain text、JSONL、profile parser、sentinel |
| `terminal_execution` | 命令权限边界声明，例如 `native_terminal`、`managed_workspace`、`disabled` |
| `savfox_approval_bridge` | 是否由 Savfox 桥接 vendor CLI 审批，例如 `disabled`、`prompt`、`required` |
| `health_check_command` / `health_check_args` | 仅供 `agent.terminal.health` 使用的可选检查命令/参数 |
| `workspace` | workspace 声明块，包含 `mode`、`base`、`cleanup_policy` |
| `command`、`args`、`stdin`、`cwd`、`env`、`timeout_secs` | 原生 CLI 调用参数 |

这些字段省略时，runtime 会按 `runtime = "codex"`、`mode = "one_shot"`、
`session_scope = "per_session"`、`io_protocol = "plain_text"`、
`terminal_execution = "native_terminal"`、`savfox_approval_bridge = "disabled"`、
`workspace.mode = "shared"` 处理。`workspace.base` 可省略，默认使用解析后的
terminal cwd；`workspace.cleanup_policy` 默认是 `per_session`。旧的顶层
`terminal_delegate` 配置不再属于支持的 agent shape。

`workspace` 配置块：

| 字段 | 取值 / 说明 |
|------|-------------|
| `mode` | `shared` 直接使用配置 cwd；`worktree` 为每个 terminal session 创建 detached git worktree；`patch_only` 在隔离 worktree 中运行，并在 `log_dir` 写入 `workspace.patch` 和 `workspace-diff-summary.txt`；`read_only` 当前会明确返回能力不足错误 |
| `base` | 可选 base path 或模板，用于创建/解析 managed workspace |
| `cleanup_policy` | `per_session`/`manual` 保留隔离 workspace；`per_turn`/`delete_on_success` 在成功后删除；`delete_always` 失败后也删除 |

`worktree` 和 `patch_only` 的恢复入口是 `metadata.json`：先查看
`workspace_path`、`workspace_cleanup_status`、`workspace_patch_path` 和
`workspace_diff_summary_path`。如果 cleanup 失败，可以在记录的 `workspace_base`
git root 下手动执行 `git worktree remove --force <workspace_path>`。如果
`patch_only` 生成了 patch，先审查 `workspace-diff-summary.txt`，再把
`workspace.patch` 应用回主工作树。

`savfox_approval_bridge = "disabled"` 表示 vendor CLI 保持自己的审批提示，Savfox 不会
逐项检查 CLI 内部的工具、文件或网络动作。`prompt` 和 `required` 是为后续 bridge
实现预留的声明值；在 runtime 明确报告 bridge 支持前，不要把它们当作沙箱保障。
同样，`terminal_execution` 在这个 runtime 切片里是策略声明；需要停用终端运行时
时应把 agent 切回 `kind = "native"`，不要把 terminal execution 当成二级开关。

每次 terminal 调用都会在
`{savfox_home}/terminal-agents/<agent_id>/sessions/<session_id>/` 下创建独立目录，
包含 `home`、`workspace`、`logs` 和 `metadata.json`。命令模板可以使用：

| 模板 | 值 |
|------|----|
| `{{session_id}}` | 当前 Savfox session id |
| `{{agent_home}}` | terminal agent 的隔离 home/config 目录 |
| `{{workspace_dir}}` | 为 terminal runtime 预留的 session 工作目录 |
| `{{log_dir}}` | stdout/stderr 日志目录 |
| `{{conversation_context}}` | 当前 Savfox session 中最近的 user/assistant turns |
| `{{attachment_manifest}}` | 本轮附件清单，包含文件名、MIME、大小和本地路径 |
| `{{terminal_input_json}}` | 结构化输入包 JSON，包含 session、agent、当前请求、历史和附件 |

`{{prompt}}` 现在渲染为完整 terminal 输入包：system prompt、session 标识、最近
对话、当前用户请求、附件 manifest 和结构化 JSON 都会包含进去。需要裸用户文本时
使用 `{{user_prompt}}`。Sessions UI 传入的图片附件会写入
`logs/attachments/`，并通过 attachment manifest 把本地文件路径暴露给 Codex 或
Claude。当前不会把大 base64 图片直接塞进命令参数。

`metadata.json` 会记录 profile、mode、session scope、I/O protocol、解析后的路径、
命令、cwd、workspace mode/base/path、cleanup status、patch path、diff summary path、
进程 id、状态、开始/完成时间、退出码、错误，以及成功持久化后的 Savfox rollout
路径。传入 terminal runtime 的 session id 必须是 UUID v7。

通过 WS-RPC session 调用 terminal agent 时，它会沿用现有 agent stream topic，
并带上 terminal 专用标记：`started`、`delta`、`log`、`status`、`message`、
`completed`、`error`。one-shot 进程运行期间，stdout/stderr 会被边读边广播：
stdout delta 用作 assistant text stream，stderr delta 作为 terminal log。complete
payload 仍会携带解析后的 terminal event 列表，便于客户端构建更细的 timeline。
Sessions UI 会使用实时 stdout delta 更新当前 terminal-agent 回复，并在 complete 时
用最终解析结果收敛。

输出解析方面，`io_protocol = "plain_text"` 会把 stdout 当作回复、stderr 当作日志。
`io_protocol = "jsonl"` 支持按行 JSON 事件，`event`/`type`/`kind` 可为
`message`、`status`、`log`、`error`、`completed`；未知 JSONL 行会保留为原始 stdout
日志。`io_protocol = "sentinel"` 支持 `::savfox-message ...`、
`::savfox-status ...`、`::savfox-error ...`、`::savfox-complete` 这类标记。
`io_protocol = "profile"` 当前会回落到 plain text parser，直到具体 profile
提供更细的 parser。

管理员可以调用 `agent.terminal.health` 检查配置的 CLI 是否可用、版本命令是否
能运行，以及当前 cwd 和 terminal runtime 根目录是否可用。agent 配置可以通过
`health_check_command` 和 `health_check_args` 覆盖 health probe；显式 RPC 参数仍
优先。`agent.terminal.metrics` 会返回 spawn count、duration、timeout count、
exit reason 总数等运行指标。`agent.terminal.cleanup` 可以清理
`{savfox_home}/terminal-agents` 下的 terminal session 目录，并支持 `dry_run`
预览。Agents UI 在交互式启动按钮旁提供了 Health Check 入口。创建/编辑 UI 先选择
agent 类型，然后显示 native provider/model 字段或 Codex/Antigravity/Claude terminal runtime
设置。

Managed PTY 已通过公开 WS-RPC 提供长驻终端进程能力：`agent.terminal.pty.start`、
`write`、`read`、`resize`、`close`、`list` 和 `close_idle`。start 可以显式传入
command，也可以解析 agent 配置中的 `terminal.interactive_command` /
`command`；write 支持 text、line、newline、interrupt、control sequence 和
manual complete；read 可以按 sequence 增量读取 transcript，也可以带 timeout 等待
指定文本。会启动/写入/关闭本地进程的 PTY 方法需要 Admin scope，`read` 和 `list`
只需要 Read scope。

会话“选项”面板仅在会话已创建，且智能体配置了 `managed_pty` 模式或显式
`interactive_command` 时显示终端操作。打开面板只检查现有进程，不会自动启动。
手动启动终端后，可以向该配置进程发送输入、查看增量更新的文本输出、中断或关闭
进程。关闭选项面板会停止轮询输出，但保留终端进程。原生智能体和未配置交互命令的
协议适配器只显示不可用原因，不提供命令输入框。

“思考过程”提供“隐藏”“回复完成后显示”“实时显示”三个带明确标签的选项，
控制对话中已返回的思考过程；输入框下方的“推理力度”单独控制推理强度。上下文
查询各自显示结果。只有绑定 Arkret 任务投递的会话可发布检查点：填写公开摘要、
查看渲染预览并审核，然后确认发布。修改摘要后预览失效，成功发布后再次发布也需要
重新预览。

### Antigravity CLI 与协议会话

安装并登录 Google Antigravity CLI（已验证 1.6.7），在终端智能体的 Runtime 选择 Antigravity CLI。可指定 agy 的绝对路径。管理员可用“Check executable”检查网关环境中的程序路径、版本与工作目录。配置示例：

```json
{"kind":"terminal","terminal":{"enabled":true,"runtime":"agy","mode":"agy_stream","command":"agy","session_scope":"per_session","workspace":{"mode":"shared","cleanup_policy":"per_session"}}}
```

网关每轮启动独立进程，通过标准输入发送提示并读取 stream-json。适配器管理参数、标准输入与会话 ID，请勿设置 args 或 stdin。禁用斜杠命令展开，权限由 CLI 配置决定，不自动批准工具。工具受阻时请检查 CLI 权限，认证失败时在网关账号下执行 `agy login`。

Codex app_server 和 agy_stream 支持 per_turn 与 per_session。后者按智能体、会话保存绑定，禁止逐轮清理。恢复失败时不会自动切换线程。管理员可在会话选项中重开 CLI 对话，或调用 `agent.terminal.cleanup` 并同时传入 `agent`、`session_id`、`reset_binding`（codex 或 agy）。这只清除本地绑定，保留外部线程和 Savfox 历史。下一轮会带入 Savfox 的近期上下文。需要空白上下文时请新建 Savfox 会话。

Codex 预设使用 `app_server` 模式，启动 `codex app-server --listen stdio://`。
使用前请安装 Codex 并完成登录。Gateway 执行初始化握手、创建 thread、转发回复流，
并检查最终 turn 状态。Codex thread ID 保存在 terminal session 目录中，后续消息
通过 `thread/resume` 继续会话；`per_turn` 则每次创建新 thread。每轮结束或超时后
停止子进程，历史由 Codex 持久化。恢复会话时只发送新提示和附件清单，不重复回放
Savfox 的历史消息。
网关要求启动响应包含轮次 ID，在配置的输出上限内暂存提前到达的消息，并忽略标记为
其他轮次的通知。仍兼容未携带轮次 ID 的旧版通知。

认证、模型、沙箱和审批策略使用 Codex 自身配置，可通过 app-server 的 CLI 配置参数
覆盖。默认 `savfox_approval_bridge = "disabled"` 会拒绝审批。选择 `prompt` 可将符合条件的命令和文件审批交给同一凭据下有权限的客户端。选择 `required` 还要求启动前已有审批客户端。只允许单次授权，断连、超时（60 秒）或取消时拒绝待处理请求。额外权限与网络授权保持关闭。不支持的服务端请求会明确报错。

Codex 和 agy 按操作者隔离 `chat.send`、`chat.abort` 和 `chat.run.get`。断线后用原请求 ID 查询结果，不重发提示。取消 Codex 时优先发送 `turn/interrupt`。终端事件显示工具状态、可用的文件变更数量和每轮 token 用量。快照保留最新用量及摘要，工具参数和补丁正文不进入摘要。

此模式不能设置 `stdin`，且忽略 `io_protocol`。迁移已有 Codex agent 时，
请按下例同时修改 `mode` 和 `args`；保留 `one_shot` 和 `exec` 参数的旧配置仍走原路径。

Codex app-server terminal agent 示例：

```json
{
  "kind": "terminal",
  "terminal": {
    "runtime": "codex",
    "enabled": true,
    "mode": "app_server",
    "session_scope": "per_session",
    "io_protocol": "plain_text",
    "terminal_execution": "native_terminal",
    "savfox_approval_bridge": "disabled",
    "workspace": {
      "mode": "shared",
      "cleanup_policy": "per_session"
    },
    "command": "codex",
    "args": ["app-server", "--listen", "stdio://"],
    "interactive_command": "codex"
  }
}
```

Claude one-shot terminal agent 示例：

```json
{
  "kind": "terminal",
  "terminal": {
    "runtime": "claude",
    "enabled": true,
    "mode": "one_shot",
    "session_scope": "per_session",
    "io_protocol": "plain_text",
    "terminal_execution": "native_terminal",
    "savfox_approval_bridge": "disabled",
    "workspace": {
      "mode": "shared",
      "cleanup_policy": "per_session"
    },
    "command": "claude",
    "args": ["-p", "{{prompt}}"],
    "interactive_command": "claude"
  }
}
```

这些目录为 one-shot 和 managed PTY 终端 session 提供明确的上下文边界，同时保留
当前 one-shot 命令行为。

### Managed PTY 平台状态

Managed PTY 使用共享的原生终端后端及 Gateway 持有的 session registry。
托管聊天与公开 WS-RPC 操作同一组进程。Web 聊天展示终端输出记录，尚非完整的终端屏幕模拟器。

| 平台 | 当前后端 | 状态 |
|---|---|---|
| Windows | 共享 ConPTY runtime | 原生输入输出、窗口调整与进程生命周期 |
| macOS | 共享 Unix PTY runtime | 已接入；发布前仍需在 macOS 实测 |
| Linux | 共享 Unix PTY runtime | 已接入；发布前仍需在 Linux 实测 |

原生 PTY 支持不等于 Codex/Claude 语义 adapter 或审批桥接。当前使用显式轮次完成和
直接终端输入处理交互提示，尚未实现厂商专用的自动状态检测。

## 与 Gateway Agent 配置的区别

这里描述的是 **运行时子 agent / 线程角色模型**。  
它与 gateway 里的“可配置 agent 实例”是相关但不同的两层：

- 运行时角色：强调线程职责和派生行为
- gateway agent 配置：强调模型、prompt、trigger、渠道策略等长期配置
