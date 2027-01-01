# Savfox 子项目架构与精简评审

2026-12-12 · 基线 `main@2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364` · 工作区版本 `0.3.1` · Windows / Rust 1.99.0

**建议先修复写入成功的判定，再统一请求结束和历史回放语义，最后收缩依赖与交付入口。** 最值得先删的是会清空模型列表的旧写入路径、把模型回答当成工具执行结果的两套实现、无法区分写入失败的会话接口。三者都可能让调用方收到与实际状态不符的成功响应。

本报告允许直接破坏旧接口、配置别名和目录布局。存量数据的处置独立决策，建议一次性转换、校验和备份，避免长期双写。本文只评审和验证，未修改运行代码、协议或依赖。

[评审口径](#scope) · [关键问题](#findings) · [48 个 Rust 成员逐项评审](#crates) · [原生端与交付链](#surfaces) · [删减与实施顺序](#plan) · [验证记录](#checks)

| 优先级 | 首要决策 | 受影响的用户行为 | 放行条件 |
|---|---|---|---|
| P0 | [统一模型账户写入](#f01) | 新增、更改、删除或设置默认模型后重新打开列表 | 操作后重读一致，其他模型、账户和凭据保持不变 |
| P0 | [把会话写入结果返回到调用方](#f02) | 并发编辑、渠道首条消息、存储异常 | 不产生重复活动路由，冲突或失败不回成功 |
| P0 | [明确多文件补丁的失败语义](#f03) | 工具报错后继续编辑或重试 | 预检失败零写入，提交中断能恢复或列出确切残留 |
| P1 | [修正任务与工具结果](#f04) | 手动触发定时任务、调用指定工具 | 请求被接受、实际执行、执行结果可分别验证 |
| P1 | [补全异步请求退出路径](#f06) | MCP 客户端报错、断开浏览器、刷新页面 | 悬挂回调归零，过期响应无法覆盖新状态 |
| P1 | [统一历史与实时终态](#f08) | 重新打开中断或失败的会话 | 同一轮次的标识、状态和错误类别一致 |
| P1 | [恢复独立构建](#f10) | 单独开发或测试 memory | 默认特性下独立编译及测试通过 |
| P2 | [收缩公共依赖与重复入口](#f12) | 增加渠道、模型服务商、客户端和发布目标 | 同一规则只有一个所有者，去掉多余写入和分发分支 |

<a id="scope"></a>

## 1. 评审口径

以 `cargo metadata --locked --offline --no-deps --format-version 1` 枚举成员。48 个包中有 44 个顶层 crate 及 4 个独立测试支持包。清点 `git ls-files` 中各包 `src/**/*.rs`（含直接子文件），共 **1,046 个文件、427,651 行**，其中 85 个文件至少 1,000 行。含注释、空行及内部测试，不含另放在 `tests/common` 的支持代码。Gateway Server、Core、TUI 合计 271,834 行，约占 63.6%。体量只用于选样，优先级依据可观察的影响。

按 Cargo 清单中普通工作区依赖去重，共 153 条有向边。统计包含可选、目标平台条件依赖及测试支持包自身的普通依赖，排除 dev/build 依赖。数字描述清单耦合，不能直接推断具体构建耗时。逐包表覆盖所有成员，深入核对写入、事件、工具、安装和分发链路。未逐行审计全部实现。

| 维度 | 独立判断依据 | 可验证的问题 |
|---|---|---|
| A 边界与依赖 | 谁拥有业务决策、依赖指向哪里 | 修改 IDE 的传输类型是否会迫使配置、代理、遥测一起变更 |
| B 数据正确性 | 成功时已提交什么，失败时保留什么 | 写失败、重启、竞争更新后读到的内容是否符合回复 |
| C 生命周期与资源 | 谁取消、谁回收、谁限制并发和积压 | 断连、无响应、慢消费者时任务数和内存是否有界 |
| D 跨端契约 | 同一动作或事件在不同入口的含义 | 实时通知、回放、CLI、网页和原生端能否复用同一组样例 |
| E 扩展与精简 | 新增能力需要同步多少份规则 | 能否删除重复分支，新增一种实现需要改哪些位置 |
| F 可验证性与交付 | 单包、目标平台和真实产物能否独立验证 | 测试是否会在错误状态下失败，发布与安装是否使用同一清单 |

**证据分级**　“实测”表示运行了对应代码。“SQL 验证”表示独立执行源码中的 SQL，未启动完整服务。“静态确认”表示调用链足以确定实现行为。“风险”描述需要特定时序、规模或故障才能触发的情况。表中 P0 建议在继续扩展相关功能前解决，P1 排在下一轮架构调整前，P2 可随模块改动处理。编号对应本次评审，链接行号固定在上述基线。

<a id="findings"></a>

## 2. 影响最大的跨项目问题

| 优先级 | 问题索引 |
|---|---|
| P0 · 3 项 | [01 模型账户](#f01) · [02 会话冲突](#f02) · [03 部分补丁](#f03) |
| P1 · 9 项 | [04 定时任务](#f04) · [05 工具回执](#f05) · [06 请求清理](#f06) · [07 Web 乱序](#f07) · [08 历史回放](#f08) · [09 事件积压](#f09) · [10 独立构建](#f10) · [11 检索语义](#f11) · [14 技能升级](#f14) |
| P2 · 2 项 | [12 依赖方向](#f12) · [13 网关契约](#f13) |

<a id="f01"></a>

### F01 · P0 · B/E　同一个模型账户文件有两套相反的写入规则

**静态确认。** [gateway-server/ws_rpc/mod:424–431](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/mod.rs#L424-L431)分派模型操作。导入在[gateway-server/ws_rpc/handlers/model:1220–1234](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L1220-L1234)调用 Core，Core 在[core/config/provider_store:357–375](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config/provider_store.rs#L357-L375)和[core/config/provider_store:378–404](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config/provider_store.rs#L378-L404)存储模型与刷新时间，最终在[core/config/provider_store:258–270](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config/provider_store.rs#L258-L270)原子写文件。另一路如下。

1. `models.add` 在[gateway-server/ws_rpc/handlers/model:989–1000](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L989-L1000)把新对象放进数组并回复 `added`。更新、删除、设默认也走[gateway-server/ws_rpc/handlers/model:807–816](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L807-L816)。
2. 该 helper 把数组交给[gateway-server/ws_rpc/handlers/model:143–179](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L143-L179)，非删除分支在序列化前执行 `models.clear()`。原来其他模型也会消失，刷新时间却可能保留。文件读取失败或反序列化失败又会被[gateway-server/ws_rpc/handlers/model:128–138](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L128-L138)当成空账户。
3. 重读走[gateway-server/ws_rpc/handlers/model:85–110](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L85-L110)，用于恢复的[model/lib:35–43](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/model/src/lib.rs#L35-L43)恒返回空列表和空默认值。无远端参数时，列表按[gateway-server/ws_rpc/handlers/model:843–877](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L843-L877)枚举文件内模型。

**影响范围。** 仅需一个已含 A、B 两个模型的账户，修改 A 后重新读文件即可观察整个数组丢失的条件。当前 Glory 源码未找到上述四个旧写方法的直接字符串调用，不能据此宣称每次 Web 导入都丢失数据。导入本身还有另一处边界，账户写入后才更新配置文件，见[gateway-server/ws_rpc/handlers/model:1291–1297](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L1291-L1297)。

**建议。** 删除 `models.add`、`models.update`、`models.delete`、`models.setdefault` 四个旧方法及网关私有读写、空目录恢复分支。保留统一的账户导入或替换、账户删除、默认模型选择。将远端快照、用户选择和禁用列表分开表示，账户 ID 与提供商 ID 用不同类型。只允许一个存储实现修改账户，区分不存在、数据损坏、I/O 错误。配置写失败时返回已提交的阶段并允许幂等重试。

**验收。** 导入两个同提供商账户，每个含两个模型，依次改名、禁用、设默认、删除单项并重启。逐步断言未改项、认证信息及默认选择。损坏文件应保留原字节并返回错误。删除旧方法后直接断言它们不可调用。

<a id="f02"></a>

### F02 · P0 · B/C　存储层检测到了冲突，RPC 仍报告成功

**静态确认及 SQL 验证。** [gateway-server/runtime/session/store:681–700](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L681-L700)的 SQL 用版本和生命周期标识拒绝旧记录，但[gateway-server/runtime/session/store:965–982](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L965-L982)的 `upsert` 仅记录警告，返回类型是 `()`。[gateway-server/ws_rpc/handlers/session:2039–2051](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/session.rs#L2039-L2051)还会跳过无效覆盖参数，随后回复 `patched`。[gateway-server/ws_rpc/handlers/session:2150–2169](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/session.rs#L2150-L2169)同样在写入后无条件回送本地副本。两个客户端从版本 1 同时编辑时，第二次更新可以影响 0 行且仍获成功响应。

**路由风险。** [gateway-server/runtime/session/store:920–957](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L920-L957)先遍历缓存查路由，未命中就生成新 UUID，写入后查不到仍返回本地对象。表只以 `id` 为主键，见[gateway-server/runtime/session/store:618–620](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L618-L620)。两个首次请求都未命中时，后续各自写锁无法保证路由唯一。[gateway-server/runtime/session/tracking:78–85](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/tracking.rs#L78-L85)和[gateway-server/runtime/session/tracking:163–170](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/tracking.rs#L163-L170)又将读出的对象整体写回。内存 SQLite 实验中，相同路由不同主键均写入成功，同主键旧版本的第二次写入被拒绝。未模拟完整渠道调度。

**建议。** 让 `try_update` 的事务模式成为唯一字段更新路径，保留确需整体替换时显式返回冲突的操作。将当前有效路由建成唯一映射，允许归档记录保留历史路由。一个事务内查建会话并应用入站增量，提交后发布缓存和事件。删除吞错的写入包装和 `unwrap_or(entry)`。将无效参数、记录缺失、版本冲突、存储故障分开返回。

**验收。** 两个独立连接用屏障同时对同一路由提交首条消息，只产生一个活动会话、两条来源记录。另测两次同版本编辑、数据库只读、删除后重建及旧写延迟到达。重启后内容必须与成功回执一致。复用现有[gateway-server/runtime/session/store:1610–1645](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L1610-L1645)的独立连接测试设计。

<a id="f03"></a>

### F03 · P0 · B/F　多文件补丁允许部分成功，调用者只收到失败

**实测。** [apply-patch/lib:4–10](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/src/lib.rs#L4-L10)承诺全有或全无。[apply-patch/lib:229–256](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/src/lib.rs#L229-L256)构造的 `_existing_paths` 未参与后续处理，[apply-patch/lib:287–339](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/src/lib.rs#L287-L339)逐项直接写删。已有[crates/apply-patch/tests/suite/tool.rs:244–258](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/tests/suite/tool.rs#L244-L258)反而断言失败时首个文件保留，而[crates/apply-patch/tests/suite/mod.rs:3–4](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/tests/suite/mod.rs#L3-L4)在 Windows 排除了该测试。

在空临时目录直接运行本次构建的 `apply_patch.exe`，补丁依次为“新增 created.txt，内容 hello”和“更新不存在的 missing.txt”。退出码 1，stdout 为空，错误指向第二个文件，首文件内容仍为 `hello\n`。代理按失败重试时面对的是已经变动的工作区。

**建议。** 删除无效路径收集。先在内存中按顺序计算每个路径的最终状态，覆盖同一文件多次编辑及移动，再预检文本、目标、权限与源版本。提交时按文件暂存、替换，失败按日志恢复。多文件跨目录提交不能仅靠一次文件改名保证原子性。若选择更小实现，至少将“部分应用”作为独立错误，带上成功路径、未应用路径和恢复信息，相应修正文档。

**验收。** 将上述场景移入跨平台测试，以错误种类和文件树作断言。增加同路径连续变更、移动冲突、第二次替换失败、进程中断后重新打开。内容验证失败不得留下任何新文件。

<a id="f04"></a>

### F04 · P1 · B/C/D　Cron 把保存、触发和执行混为一个结果

**静态确认。** [gateway-server/cron_service:117–130](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L117-L130)把读取失败降级为空集合。[gateway-server/cron_service:496–506](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L496-L506)、[gateway-server/cron_service:559–583](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L559-L583)对增、改、删先更新内存，保存失败仅警告。[gateway-server/json_store:34–44](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/json_store.rs#L34-L44)直接覆盖文件。RPC 仍复述内存操作结果，见[gateway-server/ws_rpc/handlers/cron:217–226](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/cron.rs#L217-L226)和[gateway-server/ws_rpc/handlers/cron:279–298](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/cron.rs#L279-L298)。例如，删除后收到 `removed`，磁盘仍保留旧数据时重启可能恢复该任务。执行完成分支虽有回滚尝试，也无法撤回已经发生的外部动作。

**时间契约不一致。** CLI 只等 15 秒，见[savfox-cli/ws_rpc_client:19–20](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/savfox-cli/src/ws_rpc_client.rs#L19-L20)和[savfox-cli/ws_rpc_client:83–85](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/savfox-cli/src/ws_rpc_client.rs#L83-L85)。服务默认执行超时 600 秒，[gateway-server/cron_service:39–46](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L39-L46)。手动调用在[gateway-server/cron_service:587–600](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L587-L600)等待执行结束才回复 `triggered`，已在运行时又可能直接跳过，见[gateway-server/cron_service:214–229](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L214-L229)。定时循环按快照串行执行，一个长任务还会拖延后续无关任务。

**建议。** 用现有 SQLite 基础设施分别存任务定义和执行记录，先提交再发布。手动和定时入口共用一次领取操作，返回 `run_id` 和排队中、已运行或拒绝的明确状态。相同任务互斥，无关任务用有界并发。按任务和时间索引查询执行历史，删除[gateway-server/cron_service:603–618](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/cron_service.rs#L603-L618)读全文件再截断的路径。存储加载失败时停止写入并显示原因。

**验收。** 注入读坏文件、写失败、重启、两个同时触发以及运行期间删除。慢任务的接收回执要早于 CLI 超时，重复触发不得产生两个外部动作。崩溃后区分未执行与结果未知，不能盲目重放。

<a id="f05"></a>

### F05 · P1 · D/E　工具调用的成功值来自模型回复

**静态确认。** HTTP [gateway-server/tools_invoke:101–119](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/tools_invoke.rs#L101-L119)与 WS [gateway-server/ws_rpc/handlers/model:1314–1356](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/model.rs#L1314-L1356)各自组装自然语言提示并调用默认 Agent。只要得到文本，即使内容是“无法执行”，也可能包装成 `ok: true`。两路都有输出清洗机制，WS 还经过[gateway-server/ws_rpc/utils:5–12](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/utils.rs#L5-L12)，这里的问题是没有检查指定工具是否执行，也没有核对实际参数和返回结果是否对应。

**建议。** 若只需要委托 Agent，删除两个“精确工具调用”入口，使用普通 Agent 请求。确需直接调用时，让两种传输共用 Core 中带会话、权限和审批上下文的工具执行服务，返回带调用 ID 的真实结果，沿用[core/tools/registry:68–93](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/tools/registry.rs#L68-L93)的处理器查找和类型检查。将[core/tools/registry:166–201](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/tools/registry.rs#L166-L201)分开的规格、处理器与并行标记改成一次注册，重复名称在构建时失败。显式区分仅由模型服务商执行的工具，避免要求所有规格都有本地处理器。

**验收。** 以计数型假工具测试成功、未知工具、审批拒绝、模型仅输出文本、处理器错误。只有对应调用 ID 的处理器完成并成功才回成功，HTTP 与 WS 的结果分类一致。

<a id="f06"></a>

### F06 · P1 · C　异步请求表只有正常响应能稳定走完

| 子系统 | 证据与后果 | 最小变更与回归条件 |
|---|---|---|
| 浏览器自动化，实测 | [browser-automation/cdp:37–72](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/browser-automation/src/cdp.rs#L37-L72)接收循环在关闭或错误时直接结束。两条发送路径[browser-automation/cdp:82–130](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/browser-automation/src/cdp.rs#L82-L130)先登记回调再发送，随后等待。客户端本身还持有表。模拟服务收到请求即发 Close，客户端等满外部 2 秒仍未返回。 | 合并普通与 session 请求。关闭时原子标记连接已结束并取走所有等待者，发送失败、调用方取消和到期也删除其 ID。断开后每个等待者恰好完成一次。 |
| MCP 服务端，静态确认 | [mcp-server/outgoing_message:33–69](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/outgoing_message.rs#L33-L69)忽略发送失败。[mcp-server/message_processor:146–150](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/message_processor.rs#L146-L150)正常响应会唤醒等待者，错误帧在[mcp-server/message_processor:176–178](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/message_processor.rs#L176-L178)只记日志。审批任务[mcp-server/exec_approval:92–126](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/exec_approval.rs#L92-L126)已有通道关闭后拒绝的逻辑，但发送端留在表里时收不到关闭。 | 请求表保存可携带错误的结果，按 ID 完成错误帧。EOF 和写端退出统一清表并等待任务结束。测试对端只回 error、只断开、写失败和迟到回复。 |
| MCP 客户端，静态确认 | [rmcp-client/rmcp_client:212–245](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/rmcp-client/src/rmcp_client.rs#L212-L245)通过 `take()` 消费传输，超时或握手失败后提前返回。对同一对象再初始化会得到“已在初始化”，此时实际没有握手任务。 | 让连接中的对象按值转换为就绪客户端，失败后新建传输，或引入明确的失败状态。测试失败后重试和握手期间取消。 |

**可复用的先例。** [app-server/outgoing_message:62–73](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/src/outgoing_message.rs#L62-L73)已有关闭标志、取消、回调清理和任务回收。共享生命周期测试即可，保留 MCP、CDP 及 app-server 各自的帧类型。避免为三个不同协议另建一套传输框架。

<a id="f07"></a>

### F07 · P1 · C/D　Web 查询的旧响应可以覆盖新结果

**风险。** [gateway-glory/pages/common:19–49](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/common.rs#L19-L49)读取 `revision` 触发请求，回写时未比较版本。刷新按钮只检查是否连接，见[gateway-glory/pages/common:90–100](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/common.rs#L90-L100)。若 A 发出，随后 B 刷新，B 先返回而 A 后返回，A 会覆盖 B 或写入过期错误。两者也可各自把同一 `busy` 清掉。连接保持打开且无回复时，[gateway-glory/api/ws:505–516](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/api/ws.rs#L505-L516)只给特定渠道方法设置了 30 秒期限，其他调用直接等待。

**建议。** 查询保存当前请求序号和连接代次，只有最新请求能写值、错误或结束忙状态。将读取与变更中的状态分开。RPC 层统一提供可覆盖的期限及取消清理，长任务改用运行 ID。移除按特定平台前缀判定超时的分支。

**验收。** 用可控假 RPC 强制 B 成功后 A 失败、B 成功后 A 成功、切换连接后旧结果返回三种顺序，断言界面和请求表。另测普通查询无响应、路由卸载和重复保存。仅禁用刷新按钮不足以解决重连造成的重叠。

<a id="f08"></a>

### F08 · P1 · B/D　历史回放把“没看到结束”解释成“已完成”

**实测。** 直接调用 `build_turns_from_event_msgs`，输入仅含一条 `UserMessage("hi")`，得到 `turn-1 / Completed`。历史构造器在[app-server-protocol/protocol/session_history:39–62](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-protocol/src/protocol/session_history.rs#L39-L62)结束时直接收尾，在[app-server-protocol/protocol/session_history:171–203](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-protocol/src/protocol/session_history.rs#L171-L203)预设完成状态并按序号重造 ID。主动中断有专门逻辑，失败与截断没有同等信息。

**根因。** 在线路径[app-server/bespoke_event_handling:1139–1153](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/src/bespoke_event_handling.rs#L1139-L1153)用本轮错误区分失败与完成。Core 的[core/rollout/policy:36–60](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/rollout/policy.rs#L36-L60)及[core/rollout/policy:95–109](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/rollout/policy.rs#L95-L109)不保存 `Error`、`TurnStarted` 和 `TurnComplete` 这几类事件。读取历史时[app-server/savfox_message_processor/session_handler:683–687](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/src/savfox_message_processor/session_handler.rs#L683-L687)只把 rollout 中的事件交给构造器。完整回复内容可能另存在 ResponseItem 中，但这条路径不足以还原终态。

**建议。** Core 在持久化边界写入稳定的 turn ID、开始记录和唯一终态，含可公开的错误类别。历史使用同一状态转换规则，缺终态时标为未完成或未知。令 `app-server-protocol` 只负责序列化投影。先迁移所有读取方，再删除[core/savfox/event_pipeline:29–48](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/savfox/event_pipeline.rs#L29-L48)和[protocol/protocol:1247–1258](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/protocol/src/protocol.rs#L1247-L1258)的旧事件扇出，否则可能把依赖旧事件的正文一起删掉。

**验收。** 同一输入依次走实时通知、持久化、重启后读取和 TUI 恢复，比较稳定 ID、最终文本、终态和错误类别。覆盖正常结束、工具错误后恢复、最终失败、中断、只写入用户输入即退出、回滚再执行。无需保存每个 token。

<a id="f09"></a>

### F09 · P1 · C　慢消费者能把积压推回上游

**风险。** Core 提交队列有界，事件队列无界，见[core/savfox/session_lifecycle:18–19](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/savfox/session_lifecycle.rs#L18-L19)。Exec 在[exec/lib:540–542](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/lib.rs#L540-L542)和[exec/lib:771–790](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/lib.rs#L771-L790)又通过无界队列汇聚多会话。即使[exec/output_writer:13–20](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/output_writer.rs#L13-L20)将 stdout 队列限制为 8 批，读端长时间变慢时上游仍可积压。TUI 在[tui/app/mod:889](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/tui/src/app/mod.rs#L889)、MCP 在[mcp-server/lib:41–43](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/lib.rs#L41-L43)有类似入口。未进行内存压测。

**建议。** 先定义可合并事件。相邻文本增量可按轮次、条目和字节上限拼接，进度只保留最新值，工具结果、审批、错误及终态必须可靠送达。为取消和关闭保留独立路径，避免满队列阻塞清理。限制单批字节和在队列中的总字节，复用已有可取消的输出写入器。

**验收。** 在固定输入速率下暂停消费者，记录每层队列的字节峰值、最老事件等待时间、关闭耗时。持续加长暂停时间时积压不再线性增长，恢复后拼接的正文完整，JSONL 每行可解析，每轮只有一个终态。

<a id="f10"></a>

### F10 · P1 · A/F　Memory 单独构建失败，联合构建可能掩盖问题

**实测。** [memory/storage:7–31](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L7-L31)使用 `MigrateDatabase`、`database_exists` 和 `create_database`。[Cargo.toml:279–285](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/Cargo.toml#L279-L285)关闭 SQLx 默认特性，[crates/memory/Cargo.toml:29](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/Cargo.toml#L29)仅增加 `macros`，而[crates/state/Cargo.toml:19](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/state/Cargo.toml#L19)额外开启 `migrate`。本机独立测试报 E0432 和两条 E0599，临时在命令行开启 `sqlx/migrate` 后 11 项通过。对照两次 cargo tree，单独选择 memory 时没有 migrate，同时选择 memory 和 state 时由 state 启用了它。联合构建可能掩盖这个问题。

**建议。** 此处只是创建数据库，优先复用[state/runtime:605–618](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/state/src/runtime.rs#L605-L618)的 `SqliteConnectOptions::filename(...).create_if_missing(true)` 方式，保留内存数据库特例。删掉存在性检查、二次打开及路径转 URI 字符串。若仍需要迁移 API，就在 memory 自己的清单声明。CI 用独立 Cargo 调用检查被修改的库，保留工作区组合测试。

**验收。** 默认特性下 `cargo test --locked -p savfox-memory --lib` 通过。再测含空格和 URI 特殊字符的原生路径、重复打开及并发初始化。

<a id="f11"></a>

### F11 · P1 · B/C/E　关键词检索先截断再打分，向量实现维护了两份

**SQL 验证。** [memory/storage:304–335](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L304-L335)的 `search_fts` 实际使用整串 `LIKE '%查询%'`，按新旧取候选后再打分。[memory/storage:579–591](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L579-L591)名为 BM25 的计算只按查询词是否出现累分。内存库中 `alpha beta` 未命中 `alpha extra beta`，`alpha_beta` 同时命中 `alpha beta` 与 `alpha_beta`，单独的 `%` 命中全部四条样本。如果目标是字面或分词检索，这些结果与接口命名暗示的语义不符。

**资源与重复。** [memory/manager:268–282](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/manager.rs#L268-L282)持有读锁进入[memory/search:32–51](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/search.rs#L32-L51)的远端嵌入请求，更新索引要等它结束。向量路径[memory/storage:269–299](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L269-L299)已经流式保留 Top K，但仍遍历全部向量。另有[core/embedding/mod:6–12](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/embedding/mod.rs#L6-L12)与[memory/embedding/provider:43–62](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/embedding/provider.rs#L43-L62)两套接口。仓库 Rust 调用点检索未发现 Core 版本在自身模块以外的实际消费者，Gateway 采用[gateway-server/memory_service:4–33](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/memory_service.rs#L4-L33)的 MemoryManager。

**建议。** 以 memory 为唯一检索实现。先确定产品要字面子串还是按词相关性。前者转义通配符并准确命名，后者使用可验证的全文索引与分词器，先排序再取 K。嵌入在锁外完成，对照 `search_vector` 复用缓存。保留精确向量检索作正确性基线，有实测瓶颈后再考虑近似索引。迁移有价值的测试后移除 Core 的平行实现。

**验收。** 中英文混排、非相邻词、百分号、下划线、旧高相关记录与新低相关记录都设固定期望。另用可暂停的嵌入服务证明等待网络时不阻塞索引写入。

<a id="f12"></a>

### F12 · P2 · A/E　传输类型进入底层，扩展成本沿依赖链传播

| 被依赖包 | 直接依赖它的成员 | 直接或间接依赖它的成员 | 应先移动的职责 |
|---|---:|---:|---|
| savfox-utils | 22 | 33 | [crates/utils/Cargo.toml:11–33](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/utils/Cargo.toml#L11-L33)把原生端的断言、测试资源、图像及 PTY 库放在普通依赖。先把二进制定位及测试资源挪给测试支持层，再按使用者隔离 Git、PTY、图像。 |
| savfox-protocol | 20 | 31 | [protocol/protocol:832–864](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/protocol/src/protocol.rs#L832-L864)既承载事件，又处理旧命名。统一持久化事件后清除旧序列化名称和派生事件，保留跨端必须共享的模型。 |
| savfox-core | 19 | 19 | [linux-sandbox/mounts:7–8](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/linux-sandbox/src/mounts.rs#L7-L8)与[channels/telegram/parse:1–5](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/channels/src/telegram/parse.rs#L1-L5)仅为策略、错误或动作等基础定义也引入引擎。优先复用已有协议和配置包，平台局部错误在引擎入口转换。 |
| savfox-app-server-protocol | 12 | 25 | [core/config_loader/state:4](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config_loader/state.rs#L4)、[config/types:573–582](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/config/src/types.rs#L573-L582)、[otel/traces/otel_manager:9–10](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/otel/src/traces/otel_manager.rs#L9-L10)直接使用客户端传输类型。把配置来源、认证方式的事实定义下沉，DTO 转换移到 app-server 接口层。 |

数字只看工作区内反向可达集合，不累计计算同一包。**目标依赖方向**为产品入口调用应用服务，应用服务使用领域类型和已有的窄接口。传输层依赖领域类型并在边界做格式转换。引擎不引用特定客户端的请求或响应包。先移动使用点，再决定是否需要新 crate，避免每个小结构都独立成包。

**验收。** 在 metadata 图中断言 core、config、otel 没有直接指向 app-server-protocol 的普通依赖，Linux 沙箱和渠道解析无需链接 Core。Core 的配置读取、协议 schema 测试、各平台适配测试继续独立运行。

<a id="f13"></a>

### F13 · P2 · D/E　网关方法、权限、参数和页面有多份登记

**静态确认。** [gateway-server/ws_rpc/mod:118–599](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/mod.rs#L118-L599)中有 279 个字面量方法分支，其中两个受 `arkret` 条件控制。权限按[gateway-server/security/auth/auth:332–345](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/security/auth/auth.rs#L332-L345)至[gateway-server/security/auth/auth:547–568](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/security/auth/auth.rs#L547-L568)另行判断，未分类时兜底为 Admin。方法分派还包含特定资源的额外规则[gateway-server/ws_rpc/mod:91–113](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/mod.rs#L91-L113)。多层校验需要保留，新增方法时却没有一份声明可验证各处是否同步。渠道处理在[gateway-server/ws_rpc/handlers/channel:124–141](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/channel.rs#L124-L141)接受多种参数名，Web 在[gateway-glory/pages/channels/mod:142–158](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/channels/mod.rs#L142-L158)开始手写平台表，类型化共享数据与页面临时 JSON 并存。

**建议。** 按会话、渠道、任务等域维护静态方法定义，每项绑定一个规范名、参数和结果类型、基础权限、可选特性和处理器。构建时产生分派、文档清单及前端调用封装。资源归属和参数相关的判断留在具体用例。保留当前有界并发和装箱分派，见[gateway-server/ws:383–411](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws.rs#L383-L411)和[gateway-server/ws_rpc/mod:115–118](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/mod.rs#L115-L118)。不要再引入动态插件总线。先以 Cron 及模型接口试点，去掉别名、过时入口和重复参数解包。

**验收。** 同一份方法样例用于前后端往返和权限矩阵。重复名、未声明权限及未绑定实现的条目构建失败。默认和启用 Arkret 的实际方法差异应等于声明差异。添加新渠道时，网关通用生命周期代码不新增同型平台分支。

<a id="f14"></a>

### F14 · P1 · B/E　技能升级的失败结果随来源而异

**静态确认。** ZIP 路径[skill-registry/installer:189–205](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/installer.rs#L189-L205)复用[skill-registry/archive:188–240](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/archive.rs#L188-L240)的暂存、备份和恢复。Git、本地、嵌入来源在[skill-registry/installer:254–285](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/installer.rs#L254-L285)、[skill-registry/installer:319–355](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/installer.rs#L319-L355)、[skill-registry/installer:374–411](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/installer.rs#L374-L411)先删除旧目录，部分清单写入错误还被忽略。Core 更新系统样例在[core/skills/system:65–81](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/skills/system.rs#L65-L81)也先删再写。下载、复制或写盘失败时，原来可用的技能可能已被移除。

**建议。** 把现有归档发布机制提取为“填充暂存目录、校验、发布、恢复”一个过程。来源只负责填充，统一校验 SKILL.md、清单和目标名称。删掉三套删除旧目录和宽松清单写入分支。系统样例与用户安装目录分开保留。

**验收。** 对每种来源执行同一组故障用例，分别在拉取、复制、清单写入和目录交换时中断。重新扫描后只允许完整旧版或完整新版，失败不得报成功。

<a id="crates"></a>

## 3. 全部 Rust 成员逐项评审

[引擎与数据](#engine) · [服务与诊断](#services) · [终端和本地模型](#terminal) · [执行与平台](#platform) · [网关和共享设施](#gateway) · [测试支持](#testkits)

每行对应一个 Cargo 成员，使用完整包名。主问题已在上节展开的，表内补充具体改法或独立测试。维度见[评审口径](#scope)。涉及并发和规模的后果均按风险处理，未在本机测试所有 OS 路径。

<a id="engine"></a>

### 3.1 引擎、配置和数据

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `savfox-core` | A/E · P0 | [core/config/provider_store:227–239](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config/provider_store.rs#L227-L239)对读错、解析失败及缺失统一返回空对象。[core/config/provider_store:390–404](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/config/provider_store.rs#L390-L404)接着修改并保存，受损数据可能被空值覆盖。 | 按 F01 统一读写，加载返回可区分缺失与错误的结果。仅缺失时新建。损坏输入后调用保存，不得覆盖原文件。 |
| `savfox-config` | B/E · P1 | [config/channel_store:386–425](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/config/src/channel_store.rs#L386-L425)配置身份、文件名和规范化名称耦合，原子写新文件后删除旧文件失败只警告，可能留下两份可枚举配置。 | 以稳定 ID 为文件名，名称和 slug 仅作属性，改名只写一个文件。模拟删旧失败和重复改名后枚举，确保同一 ID 只有一项。 |
| `savfox-protocol` | D/E · P1 | [protocol/protocol:846–864](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/protocol/src/protocol.rs#L846-L864)保留任务与轮次旧名，[protocol/protocol:1247–1258](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/protocol/src/protocol.rs#L1247-L1258)又为部分新事件生成旧表示。消费方需要知道哪些消息表示同一动作。 | 选定一组轮次和条目事件，完成 F08 迁移后移除旧名和转换。跨端样例中每条最终消息只出现一次。 |
| `savfox-model` | B/E · P0 | [model/lib:18–51](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/model/src/lib.rs#L18-L51)公开始终为空的默认模型和默认 slug，令[model/lib:66–76](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/model/src/lib.rs#L66-L76)的精确命中分支不可达，已影响网关恢复。 | 删除空目录 API 和空查找，分离“已知服务商”与“此账户可用的模型”。测试未知提供商与已知但空账户。 |
| `savfox-api-client` | D/E · P2 | [api-client/sse/chat:72–100](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/api-client/src/sse/chat.rs#L72-L100)已有收尾函数，另在[api-client/sse/chat:259–285](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/api-client/src/sse/chat.rs#L259-L285)与[api-client/sse/chat:320–346](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/api-client/src/sse/chat.rs#L320-L346)手写输出结束和 Completed。新增条目类型需同步多处。 | 统一一次收尾，显式传入结束原因和待提交的工具结果。用正常完成、工具结束、断流样例断言每项只完成一次且顺序稳定。 |
| `savfox-http-client` | B/D · P2 | [http-client/retry:78–104](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/http-client/src/retry.rs#L78-L104)的 `max_attempts` 在闭区间从零计数，实际代表重试次数。[core/providers/info:381–391](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/providers/info.rs#L381-L391)传入的也是重试数。字段名易令新调用方多发一次请求。 | 原样保留现有次数语义并改名 `max_retries`，消除[api-client/provider:22–40](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/api-client/src/provider.rs#L22-L40)的一一转抄。用持续失败的 mock 验证 0 和 2 对应 1 和 3 次调用。 |
| `savfox-state` | B/A · P1 | [state/runtime:458–487](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/state/src/runtime.rs#L458-L487)先提交会话，再调用[state/runtime:411–445](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/state/src/runtime.rs#L411-L445)独立事务写动态工具。第二步失败可能留下已可查但缺工具的会话。 | 一次事务按外键顺序写两表，遥测在事务外消费结果。注入工具表错误后读取两表，确保同进同退，或明确记录可重建的索引版本。 |
| `savfox-memory` | F/C · P1 | [memory/storage:18–31](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L18-L31)依赖未声明特性，且[memory/manager:268–280](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/manager.rs#L268-L280)持锁等待远端。 | 执行 F10、F11。用独立构建、慢嵌入服务、固定关键词语料三项测试覆盖。 |
| `savfox-otel` | A/E · P2 | [otel/traces/otel_manager:9–10](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/otel/src/traces/otel_manager.rs#L9-L10)和[otel/traces/otel_manager:36–71](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/otel/src/traces/otel_manager.rs#L36-L71)为记录认证方式和响应事件而依赖 IDE 协议及 API 客户端。state 又依赖 otel。 | 让业务调用方映射为少数观测字段，state 只报操作名、耗时和错误分类。验证新增 API 事件无需修改存储层或观测公共接口。 |

<a id="services"></a>

### 3.2 服务协议、登录及诊断

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `savfox-app-server` | B/D · P1 | [app-server/bespoke_event_handling:1139–1153](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/src/bespoke_event_handling.rs#L1139-L1153)从临时摘要计算在线终态，[app-server/savfox_message_processor/session_handler:683–687](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/src/savfox_message_processor/session_handler.rs#L683-L687)回读另走历史构造。 | 由引擎提交一次终态，在线和历史各做输出转换。用同一失败轮次比较实时事件和 `includeTurns` 结果。 |
| `savfox-app-server-protocol` | A/D · P1 | [app-server-protocol/protocol/session_history:145–179](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-protocol/src/protocol/session_history.rs#L145-L179)在传输包中解释回滚和轮次状态，且默认成功。 | 将历史折叠移到事件所有者，只保留 DTO 和导出。F08 的仅用户输入案例不得返回完成。 |
| `savfox-experimental-api-macros` | D/F · P2 | [experimental-api-macros/lib:170–198](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/experimental-api-macros/src/lib.rs#L170-L198)属性解析错误被 `.ok()` 隐去，字段名自行转 camelCase，无法表达显式 serde 重命名。 | 非法属性编译报错，保留一份线上的字段名定义。加编译失败用例及 serde 改名与导出名对比。 |
| `savfox-mcp-server` | C/D · P1 | [mcp-server/lib:65–105](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/src/lib.rs#L65-L105)等待三项任务，写端退出与输入 EOF 无统一关闭入口，回调和脱离管理的审批任务可继续等待。 | 连接持有任务集合与请求表，统一处理 error、EOF、取消和写失败。等待审批时关闭客户端，测试进程在期限内退出。 |
| `savfox-rmcp-client` | B/C · P1 | [rmcp-client/rmcp_client:215–244](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/rmcp-client/src/rmcp_client.rs#L215-L244)用空的待连接对象同时表示握手中和失败。 | 收窄为消费式初始化。超时后重建，重试错误必须指向真实状态。 |
| `savfox-login-oauth` | C/A · P2 | [login-oauth/server:131–165](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/login-oauth/src/server.rs#L131-L165)阻塞线程转发给异步循环，取到请求后在 select 分支内等网络处理，关闭通知只能等该轮处理让出。另有[login-oauth/server:195–198](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/login-oauth/src/server.rs#L195-L198)手动唤醒。 | 将单次交换纳入取消和期限管理，明确回调监听器的关闭与回收。以慢交换测试取消后端口可重新绑定，不再提交迟到结果。 |
| `savfox-keyring-store` | C/F · P2 | [keyring-store/lib:127–138](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/keyring-store/src/lib.rs#L127-L138)先做全局检查，再在 `get_or_init` 外创建平台后端。并发首次访问可重复初始化，进程级单例也难隔离测试。 | 在应用启动时构建并注入已有的 `KeyringStore` 接口，或改用可失败的单次初始化。并发首访只创建一次，失败后允许重试。 |
| `savfox-feedback` | B/C · P1 | [feedback/lib:298–325](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/feedback/src/lib.rs#L298-L325)内存复制日志，整读可选 rollout，读取失败静默省略，忽略 flush 返回值仍回 `Ok`。 | 先生成有总字节上限的附件清单，返回已排队、部分省略和发送未确认等可观测结果。用大文件、读取失败、发送超时验证。 |
| `savfox-debug-client` | D/C · P2 | [debug-client/reader:102–127](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/debug-client/src/reader.rs#L102-L127)仅回答两类请求，其余请求或解码失败直接 `Ok(())`，服务端可能继续等待。 | 对带 ID 的不支持请求明确回协议错误，通知独立处理。新增未知请求样例，确认双方都能继续处理下一条消息。 |
| `savfox-app-server-test-client` | C/F · P2 | [app-server-test-client/main:546–609](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-test-client/src/main.rs#L546-L609)阻塞读行及暂存通知，遇到未回复请求缺少本地截止时间。[app-server-test-client/main:757–770](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-test-client/src/main.rs#L757-L770)退出依赖固定睡眠。 | 与调试客户端共享最薄的读帧、分流和有界等待逻辑，保留各自交互。用静默子进程测试超时、最后请求 ID 和退出回收。 |

<a id="terminal"></a>

### 3.3 终端及本地模型入口

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `savfox` | E/F · P2 | [crates/savfox/README.md:1–11](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/savfox/README.md#L1-L11)声明为占位，源码[savfox/lib:1](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/savfox/src/lib.rs#L1)只嵌入 README。用户直觉中的包名与可安装二进制分离。 | 让唯一分发包拥有 `savfox` 的入口和说明，停止维护占位包构建。发布前验证实际包归属，按文档命令安装后能运行 `savfox --version`。 |
| `savfox-cli` | D/E · P1 | [savfox-cli/ws_rpc_client:23–50](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/savfox-cli/src/ws_rpc_client.rs#L23-L50)对已经以 `/ws` 结尾的地址仍追加 `/ws`，字符串拼查询参数。定时任务还受 F04 影响。 | 统一用 URL 类型规范化路径，走同一连接握手。用根地址、尾斜线、完整 WS 地址、子路径及已有查询参数建表测试，重复规范化结果相同。 |
| `savfox-arg0` | A/E · P2 | [arg0/lib:9–40](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/arg0/src/lib.rs#L9-L40)和[arg0/lib:150–186](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/arg0/src/lib.rs#L150-L186)把子程序分派、命令常量、主目录发现与引擎绑定。 | 主目录和命令常量由启动层传入，优先复用已有路径工具。独立运行入口分派测试，无需加载完整引擎。 |
| `savfox-exec` | C/D · P1 | [exec/lib:540–542](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/lib.rs#L540-L542)无界汇聚。[exec/event_processor_with_jsonl_output:105–135](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/event_processor_with_jsonl_output.rs#L105-L135)及[exec/event_processor_with_human_output:237–245](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec/src/event_processor_with_human_output.rs#L237-L245)分别理解命令和轮次完成。 | 统一识别终态后分别格式化。按 F09 验证慢 stdout、子会话交错及 Ctrl-C，普通输出只含最终结果，JSONL 每行合法。 |
| `savfox-tui` | D/E · P1 | [tui/chat_screen:910–950](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/tui/src/chat_screen.rs#L910-L950)用 `from_replay` 分隔副作用，[tui/chat_screen:3398–3456](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/tui/src/chat_screen.rs#L3398-L3456)又在分派层区分回放和实时处理。队列、历史和通知可相互影响。 | 用同一个纯状态更新函数处理事件，只在线执行通知、提交下一条消息等副作用。用相同事件序列比较最终画面，回放不产生新提交。 |
| `savfox-ansi-escape` | D/E · P2 | [ansi-escape/lib:38–70](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/ansi-escape/src/lib.rs#L38-L70)先解析样式再以 raw span 重建，样式丢失，两个错误分支都 panic。仅 TUI 直接依赖。 | 合入 TUI 文本适配模块。若需要样式则保留 span 的 style，否则明确使用纯文本。以颜色、制表符、多行和异常输入验证无 panic。 |
| `savfox-lmstudio` | A/F · P2 | [lmstudio/client:16–41](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/lmstudio/src/client.rs#L16-L41)构造客户端必须读取 Core Config 并立即联网检查，测试另设[lmstudio/client:191–198](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/lmstudio/src/client.rs#L191-L198)构造器。 | 注入目标 URL 和 HTTP 客户端，探活成为显式操作，删除测试专属构造器。离线构造及服务不可达分别测试。 |
| `savfox-ollama` | B/E · P2 | [ollama/client:55–65](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/ollama/src/client.rs#L55-L65)判断等价于 `A 或 (B 且 A)`，wire 模式对结果无影响，缺 URL 还调用 `expect`。 | 明确由 URL 或配置中的哪一个决定兼容模式，删除冗余判断，缺值返回配置错误。覆盖两种 URL 与两种协议模式的组合。 |

<a id="platform"></a>

### 3.4 执行、平台适配和工具

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `savfox-apply-patch` | B/F · P0 | [apply-patch/lib:229–256](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/src/lib.rs#L229-L256)收集现有路径后丢弃。实际写入和测试与文档冲突。 | 按 F03 采用一次预检与明确提交结果。跨平台测试比较失败前后的目录树。 |
| `savfox-exec-policy` | B/C · P1 | [exec-policy/amend:112–142](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec-policy/src/amend.rs#L112-L142)删除规则时先截断文件再写回，锁只能避免参与者同时写，无法恢复写入中断。 | 增删共用独立锁文件和临时文件原子替换，避免只锁被替换的文件。注入写失败并交错执行增删，保留完整旧版或新版。 |
| `savfox-exec-server` | C/F · P1 | [exec-server/posix/escalate_server:53–95](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec-server/src/posix/escalate_server.rs#L53-L95)启动后台任务后，`.await?` 错误可跳过 abort，内部[exec-server/posix/escalate_server:109–123](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec-server/src/posix/escalate_server.rs#L109-L123)还单独启动子任务。调用计时已在[exec-server/posix/mcp:102–108](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec-server/src/posix/mcp.rs#L102-L108)处理。 | 把后台工作放进随执行请求结束的任务集合，成功、错误和取消都关闭并回收。模拟启动错误及取消，观察任务和句柄恢复基线。 |
| `savfox-linux-sandbox` | A/F · P2 | [linux-sandbox/mounts:7–8](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/linux-sandbox/src/mounts.rs#L7-L8)和[linux-sandbox/landlock:9–10](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/linux-sandbox/src/landlock.rs#L9-L10)经由 Core 获取策略与错误类型，平台实现依赖整个引擎。 | 直接使用协议中的策略，局部错误在上层转换。用 Linux 独立构建及现有行为测试验证，保留平台特有实现。 |
| `savfox-windows-sandbox` | B/C · P1 | [windows-sandbox/lib:367–413](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/windows-sandbox/src/lib.rs#L367-L413)两线程用 Vec 累积全部输出，到 EOF 才发送。[windows-sandbox/lib:430–439](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/windows-sandbox/src/lib.rs#L430-L439)等待超时后以空数组替代，已读内容也可能丢失。 | 提取两路通用有界采集器，独立记录总字节及截断原因，超时返回已读部分。测试大输出、后代延迟关闭管道和取消，检查线程最终退出。 |
| `savfox-network-proxy` | A/E · P2 | [network-proxy/state:4–47](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/network-proxy/src/state.rs#L4-L47)为复用配置层语义直接依赖 Core 和 IDE 的来源枚举，加载与策略编译合在一起。 | 保留唯一的配置合并和受管约束逻辑，提取由 config 持有的已解析快照。用相同分层输入比较旧、新策略结果与重载行为。 |
| `savfox-stdio-to-uds` | C/D · P2 | [stdio-to-uds/lib:24–45](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/stdio-to-uds/src/lib.rs#L24-L45)主线程阻塞复制 stdin，只在本地 EOF 后检查读端线程。远端关闭而 stdin 持续打开时退出可能一直推迟。 | 定义半关闭和完整关闭的不同处理，交由一个可取消的双向转发器协调。测试本地先结束仍收尾包、远端先结束及时退出。 |
| `savfox-file-search` | C/E · P2 | [file-search/lib:111–123](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/file-search/src/lib.rs#L111-L123)、[file-search/lib:157–166](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/file-search/src/lib.rs#L157-L166)将每个查询与唤醒写入无界队列。[file-search/lib:470–490](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/file-search/src/lib.rs#L470-L490)逐条重新解析，UI 快速输入可积压过时查询。 | 仅保存最新查询与一次待处理通知，保留独立关闭信号。连续更新千次时最终结果只对应最后查询，关闭不等积压清空。 |
| `savfox-browser-automation` | C/E · P1 | [browser-automation/cdp:82–130](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/browser-automation/src/cdp.rs#L82-L130)两份代码只差 session 参数，却都缺少断连清表。 | 按 F06 合并请求注册和清理。模拟服务器读一帧后关闭，两种请求都应得到连接错误。 |

<a id="gateway"></a>

### 3.5 网关、渠道及共享设施

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `savfox-gateway-server` | B/C · P0 | F01、F02 的写入问题外，[gateway-server/runtime/session/store:532–540](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L532-L540)默认 45 秒缓存过期后，[gateway-server/runtime/session/store:872–892](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L872-L892)持变更锁运行[gateway-server/runtime/session/store:770–806](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L770-L806)目录遍历和逐文件元数据读取。 | 让会话索引承担读写，rollout 扫描降为启动修复或增量发现。用 100、1 万个文件测冷启动、缓存过期后的写入延迟和扫描数，普通查单条不应扫全目录。 |
| `savfox-gateway-shared` | A/D · P2 | [gateway-shared/agents:377–406](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-shared/src/agents.rs#L377-L406)共享边界同时包含旧 approval 和新 execution_mode，预设业务规则放在网关 DTO 包，公共 CLI 也被迫依赖它。 | 将唯一预设表移入可供原生与 WASM 使用的纯策略模块。只在确认两字段语义可推导后移除旧值。逐预设比较 TUI、Web 和服务实际结果。 |
| `savfox-gateway-glory` | C/E · P1 | 除 F07 外，[gateway-glory/pages/agents:627–664](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/agents.rs#L627-L664)、[gateway-glory/pages/agents:795–829](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/agents.rs#L795-L829)分别读 JSON 和类型化配置，保存时[gateway-glory/pages/agents:1086–1148](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/pages/agents.rs#L1086-L1148)再手拼字段。 | 只保留类型化详情到表单及表单到变更请求的转换。复用已有 Sapid 控件，逐字段测试未修改时往返保持原值、主动清空与未提交区分。 |
| `savfox-channels` | A/E · P2 | [channels/base:35–52](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/channels/src/base.rs#L35-L52)已有类型化配置能力，平台解析仍依赖 Core 的动作类型[channels/feishu/parse:1–5](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/channels/src/feishu/parse.rs#L1-L5)，Gateway [gateway-server/ws_rpc/handlers/channel:2240–2255](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/channel.rs#L2240-L2255)按平台写停止流程。 | 让 channels 持有中性的入站动作及适配器能力，网关持有运行实例、调度与投递。用假渠道注册、探活、停止，通用控制器无需新增平台名判断。 |
| `savfox-skill-registry` | B/D · P1 | 除 F14 外，[skill-registry/lib:14–22](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/lib.rs#L14-L22)将两种同名 SkillManifest 分别导出。文件清单与安装包清单字段的默认值、版本类型由两处解释。 | 保留文件与发布包的不同职责，用一个有校验的显式转换，去掉名称歧义。安装后再次读取版本与依赖应相同。 |
| `savfox-common` | A/E · P2 | [common/lib:5–39](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/common/src/lib.rs#L5-L39)把 CLI 参数、运行服务、模糊查找、权限预设、模型准备放在一起。[common/permission_presets:7–24](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/common/src/permission_presets.rs#L7-L24)又将网关类型映射回来。 | CLI 专有适配回到入口，纯匹配归实际消费者，预设按上表下沉。逐项迁走后若只剩再导出就删除此包。测试最小 feature 组合。 |
| `savfox-utils` | A/F · P2 | [utils/lib:13–36](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/utils/src/lib.rs#L13-L36)同包导出测试资源、Git、图像与 PTY，[utils/cargo_bin/mod:154–161](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/utils/src/cargo_bin/mod.rs#L154-L161)明确含仅供测试的宏。22 个成员直接引用。 | 先移出测试资源和相应依赖，保留轻量路径、字符串与 ID 函数。用 `cargo tree -e normal` 检查生产路径不再因测试工具引入断言库。 |
| `savfox-async-utils` | E/C · P2 | [async-utils/blocking:29–55](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/async-utils/src/blocking.rs#L29-L55)两个函数提供调用意图区分，却完全共用 Tokio 阻塞池，没有资源隔离。 | 无隔离需求时直接调用原生函数，将剩余取消扩展归唯一消费者。若实测 CPU 工作挤占 I/O，再在作业入口加明确并发限额。验证取消和阻塞池负载。 |

**Arkret 专项补充，P2，C/E。** [gateway-server/arkret_delivery:795–845](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/arkret_delivery.rs#L795-L845)在进程级锁外加独立文件锁，读写整个交付状态。跨进程原子替换和目录同步有明确作用。进程级锁未按存储路径划分，独立目录也会串行。先量化并发目录下的锁等待、序列化字节和同步时延，再按规范化存储路径分锁。若单目录写放大仍显著，按会话和投递 ID 逐条存储。保留现有恢复、去重和顺序保证，补多进程崩溃重启测试。渠道端[channels/arkret/crypto_state:282–298](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/channels/src/arkret/crypto_state.rs#L282-L298)与[channels/arkret/crypto_state:416–453](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/channels/src/arkret/crypto_state.rs#L416-L453)分别有持久化数据和变更守卫，拆文件时保留单一提交边界，避免将一次状态迁移拆成多次独立落盘。

<a id="testkits"></a>

### 3.6 独立测试支持包

| 包 | 维度与优先级 | 具体问题与实现位置 | 精简建议及验收 |
|---|---|---|---|
| `app_test_support` | C/F · P2 | [crates/app-server/tests/common/mcp_process.rs:499–504](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/tests/common/mcp_process.rs#L499-L504)未区分 EOF 与解析错误，[crates/app-server/tests/common/mcp_process.rs:595–605](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server/tests/common/mcp_process.rs#L595-L605)将所有不匹配消息压入待处理队列。 | 给读帧提供截止时间、EOF 分类和最大待处理数。超限输出最后几个方法名及请求 ID。用乱序和静默子进程测试。 |
| `core_test_support` | C/F · P2 | [crates/core/tests/common/process.rs:7–29](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/tests/common/process.rs#L7-L29)异步轮询中同步读文件，固定两秒，进程探测依赖外部 Unix 命令。 | 优先使用进程句柄和就绪通知，平台探测留在独立适配中，统一 CI 可调截止时间。验证启动慢和提前退出能区分。 |
| `exec_server_test_support` | A/F · P2 | [crates/exec-server/tests/common/lib.rs:26–45](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/exec-server/tests/common/lib.rs#L26-L45)创建传输时查找二进制并执行外部资源 fetch，以 assert 处理失败。 | 把资源准备移到套件启动或 CI 预热，向测试注入路径，错误带目标和阶段。准备完成后离线运行同一组用例。 |
| `mcp_test_support` | D/F · P2 | [crates/mcp-server/tests/common/mcp_process.rs:222–255](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/mcp-server/tests/common/mcp_process.rs#L222-L255)另写行读取及循环，等待请求时收到响应直接失败，与 app 测试保留无关帧的策略不同。 | 两包复用带超时的行传输和按 ID 匹配逻辑，协议层各自验证允许的消息顺序。加入交错通知、错误帧和 EOF 共用样例。 |

<a id="surfaces"></a>

## 4. 原生端、技能与交付链

### 4.1 先决定原生端提供的最小能力

`apps/` 跟踪的文件只有六个，包含 SavfoxKit 的 Swift 包清单和两个源文件，另三个平台各一份界面代码。当前目录没有完整的 iOS、macOS 工程或 Android Gradle 工程。以下结论针对这些源文件，不代表已发行客户端的行为。

| 子项目 | 问题与证据 | 建议及验收 |
|---|---|---|
| SavfoxKit · D/C · P1 | [apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift:109–151](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift#L109-L151)发送 `method=auth`、聊天字段 `text`，业务帧无 `jsonrpc`。[apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift:197–205](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift#L197-L205)等待 `result.authenticated`。延迟重连[apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift:232–235](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/shared/SavfoxKit/Sources/SavfoxKit/GatewayClient.swift#L232-L235)也不检查用户之后是否主动断开。 | 对齐下表，同一连接只保留一个可取消重连任务。若无原生产品计划，冻结或移除这份无消费者的实现。保留时用真实网关完成握手、聊天、主动断开并等待超过退避时间。 |
| iOS · D/E · P2 | [apps/ios/SavfoxApp/ContentView.swift:55–80](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/ios/SavfoxApp/ContentView.swift#L55-L80)与[apps/ios/SavfoxApp/ContentView.swift:91–98](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/ios/SavfoxApp/ContentView.swift#L91-L98)提供连接、发现、扫码入口，但连接参数被丢弃，最终统一显示不可用。 | 近期精简为打开 Web 的单一入口，去掉无作用的令牌输入与操作。只有可运行的 SDK 测试及应用构建进入 CI 后再恢复原生表单。 |
| Android · D/F · P2 | [apps/android/app/src/main/java/ai/savfox/app/MainActivity.kt:97–131](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/android/app/src/main/java/ai/savfox/app/MainActivity.kt#L97-L131)收集输入后只显示不可用，缺少可独立构建的工程。 | 与 iOS 对齐实际支持范围。若保留原生目标，先提交最小可安装构建与同一组网关帧样例，验证断网重连和错误展示。 |
| macOS · D/F · P2 | [apps/macos/SavfoxMenu/SavfoxMenuApp.swift:102–126](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/apps/macos/SavfoxMenu/SavfoxMenuApp.swift#L102-L126)保存令牌，但实际打开 Web 只取 URL。[scripts/package-mac-app.sh:15–36](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/package-mac-app.sh#L15-L36)装入 .app 的是 Rust CLI，未构建该 Swift 菜单应用。 | 选择 Web 启动器或独立菜单应用。启动器只保存地址，移除令牌字段。将打包目标按真实产物命名，验证启动后出现预期入口。 |

| 无 URL 认证信息的 WS 路径 | 网关实际约定 | 证据 |
|---|---|---|
| 连接控制 | 服务端发 `connectChallenge`，客户端使用带 `type=connect` 的控制帧，成功后服务端发 `connected` | [gateway-server/protocol:8–29](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/protocol.rs#L8-L29)、[gateway-server/ws:237–264](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws.rs#L237-L264)、[gateway-server/ws:313–320](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws.rs#L313-L320) |
| 业务帧 | `jsonrpc` 必须为 `2.0`，请求和响应通过 ID 对应 | [gateway-server/ws_rpc/mod:57–66](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/mod.rs#L57-L66)、[gateway-glory/api/ws:491–503](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-glory/src/api/ws.rs#L491-L503) |
| 纯文本聊天 | `chat.send` 使用 `params.message`，缺少消息且无附件会被拒绝 | [gateway-server/ws_rpc/handlers/session:314–339](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/ws_rpc/handlers/session.rs#L314-L339) |

### 4.2 分发、运行和工程配套

| 子项目 | 问题与证据 | 建议及验收 |
|---|---|---|
| 技能内容 · D/E · P1 | 根目录 46 个 SKILL.md 都有 `requires` 段，例如[skills/github/SKILL.md:1–10](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/skills/github/SKILL.md#L1-L10)。注册表读取[skill-registry/manifest:33–53](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/skill-registry/src/manifest.rs#L33-L53)的 `metadata.savfox.requires`，Core 前置元数据仅声明简述，依赖另读 `agents/openai.yaml`，见[core/skills/loader:25–37](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/skills/loader.rs#L25-L37)及[core/skills/loader:518–528](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/core/src/skills/loader.rs#L518-L528)。直接加载与经注册表解析的依赖信息不等价。 | 统一解析内容元数据，区分主机前置条件和 Agent 工具依赖，按含义展示缺失项。将全部 46 份文档做成同一套解析夹具，比较两入口的名称、版本、要求与未知字段诊断。 |
| Node 分发 · D/E · P2 | [nodejs/platforms.json:1–7](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/nodejs/platforms.json#L1-L7)只有五个发布目标。启动器[nodejs/bin/savfox.js:13–69](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/nodejs/bin/savfox.js#L13-L69)及[nodejs/scripts/dev.js:28–38](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/nodejs/scripts/dev.js#L28-L38)重复映射，均含表外 Windows ARM64，启动器随后找不到该包。 | 启动与开发命令直接按清单中的 os、cpu 查找，单独声明有明确测试的别名。枚举清单验证每个目标能解析对应包，未支持组合在下载前统一失败。 |
| 安装脚本 · D/F · P1 | [.github/workflows/release.yml:59–80](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/.github/workflows/release.yml#L59-L80)、[.github/workflows/release.yml:123–154](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/.github/workflows/release.yml#L123-L154)生产带版本和三元组的归档及摘要。根[install.sh:120–137](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/install.sh#L120-L137)验证摘要。[scripts/install.sh:6–29](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/install.sh#L6-L29)及[scripts/install.sh:52–62](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/install.sh#L52-L62)查旧仓库和短平台名。[deploy/install.sh:21–41](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/install.sh#L21-L41)假定有无扩展名的裸二进制。 | 保留根安装器，删除另外两份和指向它们的说明。以 CI 生成的实际文件名做安装测试，覆盖摘要不匹配。npm 的 Linux musl 与 GitHub Release 的 GNU 是不同渠道，可以各自明确目标。 |
| Web 与容器构建 · E/F · P1 | [Dockerfile:19–32](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/Dockerfile#L19-L32)重复维护前端构建细节，[deploy/docker/Dockerfile:7–19](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/docker/Dockerfile#L7-L19)安装 wasm-pack 后只构建 Rust CLI，且运行层未显式安装[deploy/docker/Dockerfile:37–38](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/docker/Dockerfile#L37-L38)探活所需的 curl。测试使用第三个[tests/docker/Dockerfile.test:10–28](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/tests/docker/Dockerfile.test#L10-L28)。 | 保留根 Dockerfile，将资产收集与校验统一到[scripts/build-web.ps1:1–11](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/build-web.ps1#L1-L11)委托的[scripts/build-web.cjs:67–76](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/build-web.cjs#L67-L76)。测试直接启动拟发布镜像，检查健康、首页、CSS 和 WASM。独立沙箱镜像用途不同，单独保留。 |
| Compose · A/E · P2 | [compose.yml:10–27](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/compose.yml#L10-L27)给网关注入 Redis 和 PostgreSQL URL，后者默认值又引用必填密码。两个服务却使用可选 profile。仓库 Rust 源码未检出读取 `REDIS_URL`、`DATABASE_URL` 的直接引用。另有[deploy/docker/docker-compose.yml:4–11](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/docker/docker-compose.yml#L4-L11)指向第二套镜像。 | 默认部署只保留已实际消费的服务。需要外部数据库时用独立覆盖文件及适配器测试。用只设网关必需参数的环境渲染配置并启动，验证无额外服务也能持久化会话。 |
| systemd 与 launchd · D/E · P2 | [deploy/savfox-gateway.service:8–12](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/savfox-gateway.service#L8-L12)是用户服务。[deploy/systemd/savfox-gateway.service:9–20](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/systemd/savfox-gateway.service#L9-L20)和[scripts/systemd/savfox-gateway.service:8–15](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/systemd/savfox-gateway.service#L8-L15)同为系统服务却使用不同数据目录。LaunchAgent 也有[deploy/ai.savfox.gateway.plist:5–12](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/ai.savfox.gateway.plist#L5-L12)和[deploy/launchd/com.savfox.gateway.plist:5–14](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/launchd/com.savfox.gateway.plist#L5-L14)等不同标签。 | 明确区分用户与系统实例，每类只保留一份模板并显式传参。验证安装、升级、卸载前后的实例名、端口、数据目录和日志路径。 |
| Nix · D/F · P1 | [flake.nix:19–39](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/flake.nix#L19-L39)和[deploy/nix/flake.nix:19–38](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/deploy/nix/flake.nix#L19-L38)仍写 Rust 1.98.0 与包版本 0.3.0。仓库工具链为[rust-toolchain.toml:1–3](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/rust-toolchain.toml#L1-L3)的 1.99.0，工作区版本见[Cargo.toml:11–17](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/Cargo.toml#L11-L17)。包又直接用 `pkgs.rustPlatform`，不能由开发 shell 推断实际打包编译器。 | 删除重复 flake，从工具链文件与 Cargo 清单取版本，开发和打包使用同一工具链。验证 `nix develop` 的 rustc 及 `nix build` 产物版本。 |
| Docker 验收测试 · D/F · P1 | [tests/docker/run-tests.sh:73–78](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/tests/docker/run-tests.sh#L73-L78)从同一接口读出“期望版本”，字段持续缺失也可能比较相等。[tests/docker/run-tests.sh:107–115](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/tests/docker/run-tests.sh#L107-L115)只测试无升级头的 GET 失败。 | 期望版本取构建输入，先断言字段非空和类型。新增真实 WS 升级、认证及只读 RPC 交互。故意去掉版本或破坏响应 ID 时测试应失败。 |
| CI · A/F · P1 | [.github/workflows/ci.yml:51–83](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/.github/workflows/ci.yml#L51-L83)按路径划分测试域，[scripts/check-ci-test-matrix.cjs:5–23](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/check-ci-test-matrix.cjs#L5-L23)从 YAML 文本匹配包名和参数。该检查本次通过，仍无法发现 F10 的独立编译缺失。 | 保留组合测试，增加按变更包逐个执行的默认特性编译。把目标包、可选特性和平台做成可执行矩阵，测试消费同一份数据。用缺少直接依赖特性的样例验证门禁会失败。 |
| 文档构建 · E/F · P1 | [scripts/docs-build.sh:40–89](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/docs-build.sh#L40-L89)构建时覆盖已跟踪的[docs/en/SUMMARY.md:1–28](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/docs/en/SUMMARY.md#L1-L28)。静态比较去重后的 Markdown 目标，当前目录有 61 项，脚本模板仅 22 项，会漏掉 39 项。链接检查[scripts/docs-link-audit.sh:6–16](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/scripts/docs-link-audit.sh#L6-L16)只扫描英文且跳过锚点。 | 删除内嵌目录模板，以各语言已有目录为准。对英中分别检查文件、锚点和构建前后差异。构建不得改动已跟踪的导航文件。 |

<a id="plan"></a>

## 5. 精简顺序与验收

### 5.1 哪些可以删，哪些必须先迁移

| 时机 | 减少的具体实现 | 剩下的责任边界 | 合并前应证明 |
|---|---|---|---|
| 可以独立做 | 补丁的无效路径收集、Ollama 重复布尔项、文档脚本的内嵌目录、Node 的两份平台映射 | 预检计划、一次明确判断、已跟踪的目录、现有平台表各自唯一 | 覆盖相同行为，文档构建不修改源文件，平台矩阵无多余目标 |
| 先锁定账户语义 | 4 个旧模型写方法和网关自写文件、恒空模型恢复 API | 账户快照交由一个存储实现，默认选择由配置层负责 | 账户往返、损坏输入和导入过程中断都可解释，已有数据先做可恢复备份 |
| 先确定产品范围 | 2 条提示词式工具调用路径，3 个原生端不可用的入口，2 份过期安装脚本 | 可证实的工具调用或普通 Agent 委托，真实可打开的客户端，根安装器 | 全仓调用点检索和对应示例更新完成。若保留原生端，须有平台构建和握手测试 |
| 先迁移读者 | 旧事件并行派发、回放自行生成 ID、Core 内另一套 embedding 实现 | 一次提交的轮次状态、一个检索实现 | 实时与回放等价，正文和工具结果不丢。Core embedding 目录共 906 行，含测试，先迁移有价值的测试再删 |
| 先移动依赖 | common 的混合再导出、utils 的测试工具、只转发调用的阻塞函数、占位分发包 | 入口拥有表现层，测试包拥有夹具，底层只保留稳定基础类型 | 对比前后普通依赖图与独立构建。不要用新增一个更大的公共包抵消删减 |

**有意保留的差异。** 不合并 Linux 与 Windows 的平台执行逻辑。CLI 人类可读输出和 JSONL 共享终态语义，保留不同编码器。网关的渠道运行上下文与 Core 的推理历史生命周期不同，二者共享稳定 ID 和提交结果即可。保留 F02 的数据库版本判断、F06 的子进程清理、F11 的流式 Top K、F14 的安装恢复日志。

### 5.2 推荐落地批次

1. **先把已复现的问题写成回归测试。** 把 F03、F06、F08、F10 的最小样例放到对应包中。为 F01、F02 增加真实 RPC 失败回执和重开存储用例。先获得能失败的测试，再改写入与完成条件。F10 可以独立合并。
2. **处理数据所有权。** 先迁移模型账户写入和会话路由，再将相同的提交规则用于 Cron 和技能发布。逐类迁移，禁止引入通用“任意 JSON 保存器”去替代各自的事务要求。表结构变更前验证旧数据中的重复活动路由，冲突项显式处理。
3. **统一执行生命周期。** 以调用 ID 或运行 ID 关联接受、执行、完成和取消。先处理 MCP/CDP 断连与 Web 乱序，再为事件流加入字节预算。记录等待者数量、队列积压、写入冲突和取消回收时间，避免采集消息正文。
4. **用真实扩展任务检验架构。** 新增一个测试渠道、一种本地模型服务商及一个只读 RPC。理想结果分别是只增加适配器及声明、无需加载引擎即可构造客户端、增加方法同时产生调用类型及契约测试。若仍要改多个全局 match，继续收回分散决策。
5. **最后减少包和交付入口。** 切断 F12 所列反向依赖后再合并小包。以客户实际安装的二进制、容器和 Web 资源做验收。禁止将删行数作为唯一目标，跟踪同一数据的写入口数量、变更触及的模块数、单包独立编译结果和故障场景的恢复结果。

<a id="checks"></a>

## 6. 验证记录与限制

### 6.1 本次实际执行

| 检查 | 结果 | 证明范围 |
|---|---|---|
| Cargo metadata、Git 跟踪文件统计、直接及传递依赖清点 | 48 个成员，逐包表与清单一一对应 | 依赖声明和源码范围，不代表所有特性同时生效 |
| 两组 Rust 库测试，命令见下 | 79 + 88 = **167 通过**，其中 ansi-escape 本次为 0 项 | 仅所列 10 个包的库测试，不含全量集成测试 |
| memory 独立默认特性 | **编译失败**，SQLx 0.9.1 的 migrate 未启用 | E0432 位于 storage.rs 第 7 行，E0599 位于第 25、29 行 |
| memory 命令行临时开启 `sqlx/migrate` | **11 通过** | 特性对照试验，未变更 Cargo.toml 或锁文件 |
| Node v24.18.0 的 7 个测试文件及 CI 矩阵脚本 | **43 通过、2 跳过、0 失败**，矩阵脚本通过 | Windows 本机缺少 zsh、fish，跳过对应 PATH 测试 |
| 补丁 CLI 探针、CDP 本地模拟服务、历史构造函数 | 分别复现部分写入、断连未完成、无终态却显示成功 | 使用当前源码构建的可执行文件和库，独立临时目录、环回地址，无外部业务数据 |
| 两组 SQLite 语句、文档目录比较 | 重复路由插入、旧版本被拒、LIKE 通配符行为、目录少 39 项 | 只验证 SQL 和文本差异，未对完整在线请求做并发压测 |

```powershell
cargo metadata --locked --offline --format-version 1 --no-deps
cargo test --locked --offline -p savfox-async-utils -p savfox-ansi-escape -p savfox-apply-patch -p savfox-file-search -p savfox-http-client --lib --quiet
cargo test --locked -p savfox-gateway-shared -p savfox-browser-automation -p savfox-skill-registry -p savfox-model -p savfox-app-server-protocol --lib --no-fail-fast --quiet
cargo test --locked --offline -p savfox-memory --lib --quiet
cargo test --locked -p savfox-memory --features sqlx/migrate --lib --quiet
cargo tree --locked -p savfox-memory -e features -i sqlx
cargo tree --locked -p savfox-memory -p savfox-state -e features -i sqlx
node scripts/check-ci-test-matrix.cjs
node --test scripts/ui-sources.test.cjs scripts/install.test.cjs scripts/verify-web-bundle.test.cjs scripts/check-ci-test-matrix.test.cjs scripts/gateway-browser-response.test.cjs scripts/cargo-target.test.cjs scripts/release-packaging.test.cjs
```

离线命令要求本机已有锁定依赖。本次初次离线解析缺少 Arkret 的 Git 修订，联网按锁文件补齐后再执行。该环境问题与 F10 的特性缺失分开记录。

### 6.2 可重复的最小实验

- **F02 会话。** 在内存 SQLite 执行[gateway-server/runtime/session/store:619](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L619)建表语句和[gateway-server/runtime/session/store:693](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/gateway-server/src/runtime/session/store.rs#L693)写入语句。依次写入两个不同 ID 的 JSON，均有 `routingId="same"`、`version=1`、`lifecycleGeneration="g"`，预期旧版本参数为空。随后对第一个 ID 连续两次以预期版本 1、生命周期 g 写版本 2。四次受影响行数为 `1, 1, 1, 0`，相同路由共两行。这里使用简化 JSON，只验证数据库约束。RPC 是否误报依据 F02 的调用链。
- **F03 补丁。** Windows 下按名称过滤[crates/apply-patch/tests/suite/tool.rs:244–258](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/apply-patch/tests/suite/tool.rs#L244-L258)实际运行 0 项，未将其计作通过。改在空临时目录以该测试的补丁字符串作为唯一参数调用 `target/debug/apply_patch.exe`。检查退出码、标准输出及 `created.txt` 内容，结果见 F03。
- **F06 CDP。** 本机临时 WebSocket 服务接受连接，读到一条 `Browser.getVersion` 请求后直接关闭，不发业务响应。客户端保持存活，在 `send_request` 外套两秒超时。已观测到服务发出 Close，调用结果为外层 `Err(Elapsed(()))`，并未及时返回连接错误。
- **F08 回放。** 调用[app-server-protocol/protocol/session_history:14–20](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/app-server-protocol/src/protocol/session_history.rs#L14-L20)，传入只含 `UserMessageEvent` 的切片，消息为 hi、图片为 None、其余列表为空。检查首轮 ID 与状态，实际为 `turn-1` 和 `Completed`。
- **F11 检索。** 按顺序插入 `alpha extra beta`、`alpha beta`、`alpha_beta`、`unrelated`，执行[memory/storage:313–318](https://github.com/savfox-ai/savfox/blob/2f5a693885e3ebe2e826ce08d6fa9cbc60c5a364/crates/memory/src/storage.rs#L313-L318)中的查询，限制 10 条，分别绑定首尾加百分号的查询串。命中数依次为 1、2、4，对应 F11 中的三个查询。

**边界。** 未执行全工作区测试、全特性 Clippy、真实网关端到端并发、原生应用构建、浏览器 WASM 构建、容器或 Nix 部署。本次未连接真实模型账户、外部渠道或用户会话库。涉及资源增长、平台行为、重启恢复及时序的推断需按所列验收用例实测。报告中的目标结构和删减批次均为建议，尚未实施。
