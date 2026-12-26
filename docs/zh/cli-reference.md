# CLI 参考

## 全局选项

以下选项适用于所有子命令：

| 选项 | 说明 |
|------|------|
| `-m, --model <MODEL>` | 指定使用的 LLM 模型 |
| `-c, --config <KEY=VALUE>` | 覆盖配置值（可重复使用） |
| `--oss` | 使用本地开源提供商（Ollama、LM Studio） |
| `--search` | 启用网络搜索模式 |
| `--sandbox <MODE>` | 沙箱策略：`read-only`、`workspace-write`、`full-access` |
| `--ask-for-approval <POLICY>` | 审批策略：`never`、`on-request`、`unless-trusted`、`on-failure` |
| `--full-auto` | 低干预模式（`--ask-for-approval on-request --sandbox workspace-write`） |
| `--yolo` | 跳过所有确认和沙箱限制（**危险**） |
| `-C, --cd <DIR>` | 设置工作目录 |
| `-i, --image <FILE>` | 附加图片（逗号分隔路径） |
| `--add-dir <DIR>` | 沙箱模式下额外可写目录 |
| `--enable <FEATURE>` | 启用特性标志（可重复使用） |
| `--disable <FEATURE>` | 禁用特性标志（可重复使用） |

## 子命令

### `plugins install`

运行 `savfox plugins install ./my-plugin/ --force` 可替换已有插件。源目录和目标目录不能重叠，本地插件只支持普通文件和目录。Savfox 逐个暂存并校验插件，再替换旧版本。如果保存锁文件失败，会尝试恢复旧版本。

### `exec`（别名：`e`）

非交互式执行任务。

```bash
savfox exec "为注册表单添加输入验证"
savfox e "解释这个函数的作用"
```

**选项：**

| 选项 | 说明 |
|------|------|
| `--json` | 以 JSONL 格式输出事件（每行一个 JSON 对象） |
| `--color <MODE>` | 颜色输出：`auto`、`always`、`never` |
| `--output-last-message <FILE>` | 将智能体最终消息保存到文件 |
| `--output-schema <FILE>` | 指定期望响应格式的 JSON Schema 文件 |

恢复会话时，exec 默认继承最后记录的工作目录、沙箱和审批策略。可通过 `--sandbox` 或 `--ask-for-approval` 显式覆盖，并继续遵守当前管理策略。历史缺失或无法可靠读取时，默认退回只读沙箱。非交互执行会立即拒绝需要人工确认的请求，诊断写入 stderr。

如果管道下游停止读取标准输出，Ctrl+C 仍会清理会话并以状态码 130 退出。正常读取时，JSONL 事件仍按顺序输出，包括中断事件。中断时，如果输出队列已满导致事件丢失，或最后的输出未在 250 毫秒内写完，程序会向标准错误报告，终态事件可能无法送达。

### `review`

非交互式代码审查。

```bash
savfox review
savfox review "重点关注安全问题"
```

### `resume`

恢复之前的交互式会话。

```bash
savfox resume              # 交互式会话选择器
savfox resume --last       # 恢复最近的会话
savfox resume <SESSION_ID> # 恢复指定会话
```

### `fork`

从之前的会话分叉，探索不同方向。

```bash
savfox fork
```

### `apply`（别名：`a`）

将智能体生成的最新 diff 应用到工作目录。

```bash
savfox apply
```

### `login` / `logout`

管理认证凭证。

```bash
savfox login       # 交互式登录流程
savfox --oss login # 本地 OSS 提供商登录
savfox logout      # 移除已存储的凭证
```

设备码登录从申请时开始计时。服务端指定的有效期和 15 分钟上限以较短者为准，打开浏览器所用的时间也计入其中。

### `gateway`

启动或管理网关服务器。

```bash
savfox gateway                          # 启动服务器
savfox gateway --port 8080 --token abc  # 自定义端口和令牌
savfox gateway status                   # 检查服务器状态
savfox gateway logs --follow            # 实时查看日志
savfox gateway models                   # 列出可用模型
```

详见 [网关服务器](gateway.md)。

**管理子命令：**

| 子命令 | 说明 |
|--------|------|
| `status` | 检查网关健康状态 |
| `logs [--follow] [--lines N]` | 查看或实时跟踪日志 |
| `models` | 列出可用的 LLM 模型 |
| `approvals {list\|approve\|deny}` | 管理执行审批 |
| `devices {list\|pair\|revoke}` | 管理设备配对 |
| `channels` | 管理聊天桥接通道 |
| `nodes` | 管理连接的节点 |

### `status`

查询需要认证的 Gateway 状态接口。Gateway 不可达、令牌被拒绝或响应数据无效时，命令会以非零状态退出。

```bash
savfox status --token "$SAVFOX_GATEWAY_TOKEN"
savfox status --format json
```

`--token` 默认读取 `SAVFOX_GATEWAY_TOKEN`（兼容回退到旧的 `SAVFOX_TOKEN`）；`--format` 支持 `table` 或 `json`。

### `mcp-server`

以 MCP（模型上下文协议）服务器模式运行 Savfox。

```bash
savfox mcp-server
```

详见 [MCP 服务器](mcp-server.md)。

### `mcp`

管理 MCP 服务器配置。

```bash
savfox mcp
```

### `app-server`

运行应用服务器（通过 stdio 的 JSON-RPC），供 IDE 扩展使用。

```bash
savfox app-server
```

**代码生成子命令：**

```bash
savfox app-server generate-ts -o ./types           # 生成 TypeScript 类型绑定
savfox app-server generate-json-schema -o ./schema  # 生成 JSON Schema
```

`generate-ts` 在输出目录的 `.savfox-typescript.json` 中记录生成文件。
更新绑定时请保留清单，以便清理已过期的导出。首次升级无清单的旧版 CLI 导出目录时，仅迁移协议目录中同时保留原生成标记和 ts-rs 文件头的绑定。
生成器在临时目录构建索引并进行格式化，跳过无关文件。
如果生成路径与手写文件冲突，生成器会停止并保留原文件。

### `sandbox`

在平台原生沙箱中运行命令。

```bash
savfox sandbox macos <command>    # macOS Seatbelt
savfox sandbox linux <command>    # Linux Landlock + seccomp
savfox sandbox windows <command>  # Windows 受限令牌
```

详见 [沙箱与安全](sandbox.md)。

### `features`

查看和管理特性标志。

```bash
savfox features              # 列出所有特性标志
savfox features enable <F>   # 启用特性
savfox features disable <F>  # 禁用特性
```

### `config`

`savfox config get gateway.port` 按点分路径读取持久化配置中的字段。
`savfox config validate` 校验配置文档，不会把网关版本和连接信息作为配置传入。

通过 WS-RPC 管理网关配置。`savfox config set gateway.port 18882` 使用合并补丁，
仅修改指定字段并保留其它配置。设置为 JSON `null` 会删除该字段。
持久化的配置修改需要重启网关才能生效。

### `cron`

使用 `savfox cron add reminder "every 5m" --message "检查进度" --enabled` 创建网关任务。
间隔格式为正整数加 `s`、`m`、`h` 或 `d`，也支持 cron 表达式。
`--payload-type` 支持 `systemEvent`（默认）和 `agentTurn`，以及对应的蛇形命名。

### `sessions`

`savfox sessions delete <ID>` 删除网关会话。
使用 `savfox sessions export <ID> --format markdown --output session.md` 导出完整的可用用户/助手对话。
支持 `json`（含元数据的历史文档）、`markdown` 和 `text`；省略 `--output` 时，
按指定格式输出到标准输出。导出复用 `chat.history`，包含全部可用消息，不受聊天视图默认最近 50 条的限制。

### `cloud`（别名：`cloud-tasks`）

**实验性功能。** 管理云端任务。

```bash
savfox cloud exec "<query>" --env <ENV_ID>  # 提交任务
savfox cloud status <TASK_ID>               # 查看任务状态
savfox cloud list                           # 列出任务
savfox cloud apply <TASK_ID>                # 本地应用 diff
savfox cloud diff <TASK_ID>                 # 查看 diff
```

### `completion`

生成 Shell 自动补全脚本。

```bash
savfox completion bash > ~/.bash_completion.d/savfox
savfox completion zsh > ~/.zfunc/_savfox
savfox completion fish > ~/.config/fish/completions/savfox.fish
savfox completion powershell > savfox.ps1
```
