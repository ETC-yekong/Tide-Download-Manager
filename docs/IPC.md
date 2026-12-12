# Tide IPC 协议

本文档是 `tided`、`tide`、`tide-host`、`tide-gui` 与浏览器扩展之间的唯一契约。
改协议时请同时更新本文件、`crates/tide-ipc/src/lib.rs` 与 `PROTOCOL_VERSION`。

## 1. 传输层

| 平台 | 端点 |
| --- | --- |
| Linux | `$XDG_RUNTIME_DIR/tide/tide.sock`（缺失时 `$TMPDIR/tide-<user>/tide.sock`），权限 `0600`，目录 `0700` |
| macOS | `$TMPDIR/tide/tide.sock`（等价于每用户私有目录） |
| Windows | 命名管道 `\\.\pipe\tide-<user>` |

覆盖顺序：`TIDE_SOCKET` 环境变量 → 平台默认值。

* 帧格式：**一行一个 JSON 对象**，UTF-8，`\n` 结尾，单帧上限 8 MiB。
* 单实例：daemon 绑定端点失败即退出；残留的 socket 文件会被清理。
* 客户端可随时连接/断开，状态完全由 daemon 持有。

## 2. 信封

请求：

```json
{"id": 7, "method": "add", "params": {"url": "https://example.com/a.iso"}}
```

成功响应：

```json
{"id": 7, "ok": true, "result": {"id": "a1b2c3d4", "status": "downloading"}}
```

失败响应：

```json
{"id": 7, "ok": false, "error": {"code": "invalid_params", "message": "url is not http(s)"}}
```

错误码（稳定）：`invalid_params`、`not_found`、`unsupported`、`io`、`internal`、
`protocol`、`timeout`、`disconnected`、`busy`、`canceled`。

`id` 由客户端自增，daemon 原样回填；服务端推送的事件不带 `id`。

## 3. 方法表

| method | params | result |
| --- | --- | --- |
| `ping` | `null` | `PingInfo` |
| `add` | `AddParams` | `JobView` |
| `list` | `{}` | `JobView[]` |
| `get` | `{"id": "..."}` | `JobView` |
| `pause` | `{"id": "..."}` | `JobView` |
| `resume` | `{"id": "..."}` | `JobView` |
| `retry` | `{"id": "..."}` | `JobView`（失败任务清空进度重来） |
| `cancel` | `{"id": "..."}` | `JobView`（停止并标记 `cancelled`，丢弃进度；终态任务被拒绝） |
| `remove` | `{"id":"...","delete_files":false}` | `null` |
| `pause_all` / `resume_all` | `{}` | `null` |
| `settings_get` | `null` | `Settings` |
| `settings_set` | 任意字段子集 | `Settings`（完整值） |
| `stats` | `null` | `StatsView` |
| `subscribe` | `{}` | `{"ok": true}`，随后该连接收到事件 |
| `shutdown` | `{}` | `null`（优雅退出，保存队列） |

### AddParams

```json
{
  "url": "https://example.com/big.iso",
  "filename": "big.iso",
  "dir": "/home/me/Downloads",
  "category": "videos",
  "connections": 8,
  "headers": {"Referer": "https://example.com/", "Cookie": "a=b"},
  "start": true
}
```

除 `url` 外全部可选。`connections` 会被归一化为 4–32 的 4 倍数预设值，
并夹取到 `Settings.max_connections`。`category` 在 `categorize_by_type` 开启时
覆盖按文件名扩展名推导的分类目录。
文件名解析顺序：显式 `filename` → `Content-Disposition`（含 RFC 5987 `filename*`）
→ URL 末段 → `download`。重名时追加 ` (1)`。

### JobView

```json
{
  "id": "a1b2c3d4",
  "url": "https://example.com/big.iso",
  "filename": "big.iso",
  "dir": "/home/me/Downloads",
  "dest": "/home/me/Downloads/big.iso",
  "category": "",
  "status": "downloading",
  "total_bytes": 1073741824,
  "downloaded_bytes": 536870912,
  "speed_bps": 24117248,
  "connections": 8,
  "active_connections": 8,
  "eta_secs": 22,
  "error": null,
  "created_at": 1765000000,
  "completed_at": null,
  "segments": [{"index": 0, "start": 0, "end": 134217727, "cursor": 67108864}]
}
```

`status`: `queued` | `connecting` | `downloading` | `paused` | `completed` | `failed` | `cancelled`。
`total_bytes == 0` 表示服务器未给长度（此时退化为单连接、不可断点续传）。
`category` 为分类子目录名（`videos`/`audio`/`images`/`documents`/`archives`/`programs`/`others`，
未开启分类时为 `""`）。

### Settings

```json
{
  "download_dir": "/home/me/Downloads",
  "max_connections": 8,
  "max_concurrent_jobs": 3,
  "speed_limit_bps": 0,
  "min_segment_bytes": 1048576,
  "auto_resume": true,
  "notify_on_complete": true,
  "categorize_by_type": false,
  "user_agent": "Mozilla/5.0 ... Tide/0.4.0"
}
```

`max_connections` 会被归一化为 4–32 的 4 倍数预设值。
`categorize_by_type` 开启后，新任务按扩展名存入下载目录下的
`videos`/`audio`/`images`/`documents`/`archives`/`programs`/`others` 子目录。

## 4. 事件（`subscribe` 之后）

```json
{"event": "hello", "version": "0.4.0", "pid": 4242, "protocol": 1}
{"event": "job", "job": { ...JobView... }}
{"event": "removed", "id": "a1b2c3d4"}
{"event": "stats", "speed_bps": 32000000, "active_jobs": 2, "downloaded_bytes": 123456789}
{"event": "notice", "level": "info", "message": "big.iso 下载完成"}
```

* `hello` 每条订阅连接只发一次，客户端据此判断 daemon 版本。
* `job` 在状态变化时立即发送，下载中约每 500 ms 发送一次进度。
* 事件可能乱序丢失（广播队列满时丢弃最旧的），因此 `job` 是**全量快照**而不是增量，
  客户端永远可以用它覆盖本地状态。

## 5. 浏览器原生消息（扩展 ↔ `tide-host`）

浏览器侧使用 Chrome 的 4 字节小端长度前缀 + JSON 帧。`tide-host` 负责与 daemon
之间的协议转换，因此扩展完全不需要懂 Unix socket。

扩展 → host：

```json
{"type": "ping"}
{"type": "add", "url": "https://example.com/f.zip", "filename": "f.zip",
 "headers": {"Referer": "https://example.com/"}, "connections": 8}
{"type": "list"}
{"type": "pause", "id": "a1b2c3d4"}
{"type": "resume", "id": "a1b2c3d4"}
{"type": "retry", "id": "a1b2c3d4"}
{"type": "cancel", "id": "a1b2c3d4"}
{"type": "remove", "id": "a1b2c3d4"}
{"type": "settings"}
{"type": "open"}          // 唤起 GUI（若安装）或打开下载目录
```

host → 扩展：

```json
{"type": "pong", "version": "0.4.0", "daemon": true, "protocol": 1}
{"type": "added", "ok": true, "job": { ...JobView... }}
{"type": "jobs", "jobs": [ ...JobView... ], "stats": { ...StatsView... }}
{"type": "ok", "result": {}}
{"type": "error", "code": "daemon_missing", "message": "..."}
```

约定：

* host 启动后先发 `pong`，扩展据此点亮工具栏图标。
* host **禁止**写 stdout 日志（stdout 属于协议），日志写 stderr 或文件。
* 扩展每 20 s 发一次 `ping` 保活，避免 Service Worker 被回收后端口静默失效；
  端口 `onDisconnect` 时自动重连。
* `add` 成功返回后扩展应取消浏览器自己的下载任务。

## 6. 兼容性

* 客户端必须忽略未知字段与未知事件类型。
* 新增可选参数不需要改 `PROTOCOL_VERSION`；删除/改名必须改。
* daemon 对未知 method 返回 `{"code":"unsupported"}`，客户端可据此降级。
