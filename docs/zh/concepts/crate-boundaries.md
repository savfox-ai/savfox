# Crate 边界

这个文档说明新代码应该落在哪一层。

## 规则

### `savfox-core`

承载 transport 无关的共享 Agent 行为：
- 配置加载与编辑
- auth、session、rollout、tools、sandbox
- model/provider runtime 协调
- skills、memory、prompt 组装

不要把 gateway 专有 HTTP handler、Glory UI state 或 editor 专有 JSON-RPC framing 放进这里。

### Surface crates

以下 crate 应保持轻薄：
- `savfox-cli`
- `savfox-tui`
- `savfox-app-server`
- `savfox-mcp-server`
- `savfox-server`
- `savfox-ui`
- `savfox-desktop`
- `savfox-server-manager`

Desktop 通过进程和 HTTP/WebSocket 与 Server 交互。服务管理器默认提供同步监督和系统服务适配，CLI 按需启用 `commands`。权限预设位于 `savfox-common` 的 `agent-boundary` 功能，Arkret 范围校验位于 `savfox-channel-contract` 的 `arkret` 功能。

它们可以处理 transport、生命周期和 UX，但不应复制核心策略逻辑。

### 协议 crate

- `savfox-protocol`：native 表面共享协议与数据模型
- `savfox-app-server-protocol`：app-server 专有 wire contract 与导出面
- `savfox-server-protocol`：gateway browser/backend 共享 serde 类型

协议 crate 应该只承载数据契约，不承载运行时业务逻辑。

## 依赖方向

推荐方向：

```text
surface crates -> core / protocol / support crates
support crates -> protocol / lower-level support crates
core -> protocol / lower-level support crates
```

避免：
- `savfox-core` 依赖 gateway、TUI、app-server 或 Glory
- 协议 crate 依赖 surface crate
- `savfox-ui` 依赖 native-only runtime crate
- `savfox-channels` 依赖 TUI 或 app-server

## 独立构建

运行 `node scripts/check-crate-boundaries.cjs` 可分别检查各包的依赖树。修改清单后还应运行 CI 中的独立功能组合检查。

- 五个程序入口共用 `savfox-bootstrap`，在启动 Tokio 前完成补丁分派和沙箱别名初始化。
- `savfox-config` 的 `formats` 功能解析配置文件，core 提供 TOML 错误定位并解析运行时设置。
- `savfox-channel-contract` 定义消息与适配器接口。网关的 `security::webhook` 校验请求，`channel_runtime` 管理连接，`session_bridge` 调用 Agent。
- `savfox-local-models` 接收已解析的服务地址和 HTTP 客户端。只有终端入口需要启用 `savfox-common` 中的本地模型准备功能。
- `savfox_core::input::prepare_user_input` 在序列化前读取本地图片。基础协议的依赖树不应引入伪终端、图片处理和测试工具。
