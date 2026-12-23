# `mobile/peer-client` (`sb-mobile-peer-client`)

SchrodingerBox 共享 Rust 移动端通信客户端（独立 Cargo workspace，不纳入根仓库桌面端 `members`），直接复用 `workbench-core` 的真实密码学、配对与 Peer RPC 实现：

- `HostIdentity::load_or_generate`：Ed25519 密钥与自签 X.509 证书持久化到 Android `filesDir`（或 iOS App Sandbox）。
- `decode_pairing_v2_code`：离线解析 `sbpair2:`（兼容 `wbpair2:`），返回权限摘要供扫码/粘贴后核对（绝不暴露 `secret`）。
- `redeem_peer_invite_over_tls`：走 `sb-pair/1` TLS 1.3 首次配对握手（TCP 直连优先，自动回落 WSS `sb-relay`）。
- `LivePeerTrustStore` + `PeerMtlsConnector` + `PeerRpcClient`：走 `workbench-peer/1` 日常 mTLS 长连接，支持自动重连指数退避与推送事件流。

## 跨语言入口与线程约束

### 1. Android JNI (`#[cfg(target_os = "android")]`)

Kotlin 侧声明：

```kotlin
package com.schrodingerbox.mobile.bridge

object NativePeerBridge {
    init {
        System.loadLibrary("sb_mobile_peer_client")
    }

    external fun nativeInvoke(commandJson: String): String?
}
```

### 2. C-ABI（iOS SwiftUI / 原生调用方）

```c
char *sb_mobile_invoke(const char *command_json);
void sb_mobile_free_string(char *ptr);
```

两条入口均直接委托给同一个 `dispatch_command_json(&str) -> String`。

> **重要线程约束**：`nativeInvoke` 与 `sb_mobile_invoke` 均为**同步阻塞调用**（内部通过 Tokio `block_on` 等待网络/TLS I/O，或通过 `Condvar` 阻塞等待 `poll_events(timeout_ms)`）。**严禁在 Android 主线程（UI/Main Thread）或 iOS 主线程直接调用**；必须调度在 `Dispatchers.IO`、专用后台线程或前台保活 Service 线程中执行。

## 统一响应信封

所有命令均返回如下 JSON：

```json
{
  "ok": true,
  "data": { ... }
}
```

失败时返回：

```json
{
  "ok": false,
  "error_code": "string_code",
  "error_message": "human readable reason"
}
```

## 枚举值约定

以下字段在传入命令 JSON 时均支持**大小写不敏感**解析（兼容 `workbench-core` 默认 PascalCase 与移动端常用小写）：

- `harness`：`Codex` / `Pi` / `Agy`（兼容 `codex` / `pi` / `agy`）
- `thinking_level`（可选）：`Off` / `Low` / `Medium` / `High` / `XHigh` / `Max` / `Ultra`（兼容 `off` / `low` / `medium` / `high` / `xhigh` / `x_high` / `x-high` / `max` / `ultra`）

注意：服务端**返回**的响应 JSON（如 `get_capabilities`、`list_threads`、`create_thread`）中的 `HarnessKind` 与 `ThinkingLevel` 保持 `workbench-core` 的标准 PascalCase 序列化格式（如 `"Codex"`、`"High"`）。

## JSON 命令契约（按 `cmd` 标签分发）

| `cmd` | 请求参数 | 成功 `data` |
| --- | --- | --- |
| `init` | `{ "cmd": "init", "data_dir": "/data/.../files/peer" }` | `{ "mobile_host_id", "mobile_cert_fp" }` |
| `preview_invite` | `{ "cmd": "preview_invite", "code": "sbpair2:..." }` | `{ "invite_id", "issuer_host_id", "issuer_display_name", "issuer_cert_fp", "workspace_count", "harness_count", "model_count", "capability_tags", "expires_at_ms", "expired", "has_direct_endpoints", "has_relay", "grant_digest" }` |
| `enroll_invite` | `{ "cmd": "enroll_invite", "code": "sbpair2:...", "device_name": "Pixel 9" }` | `PairedHostRecord`（供 Android 本地持久化） |
| `connect_host` | `{ "cmd": "connect_host", "host": PairedHostRecord }` | `HostConnectionStatus` |
| `disconnect_host` | `{ "cmd": "disconnect_host", "host_id": "wb-..." }` | `HostConnectionStatus` |
| `host_connection_status` | `{ "cmd": "host_connection_status", "host_id": "wb-..." }` | `HostConnectionStatus` |
| `list_shared_workspaces` | `{ "cmd": "list_shared_workspaces", "host_id": "wb-..." }` | `ListSharedWorkspacesResponse` |
| `get_capabilities` | `{ "cmd": "get_capabilities", "host_id": "wb-...", "shared_workspace_id"?: "..." }` | `RemoteCapabilitiesResponse` |
| `list_threads` | `{ "cmd": "list_threads", "host_id": "wb-...", "shared_workspace_id"?, "search"?, "cursor"?, "limit"? }` | `ListRemoteThreadsResponse` |
| `subscribe_thread` | `{ "cmd": "subscribe_thread", "host_id": "wb-...", "thread_id": "...", "shared_workspace_id"?, "after_seq"?, "tail_limit"? }` | `SubscribeThreadViewResponse` |
| `unsubscribe_thread` | `{ "cmd": "unsubscribe_thread", "host_id": "wb-...", "subscription_id": 1 }` | `{ "unsubscribed": true\|false, "subscription_id": 1 }` |
| `load_transcript_snapshot` | `{ "cmd": "load_transcript_snapshot", "host_id": "wb-...", "thread_id": "...", "shared_workspace_id"?, "before_seq"?, "after_seq"?, "limit"? }` | `TranscriptPage` |
| `send_message` | `{ "cmd": "send_message", "host_id": "wb-...", "thread_id": "...", "message": "...", "shared_workspace_id"? }` | 服务端回包 JSON |
| `stop_thread` | `{ "cmd": "stop_thread", "host_id": "wb-...", "thread_id": "...", "shared_workspace_id"?, "reason"? }` | 服务端回包 JSON |
| `create_thread` | `{ "cmd": "create_thread", "host_id": "wb-...", "shared_workspace_id": "...", "harness": "Codex"\|"codex"\|"Pi"\|"pi"\|"Agy"\|"agy", "first_prompt": "...", "model_id"?, "thinking_level"? }` | `RemoteCreateThreadResponse` |
| `update_thread_config` | `{ "cmd": "update_thread_config", "host_id": "wb-...", "thread_id": "...", "shared_workspace_id"?, "model_id"?, "thinking_level"? }` | `RemoteUpdateThreadConfigResponse` |
| `resolve_interaction` | `{ "cmd": "resolve_interaction", "host_id": "wb-...", "thread_id": "...", "interaction_id": "...", "resolution_json": string \| object, "shared_workspace_id"? }` | `RemoteResolveInteractionResponse` |
| `list_dir` | `{ "cmd": "list_dir", "host_id": "wb-...", "shared_workspace_id": "...", "rel_path"?, "limit"? }` | `RemoteListDirResponse` |
| `read_file` | `{ "cmd": "read_file", "host_id": "wb-...", "shared_workspace_id": "...", "rel_path": "...", "max_bytes"? }` | `RemoteReadFileResponse` |
| `list_changes` | `{ "cmd": "list_changes", "host_id": "wb-...", "thread_id": "...", "shared_workspace_id"? }` | `RemoteListChangesResponse` |
| `poll_events` | `{ "cmd": "poll_events", "timeout_ms": 5000 }` | `{ "events": MobileBridgeEvent[] }` |

### `resolution_json` 示例

- 审批：`{"kind":"approval","approved":true,"note":null}`
- 单题提问：`{"kind":"question","selected_options":["opt-1"],"free_text":null,"cancel":false}`
- 多题提问：`{"kind":"multi_question","answers":[{"prompt_id":"p1","selected_options":["a"],"free_text":null}],"cancel":false}`

### `MobileBridgeEvent` 类型（`poll_events` 返回）

- `{"type":"host_state_changed","host_id":"...","connected":true,"detail":"..."}`
- `{"type":"thread_stream_event","host_id":"...","subscription_id":1,"thread_id":"...","event_json":{...}}`
- `{"type":"notification","notification_id":"...","host_id":"...","host_name":"...","thread_id":"...","thread_title":"...","kind":"task_completed"|"approval_required"|"question_required","summary":"...","created_at_ms":1750000000000}`

## 重连与重新订阅契约

- 实时会话订阅（`subscribe_thread`）**严格按单次 mTLS 连接生命周期存活**；当网络抖动导致底层 mTLS 连接断开时，桌面端会自动释放旧连接的全部订阅。
- 底层自动重连任务会在连接恢复后向 `poll_events` 推送 `{"type":"host_state_changed","host_id":"...","connected":true,"detail":"reconnected via ..."}`。
- 上层 UI / 前台 Service 收到 `host_state_changed` 且 `connected == true` 时，**必须对当前关注的会话重新调用 `subscribe_thread`**（可携带本地已见最大 `after_seq`）以恢复实时流推送。
