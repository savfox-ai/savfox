# Device pairing

## Pair a device in the gateway

1. Open **Devices → Pair device** (`/devices/pair`) with pairing permission. Enter the node ID and device ID from the device, then select **Generate pairing code**.
2. Check the IDs shown alongside the verification code. Creating a request leaves it pending. Keep the code private.
3. Open **Nodes → Device pairing requests**. Check the node, device and request time before accepting. Reject unfamiliar requests.
4. Select an approved node to rotate or revoke its token. Token controls require both the device ID and the current pairing request ID. Renaming a node changes its display name without changing its pairing status or IDs.

## WebSocket methods

The pairing methods and `node.rename` require Pairing scope. These examples use placeholder IDs.

```json
{"jsonrpc":"2.0","id":1,"method":"node.pair.request","params":{"node_id":"laptop","device_id":"device-1","device_name":"Office laptop"}}
```

The result includes `request.requestId` and `request.verificationCode`. To check a code, call `node.pair.verify` with `{"code":"ABCD1234"}`. A valid code alone does not indicate approval. Check the returned status.

```json
{"jsonrpc":"2.0","id":2,"method":"node.pair.list","params":{"pending_only":true}}
```

Each entry in `requests` contains `requestId`, `nodeId`, `deviceId`, `deviceName`, `status` and `createdAt` (Unix milliseconds). This view omits credentials. Use the exact request ID for approval or rejection.

```json
{"jsonrpc":"2.0","id":3,"method":"node.pair.approve","params":{"request_id":"request-1"}}
```

Approval returns the device token in `result.request.token`. Keep it out of logs. To reject, use `node.pair.reject` with the same parameter shape.

## Manage nodes and tokens

- `node.list` accepts `{"compact":true}` to omit the capability catalog. `node.describe` takes `node_id` for the selected node.
- `node.rename` takes `{"node_id":"laptop","name":"Studio laptop"}` and updates the latest pairing record.
- `device.pair.list` returns approved and revoked devices. Use `device.token.rotate` or `device.token.revoke` with `{"device_id":"device-1","request_id":"request-1"}`. Use the `request_id` from `node.list` to guard against changes since the page loaded.
