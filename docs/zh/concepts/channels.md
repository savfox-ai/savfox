# 聊天渠道生命周期

聊天渠道负责把外部消息平台接进 Savfox gateway，并在平台消息格式与 gateway 操作之间做转换。

## 渠道配置指南

运行 `savfox gateway`，在管理界面的渠道页添加对应平台，保存并启用配置。先按下表验证一次收发，再设置群组路由。

| 平台 | 最小配置 | 验证方式 |
| --- | --- | --- |
| [Discord（英文）](../../en/channels/discord.md) | 在开发者门户创建机器人并邀请到服务器，填写 `bot_token`，使用 `stream` 模式。读取服务器普通消息时开启 Message Content Intent。 | 私信机器人一条短消息，确认回复出现在同一会话。 |
| [Telegram（英文）](../../en/channels/telegram.md) | 通过 BotFather 的 `/newbot` 创建机器人，填写 `bot_token`，启用 `polling` 并留空 `webhook_url`。 | 在与机器人的私聊中发送 `/start`，再发一条问题，确认收到回复。 |
| [Slack（英文）](../../en/channels/slack.md) | 给应用添加 `app_mentions:read` 和 `chat:write` 权限并安装到工作区，填写 `bot_token` 和 `signing_secret`。将事件订阅指向网关的 `/webhooks/slack`，订阅 `app_mention`。 | 邀请机器人加入频道，提及机器人并附上问题，确认收到回复。 |

其他渠道按使用场景查阅。

- 原生接入与自定义集成可参考 [Arkret](../channels/arkret.md) 和 [Webhook](../channels/webhook.md)。
- 团队协作平台包括 [飞书（英文）](../../en/channels/feishu.md)、[Google Chat（英文）](../../en/channels/googlechat.md)、[Mattermost（英文）](../../en/channels/mattermost.md) 和 [Microsoft Teams（英文）](../../en/channels/msteams.md)。
- 即时通信平台包括 [LINE（英文）](../../en/channels/line.md)、[Signal（英文）](../../en/channels/signal.md) 和 [WhatsApp（英文）](../../en/channels/whatsapp.md)。
- 社区与开放协议包括 [IRC（英文）](../../en/channels/irc.md)、[Matrix（英文）](../../en/channels/matrix.md)、[Nostr（英文）](../../en/channels/nostr.md) 和 [Twitch（英文）](../../en/channels/twitch.md)。

### 开发者指南

新增渠道或维护已有实现时，请先阅读[适配器契约](../channels/adapter-contract.md)。

## 架构概览

```text
外部平台                Gateway                 Agent Engine
(Discord/Telegram)       (channel.rs)            (ThreadManager)
     |                       |                         |
     |-- webhook / stream -->|                         |
     |                       |-- 解析 payload          |
     |                       |-- ChannelAction         |
     |                       |-- 调用 agent ---------->|
     |                       |                         |-- 执行 turn
     |                       |<-- agent response ------|
     |<-- 平台 API 返回 ------|                         |
```

## Chatchannel trait

渠道实现统一遵循 `Chatchannel` trait，主要能力包括：

- `start()`：启动渠道接入
- `send_message()`：发送纯文本
- `send_rich_message()`：发送富文本/结构化消息
- `handle_webhook()`：把入站事件解析为 `ChannelAction`

## ChannelAction

典型动作包括：

| 动作 | 说明 |
|------|------|
| `StartThread` | 新建会话并开始处理 |
| `SendToThread` | 把消息送到已有线程 |
| `Approve` | 响应执行审批 |
| `Ignore` | 忽略无关事件 |

## 入站流程

1. 平台把事件发送到 `/webhooks/<platform>` 或实时流入口
2. 渠道校验签名或平台身份
3. 解析为 `ChannelAction`
4. 对于用户消息：
   - 进入 session 跟踪
   - 进入 runtime 做路由和 trigger 判定
   - 需要时调用 agent
5. 对于审批消息：
   - 转给审批系统继续处理

## 出站流程

1. gateway 根据渠道地址找到对应实现
2. 把统一消息格式转换成平台 API 所需格式
3. 调用平台 API 发送
4. 若失败，runtime 侧可按策略重试

## 地址格式

渠道地址一般使用：

```text
platform:identifier
```

例如：

- `discord:12345`
- `telegram:98765`
- `slack:C012345`
- `matrix:!roomid:matrix.org`

## 渠道职责边界

渠道层主要负责：

- 平台协议和鉴权
- 消息收发格式转换
- 基础元信息提取（sender、group、thread、mention 等）

真正的 agent 选择、session 复用、trigger 判定和 ambient context 处理，主要在 gateway runtime 中完成。

## 支持的渠道

仓库中已经支持或正在维护的渠道包括：

- Discord
- Telegram
- Slack
- Matrix
- WhatsApp
- Signal
- IRC
- Webhook

不同渠道在 parser 层允许的 fallback 行为可能不同，但最终都会汇总到统一 runtime。
