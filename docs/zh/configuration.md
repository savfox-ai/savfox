# 配置

Savfox 使用分层配置系统，支持配置档案、命令行覆盖和特性标志。

## 流式请求

HTTP 模型流的每次尝试中，上传请求、等待响应头和读取错误正文共用一次 `stream_idle_timeout_ms` 时限。收到成功响应头后，该时限仅约束事件间的空闲时间。持续返回事件的流可以运行更久。

## 配置文件位置

```
~/.savfox/config.toml
```

Windows 上：`%USERPROFILE%\.savfox\config.toml`

## MCP 工具输出

设置 `features.mcp_mixed_output = true` 后，Savfox 会先发送 MCP 返回的结构化 JSON，再按顺序发送补充内容。成功时会跳过重复的纯 JSON 文本。仅支持文本的模型不会收到附带的图片块。该选项默认关闭，补充内容会占用上下文。

## 配置区块

### 认证

```toml
[auth]
provider = "openai"        # 或 "chatgpt"、"ollama"、"lmstudio" 等
api_key = "sk-..."         # API 密钥（使用密钥认证时）
```

对于 ChatGPT 托管认证（推荐），使用 `savfox login` 而非手动设置 API 密钥。

### 模型选择

多个供应商账号提供同名模型时，Savfox 按当前选中的账号选择默认模型并读取能力声明。刷新一个供应商的模型目录会保留其他账号已导入的目录。

模型接口返回 HTTP 429 时，传输层在本地退避时间和有效的 `Retry-After` 等待时间均结束后重试。每轮 HTTP 重试累计最多等待 60 秒，包括本地退避。流式响应和上下文压缩各自的重连循环也有独立的 60 秒等待上限。若下次等待会超出剩余额度，当前循环立即返回原始错误。请求执行时间不计入等待额度。已建立的 WebSocket 流返回的等待提示同样适用于下一次转用 HTTP 的请求。取消回合会中断流式响应或压缩的重试等待。

```toml
[model]
provider_id = "openai"
model = "gpt-4o"
```

### 子代理 token 预算

在同一根会话中，子代理工具可以向已创建的子代理发送输入，也可以中断、等待和关闭它们。其他根会话创建的子代理会显示为不可用。

设置 `agents.max_reported_tokens` 可以限制一个运行中父会话内的子代理工作。例如，设为 `50000` 后，所有子代理的 provider 累计上报 50,000 个 token 时，系统会阻止创建新子代理、发起新的子代理模型请求以及启动排队中的子代理工具。已启动的工具可以完成，子代理仍可等待结果或关闭代理。父会话仍可继续，已完成的结果仍然可用。设为零会禁止创建子代理，默认不限额。

已发出的并发请求可能使总量超过阈值。计数只包含已完成响应中 provider 上报的总 token，估算值、缺少用量的响应以及父会话的请求均不计入。新建或恢复父会话时重新计数。

### 沙箱策略

```toml
[sandbox]
mode = "workspace-write"   # "read-only"、"workspace-write"、"full-access"
```

### 网关服务器

```toml
[gateway]
port = 18881
host = "127.0.0.1"
token = "my-secret-token"  # 省略则自动生成
```

### 聊天桥接

```toml
[gateway.bridges.discord]
enabled = true
bot_token = "..."

[gateway.bridges.telegram]
enabled = true
bot_token = "..."

[gateway.bridges.slack]
enabled = true
bot_token = "..."
signing_secret = "..."
```

### MCP 服务器

```toml
[mcp.servers.my-server]
command = "node"
args = ["server.js"]
```

`startup_timeout_sec` 默认是 30 秒，握手和首次获取工具列表的所有分页共用这段时间。后续工具调用单独使用 `tool_timeout_sec`。

### Skills

```toml
[skills]
enabled = true
# paths = ["./custom-skills/"]
```

### Shell 偏好

```toml
[shell]
# 终端/Shell 偏好设置
```

### Git 集成

```toml
[git]
# Git 相关设置
```

## 发现时限

项目指令发现和读取共用十秒。超时会停止会话初始化并提示工作目录。可选技能每个根目录最多等待六十秒，含排队时间。超时的目录本次跳过，下一次查询会重试。无法及时确定技能策略时，本次不加载技能。

## 命令行覆盖

使用 `-c` 从命令行覆盖任意配置值：

```bash
savfox -c model.model=gpt-4o exec "你好"
savfox -c sandbox.mode=read-only exec "读取这个文件"
savfox -c gateway.port=9090 gateway
```

可以叠加多个覆盖：

```bash
savfox -c model.model=gpt-4o -c sandbox.mode=full-access exec "执行操作"
```

## 特性标志

特性标志控制实验性和开发中功能的访问权限。

### 阶段

- **under-development** — 尚未准备好供一般使用
- **experimental** — 可用但可能变化
- **stable** — 生产就绪
- **deprecated** — 将在未来版本中移除

### 管理特性标志

通过 CLI：

```bash
savfox features              # 列出所有标志及其状态
savfox features enable <F>   # 启用特性
savfox features disable <F>  # 禁用特性
```

或通过命令行选项：

```bash
savfox --enable my-feature exec "使用新特性"
savfox --disable some-feature exec "不使用该特性"
```

## 配置优先级

配置按以下顺序解析（后者覆盖前者）：

1. **系统默认** — 内置默认值
2. **用户配置** — `~/.savfox/config.toml`
3. **工作区配置** — 项目级 `.savfox/config.toml`
4. **配置档案** — 命名档案覆盖
5. **命令行覆盖** — `-c key=value` 选项
6. **云端要求** — 企业/托管设置（如适用）

## WebSocket 恢复

WebSocket 故障后，本次采样继续使用 HTTP。等待五分钟或服务端 Retry-After 指定的更长时间后，允许一个后续请求试连。收到 HTTP 426 后，本会话停止试连。

## JSON Schema

导出配置的 JSON Schema 供编辑器集成：

```bash
savfox app-server generate-json-schema -o ./schema
```

这会生成一个 JSON Schema 文件，编辑器可以用它来提供 `config.toml` 的自动补全和验证。

## 本地会话隐私

在 Unix 上，会话记录器以 `0700` 权限新建会话目录，以 `0600` 权限新建对话日志和会话名称索引。更严格的 umask 可以进一步限制权限。打开或恢复会话时，已有目录和文件的权限保持不变。
