# 协议所有权

Savfox 当前有三层协议承载，它们相关但不能混用。

## 所有权表

| Crate | 负责 | 不应负责 |
| ----- | ---- | -------- |
| `savfox-protocol` | 多个 native surface 共享的领域模型；tool/user-input/config/session 基元 | editor 专有 JSON-RPC 包装；browser 专有 view model |
| `savfox-app-server-protocol` | app-server JSON-RPC request/notification 以及 TS/schema 导出面 | 通用运行时业务逻辑；gateway browser 模型 |
| `savfox-server-protocol` | Server、CLI 和 UI 共用的 HTTP、WebSocket 握手和 JSON-RPC 消息 | TUI/editor 专有契约；core-only 内部模型 |

## 决策规则

### 放进 `savfox-protocol` 的情况

- 多个 native surface 需要同一个领域概念
- 该类型表达的是共享 agent/runtime 语义
- 数据应尽量保持 transport-neutral

### 放进 `savfox-app-server-protocol` 的情况

- 类型因为 app-server 与 IDE/editor 的 JSON-RPC 协议而存在
- 导出 tooling 必须包含它
- 它带有 app-server 的版本化约束

### 放进 `savfox-server-protocol` 的情况

- Server 和 UI 或 CLI 直接交换的数据
- 它特定于 gateway 的 REST/WebSocket 或 web UI 行为
- wasm/native serde 兼容性是主要诉求

## 会话记录中的 token 用量

收到服务商新报告的用量时，`token_count` 事件会记录 `usage_attribution.model_provider_id` 和 `usage_attribution.request_model`，分别表示配置中的服务商标识和请求发送的模型名。按模型汇总时只计入该事件的 `info.last_token_usage`。会话累计值可能跨模型，旧记录、速率限制通知和本地估算快照可以省略 `usage_attribution`。

## 文件搜索的匹配位置

app-server 的 `FuzzyFileSearchResult.indices` 是相对于 `path` 的可选位置数组，按升序排列，从零开始，以扩展字素簇为单位。例如，路径 `e\u0301x` 以 e 和组合重音组成的 é 开头，其中 x 的位置为 1。

## 交互回复

对每条审批或提问，使用该请求的事件 ID 回复。消息中的轮次 ID 用于归类展示。请求在撤销或回复后失效。即使已获得会话级批准，命令在沙箱外重试时仍需重新明确授权。单独的 + 或 - 仅适用于没有歧义的首次审批。
