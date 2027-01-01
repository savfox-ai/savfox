# 设备配对

## 在网关中配对设备

1. 使用有配对权限的账号打开“设备 → 设备配对”（`/devices/pair`），输入设备提供的节点 ID 和设备 ID，点击“生成配对码”。
2. 核对配对码旁的两个 ID。生成配对码后，请求仍需审批。请妥善保管配对码。
3. 在“节点 → 设备配对请求”中核对节点、设备和申请时间，确认后再接受。拒绝来源不明的请求。
4. 选择已批准且有设备 ID 的节点，可轮换或撤销令牌。重命名只修改显示名称，原来的配对状态和标识保持不变。

## WebSocket 方法

配对操作和 `node.rename` 需要 Pairing 权限。以下 ID 均为示例。

```json
{"jsonrpc":"2.0","id":1,"method":"node.pair.request","params":{"node_id":"laptop","device_id":"device-1","device_name":"办公电脑"}}
```

结果包含 `request.requestId` 和 `request.verificationCode`。调用 `node.pair.verify` 时传入 `{"code":"ABCD1234"}`。即使配对码有效，也需检查返回的审批状态。

```json
{"jsonrpc":"2.0","id":2,"method":"node.pair.list","params":{"pending_only":true}}
```

`requests` 中每条记录包含 `requestId`、`nodeId`、`deviceId`、`deviceName`、`status` 和以毫秒表示的 Unix 时间戳 `createdAt`。此视图省略令牌和验证码。审批时使用目标请求的 ID。

```json
{"jsonrpc":"2.0","id":3,"method":"node.pair.approve","params":{"request_id":"request-1"}}
```

审批通过后，设备令牌位于 `result.request.token`，请勿写入日志。拒绝请求使用 `node.pair.reject`，参数格式相同。

## 管理节点和令牌

- `node.list` 可传入 `{"compact":true}` 省略能力目录。查询单个节点详情时向 `node.describe` 传入 `node_id`。
- `node.rename` 使用 `{"node_id":"laptop","name":"工作室电脑"}` 更新最近的配对记录。
- `device.pair.list` 返回已批准或已撤销的设备。调用 `device.token.rotate` 或 `device.token.revoke` 时传入 `{"device_id":"device-1","request_id":"request-1"}`。使用 `node.list` 返回的 `request_id`，网关会确认该请求仍是当前已批准的配对记录。
