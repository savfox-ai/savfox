# Codex 与 Antigravity CLI 接入复核及任务计划

基线为 Savfox `main` 的 `6ddbb74e4`。这里的 agy 指 Google Antigravity CLI。范围覆盖浏览器和 Desktop 共用的智能体配置、Gateway 终端代理与外部 CLI 之间的调用。直接使用模型 API、手动操作 PTY 和 Savfox 自己提供的 app-server 分开评估。

## 现状与证据

| 环节 | Codex | agy |
| --- | --- | --- |
| 配置 | [后端预设](../crates/server/src/terminal_agent.rs)为 `app_server`，但[编辑器](../crates/ui/src/pages/agents.rs)的 `json_terminal_runtime_fields` 缺省为 `one_shot`，只读 profile，保存时又用它覆盖 runtime | 编辑器无选项，[validate_agent_shape](../crates/server/src/ws_rpc/handlers/agent.rs) 只接受 codex 和 claude。手填可执行文件无法提供完整的 agy 语义 |
| 执行 | [适配器](../crates/server/src/codex_app_server.rs)已处理握手、创建与恢复线程、增量文本、提前通知、轮次过滤、超时和输出限制。[委派层](../crates/server/src/agent_terminal_delegate.rs)按会话加锁，恢复时只传新输入与附件清单 | 未找到专用进程参数、事件解析、会话绑定或测试 |
| 结果 | 按 item ID 聚合全部 agentMessage，忽略 phase。空回复经 parse_plain_text_output 处理时可能把 stderr 日志作为答案。工具事件和用量未映射，委派结果 usage 为空。线程恢复出错会返回错误，未提供专用重绑流程 | 需要区分最终结果、工具受阻、认证错误和进程失败 |
| 控制 | 命令、文件及权限申请默认拒绝或不给权限。未知请求报错。超时会终止进程，未发送协议级 turn/interrupt | 需确定目标版本支持的权限行为，不能假设与 Codex 共用审批协议 |

本机 Windows 探测中，裸命令 codex 直接创建进程时返回 0.180.0-alpha.5.1，npm 的 codex.cmd 返回 0.172.0。两者均通过 stdio initialize 探测。执行 `cargo test --locked -p savfox-server --lib codex_app_server`，8 项通过，0 项失败。测试使用模拟协议和替身进程，未提交真实模型任务，PATH 中未找到 agy。

## 建议迭代与验收

每行可独立跟踪。P0 作为基础接入的发布条件，P1 完成交互体验。已有 Codex one-shot 配置保持原义。

| 编号 | 优先级 | 任务与验收标准 | 依赖 |
| --- | --- | --- | --- |
| T1 | P0 | 统一 runtime、profile 和 mode 的解析及保存校验。新建 Codex 套用后端预设，旧配置缺 mode 时维持原行为。仅有 runtime 的配置读写不变。拒绝矛盾的 profile、错误的模式、非 stdio 监听、遗留 exec 参数或显式 stdin。UI 和直接 RPC 均有回归测试 | 无 |
| T2 | P0 | 区分 Codex 进度与答案。使用 item ID 合并增量和完成事件，commentary 只显示为进度，partial_answer 和 final_answer 按协议顺序保留，旧版无 phase 兼容。混合多条消息、只有完成帧、跨轮通知和失败轮次均有样例，最终回复与历史一致且不重复。仅有 stderr 时禁止把日志写进聊天回复 | 无 |
| T3 | P0 | 采集目标 agy 版本的脱敏协议样例，验证非交互认证、输入方式、JSON 事件、权限拒绝和恢复参数。实现独立适配器，优先采用单轮进程与 stream-json 输出。复用进程限时、限量和工作区管理。缺失 result、错误状态、异常退出均不得报成功，工具受阻须明确提示，即使退出码为 0。禁止自动放宽权限 | 本机或 CI 有可用的 agy |
| T4 | P0 | 为 agy 按智能体和会话保存 conversation_id，恢复时显式传 --conversation，不用全局 --continue。验证并发两会话互不串线、重启后能续聊、per_turn 不复用、恢复失败不静默新建。为两端提供显式重开会话操作并检查清理策略 | T3 |
| T5 | P0 | 在 server-protocol、网关校验、预设、编辑器和健康检查中贯通 agy。报告实际可执行路径、版本和可操作的错误。验证新建、编辑、保存、重载、发消息全链路，运行 Web 构建并验证网关静态资源。同步中英文 agents 文档 | T1、T3、T4 |
| T6 | P0 | 增加跨进程测试和真实 CLI 冒烟测试。覆盖下方矩阵，确认取消或超时后无残留进程、无重复终态、下一轮可用。记录实际 CLI 版本和跳过原因 | T2、T5 |
| T7 | P1 | Codex 接入可选的 Savfox 审批桥，校验操作者、会话和请求 ID，超时、断连或重复应答不得误授权。支持 turn/interrupt，必要时终止进程。agy 仅在目标版本可可靠交互时启用审批桥 | T6 |
| T8 | P1 | 映射工具状态、文件变更摘要和 token 用量，按 CLI 能力展示。验证事件脱敏、断线重连与历史回放，避免重复计量 | T6 |

## 验证矩阵

- 常规 CI 使用可控的替身进程，重放成功、提前通知、乱序、无效帧、超限、EOF、无权限和超时。断言结果内容、退出状态、会话绑定和清理结果。
- Windows 和 Linux 的真实 CLI 测试使用独立测试工作区。经 UI 创建后从 Gateway 发起两轮，重启 Gateway 后继续，另开会话验证隔离。分别测试未登录、受限工具、主动取消与会话丢失。没有凭据时明确标记未验证。
- 回归运行 `cargo test -p savfox-server --lib codex_app_server`、新增 agy 测试、`cargo test -p savfox-server-protocol -p savfox-ui` 及 `scripts/build-web.ps1`。同时覆盖旧 Codex exec 和 Claude 配置的读写与派发。

协议依据见 [Codex App Server](https://learn.chatgpt.com/docs/app-server) 与 [Antigravity CLI Headless mode](https://antigravity.google/docs/cli/headless/)。以目标 CLI 版本的实际测试确定支持范围。
