# Savfox Server

独立发行包 `savfox-server-<版本>-<平台>` 包含内嵌 UI 的服务程序。也可以运行 `savfox server`。配置写入 `[server]` 节。服务令牌使用 `SAVFOX_SERVER_TOKEN`，支持远程地址的 CLI 命令可用 `SAVFOX_SERVER_URL`。显式命令行参数优先。


默认网关和 CLI 包含 Arkret。无头部署可以执行
`cargo build --locked -p savfox-server --bin savfox-server`，随后用
`savfox-server --host 127.0.0.1 --port 18881` 启动。参数、启动流程和沙箱初始化与
`savfox server` 一致。网关在本地审计日志中记录 Bearer 鉴权结果，成功时只记录令牌标签，不写入凭据。
轮转的日志保留在本地。受管策略冲突会阻止执行。

仅启用 Arkret 渠道时执行
`cargo build --locked -p savfox-server --bin savfox-server --no-default-features --features arkret`。
默认构建包含 `external-channels`。关闭此特性会移除 Discord、Telegram、钉钉、飞书和 Matrix 的 SDK，
停用外部渠道监听、Webhook 和发送入口，已有配置保留在磁盘上。

受保护的 HTTP 请求会等待审计批次同步到磁盘。写入失败时，已通过鉴权的请求返回 HTTP 503。
正常关闭会等待已入队记录落盘。共享 Arkret 对话按请求隔离执行记录，引用历史前重新核对可见流和已接纳原件。
流不完整或读取时发生变化，本轮省略历史引用。

网关服务器提供 HTTP/WebSocket 远程访问能力，支持 Web 客户端、聊天平台集成和多设备使用。

模型发现凭据、provider 管理权限、WebChat 认证引导与账户文件名校验，见
[网关凭据边界](gateway/credential-boundaries.md)。

Web 控件复用 Sapid 的按钮、选择框、折叠面板、菜单、表单、文件选择与确认对话框；
应用辅助函数只适配状态、本地化和样式。侧栏使用 Sapid 的 Burger，展开和收起标签
随界面语言更新。下拉箭头和选中标记由 Sapid 绘制，悬停样式
保持控件位置不变。确认对话框默认聚焦“取消”，离开页面会取消尚未处理的确认。
技能 ZIP 上传使用 Sapid 文件选择器，保留 50 MiB 限制。

Gateway 可识别 ZIP 顶层的技能目录，也可以识别统一放在 `skills/` 下的多个技能。每个技能解包完成后才替换旧版本；某个技能解包失败时，它的旧版本会保留，其他完整的技能仍可安装。

如果进程在 ZIP 替换期间中断，下次 ZIP 安装或上传冲突检查会恢复尚未替换完成的旧技能。已发布成功的新版本会保留。

发送聊天消息时才读取选中的图片。技能选择器每次导入一个 ZIP，导入结束后可以再次选择。
Sapid 有限图标集合未覆盖的应用图标继续使用 SVG 资源。Markdown 代码块在 Sapid
支持的大小范围内使用其组件，超出限制时以 Glory 代码文本保留完整内容。

Web 聊天区使用 Glory 的动态高度虚拟列表，仅挂载可见消息及少量预加载行。
流式正文和推理按 32 毫秒间隔合并，仅更新当前回复对应的字段；完成、失败或取消时
会写入尚未显示的片段。停留在底部附近时跟随新输出，向上滚动阅读历史时保持阅读位置。
虚拟化作用于已加载消息；打开会话仍请求最近 200 条，服务端目前仍读取完整 rollout
后再截取返回范围。

运行 `./scripts/build-web.ps1` 后，可使用
`node scripts/check-web.cjs --chat-performance` 复检 2,000 条消息下的节点数量、
阅读位置、流式结束完整性、移动端尺寸切换和清空视图。

Web 首页 `/` 默认进入对话，没有已接入模型时提供连接入口；运维概览位于 `/overview`。
桌面对话默认使用导航图标栏，
会话列表可收起；手机端在会话列表和对话之间切换。输入框随正文增高。推理显示、终端
和检查点工具使用 Sapid 抽屉，关闭时停止轮询并保留输入草稿。“清空当前视图”仅清除
已显示的消息，不删除保存的历史。顶栏连接标记仅表示网关连接状态。

`/models/connect-provider` 每次仅展示一种认证方式。验证并发现模型后，选择导入的模型
及默认模型，保存后直接进入使用该模型的新会话。修改凭据会使发现结果及尚未返回的
旧请求失效；不支持发现的接口可明确选择手动输入模型 ID。保存同时更新全局默认模型，
模型 ID 的命名空间完整保留。手机导航也复用 Sapid 抽屉。配置页的次要操作收纳在“更多操作”中，手机端使用分类
选择器和底部保存栏。

浏览器管理权限、私有会话所有权、置顶与归档持久化，以及出站响应大小限制，见
[网关访问权限与下载限制](gateway/access-and-download-limits.md)。

安装器使用完整相对名称列出软件包，例如 `github.com/org/repo`。命名空间目录不能作为软件包卸载。随包提供的技能归所在软件包管理，除非它们有独立的安装清单。嵌套的 SKILL.md 文件归父技能管理，独立注册的子包除外。安装器跳过旧的 skills/registry 检出目录以及清单无法读取或与安装路径不符的软件包。

## 启动网关

```bash
savfox server
savfox server --port 8080
savfox server --port 8080 --token my-secret-token
savfox server --host 0.0.0.0 --port 443 --tls-cert cert.pem --tls-key key.pem
```

**服务器选项：**

| 选项 | 默认值 | 说明 |
|------|--------|------|
| `--host <ADDR>` | `127.0.0.1` | 绑定地址 |
| `--port <PORT>` | `18881` | 监听端口 |
| `--token <TOKEN>` | `SAVFOX_SERVER_TOKEN` | 命令行优先于环境变量，之后读取网关配置。两份 Compose 文件均要求提供非空的 `SAVFOX_TOKEN` 并将其映射到容器内的 `SAVFOX_SERVER_TOKEN`。 |
| `--tls-cert <PATH>` | — | HTTPS/WSS 所需的 TLS 证书 |
| `--tls-key <PATH>` | — | TLS 私钥 |

如果命令行、环境变量和配置均未提供令牌，网关会复用 `<savfox-home>/gateway/token` 中格式有效的令牌。
首次启动或该文件无效时才会生成并持久化新令牌。启动输出只显示令牌指纹和令牌文件路径。

## 认证

所有 API 和 WebSocket 请求都需要 Bearer 令牌：

```
Authorization: Bearer <token>
```

令牌支持三种权限范围：
- **Operator** — 完全访问所有 API 和智能体执行
- **Viewer** — 只读访问状态、会话和日志
- **Chat** — 仅收发聊天消息

验证令牌：

```bash
curl -X POST http://localhost:18881/api/token/validate \
  -H "Authorization: Bearer <token>"
```

## REST API 端点

| 路径 | 方法 | 说明 |
|------|------|------|
| `/health` | GET | 健康检查 |
| `/api/status` | GET | 服务器状态信息 |
| `/api/config` | GET | 当前配置 |
| `/api/config/patch` | POST | 修补配置 |
| `/api/config/apply` | POST | 应用配置变更 |
| `/api/message` | POST | 向智能体发送消息 |
| `/api/sessions` | GET | 列出会话 |
| `/api/sessions/<id>/history` | GET | 会话对话历史 |
| `/api/restart` | POST | 重启服务器 |
| `/api/agent` | POST | 调用智能体 |
| `/api/agent/wait` | POST | 调用智能体并等待完成 |
| `/api/exec/approval/*` | GET/POST | 执行审批管理 |
| `/v1/chat/completions` | POST | OpenAI 兼容的 Chat API |
| `/v1/responses` | POST | OpenResponses API |

### 聊天流式响应限制

聊天补全流最多缓存 64 个数据帧，每帧不超过 16 KiB，另有两个独立终态帧。
文本和推理增量按 UTF-8 字符边界分片；单次传入的增量超过 1 MiB 时会拒绝。
客户端断开或耗尽输出缓存后，网关取消该请求的 core 调用，清理其审批注册并关闭
本次调用专用的 core 会话，不会中断其它并发轮次。调用方的逻辑会话 ID 和持久化历史会保留。

仍连接的客户端会收到 SSE `error` 对象，包含 `type: "stream_error"` 和具体错误码
（例如 `slow_consumer`），随后收到 `[DONE]`。失败时不会返回表示成功的 `finish_reason: "stop"`。

终端代理继续遵循其配置的进程和会话生命周期：HTTP 断开只停止响应投递，不会终止持久化
托管终端。其输出使用相同的有界 SSE 缓存和明确失败终态。停止终端执行请使用终端或 WebSocket 控制接口。

## WebSocket JSON-RPC

连接 WebSocket 端点进行实时双向通信：

```
ws://localhost:18881/ws
```

认证后的业务请求只使用 JSON-RPC 2.0，`jsonrpc` 必须为 `"2.0"`。请求示例：

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "status",
  "params": {}
}
```

主要方法组：
- **Agent** — `agent`、`agent.identity`、`agent.wait`
- **Chat** — `chat.send`、`chat.history`、`chat.abort`
- **Sessions** — `sessions.list`、`sessions.preview`、`sessions.patch`、`sessions.reset`、`sessions.delete`
- **Config** — `config.get`、`config.set`、`config.apply`、`config.patch`
- **Cron** — `cron.list`、`cron.add`、`cron.update`、`cron.remove`、`cron.run`、`cron.runs`

  变更落盘后立即唤醒调度器，最多并发运行 4 个定时任务。启动前复查任务是否仍存在、启用、到期且定义未变。手动触发与定时触发共用同一任务的互斥保护。关停会取消尚未完成的调度工作，已经产生的外部效果无法撤回。

  Core 的实验性 `cron` 工具只做时间预览。传入 `{"schedule":"0 0 9 * * *"}` 最多返回 5 个 UTC 时间。工具拒绝增删字段和命令字符串。管理任务请使用网关 RPC 或 `savfox cron`。
- **Models** — `models.list`
- **System** — `connect`、`health`、`status`、`wake`、`send`

### 分批搜索会话历史

给 `chat.history` 传入 `search` 可按可见消息文本做不区分大小写的子串匹配。沿用会话权限和渠道过滤。省略 `search` 时返回原有历史格式。

`{"session_id":"s1","limit":20,"search":{"query_id":"q1","text":"构建失败"}}`

响应回传 `query_id`。把 `next_before_index` 传给下一次的 `search.before_index` 即可向前翻页。单页为空也可继续，直到游标为 null。每页最多检查 256 条候选，读取量达到 1 MiB 时读完当前记录即停止，也会在达到匹配条数上限后停止。`limit` 可取 1 至 128。首次建索引可能读取整个文件。页内按时间正序排列。取消时停止翻页并忽略旧查询 ID 的迟到响应。若会话历史已改写，请重新查询。

## 管理子命令

### 状态

```bash
savfox server status
```

### 日志

```bash
savfox server logs              # 查看最近日志
savfox server logs --follow     # 实时跟踪日志
savfox server logs --lines 100  # 最近 100 行
```

### 模型

```bash
savfox server models
```

### 审批

```bash
savfox server approvals list
savfox server approvals approve <ID>
savfox server approvals deny <ID> --reason "不安全"
```

### 设备

```bash
savfox server devices list
savfox server devices pair --name "我的手机"
savfox server devices revoke <ID>
```

### 通道

管理聊天桥接通道集成：

```bash
savfox server channels
```

渠道配置 RPC 使用不可变的实例 ID，例如 `matrix-support`。调用 `channels.config.save` 时，`channel` 传平台，`id` 传完整实例 ID，新建也一样。调用 `channels.config.get`、`channels.config.delete` 和 `channels.arkret.unbind` 时，`channel` 传完整实例 ID。用 `channels.config.list` 查看实例，不能仅凭平台名选中配置。`channels/` 目录的文件必须命名为 `<id>.json`，且与文件内的小写 ID 一致。升级前请先核对并更正不匹配的文件名。

`channels.status` 的 `channels` 返回平台概览，`instances` 按实例 ID 返回健康状态。面板只统计已保存实例。错误字段统一为 `last_error`，缺失、空值或仅含空白的内容均不计错。指标使用下划线命名，`last_message_time` 和 `last_event_time` 是毫秒级 Unix 时间戳，`connection_uptime_ms` 是毫秒时长。

`channels.list` 列出全部平台，分别用 `configurable`、`receive`、`send`、`probe`、`listener` 表示可配置、接收、发送、探测和常驻监听能力。`endpoint` 非空时提供 HTTP 入站地址。配置 Webhook 不代表监听器已运行。没有探测能力时，`channels.test` 只检查配置。调用 `channels.login` 和 `channels.logout` 必须传已保存的 `id`，且该实例的 `runtime_capability` 必须为 `persistent`。保存配置后服务端会自动更新该实例的运行状态。停止监听不再清除平台凭据。

### 节点

管理多节点配置中的已连接节点：

```bash
savfox server nodes
```

## 聊天平台桥接

网关可以将对话桥接到外部聊天平台。在 `config.toml` 中配置桥接：

```toml
[server.bridges.discord]
enabled = true
bot_token = "your-discord-bot-token"

[server.bridges.telegram]
enabled = true
bot_token = "your-telegram-bot-token"
webhook_secret_token = "可选的 telegram secret token"

[server.bridges.slack]
enabled = true
bot_token = "xoxb-your-slack-bot-token"
signing_secret = "your-signing-secret"

[server.bridges.webhook]
enabled = true
secret = "通用 webhook 的 HMAC 共享密钥"
```

**支持的平台：**

| 平台 | 配置键 | 必需字段 |
|------|--------|----------|
| Discord | `bridges.discord` | `bot_token` |
| Telegram | `bridges.telegram` | `bot_token` |
| Slack | `bridges.slack` | `bot_token`、`signing_secret` |
| Matrix | `bridges.matrix` | 服务器地址、凭证 |
| Mattermost | `bridges.mattermost` | 服务器地址、令牌 |
| Google Chat | `bridges.google_chat` | 服务账号 |
| Line | `bridges.line` | 频道令牌 |
| 飞书 | `bridges.feishu` | 应用凭证 |
| IRC | `bridges.irc` | 服务器、频道、昵称 |
| Webhook | `bridges.webhook` | URL/`secret`（建议配置） |

每个桥接在聊天平台和 Savfox 智能体之间双向路由消息。

### Webhook 安全校验

当配置了对应安全字段时，网关会强制校验请求来源：

- Discord：`x-signature-ed25519` + `x-signature-timestamp`
- Slack：`x-slack-signature` + `x-slack-request-timestamp`（5 分钟防重放窗口）
- Telegram：`x-telegram-bot-api-secret-token`
- 通用 Webhook：`x-signature` 或 `x-hub-signature-256`（HMAC-SHA256）

常见失败响应：

- `401 invalid_signature`：签名或 token 不匹配
- `401 missing_signature`：缺少必要签名头
- `401 stale_signature`：Slack 时间戳超出允许窗口

## 后台服务

网关运行以下后台服务：

- **会话清理** — 每 5 分钟清除过期会话
- **定时调度器** — 执行计划任务（每 60 秒检查一次）

### 定时任务服务

通过 WebSocket API 安排定期任务：

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "cron.add",
  "params": {
    "name": "daily-report",
    "schedule": { "kind": "cron", "expression": "0 0 9 * * *" },
    "payload": { "type": "agent_turn", "message": "生成每日状态报告" }
  }
}
```

调度类型：
- `at` — 一次性执行，在指定时间触发
- `every` — 按固定间隔重复
- `cron` — 标准 cron 表达式

网关原子替换 `$SAVFOX_HOME/cron/jobs.json` 后，才会报告任务新增、更新或删除成功。
存储失败时，网关返回 JSON-RPC 错误 `-32603` 或 HTTP `500`，内存保留上次成功提交的任务。
文件加载失败时，请修复后重试。如果其他进程修改了正在使用的任务文件，请核对内容并重启网关。
重复触发正在执行的任务会返回错误（HTTP `409`）。

## 速率限制

网关内置令牌桶速率限制器以防止滥用。速率限制按令牌粒度应用，可按需配置。

对话执行事件（终端标准输出和错误输出、流式块、输入状态、错误与完成内容）仅发送给发起请求的凭据主体。其他凭据即使具有 Operator 权限也不会接收；同一凭据重新连接的客户端仍须保留 Chat 权限，Claude 原生事件保持写入权限要求。

WebSocket 握手失败时会释放预留的每 IP 连接名额，普通 HTTP 请求或无效升级请求不会永久耗尽并发连接配额。

旧版 `type: request`、`type: response`、`type: approvalResponse` 封装及专属的
app-server 分发器已经移除，不提供兼容或回退入口。这些帧会收到控制错误，不会
执行方法或处理审批。配置、登录、会话和审批统一使用 gateway 的 JSON-RPC 方法，
由同一个入口校验方法权限及会话所有权。审批使用 `exec.approval.resolve`，并提供
`request_id`、一次性 `nonce` 和 `decision`；原有审批权限及所有权校验继续适用。
认证、事件推送及 ping/pong 使用控制帧。

## 工具调用

网关已移除 `POST /tools/invoke` 和 `tools.invoke`。需要委托智能体时使用 `POST /api/agent`。智能体回复不能作为某个工具已执行的凭据。
