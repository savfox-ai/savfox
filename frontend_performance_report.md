# 前端性能检查待办

## 会话切换与消息渲染

- 在 [聊天工作台](crates/gateway-web/src/chat/view.rs) 切换会话时，测量重复的目录查询和页面重建。复用目录数据前，验证旧会话的请求、流式更新和草稿不会写入新会话。
- 在 [消息列表](crates/gateway-web/src/chat/view/workspace.rs) 和 [Markdown 渲染器](crates/gateway-web/src/components/semantic_markdown.rs) 评估复用未变的内容块。用长回复、未闭合围栏和跨段引用测试，确保最终结果与全文解析一致。定稿消息缓存需限制内存并随会话释放。
- 对比原生会话和终端会话的附件、智能体选择、审批、工具事件和取消行为。用实际请求验证图片能否到达模型。统计每次增量的事件数量和字节数，再决定是否合并重复事件。

## 数据查询与推送

- [概览页](crates/gateway-web/src/pages/overview.rs) 的 `uptime_ms`、`tick_interval_ms` 和 `cron_enabled` 仍需核对数据来源。区分无法获取的值与服务未启用的状态。
- 核对 [用量页](crates/gateway-web/src/pages/usage.rs) 的 `daily_distribution` 数据来源，评估合并 `usage.status` 和 `usage.cost` 的重复会话查询。
- 核对审批记录的 `ask` 与 `reason`、审批通知的事件名，以及客户端空闲连接的保活需要。
- 评估将网关消息和查询结果统一为共享类型，包括 [节点和配对模型](crates/gateway-shared/src/nodes.rs)，并在通用查询接口中减少重复反序列化。
- [全局审批通知](crates/gateway-web/src/components/approvals.rs) 与 [审批页](crates/gateway-web/src/pages/approvals.rs) 都会查询 `exec.approvals.get`。评估按登录凭据共享待审批列表，验证断线重连、审批完成和切换账户后的同步。
- 评估用完成通知减少 [登录页](crates/gateway-web/src/pages/models/login.rs) 的轮询，保留断线和超时后的状态核对。
- 在 [日志页](crates/gateway-web/src/pages/logs.rs) 测量大列表的节点数量和滚动耗时。评估按需订阅日志时，验证离页退订、重连去重和缓冲区上限。

## 构建与交付

### 静态资源指纹与预压缩

- 在 [构建脚本](scripts/build-web.cjs) 中评估合并 CSS、按内容生成文件名及 Brotli 预压缩。同步更新 HTML 和 JS 加载器引用，验证旧标签页在发布后的行为。
- 仅对含内容指纹的 URL 设置长期 immutable 缓存。按 Accept-Encoding 协商压缩版本，设置 Vary 和 Content-Encoding，确保不同编码的强验证器不同。

### 评估 WASM 发布构建参数

在相同工具链和依赖下，对比 [现有发布构建](scripts/build-web.cjs) 与单独的 WASM profile。分别评估 LTO、较少的 codegen units、体积优化等级及可选 wasm-opt 的影响。记录未压缩字节数、传输字节数、启动时间和构建耗时，再决定是否采用。保留开发环境的快速增量构建。
