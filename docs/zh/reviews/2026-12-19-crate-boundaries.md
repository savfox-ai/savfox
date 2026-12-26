# Savfox 的 crate 命名与职责边界评审

基于提交 `76d609c2e`。本文记录建议，表中的目标名称尚未生效。与[此前的架构评审](2026-12-12-architecture-review.md)互补，本次重点是改动一项功能时，哪些包应该一起修改、构建和测试。

## 范围与结论

在根目录运行 `cargo metadata --no-deps --format-version 1`，按包名匹配工作区内的普通依赖，合并各平台和可选 feature 的声明，排除构建依赖和开发依赖。48 个成员中有 44 个顶层包和 4 个嵌套测试支持包，合计 149 条不同的普通依赖边。以下数字包括可选路径，不能直接推断某个平台的实际编译时间。源码行数统计各成员 `src/**/*.rs`，包含空行、注释和内联测试，不含独立 tests 目录。

| 观察 | 对切分的影响 |
| --- | --- |
| 22 个成员直接依赖 utils，20 个依赖 protocol，19 个依赖 core | 优先控制这些包向外暴露的类型和默认依赖 |
| gateway-server 105,249 行，core 93,127 行，tui 73,850 行 | 先识别可独立测试的领域，避免按目录大小机械拆包 |
| channels 的 32,261 行中有 23,096 行在 arkret 下 | 先检查 feature 隔离和独立维护需求，再决定是否抽包 |
| common 约千行，沿普通依赖可到达另外 19 个成员 | 共享代码的调用成本取决于依赖方向，不能只看文件长度 |

**优先处理 channels → core、protocol → utils 和 common 的职责混杂。** 最适合直接合并的是 ansi-escape、async-utils。保留独立进程、跨平台构建目标、对外协议和安全边界，即使实现很小。

## 第一批值得改的依赖

### 1. 让通道适配器能够脱离引擎测试

在 [channels/src/base.rs](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/channels/src/base.rs) 和各平台实现中，直接引用 core 的路径集中在 `config::channel_store` 和 `channel`。前者已经由 [config](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/config/src/lib.rs) 实现，后者定义在 [core/src/channel.rs](../../../crates/channel-contract/src/lib.rs)。工作区中显式使用 `savfox_core::channel` 的是 channels 和 gateway-server。

1. 将配置访问改为 `savfox_config::channel_store`。保留 core 原有配置重导出。
2. 若可以调整 Rust 公共 API，把 Channel、ChannelAction、RichMessage、CodeBlock 等放进 `channels::contract`，同步迁移网关。若必须保留旧导入路径，抽出轻量的 `channel-contract`，由 core 和 channels 同时引用。避免 core 反向依赖带平台 SDK 的 channels。
3. 将网关的 [channel](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/gateway-server/src/channel/mod.rs) 按职责改为 session_bridge 和凭据校验模块，将 [channels](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/gateway-server/src/channels/mod.rs) 中的运行、重试、投递统一归到 channel_runtime。平台报文解析和 API 客户端留在 channels。按平台逐个迁移，共享已有实现。
4. 核对 [channels 的 feature 清单](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/channels/Cargo.toml)。arkret 已有开关，但 arkret-canonical 和 arkret-models-kernel 仍是普通依赖。先确认其他模块的调用，再决定能否按需启用。若仍需独立发布或测试 Arkret，抽出 `channel-arkret`，由网关组合适配器，避免适配器与聚合包互相依赖。

验收时分别检查默认、无默认 feature 和 arkret 组合。用 `cargo tree -p savfox-channels -e normal` 确认不再引入 core，回归入站解析、审批、出站投递和会话路由。

### 2. 收窄 protocol 和 utils 的默认能力

[protocol/src/models.rs](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/protocol/src/models.rs) 的 `local_image_content_items_with_label_number` 会读文件、缩放图片并生成失败提示。[utils 的原生依赖](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/utils/Cargo.toml) 同时包含 image、portable-pty、assert_cmd 和 runfiles。只使用协议类型的原生调用方也会涉及这些依赖。WASM 有单独的条件编译路径。

- 将本地图片准备放到输入处理层，协议保留可序列化的内容和纯转换。先盘点公开构造函数及其调用者，保留图片编号、错误占位文本和序列化结果。
- 将 cargo_bin 和测试资源发现放进测试专用 feature 或测试支持包，迁移单元测试及集成测试的开发依赖。将 PTY 和图片能力设为显式依赖。对 AbsolutePathBuf 和 GhostCommit 优先区分数据定义与操作实现，避免为单个类型创建包。
- 分别检查 protocol 单包依赖树、原生 CLI 和 WASM。全工作区构建可能合并 feature，不能替代单包验证。

### 3. 明确启动层与交互层的区别

[common](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/common/src/lib.rs) 包含 CLI 参数、显示、权限预设、服务 IO 和本地模型准备。[permission_presets](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/common/src/permission_presets.rs) 将网关类型带入终端路径。gateway-server 对 common 的源码使用只有 [env_filter_from_default](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/gateway-server/src/lib.rs)，却启用了 cli feature。app-server 和 mcp-server 主要复用 [service_runtime](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/common/src/service_runtime.rs)。

- 将日志过滤与标准输入读取放入轻量服务模块或独立 feature，让 core、gateway-shared、ollama、lmstudio 等依赖仅随使用它们的功能启用。先看单包依赖树，再决定是否值得增加新包。
- 权限预设的语义由一处定义，终端和网关各自映射展示类型。用同一组预设测试校验审批和沙箱策略。仅 TUI 使用的模糊匹配可迁回 TUI。
- [arg0](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/arg0/src/lib.rs) 管理五个二进制入口的子命令分派、环境、PATH 生命周期、线程栈和 Tokio。建议保留独立包，目标名 `bootstrap`。它还能被 core 集成测试单独调用。主目录查询直接使用 utils，补丁标志由 apply-patch 定义并在 core 重导出。Linux 下 linux-sandbox 仍依赖 core，不能因此宣称已完全解耦。
- 仅当 common 已经减重、启动功能可以独立启用，且 core 测试不会被迫依赖交互层时，再考虑把 bootstrap 合入。启动测试应使用子进程隔离环境修改，覆盖 Unix 别名、Windows 批处理、内部补丁参数和 Linux 沙箱。

## 成员逐项建议

下文省略普通包名前的 `savfox-`。目标名首先用于说明职责，可先写入 README 或模块名。涉及公开包时再按兼容计划调整 Cargo 名称。

### 入口、终端及服务

| 当前成员 | 建议 |
| --- | --- |
| savfox | 保留[发布占位包](https://github.com/savfox-ai/savfox/blob/76d609c2ed67eaef6880392bfb17b12636f521de/crates/savfox/README.md)，说明安装入口为 savfox-cli。避免再用它承载引擎 API |
| savfox-cli | 保留包名和 savfox 二进制名。目录可在统一迁移时简化为 cli，先核对安装脚本和 CI |
| arg0 | 保留，目标名 bootstrap，入口函数可改为 run 和 initialize |
| common | 先按调用者收窄依赖。剩下的若仅服务终端，可命名 cli-support |
| tui | 保留。优先在包内分开 chat_screen 的事件处理、视图构造和状态更新，保留快照测试 |
| ansi-escape | 合入 tui 的 ansi 模块。实际输出绑定 Ratatui，同步迁移 TUI 集成测试的导入 |
| async-utils | 仅 core 声明普通依赖。取消和阻塞任务辅助函数可迁入 core 内部，先检查 CancelErr 的公开签名和文档测试 |
| exec | 保留非交互式 Agent 入口。文档明确 stdout 和 JSONL 契约 |
| exec-server | 建议命名 shell-exec-server。它提供 shell MCP 服务和 execve 包装器，与 exec 的 Agent 运行流程不同。保留两个现有二进制名 |
| app-server | 保留 IDE 服务入口，传输编解码和业务调用分别测试 |
| mcp-server | 保留 Savfox 对外提供 MCP 工具的角色 |
| rmcp-client | 目标名 mcp-client，与 mcp-server 对称，rmcp 作为内部实现名称 |
| app-server-test-client | 保留自动化场景驱动，优先复用调试客户端的进程与协议处理 |
| debug-client | 目标名 app-server-debug-client。若共用大部分逻辑，可与上一项合为一个开发工具包，保留两个 bin |
| stdio-to-uds | 保留独立转发进程，便于单独部署和测试 |

### 引擎、模型与数据

| 当前成员 | 建议 |
| --- | --- |
| core | 保留会话、回合、工具调度和策略编排。先将纯配置解析和平台适配移到现有归属包，避免直接拆出相互依赖的 agent、session、tools 包 |
| config | 保留配置格式、约束、合并与持久化。core 负责结合登录、运行环境和策略生成运行时配置 |
| protocol | 保留引擎事件与共享消息。可用 agent-protocol 明确范围，优先清理本地 IO |
| app-server-protocol | 保留 IDE JSON-RPC 契约、版本与导出。避免其他领域为了一个枚举依赖整套 IDE 协议 |
| experimental-api-macros | 保留过程宏编译边界。若持续只服务 app-server-protocol，可用 app-server-macros |
| api-client | 优先考虑 llm-client，明确多供应商请求、流式响应和错误映射 |
| http-client | 保留通用 HTTP 层，避免引入模型和会话概念 |
| model | 目标名 model-catalog，负责模型元数据与默认值。保留 provider_id 的 WASM 可用性 |
| lmstudio | 与 ollama 合为 local-models 的候选。先让调用者提供 URL、模型名和 HTTP 客户端，隔离 core::Config |
| ollama | 与上一项共同评估。保留各自的探测、拉取和错误处理模块，按需启用 |
| login-oauth | 可简化成 oauth-login。优先将 AuthMode 到 IDE 协议的映射放回服务边界，保留原有登录存储格式 |
| keyring-store | 保留操作系统凭据存储边界 |
| state | 目标名 state-db，明确 SQLite 会话元数据和日志，区别于 core 的运行时状态 |
| memory | 保留记忆索引与搜索。对照 core/embedding、core/md_memory 和 memory/embedding 的调用场景，统一可复用接口，保留不同存储语义 |
| skill-registry | 保留技能源和获取逻辑。core 负责运行时发现与加载，避免两个入口各做一次安装决策 |
| feedback | 保留跨入口反馈采集，避免与全局遥测初始化绑定 |
| otel | 保留 OpenTelemetry 适配器。仅在职责扩展到其他后端时考虑 telemetry |

### 网关、执行环境与工具

| 当前成员 | 建议 |
| --- | --- |
| gateway-server | 保留 HTTP、WebSocket、鉴权和服务装配。先按领域拆分 RPC 处理与通道运行模块，保留方法名和别名 |
| gateway-shared | 目标名 gateway-protocol。先将非传输业务规则归位，保留原生和 WASM 兼容 |
| gateway-glory | 目标名 gateway-web，框架名留给实现。改目录前核对构建指纹、静态资源同步和 CI |
| channels | 保留平台适配层，按上文解除 core 依赖，优先验证 Arkret 隔离 |
| browser-automation | 保留浏览器外部进程与控制接口边界。单一调用方不足以说明应该合并 |
| apply-patch | 保留补丁解析、应用和独立命令，统一内部启动标志 |
| exec-policy | 保留可独立测试的命令策略与规则检查 |
| file-search | 保留共享搜索库和独立工具 |
| linux-sandbox | 保留。复用 protocol 的策略类型，逐步改用本地错误并在 core 边界映射 |
| windows-sandbox | 保留平台专用实现及独立的 runner、setup 入口，不强行与 Linux 共包 |
| network-proxy | 保留独立代理进程。无工作区普通反向依赖不能证明无人使用 |
| utils | 限制默认依赖，先隔离测试、PTY 和图像能力，避免继续接收领域代码 |

### 测试支持包

四个包都位于所属项目的 tests/common。保留引擎和各服务的专用夹具，避免所有测试统一依赖一个重型支持包。先确认发布配置与外部脚本，再统一包名。Cargo 包名用连字符，Rust 导入使用下划线。

| 当前完整包名 | 建议完整包名 |
| --- | --- |
| core_test_support | savfox-core-test-support |
| app_test_support | savfox-app-server-test-support |
| exec_server_test_support | savfox-exec-server-test-support |
| mcp_test_support | savfox-mcp-server-test-support |

## 实施和验收

1. **先建立基线。** 记录常用入口单包的 `cargo tree -e normal`、feature 组合及独立检查结果。对已有公开包检查发布流程、脚本、下游使用和文档链接。包名、Rust 导入名、目录、二进制名可以分开迁移。
2. **先改依赖，再改名字。** 通道配置、通道契约、common 服务功能、protocol 图片处理各自独立提交。迁移协议时运行 `cargo test -p savfox-app-server-protocol`，核对序列化和导出差异。改动网关共享层或前端时运行 `scripts/build-web.ps1` 并验证网关静态资源。
3. **逐个合并小包。** 先 ansi-escape，再 async-utils，分别运行 TUI 和 core 测试，检查集成测试、文档示例、依赖清单与锁文件。对外公开的 Rust 路径如需延续，先提供兼容导出或暂留原包。
4. **最后决定新包和命名。** 优先处理容易误导读者的 arg0、api-client、exec-server。只有存在独立目标、明确契约、可验证的依赖隔离或部署收益时才新增包。区分冷构建、增量检查和独立测试耗时，在同一工具链和 feature 下比较。

完成标准是通道适配器可以独立于引擎测试，基础协议不负责本地文件处理，服务端复用日志或 IO 时无需开启终端功能，同时保持命令、协议、配置和安装方式兼容。成员数量作为观察值，不设硬性目标。
