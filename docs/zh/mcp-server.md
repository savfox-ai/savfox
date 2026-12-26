# MCP 服务器

Savfox 可以作为 [MCP（模型上下文协议）](https://modelcontextprotocol.io/) 服务器运行，将自身能力作为工具暴露给其他 AI 智能体和应用使用。

## HTTP 服务恢复

初始化或工具发现遇到 HTTP 408、429、500、502、503 或 504 时，后续轮次可重试启动。连续失败会逐步延长等待，并遵守更长的 Retry-After 时间。认证或配置错误需先修复。恢复过程不会重放工具调用。

## 什么是 MCP？

模型上下文协议（Model Context Protocol）是一个开放标准，用于将 AI 模型连接到外部工具和数据源。将 Savfox 作为 MCP 服务器运行后，你可以将其集成到任何兼容 MCP 的客户端中（Claude Desktop、其他 AI IDE、自定义智能体等）。

## 运行 MCP 服务器

```bash
savfox mcp-server
```

这会启动一个通过 stdio 使用 JSON-RPC 2.0 通信的 MCP 服务器。服务器从 stdin 读取请求，将响应写入 stdout。

Savfox 作为 MCP 服务器或连接外部 MCP 服务器时，继续使用 `initialize` 和 `notifications/initialized` 初始化流程。升级 MCP SDK 不会启用 2026 年的免握手协议或 `server/discover`；SDK 默认请求该协议时，会限制为仍支持初始化流程的最新版本。

## 配置 MCP 客户端

要在 MCP 客户端中使用 Savfox 作为工具，需要将其添加到客户端的 MCP 服务器配置中。

### 示例：Claude Desktop

在 Claude Desktop 配置文件（`claude_desktop_config.json`）中：

```json
{
  "mcpServers": {
    "savfox": {
      "command": "savfox",
      "args": ["mcp-server"]
    }
  }
}
```

### 示例：通用 MCP 客户端

任何支持 stdio 传输的 MCP 客户端都可以连接到 Savfox：

```json
{
  "command": "savfox",
  "args": ["mcp-server"],
  "transport": "stdio"
}
```

Savfox 启动时会读取外部 MCP 服务的全部工具列表分页，各页共用一次发现超时。设置 `RUST_LOG=savfox_core::mcp_connection_manager=debug` 可查看每个服务传输连接、初始化和工具发现的耗时、结果，以及成功发现的工具数量。

列出资源或资源模板时，每个服务器的所有分页共用一次工具超时。返回重复游标的服务器会从该次结果中略过，其他服务器仍可返回资源。

## 管理 MCP 服务器

Savfox 也可以作为 MCP **客户端**，连接到其他 MCP 服务器来扩展自身的工具能力。

### 在 config.toml 中配置 MCP 服务器

```toml
[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]

[mcp.servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "ghp_..." }
```

### 通过 CLI 管理

```bash
savfox mcp          # 管理 MCP 服务器配置
```

## 协议

MCP 服务器实现标准 MCP 协议：

- **传输方式**：stdio（stdin/stdout）
- **数据格式**：JSON-RPC 2.0
- **能力**：工具列表、工具调用、流式结果

当被外部智能体作为工具调用时，Savfox 可以：
- 执行代码分析和修改
- 在沙箱环境中运行命令
- 应用补丁和 diff
- 搜索和导航代码库

## 审批处理

当 MCP 服务器需要执行可能存在风险的操作时，它会遵循已配置的审批策略。调用方 MCP 客户端会收到审批请求，可以通过程序化方式响应或提示用户确认。

命令与补丁审批最多等待 5 分钟。客户端返回错误、响应格式无效、请求被取消、连接关闭或等待超时时，服务器按拒绝处理。迟到的响应不会改变决定。
