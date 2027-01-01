# Savfox 前端性能与协议对齐深度审查及改进报告

本文件保留原报告中尚待评估的建议。原始测量、故障判断与收益估计有待在目标环境复核，源码行号可能随提交变化。

> [!IMPORTANT]
> **核心体检结论速览**
> 1. **静态资源与产物体积**。评估 Release WASM 体积、依赖裁剪、文件指纹及预压缩。
> 2. **细粒度响应式被多处“全量 Key 重挂载”与无节制同步 `flush()` 击穿**：顶层路由以完整 URL（含 `?session_id=`）为 `each` Key，点击切换会话即销毁重建整棵工作台并重发 4 个全局 RPC；流式对话中每 32ms 因 `each(vec![body.get()]).key(Clone::clone)` 销毁重建整条消息 DOM 并从头重解析全量 Markdown；多字段表单（Channels / Config）每次按键触发数十次完整 `HashMap`/`Value` 深拷贝。
> 3. **前后端协议存在多处硬性失配与双轨分裂**：原生对话走 HTTP SSE (`/api/chat/completions`) **静默丢弃所有图片附件**、绕过 Agent 权限与审批策略、丢失工具调用卡片事件；设备与节点页存在 **5 处方法名/参数名/驼峰字段硬错误**（`pairing.generate`、`device.pair.accept`、`node.rename` 等调用必返 `-32601`/`-32600`）；WebSocket 收发双向均存在 **2~3 次重复全量 JSON 反序列化**。

---

## 一、 细粒度刷新与响应式架构 (Fine-Grained Reactivity)

### 1.1 `ui::set` 缺少相等性守卫且每次写入强制同步 `app.flush()`

- **代码定位**：
  - [ui.rs](crates/gateway-web/src/ui.rs#L133-L141)
  - [lib.rs](crates/gateway-web/src/lib.rs#L23-L38)
  - 高频连续调用点示例：[common.rs](crates/gateway-web/src/pages/common.rs#L40-L46)、[editor.rs](crates/gateway-web/src/pages/config/editor.rs#L152-L160)、[login.rs](crates/gateway-web/src/pages/models/login.rs#L169-L177)、[tts.rs](crates/gateway-web/src/pages/tts.rs#L20-L25)
- **问题复核**：
  1. 在 Glory `0.14.2` 运行时中，`Cage::try_revise` **每次调用都会无条件推进版本号并标脏所有下游 `Bond`/`Effect`**，即使写入的新值与旧值完全相等。
  2. `ui::set` 每次修改单个 `Cage` 后立即同步调用 `flush()`（`app.app().flush()`）。当一次异步回调连续调用 4~6 次 `ui::set`（如设置 `busy`、`error`、`value`、`revision`）时，主线程会串行执行 **4~6 轮完整的响应式图求值与 DOM 变更提交**，无法合并同一事件周期内的中间态（甚至暴露半更新中间态触发多余的派生 Effect）。
- **解决方案**：
  1. **相等性短路写入**：对实现 `PartialEq` 的状态提供相等性守卫（或将 `ui::set` 默认约束为 `T: PartialEq + 'static`，对非 `PartialEq` 类型提供 `ui::set_unchecked`）：
     ```rust
     pub fn set<T: PartialEq + 'static>(cage: Cage<T>, value: T) {
         if cage.try_with_untracked(|current| *current == value).unwrap_or(false) {
             return;
         }
         let _ = cage.try_revise(|current| *current = value);
         schedule_flush();
     }
     ```
  2. **微任务合并 `flush` + `Runtime::batch`**：在 `browser` 模块维护 `FLUSH_SCHEDULED: Cell<bool>`，异步上下文调用 `schedule_flush()` 时通过 `queueMicrotask`（或 `js_sys::Promise::resolve(&JsValue::NULL)`）将同一微任务队列内的所有 `Cage` 更新合并为 **1 次** `app.app().flush()`；多信号同步批量更新封装 `ui::batch(|| { ... })`（底层委托 Glory 原生的 `app.app().runtime().batch(...)`），仅在卸载清理与单元测试中调用同步 `flush_now()`。

---

### 1.2 顶层路由出口以完整 URL（含 `?session_id=` 与详情子路径）作为 `each` Key，导致同页切换时整棵工作台销毁重建与重复全量 RPC

- **代码定位**：
  - [shell.rs](crates/gateway-web/src/components/shell.rs#L369-L388)
  - [workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L140-L154) & [workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L288-L294)
  - [chat/view.rs](crates/gateway-web/src/chat/view.rs#L116-L122) & [workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L59)
  - 同类受影响页面：[agents.rs](crates/gateway-web/src/pages/agents.rs#L1270-L1410)、[cron.rs](crates/gateway-web/src/pages/cron.rs#L159-L246)、[nodes.rs](crates/gateway-web/src/pages/nodes.rs#L6-L65)、[hubs.rs](crates/gateway-web/src/pages/hubs.rs#L6-L38)
- **问题复核**：
  `shell.rs` 使用 `let routes = ctx.scope.bond(move || vec![path.get()]);` 并通过 `each(routes).key(Clone::clone)` 渲染页面。由于 Key 是完整路径字符串：
  - 用户在会话页左侧点击任意另一个会话（调用 `ctx.navigate("/sessions?session_id=...")`）或点击“新建会话”（`ctx.navigate("/sessions")`）时，Key 发生变化，**整个 `chat::render` 组件树与 `Scope` 被彻底销毁并重新构建**：
    - 左侧会话栏的搜索关键字 `search`、智能体筛选 `agent_filter`、会话列表滚动位置全部被重置丢失；
    - 每次点击切换一个会话，除了请求 `chat.history` 外，还会**重复并发重发 4 个全局查询 RPC**：`sessions.list`、`agents.list`、`models.list`、`config.get`！
  - 同理，在 `/agents` 点击不同 Agent 或切换 `Overview / Files / Tools / Skills` 子标签、在 `/cron` 点击不同任务、在 `/devices` 点击不同节点时，都会销毁左侧列表 DOM 并重新拉取全量列表 RPC。

```mermaid
flowchart LR
    subgraph Current["当前：完整 URL 作 Key (每次点选会话整页重建)"]
        Click1["点击会话 B"] --> Nav1["ctx.navigate('/sessions?session_id=B')"]
        Nav1 --> KeyChange["each(routes) Key 改变"]
        KeyChange --> Destroy["销毁整棵 Chat 工作台\n(丢失搜索词/筛选/列表滚动)"]
        Destroy --> Fetch5["重发 5 个 RPC:\nsessions.list + agents.list +\nmodels.list + config.get + chat.history"]
    end
    subgraph Target["改进后：一级路由段作 Key (细粒度切换)"]
        Click2["点击会话 B"] --> Nav2["更新 ctx.path / state.session"]
        Nav2 --> SameKey["route_section 仍为 'sessions'\n工作台与左侧列表保持挂载"]
        SameKey --> Fetch1["仅触发 history_effect:\n单次请求 chat.history(B)"]
    end
```

- **解决方案**：
  1. 在 [route.rs](crates/gateway-web/src/route.rs) 新增顶层路由归类函数 `pub fn route_group_key(path: &str) -> &'static str`（例如 `"" | "/sessions" | "/sessions/*" => "sessions"`，`"/agents" | "/agents/*" => "agents"`，`"/config/diagnostics" => "diagnostics"`，`"/config" | "/config/*" => "config"` 等）。
  2. `shell.rs` 的 `route-outlet` 改为订阅 `ctx.scope.bond(move || vec![crate::route::route_group_key(&path.get())])` 并以该 `&'static str` 为 `each` Key。
  3. 在 `chat::view::render` 中通过 `ctx.scope.effect` 监听 `ctx.path` 变化，解析 `session_from_path(&ctx.path.get())` 并细粒度更新 `state.session`（主从页 `agents.rs`、`cron.rs`、`nodes.rs` 同理从 `ctx.path` 派生当前选中项 `Bond<String>` 并调用 `.with_partial_eq()`），使同模块内导航仅刷新右侧详情区。

---

### 1.3 全项目普遍使用 `each(vec![full_data]).key(...)` 模拟响应式绑定，导致流式输出与列表更新退化为全子树拆卸

- **代码定位**：
  1. **流式消息气泡每 32ms 整棵重挂载**：[workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L392-L426)
  2. **配置页搜索每敲一字克隆并序列化整棵 JSON Schema**：[editor.rs](crates/gateway-web/src/pages/config/editor.rs#L376-L386)
  3. **模型/智能体下拉框将完整目录 JSON 格式化为 Key**：[workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L764-L772)
  4. **通用列表 `records` 与各管理页将完整 JSON 内容 Hash + 行号拼入 Key**：[common.rs](crates/gateway-web/src/pages/common.rs#L342-L377) & [common.rs](crates/gateway-web/src/pages/common.rs#L422-L427)（以及 [overview.rs](crates/gateway-web/src/pages/overview.rs#L284-L322)、[logs.rs](crates/gateway-web/src/pages/logs.rs#L95)、[models/mod.rs](crates/gateway-web/src/pages/models/mod.rs#L39)、[skills.rs](crates/gateway-web/src/pages/skills.rs#L112)）
- **问题复核**：
  - **流式消息 `O(L²)` 级 DOM 重建风暴**：虽然 [stream_updates.rs](crates/gateway-web/src/chat/stream_updates.rs#L24-L78) 精心使用了 `message.field("content", ...)` 和 32ms 节流来隔离历史消息，但在 [workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L392-L426) 内部却写成了：
    ```rust
    let content = scope.bond(move || vec![body.get()]);
    // ...
    each(content)
        .key(|value| value.clone())
        .children(move |each_row| markdown(&each_row.value.get_untracked()))
    ```
    这意味着流式回复期间每 32ms（每秒 ~31 次）：整段正在增长的回复文本被克隆两次，因为 `key` 等于全文字符串，Glory 判定旧项删除、新项插入——**整条消息已渲染的所有前序段落、表格、代码块、复制按钮 DOM 被全部销毁并从第 0 字节重跑 `pulldown_cmark` 与代码分词**！回复越长，单帧耗时呈线性增长，总工作量呈 `O(L²)` 二次方劣化。
  - **配置搜索框按键卡顿**：`config/editor.rs:376` 在 `search` 每变化一个字符时，`Bond` 都会深拷贝 `schema_value.get()`（整份 `config.schema`）与 `models.get()`，并在 `key` 函数里执行 `schema.to_string().hash(&mut hash); models.to_string().hash(&mut hash);`！
  - **`record_key` 破坏列表行状态保留**：`format!("{i}-{}", record_key(&value))` 对整条记录调 `value.to_string()` 计算 Hash。任何一行某个状态字段更新（如某个 Skill 切换开关、某个渠道状态数值跳动）或列表顶部插入一行，该行（及后续行）Key 全部失效，导致行内 `sapid::collapsible`（“More” 展开态）、正在输入的密码框草稿（如 `skills.rs:159` 的 `primary_env` 输入框）瞬间被卸载清零。
- **解决方案**：
  1. **流式 Markdown 块级增量渲染**：在 `semantic_markdown.rs` 中将 `parse(content)` 产出的 `Vec<Block>` 按块切分：前 `N - 1` 个已闭合块（段落、已闭合 ` ``` ` 代码块、表格、分割线）内容不再变化，作为稳定前缀块；仅最后 1 个正在生长的块随 32ms tick 更新。消息视图用 `each(blocks_bond).key(|(idx, block_hash)| (*idx, *block_hash))` 渲染——前序已闭合代码块和表格在整个流式生成过程中 **0 次 DOM 重建、0 次重复分词**。
  2. **以 `Cage::try_version()` 替代大对象 `Clone` + `to_string()` Hash**：在 `config/editor.rs` 与 `catalog_picker` 中，利用 Glory `0.14.2` 原生提供的 O(1) 版本戳 `schema_value.try_version().unwrap_or(0)` 和 `models.try_version().unwrap_or(0)` 作为 `each` Key 组成部分，子闭包内通过 `schema_value.with_untracked(|payload| ...)` 借用读取，消除每次搜索按键对整棵 Schema 树的深拷贝与 JSON 序列化。
  3. **`common::records` 改为稳定主键 + 响应式行投影**：`each` 的 `.key(...)` 仅使用稳定业务主键 `item_id(&value)`（无 ID 时退化为稳定序号），将 `each_row.value`（`Cage<Value>`）直接传给行渲染函数，行内可变文本/状态通过 `row.map(|v| ...).with_partial_eq()` 响应式更新，从而在刷新时保留折叠状态与输入框焦点。

---

### 1.4 多字段大表单使用单一 `Cage<HashMap>` / `Cage<Value>` + `.get()` 全量克隆，单次按键引发数千次字符串拷贝与隐藏 Diff 计算

- **代码定位**：
  - [channels/view.rs](crates/gateway-web/src/pages/channels/view.rs#L6-L36) & [channels/view.rs](crates/gateway-web/src/pages/channels/view.rs#L1254-L1347)
  - [config.rs](crates/gateway-web/src/pages/config.rs#L279-L283) & [config/editor.rs](crates/gateway-web/src/pages/config/editor.rs#L483-L509)
- **问题复核**：
  1. `channels/view.rs` 将整个表单存为 `type FormValues = Cage<HashMap<String, String>>`，每个输入控件通过 `scope.bond(move || values.get().get(&read_key).cloned().unwrap_or_default())` 绑定且未加 `.with_partial_eq()`。在 Arkret（30 个配置项 + 7 个路由/策略项）或 Matrix（22 个配置项 + 7 个路由/策略项）表单中，用户在任意文本框每敲 **1 个字符**：
     - `update()` 克隆整张 `HashMap` 写回；
     - 全部 ~35 个控件的 `Bond` 同时被标脏重算，**每个 `Bond` 调用 `values.get()` 各克隆一次整张 `HashMap`**；
     - `visible` `Bond` 与 `each(visible).key(...)` 对每个可见字段**再各克隆一次整张 `HashMap`**；
     - 单次按键累计触发 **~70 次 `HashMap` 深拷贝（逾 2,000 次 `String` 堆分配）**，并向下游所有未修改的 `sapid::text_field` 重新派发属性。
  2. `config/editor.rs:483` 底部的 `"Review changes"` 使用 `ui::details`（内部强制 `ContentPolicy::KeepMounted`），其子节点的 `Bond` 在**折叠面板关闭不可见**时仍处于活跃态：用户在配置页任意输入框每敲 1 个字符，都会深拷贝 `baseline` 与 `draft` 整棵配置对象并执行全树递归 `compute_deep_diff`！
- **解决方案**：
  1. 在 `channels/view.rs` 中改用每字段独立 `Cage<String>`（表单容器维护 `Rc<RefCell<HashMap<String, Cage<String>>>>` 按字段 key 获取，提交时一次性汇总为 `HashMap<String, String>`）；即便保留单 `Cage<HashMap>`，也应立即把 `values.get().get(&read_key).cloned()` 替换为零拷贝借用 `values.map(move |map| map.get(&read_key).cloned().unwrap_or_default()).with_partial_eq()`，并将 `mode` 拆为独立的 `with_partial_eq()` `Bond`，将每次按键复杂度从 `O(N²)` 降至 `O(N)` 借用比对且 0 次多余 DOM 更新。
  2. 在 `config/editor.rs` 中为所有字段投影 `draft.map(...)` 加上 `.with_partial_eq()`；为 `"Review changes"` 显式绑定 `review_open: Cage<bool>`，在 `Bond` 内当 `!review_open.get()` 时直接返回空串，仅在用户展开面板时计算 `compute_deep_diff`。

---

## 二、 前后端协议对齐与契约一致性 (Protocol Alignment)

### 2.1 聊天传输协议双轨分裂：原生智能体走 HTTP SSE 导致图片附件全部静默丢失、Agent 权限/审批旁路、工具调用卡片失效；终端智能体走 WS 存在 3 倍帧放大

- **代码定位**：
  - 前端双轨分支：[chat/view.rs](crates/gateway-web/src/chat/view.rs#L562-L619)、[api/client.rs](crates/gateway-web/src/api/client.rs#L156-L279)、闲置死代码 `stream_chat_ws` [api/client.rs](crates/gateway-web/src/api/client.rs#L294-L315)
  - 服务端 HTTP SSE：[openai.rs](crates/gateway-server/src/runtime/routing/openai.rs#L78-L90) & [openai.rs](crates/gateway-server/src/runtime/routing/openai.rs#L431-L457)、[invocation.rs](crates/gateway-server/src/session_bridge/invocation.rs#L308-L335)
  - 服务端 WS-RPC：[ws_rpc/handlers/session.rs](crates/gateway-server/src/ws_rpc/handlers/session.rs#L780-L1120)
- **问题复核**：
  1. **原生对话图片附件 100% 静默丢弃**：前端允许用户在原生会话中选择最多 8 张（32 MiB）图片，转成 Base64 Data URL 组装为 OpenAI 多模态数组发往 `POST /api/chat/completions`；然而服务端 `openai.rs:84` 的 `MessageContent::to_texts()` 写道：
     ```rust
     ContentPart::Text { text } => Some(text.clone()),
     _ => None, // ContentPart::ImageUrl 被直接丢弃！
     ```
     浏览器耗费大量 CPU 与带宽编码上传数兆图片，服务端却将其静默丢弃（仅发图片不配文字时 `prompt` 甚至变为空串）！
  2. **原生对话绕过选定 Agent 配置与交互式审批**：`/api/chat/completions` 请求体只携带 `model` 不携带 `agent`，调用 `invoke_agent_text_in_session_stream` 时 `security` 为 `None`（强制退化为 `ExecutionMode::Unattended`），既未加载选定原生 Agent 的专属 `permission_policy` / `sandbox` / `fallback_models`，也未接入交互式审批通道。
  3. **结构化工具事件断流**：`ws_rpc` 的 `chat.send` 已完整推送 `tool.call`、`tool.result`、`agent.stream.block`、`typing.start/stop`，但前端原生对话走 `/api/chat/completions` 仅解析文本与 `reasoning_content`，导致前端已编写的 [chat/tools.rs](crates/gateway-web/src/chat/tools.rs) (`ToolCard`) 与 [chat/message.rs](crates/gateway-web/src/chat/message.rs) 彻底闲置。
  4. **WS `chat.send` 每 Token 3 倍帧放大**：在 `ws_rpc/handlers/session.rs:880-1035` 中，服务端每收到一个 `AgentMessageDelta` 或 `AgentReasoningDelta`，会连续向客户端发送 **3 帧** WebSocket 事件：`agent.stream` + `agent.stream.block (phase=delta)` + `agent.stream.progress`；而前端 [chat/view.rs](crates/gateway-web/src/chat/view.rs#L218) 只监听了 `agent.stream`（甚至忽略了 `agent.error`），其余 2/3 的高频流式帧在前端主线程白做 JSON 解析后被直接丢弃。

```mermaid
sequenceDiagram
    participant UI as gateway-web (Chat)
    participant HTTP as POST /api/chat/completions
    participant WS as WS /ws (chat.send)

    Note over UI,HTTP: 当前原生 Agent 路径（协议失配）
    UI->>HTTP: JSON + Base64 图片 (无压缩, 独立连接)
    Note right of HTTP: to_texts() 静默丢弃所有 ImageUrl!<br/>security=None 绕过 Agent 权限策略!
    HTTP-->>UI: SSE 纯文本/思考 delta (无 tool.call 事件)

    Note over UI,WS: 当前终端 Agent / 目标统一路径
    UI->>WS: JSON-RPC chat.send (含 agent, session_id, attachments)
    Note right of WS: 当前每 token 推送 3 帧:<br/>agent.stream + block + progress<br/>(前端丢弃后 2 帧 + 未订 agent.error)
    WS-->>UI: 单通道复用推送流式块与工具状态
```

- **解决方案**：
  1. **前端统一收敛至 WebSocket `chat.send` RPC**：移除前端内部对 `/api/chat/completions` 的调用与死代码 `stream_chat_ws`（`/v1/chat/completions` 仅保留给外部第三方 OpenAI 客户端，同时在 `openai.rs` 中将 `ContentPart::ImageUrl` 解析为 `UserInput::Image` 修复外部调用丢图 Bug）；在 `ws_rpc` `handle_chat_send` 原生分支（`session.rs:856`）将 `attachments` 映射进 `Op::UserInput.items` 以原生支持多模态图片。
  2. **合并流式事件帧**：`chat.send` 增加可选参数 `stream_mode: "compact"`（默认仅发送 `agent.stream` + `tool.call` + `tool.result` + `agent.error` + `agent.complete`，不再每 token 重复发送 `agent.stream.block(delta)` 与 `agent.stream.progress`），立减 **66%** 流式 WebSocket 帧数与前端反序列化开销。
  3. **前端补齐事件消费**：在 `chat/view.rs` 订阅 `agent.error`、`tool.call`、`tool.result`，接入 `ToolCard` 展示工具执行进度与结果。

---

### 2.2 设备与节点模块（`/devices`、`/devices/pair`）存在 5 处硬性 RPC 契约错误

- **代码定位与逐项核对表**：

| 序号 | 前端调用位置 | 前端发送/读取内容 | 服务端真实实现位置 | 服务端真实契约 | 当前运行后果 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | [device_pair.rs](crates/gateway-web/src/pages/device_pair.rs#L38-L41) | 调用 `"pairing.generate"`，读取 `value["code"]` | [ws_rpc/mod.rs](crates/gateway-server/src/ws_rpc/mod.rs#L531)、[system.rs](crates/gateway-server/src/ws_rpc/handlers/system.rs#L64-L106) | 无 `"pairing.generate"`；仅有 `"device.pair.qr"`（返回 `url`, `token`, `expires_at`） | 点击生成配对码 **100% 报错 `-32601 method not found`** |
| 2 | [nodes.rs](crates/gateway-web/src/pages/nodes.rs#L131) | 点击 Accept 调用 `"device.pair.accept"` | [ws_rpc/mod.rs](crates/gateway-server/src/ws_rpc/mod.rs#L319) | 方法名为 `"device.pair.approve"` | 点击接受配对 **100% 报错 `-32601 method not found`** |
| 3 | [nodes.rs](crates/gateway-web/src/pages/nodes.rs#L108-L111) | 点击 Rename 调用 `"node.rename"` | [ws_rpc/mod.rs](crates/gateway-server/src/ws_rpc/mod.rs#L299-L324) | 未注册 `"node.rename"` | 点击重命名节点 **100% 报错 `-32601 method not found`** |
| 4 | [nodes.rs](crates/gateway-web/src/pages/nodes.rs#L75-L86) | `"device.token.rotate"` / `"revoke"` 传参 `{"node_id": id}` | [node.rs](crates/gateway-server/src/ws_rpc/handlers/node.rs#L386-L401) | `require_str(params, "device_id")?` | 轮换/吊销令牌 **100% 报错 `-32600 missing 'device_id'`** |
| 5 | [nodes.rs](crates/gateway-web/src/pages/nodes.rs#L95-L147) | 读取设备 `id`/`device_id`、`name`、`requested_at` 及节点 `platform`/`version`/`last_seen` | [pairing_store.rs](crates/gateway-server/src/pairing_store.rs#L16-L31)、[node.rs](crates/gateway-server/src/ws_rpc/handlers/node.rs#L98-L108) | `PairingRecord` 为 `camelCase`（`deviceId`, `deviceName`, `createdAt`）；节点仅返回 `node_id`, `name`, `status`, `device_id`, `updated_at` | 配对卡片标题/时间全空，`device_id` 取到 `""` 导致 Reject 同样失败；节点元数据 3 项恒空 |

- **解决方案**：
  1. 修正 [gateway-shared/src/nodes.rs](crates/gateway-shared/src/nodes.rs) 中的 `NodeEntry`、`NodeDetail`、`DevicePairEntry`（当前该文件里的共享结构体字段与服务端完全脱节且前后端均未使用），令服务端 `handlers/node.rs` 直接序列化共享结构体，前端 `nodes.rs` 直接反序列化该结构体。
  2. 前端将 `"device.pair.accept"` 改为 `"device.pair.approve"`；将 `"pairing.generate"` 对齐至 `"device.pair.qr"`（展示配对 `token` 与 `url`）；令牌轮换/吊销传入节点的 `device_id`（当 `device_id` 为空时禁用按钮或按 `node_id` 回退）。
  3. 服务端 `ws_rpc/mod.rs` 与 `pairing_store.rs` 补齐 `"node.rename"` handler（持久化更新 `device_name`）。

---

### 2.3 WebSocket JSON 帧在客户端与服务端存在 2~3 次重复全量反序列化，且 `gateway-shared` 类型体系未被消费

- **代码定位**：
  - 客户端三重解析：[api/ws.rs](crates/gateway-web/src/api/ws.rs#L270-L390) & [api/ws.rs](crates/gateway-web/src/api/ws.rs#L517)
  - 服务端双重解析：[ws.rs](crates/gateway-server/src/ws.rs#L157-L166) & [ws.rs](crates/gateway-server/src/ws.rs#L391-L418) & [ws_rpc/mod.rs](crates/gateway-server/src/ws_rpc/mod.rs#L50)
  - 概览/用量/审批协议漂移：[overview.rs](crates/gateway-web/src/pages/overview.rs#L9-L16) & [overview.rs](crates/gateway-web/src/pages/overview.rs#L155-L245) vs [system.rs](crates/gateway-server/src/ws_rpc/handlers/system.rs#L41-L60)；[usage.rs](crates/gateway-web/src/pages/usage.rs#L195-L210) vs [config_core.rs](crates/gateway-server/src/ws_rpc/handlers/config_core.rs#L25-L53)；[approvals.rs](crates/gateway-web/src/pages/approvals.rs#L28) vs [skill.rs](crates/gateway-server/src/ws_rpc/handlers/skill.rs#L377)
- **问题复核**：
  1. **前端 `WsRpc::on_message` 热路径重复解析**：
     - 收到服务端事件帧（如高频 `{"type":"event","event":"agent.stream","payload":{...}}`）时：① 第 271 行执行第 1 次 `serde_json::from_str::<Value>(&text)`，`match "event"` 落入 `_ => {}`；② 第 359 行尝试第 2 次 `serde_json::from_str::<JsonRpcResponse>(&text)`（因无 `id` 失败）；③ 第 378 行**再次执行第 3 次 `serde_json::from_str::<Value>(&text)`**！
     - 收到大体积 JSON-RPC 响应（如 `chat.history`、`config.schema`、`models.list`）时：① 第 271 行先做第 1 次完整 `from_str::<Value>(&text)`；② 第 359 行再做第 2 次完整 `from_str::<JsonRpcResponse>(&text)`；③ 第 517 行 `from_value::<T>(result)`（而因 95% 页面调用 `call::<Value>`，后续页面又在多个 `Bond` 中反复 `serde_json::from_value::<SessionsResponse>(source.get())` —— 如 `chat/view.rs:152` 与 `workspace.rs:99, 117` 对同一份 `sessions.list` 重复反序列化 **3 次**）。
  2. **服务端入站双重解析**：`ws.rs:157` 的 `looks_like_jsonrpc(text)` 将整帧文本完整解析为 `serde_json::Value` 仅为了判断顶层是否含 `"jsonrpc"` 键，随后 `dispatch_rpc` 再从 `raw_text` 重新 `from_str::<JsonRpcRequest>`。
  3. **Overview 双重磁盘安全审计 + 状态字段缺失**：`handle_status` (`system.rs:46`) 每次被调用都会扫描磁盘执行 `security_audit::run_audit`，而 `overview.rs` 挂载时同时请求 `status` 与 `security.audit`，导致同一次打开执行 **2 遍**完整磁盘安全审计；且 `handle_status` 未返回前端 `overview.rs` 读取的 `version`、`uptime_ms`、`tick_interval_ms`、`cron_enabled`，导致 `Uptime` 与 `Tick interval` 恒显示 `"—"`。
  4. **Usage / Approvals / `EVENT_TYPES` 漂移**：`handle_usage_status` 从不返回 `daily_distribution`（致 `usage.rs:196` “Daily usage” 卡片恒空），且 `usage.rs` 同时请求 `usage.status` 与 `usage.cost` 触发两次 `session_store.list()`；`pages/approvals.rs:28` 读 `"reason"` 而服务端存 `"ask"`；服务端 `EVENT_TYPES` (`session.rs:2649`) 写 `"approval.requested"` 而真实广播为 `"exec.approval.requested"`；`GatewayMessage` 未放入 `gateway-shared`，前端也未发送 `GatewayMessage::Ping` 保活心跳。
- **解决方案**：
  1. **前端 WebSocket 单次零冗余解析**：在 `api/ws.rs` 中仅调用 **1 次** `serde_json::from_str::<Value>(&text)`（或基于 `&serde_json::value::RawValue` 的借用信封结构体 `InboundFrame<'a>`），直接在已解析的 `frame` 上按 `frame.get("type")`、`frame.get("id")`、`notification(&frame)` 分发，将所有入站帧的 JSON 解析次数严格降为 **1 次**。
  2. **服务端 `looks_like_jsonrpc` 轻量化**：使用只反序列化顶层鉴别字段、用 `serde::de::IgnoredAny` 跳过 `params` 大对象的零分配探针结构体替代 `serde_json::from_str::<Value>(text)`。
  3. **下沉 `GatewayMessage` 与类型化 RPC 契约至 `savfox-gateway-shared`**：在 `pages/common.rs` 提供 `query_typed<T: DeserializeOwned + 'static>(...) -> TypedQuery<Rc<T>>`，在 RPC 返回时仅反序列化 1 次并以 `Rc<T>` 共享给所有 `Bond`；修复 `handle_status`（移除默认同步 `run_audit`，补齐 `version` / `uptime_ms` / `tick_interval_ms` / `cron_enabled`）、`handle_usage_status`（补齐 `daily_distribution` 或合并至单一 `usage.summary`）、`approvals.rs`（兼容 `"ask"` / `"reason"`）与客户端 30s 空闲 `Ping/Pong` 保活。

---

## 三、数据刷新与服务端推送

### 3.4 OAuth 登录 2000ms 刷盘轮询

- **代码定位**：
  - OAuth 2s 轮询：[models/login.rs](crates/gateway-web/src/pages/models/login.rs#L191-L225) vs 服务端登录完成协程 [ws_rpc/mod.rs](crates/gateway-server/src/ws_rpc/mod.rs#L656-L702)
- **问题复核**：
  1. `models/login.rs` 在发起 ChatGPT / DeviceCode 登录后，每 2 秒调用一次 `account/read {"refreshToken": true}`（最长持续 15 分钟 = 450 次），迫使服务端每 2 秒执行一次 `auth_manager.reload()` 同步读取磁盘/系统密钥环；而服务端 `ws_rpc/mod.rs:658, 697` 本就有后台任务在登录完成的瞬间唤醒并执行 `auth_manager.reload()`，只因未发 WS 通知才导致前端高频盲轮询。
- **解决方案**：
  1. 服务端 `handle_account_login_start` 的后台任务在 `block_until_done()` / `complete_device_code_login()` 结束时通过 `session_mgr.send_to_owner` 推送 `"account.login.completed"` 事件；前端 `login.rs` 订阅该事件即时完成状态切换，仅辅以浏览器 `visibilitychange`（用户完成网页授权切回当前标签页时触发一次 `account/read`）作为兜底。

---

### 3.5 重复请求与未启用的服务端推送能力（Approvals 双实例挂载 / Logs 静态拉取）

- **代码定位**：
  - 审批双实例：[components/approvals.rs](crates/gateway-web/src/components/approvals.rs#L13-L70) vs [pages/approvals.rs](crates/gateway-web/src/pages/approvals.rs#L6-L13)
  - 服务端闲置的日志推送基础设施：[runtime/session/session.rs](crates/gateway-server/src/runtime/session/session.rs#L32) & [runtime/session/session.rs](crates/gateway-server/src/runtime/session/session.rs#L148-L180) vs [pages/logs.rs](crates/gateway-web/src/pages/logs.rs#L8)
- **问题复核**：
  1. `shell.rs:379` 全局持久挂载了 `components::approvals::center(ctx)`（内部已调用 `exec.approvals.get` 并订阅 `exec.approval.requested` / `resolved` 增量维护列表）；当用户导航到 `/approvals` 页面时，`pages::approvals::render` 会再次请求 `exec.approvals.get`、每次通知触发全量 `state.refresh()`，且**全局审批卡片与页面审批列表在同一屏上下同时重复渲染**！
  2. 服务端 `ClientSession` 已实现 `subscribed_to_logs: bool` 与 `GatewaySessionManager::broadcast_log`（推送 `"log"` 事件），但 `ws_rpc` 未暴露任何方法开启 `subscribed_to_logs = true`，导致 `/logs` 页只能拉取 50 行静态快照，迫使用户不断手动点 Refresh。
- **解决方案**：
  1. 将待审批列表 `pending_approvals: Cage<Vec<ExecApprovalFull>>` 抽为 `AppContext` 单例状态：全局仅初始化 1 次并按事件增量增删；当 `ctx.path` 为 `/approvals` 时自动折叠顶层 `approval-center` 浮层，由 `/approvals` 页直接渲染同一 `Cage`。
  2. 在 `ws_rpc` 新增 `logs.subscribe` / `logs.unsubscribe` 方法切换当前连接的 `session.subscribed_to_logs` 与 `log_level_filter`，前端 `/logs` 页进入时订阅 `"log"` 事件增量推入有界环形缓冲（退出页面 `on_cleanup` 自动 `logs.unsubscribe`）。

---

## 四、 渲染管线与运行时 CPU / 内存性能优化 (Runtime & Rendering)

### 4.1 Markdown LRU 缓存沦为死代码 + 代码块双重分词 + 全文多余字符遍历与拷贝

- **代码定位**：
  - [markdown_renderer.rs](crates/gateway-web/src/components/markdown_renderer.rs#L1-L100)
  - [semantic_markdown.rs](crates/gateway-web/src/components/semantic_markdown.rs#L417-L465)
- **问题复核**：
  1. `markdown_renderer.rs` 标注了 `#![allow(dead_code)]`：其中的 `MARKDOWN_CACHE`（200 条 LRU）、`render_markdown_cached`、`SCRIPT_RE`、`EVENT_HANDLER_RE`、`MARKDOWN_STYLES` **完全没有被调用**！实际入口 `pub fn markdown(content: &str)` 直接穿透调用 `semantic_markdown::render(&truncate_markdown_input(content))`，无任何缓存。当用户在长对话虚拟列表（`glory::ui::list`）上下滚动时，滚出又滚入视口的历史消息每次都要重新执行完整的 `pulldown_cmark` 解析。
  2. `truncate_markdown_input` 对每条短消息都先跑一遍 `content.chars().count()` 全文 UTF-8 解码计数，再无条件执行 `content.to_string()` 堆分配。
  3. `semantic_markdown.rs:447` 对每个代码块先调用 `sapid::tokenize_code(&source, sapid::CodeLanguage::Plain).is_ok()` 做一次完整词法分析，通过后又创建 `sapid::code_block().source(source)` 在构建期**对同一段代码做第 2 次完整词法分析**；并且未将围栏语言 `language` 映射到 `sapid::CodeLanguage`，导致所有代码块均以 `Plain` 无高亮模式分词。
- **解决方案**：
  1. 清理 `markdown_renderer.rs` 中废弃的 HTML 字符串渲染与正则死代码，将 LRU 缓存迁移到 `semantic_markdown.rs` 缓存解析结果 `Rc<[Block]>`（对非流式已定稿消息命中缓存直接构建轻量语义节点）。
  2. `truncate_markdown_input` 返回 `std::borrow::Cow<'_, str>`：当 `content.len() <= MAX_MARKDOWN_INPUT_CHARS` 时直接 `Cow::Borrowed(content)`（O(1) 字节长度判断，零遍历、零分配）。
  3. 编写 `map_code_language(&language) -> sapid::CodeLanguage` 启用真实语法高亮；用轻量预算前置检查（`source.len() <= sapid::MAX_CODE_BYTES`）或在 `tokenize_code` 失败时捕获构建回退，消除正常代码块的双重 `tokenize_code` 调用。

---

### 4.2 列表渲染热路径中的运行时 SVG Base64 编码、JSON `to_string()` 搜索与重复结构体反序列化

- **代码定位**：
  - 运行时 Base64 图标编码：[workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L22-L28) & [workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L299)
  - 搜索框按键对每个元素执行 `Value::to_string().to_lowercase()`：[logs.rs](crates/gateway-web/src/pages/logs.rs#L22)、[models/mod.rs](crates/gateway-web/src/pages/models/mod.rs#L28)、[agents.rs](crates/gateway-web/src/pages/agents.rs#L1285)
  - 同一份 `sessions.value` 在 3 个 `Bond`/`Effect` 中重复 `serde_json::from_value::<SessionsResponse>`：[chat/view.rs](crates/gateway-web/src/chat/view.rs#L152)、[workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L99)、[workspace.rs](crates/gateway-web/src/chat/view/workspace.rs#L117)
  - 壳层 43 个导航锚点（窄轨 + 宽栏 + 移动端 `KeepMounted` 抽屉）三重常驻：[shell.rs](crates/gateway-web/src/components/shell.rs#L211-L470)
- **问题复核**：
  - `workspace::icon` 每次调用都在运行时执行 `base64::engine::general_purpose::STANDARD.encode(source)` 拼接 Data URI，会话列表每渲染一行都会对删除图标 `ICON_X` 重新做一次 Base64 编码和字符串分配。
  - 在 `/logs`、`/models`、`/agents` 搜索框每输入一个字符，过滤闭包都会把数组中每条 `serde_json::Value` 完整序列化为 JSON 字符串再转小写匹配，几百条日志或模型时单次按键产生上千次临时字符串分配。
  - `/logs` 与左侧会话列表未使用 `glory::ui::list` 虚拟滚动，记录数增长后全量挂载 DOM。
- **解决方案**：
  1. 对 `utils::icons` 改用编译期常量 Data URI（或直接使用 `shell-icons.css` / `sapid::Icon`），彻底消除运行时 Base64 编码。
  2. 数据加载完成时一次性反序列化为强类型结构体并预计算小写检索索引串 `search_index: String`，搜索 `Bond` 仅做 `entry.search_index.contains(&query)` 子串匹配，零 JSON 序列化、零分配。
  3. `/logs` 列表与会话侧边栏列表接入 `glory::ui::list` 虚拟列表；`shell.rs` 的 `mobile-navigation` 抽屉去掉 `ContentPolicy::KeepMounted`（使用默认 `Unmount`），减少桌面端约 40% 的常驻导航节点与路由监听 `Bond`。

---

## 五、 WASM 产物体积、构建管线与静态资源传输优化 (Bundle & Asset Delivery)

### 5.1 静态资源指纹与预压缩

- 在 [构建脚本](scripts/build-web.cjs) 中评估合并 CSS、按内容生成文件名及 Brotli 预压缩。同步更新 HTML 和 JS 加载器引用，验证旧标签页在发布后的行为。
- 仅对含内容指纹的 URL 设置长期 immutable 缓存。按 Accept-Encoding 协商压缩版本，设置 Vary 和 Content-Encoding，确保不同编码的强验证器不同。

---
### 5.2 WASM 编译配置缺失与无关依赖膨胀（实测未压缩 WASM 达 29.01 MB）

- **代码定位**：
  - [Cargo.toml](Cargo.toml#L401-L439)
  - [crates/gateway-web/Cargo.toml](crates/gateway-web/Cargo.toml#L15-L89)
  - [i18n.rs](crates/gateway-web/src/i18n.rs#L45-L77)
  - [Justfile](Justfile#L18-L21)
- **问题复核**：
  1. 当前静态目录中的 `savfox_gateway_glory_bg.wasm` 实测为 **29,013,353 字节（27.67 MiB）**：`just gateway` 默认调用不带 `-Release` 的 `scripts/build-web.ps1` 构建 Debug WASM；而即便加了 `-Release`，根 `Cargo.toml` 也**完全没有定义 `[profile.release]`**（默认 `codegen-units = 16`、无 LTO、无符号裁剪、无 `opt-level = "s"`/`"z"`），`build-web.cjs` 也未集成 `wasm-opt`。
  2. **浏览器 WASM 混入大量无关 Feature 与重依赖**：
     - 根 `Cargo.toml:402` 配置了 `glory = { version = "=0.14.2", default-features = false, features = ["web", "ssr"] }`——服务端渲染器 `glory-ssr` 仅在 native `#[cfg(test)]` 单测中使用，却被无条件编译进了浏览器 `wasm32` 二进制；
     - 根 `Cargo.toml:404` 配置了 `sapid = { version = "=0.14.0", features = ["code", "json", "dates", "files"] }`——经全仓检索，`gateway-web` 对 `"dates"`（全套日历/日期时间选择器 18+ 模块）和 `"json"`（JSON 树视图）的调用次数为 **0**；
     - `gateway-web` 引入了完整的 `toml = "1.1.8"` 解析器 crate，仅仅为了在浏览器启动时 `parse()` 两个编译期已知的静态文件 `locales/en.toml` 与 `locales/zh-CN.toml`。
- **解决方案**：
  1. **依赖特性精准裁剪**（严格保持 Glory `0.14.2` / Kartis `0.14.1` / Sapid `0.14.0` 锁定版本不变）：
     - 将根 `Cargo.toml` 中 `glory` 默认特性改为 `features = ["web"]`，在 `crates/gateway-web/Cargo.toml` 的 `[target.'cfg(not(target_arch = "wasm32"))'.dev-dependencies]` 中单独声明 `glory = { workspace = true, features = ["ssr"] }`；
     - 将 `sapid` 特性精简为实际使用的 `features = ["code", "files"]`；
     - 在 `crates/gateway-web/build.rs` 中编译期解析 `locales/*.toml` 生成静态 Rust `match` 函数（返回 `&'static str`），将 `toml` 从 `[dependencies]` 移至 `[build-dependencies]`（同时消除首屏启动时的 TOML 解析与 `HashMap` 扁平化开销）。
  2. **新增 WASM 专属编译 Profile 与 `wasm-opt` 流水线**：
     在根 `Cargo.toml` 增加：
     ```toml
     [profile.wasm-release]
     inherits = "release"
     opt-level = "s"
     lto = true
     codegen-units = 1
     strip = "symbols"
     ```
     在 `scripts/build-web.cjs` 的 `--release` 构建中使用 `--profile wasm-release`，并在系统存在 `wasm-opt` 时自动执行 `wasm-opt -Os`；同时让 `just gateway` 默认对前端采用 `-Release` 构建（开发热重载仍走 `just gateway-frontend` debug 快速增量编译）。结合 5.1 的 Brotli 预压缩，最终浏览器网络传输的 WASM 体积可从 ~29 MB 降至 **~1 MB 以内**。

---

## 六、 改进优先级路线图与量化收益评估

> [!TIP]
> 建议按 **P0（修 Bug + 立竿见影降载） -> P1（细粒度响应式与协议收敛） -> P2（架构演进与虚拟化）** 三阶段推进，每阶段均可独立合并并通过 `just test-gateway` 与 `scripts/build-web.ps1 -Release` 验证。

| 优先级 | 改进项 | 涉及核心文件 | 预期性能 / 稳定性收益 |
| :--- | :--- | :--- | :--- |
| **P0** | 评估内容指纹、Brotli 预压缩与 CSS 合并 | `static_assets.rs`、`build-web.cjs`、`index.html` | 对比冷启动传输量与请求数 |
| **P0** | WASM 依赖裁剪（剥离 `glory/ssr`、`sapid/dates,json`、运行时 `toml`）+ `wasm-release` LTO Profile | `Cargo.toml`、`gateway-web/Cargo.toml`、`i18n.rs`、`Justfile` | 显著缩减 `.wasm` 原始体积与浏览器编译/实例化耗时，消除启动期 TOML 动态解析 |
| **P0** | 修复 `/devices` 与 `/devices/pair` 5 处硬性 RPC 方法名/参数/驼峰字段失配；移除 `handle_status` 默认同步磁盘安全审计 | `device_pair.rs`、`nodes.rs`、`handlers/node.rs`、`handlers/system.rs`、`gateway-shared/src/nodes.rs` | 修复设备配对、节点重命名、令牌轮换 100% 报错 Bug；`/overview` 打开时服务端磁盘审计开销立减 **50%** 并补齐运行时间指标 |
| **P1** | `ui::set` 增加 `PartialEq` 短路与微任务合并 `flush`；顶层 `route-outlet` 改为按一级路由段 Key 复用工作台 | `ui.rs`、`lib.rs`、`route.rs`、`shell.rs`、`chat/view.rs` | 同页切换会话消除 **4 个重复全局 RPC** 与整棵 DOM 树重建，保留搜索/筛选与列表滚动位置；多信号更新合并为单次 DOM 提交 |
| **P1** | WebSocket 收发改为单次 JSON 解析；聊天主链路统一收敛至 WS `chat.send` 并合并 3 倍流式帧 | `api/ws.rs`、`chat/view.rs`、`gateway-server/src/ws.rs`、`handlers/session.rs`、`openai.rs` | 修复原生对话 **图片附件 100% 丢失** 与 Agent 权限旁路 Bug；WS 入站 JSON 解析 CPU 下降 **50%~66%**；流式 WS 帧数下降 **66%** |
| **P1** | 流式 Markdown 改为块级增量渲染 + 已定稿消息 `Rc<[Block]>` LRU 缓存 + 消除代码块双重 `tokenize_code` | `chat/view/workspace.rs`、`semantic_markdown.rs`、`markdown_renderer.rs` | 长回复流式输出从每 32ms 全文重解析/`O(L²)` DOM 重建降为 **仅尾部活跃块 `O(Δ)` 增量更新**；代码块分词耗时减半并恢复语法高亮 |
| **P2** | `channels` / `config` 大表单细粒度字段投影（`.with_partial_eq()` + 懒算 Diff）；下沉类型化 `query_typed<T>`；打通 `logs.subscribe` / `terminal` / `account.login.completed` 服务端推送与 `/logs` 虚拟滚动 | `channels/view.rs`、`config/editor.rs`、`pages/common.rs`、`pages/logs.rs`、`models/login.rs` | 大表单按键消除 ~70x `HashMap` 克隆与隐藏全树 Diff；彻底用事件推送替代终端 1s 轮询、OAuth 2s 刷盘轮询与日志手动刷新 |
