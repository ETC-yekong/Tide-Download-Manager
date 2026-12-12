# Tide 设计文档

> 一个跨平台、多连接、可断点续传的下载管理器（IDM / NDM 同类），
> 浏览器插件接管下载，常驻后台，体积尽量小；Linux 下适配 DE/WM 并原生支持 Wayland。

本文记录**已实现**的架构与取舍，以及后续路线图。协议细节见 [IPC.md](./IPC.md)。

---

## 1. 目标与约束

| # | 需求 | 落地方式 |
|---|------|----------|
| 1 | Linux / macOS / Windows | 纯 Rust，无平台专属运行时；同一份源码交叉编译 |
| 2 | 像 IDM/NDM 一样由浏览器插件抓取链接 | MV3 扩展 + Native Messaging，`tide-host` 桥接 daemon |
| 3 | 下载要快 | 多连接分段 + 动态段窃取（work stealing）+ 预分配 + pwrite |
| 4 | 常驻后台 | 独立 `tided` 守护进程，systemd/launchd/注册表自启，崩溃自动恢复 |
| 5 | 体积尽可能小 | `opt-level="z"` + fat LTO + strip + rustls（不链 OpenSSL）+ 关闭 HTTP/2 |
| 6 | Linux DE/WM 适配 | XDG 目录、SNI 托盘、portal、`user-dirs.dirs`、`x-scheme-handler/tide` |
| 7 | 原生 Wayland | GUI 用 winit 的 Wayland 后端 + Slint 软件渲染，不依赖 X11/XWayland |

非目标（当前）：BT/磁力、HLS 视频合并、DRM、Safari 扩展、多用户共享、云同步。

---

## 2. 技术选型

**Rust + tokio + reqwest(rustls) + Slint(Wayland, software renderer)。**

对比过的方案：

| 方案 | 二进制体积 | 空闲内存 | Wayland | 结论 |
|------|-----------|----------|---------|------|
| Electron | 80–150 MB | 80–200 MB | 靠 Chromium | 与"小而快"直接冲突，否 |
| Qt/C++ | 20–40 MB + 系统 Qt | 30–60 MB | 好 | 构建链重、跨平台分发麻烦，否 |
| Tauri | 5 MB + WebView | 40–80 MB | 依赖 WebKitGTK | WebView 体积不可控、Wayland 下偶发问题，否 |
| Go + gioui | 8–15 MB | 20 MB | 好 | 生态可用，但 TLS/HTTP 细粒度控制与体积不如 Rust，否 |
| **Rust + Slint** | **见 §7** | **< 30 MB** | **原生** | **采纳** |

关键点：

* **reqwest + rustls + webpki-roots**：不依赖系统 OpenSSL，Linux/macOS/Windows 行为一致，
  体积比 OpenSSL 方案小，交叉编译不需要目标平台的 C 库。
* **关闭 HTTP/2**：单主机大文件下载时，8 条 HTTP/1.1 连接 = 8 个拥塞窗口；
  HTTP/2 多路复用共用 1 个窗口，实测反而更慢。协议层用 `.http1_only()` 固定。
* **Slint + software renderer**：不依赖 GL/EGL 与 Qt，在 XWayland 缺失、GPU 驱动异常的
  Wayland 会话里也能启动；代价是复杂动画能力有限，对本项目足够。

---

## 3. 进程与数据流

```
┌──────────────┐  native messaging (4B LE length + JSON, stdio)
│ 浏览器扩展    │◄───────────────────────────────►┌────────────┐
│ Chrome/Edge  │                                  │ tide-host  │
│ Firefox      │                                  └─────┬──────┘
└──────────────┘                                        │ IPC: NDJSON over
                                                        │ $XDG_RUNTIME_DIR/tide/tide.sock (0600)
┌──────────────┐                                        ▼
│ tide (CLI)   │◄──────────────────────────────►┌────────────────┐
└──────────────┘                                │     tided      │
┌──────────────┐                                │  ┌──────────┐  │
│ tide-gui     │◄──────────────────────────────►│  │  engine  │  │
│ (Wayland)    │                                │  └────┬─────┘  │
└──────────────┘                                └───────┼────────┘
                                                        │ pwrite
                                                        ▼
                                              ~/Downloads/xxx.part → xxx
                                              xxx.tidemeta (断点信息)
```

设计原则：

1. **daemon 是唯一写者**。UI/CLI/插件都可随时断开，下载不受影响；断线重连后 `list` 即全量状态。
2. **协议是行分隔 JSON**，可用 `socat` 手工调试，服务端不认识的方法回 `unsupported`。
3. **单实例**由 socket bind 保证：绑定失败且能连上 → 已有 daemon，直接退出 0。
4. 所有进程共享 `tide-ipc`，端点、路径、序列化只有一份实现。

状态文件：

| 路径 | 内容 |
|------|------|
| `$XDG_DATA_HOME/tide/jobs.json` | 队列（原子写：tmp + rename） |
| `$XDG_CONFIG_HOME/tide/settings.json` | 设置 |
| `$XDG_RUNTIME_DIR/tide/tide.sock` | IPC，0600 |
| `<目标文件>.tidepart` | 预分配的部分文件 |
| `<目标文件>.tidemeta` | 分段游标、ETag、总长度，≤2 次/秒 |

把断点信息放在**目标文件旁边**而不是数据目录，好处是：换机器/丢数据目录也能续传，
且下载完成时两个 sidecar 一起删除，不留垃圾。

---

## 4. 下载引擎

### 4.1 探测（一次请求）

`GET` + `Range: bytes=0-0`：

* `206` → 服务器支持 Range；`Content-Range` 给出总长度；同时拿到 `ETag`/`Last-Modified`/
  `Content-Disposition`；
* `200` → 服务器忽略 Range，退化为单连接（总长度取 `Content-Length`）；
* `416` → 空文件或长度未知，按空文件处理。

只探测一次、只传 1 字节。比 HEAD 更可靠（很多 CDN 的 HEAD 不返回 `Accept-Ranges`）。

### 4.2 分段与调度

* 连接数 `N = clamp(用户设置, 1, 16)`，且保证每段 ≥ `min_segment_bytes`（默认 1 MiB）；
* 总长度未知、或 `< 2 × min_segment`、或服务器不支持 Range → 单连接；
* 预分配：`set_len(total)`（稀疏文件，跨平台，Windows 上比逐块 append 快一个数量级）；
* 每条连接只发**一次** Range 请求，流式读完整段；不在每个 chunk 上重建请求（省 RTT/TLS）。

### 4.3 动态分段（work stealing）

IDM 的核心体验：连接数不多，但最慢的那条不会拖住整体。

```
初始 8 段 ──► 某条连接提前下完
                     │
                     ├─ 找剩余字节最多的段
                     ├─ 把它的上半段"偷"过来（原子缩短 victim 的 end）
                     └─ 自己继续下，连接数始终不变
```

实现要点：

* `Segment.end` / `cursor` 是原子量，victim 在每次写之前重新读 `end`；
  被缩短后立刻停止，不会和新段重叠写坏数据；即使有 ≤1 个 chunk 的重叠，
  写入内容相同，只是进度统计会被 clamp。
* 未知长度段永远不参与窃取（`remaining() == u64::MAX` 的哨兵被显式排除）。
* 段数上限 128，防止碎片化；连接数恒定，不会因为分段变成 64 条连接。

### 4.4 写入

`pwrite` / `seek_write`（`util::write_at`）直接按偏移写，多个 worker 共用一个 `File`，
不需要加锁、不需要 seek，也不会互相踩游标。写入在 tokio 线程内联完成：
page cache 上的 8–64 KiB `pwrite` 是微秒级，`spawn_blocking` 的调度开销反而更大。

### 4.5 断点续传

* 每 500 ms 采样进度，最多每 1 s 落一次 `*.tidemeta`；暂停/失败时立即落盘；
* 恢复时校验：总长度一致、ETag（两边都有时）一致、段游标在 `[start, end+1]` 内、段覆盖完整，
  任一不满足就**从头开始**（宁可不续传，也不产出坏文件）；
* 续传请求带 `If-Range`，服务器换了内容会返回 `200`，触发单连接重下而不是拼接新旧数据；
* 完成时 `sync_all` → `rename(part → dest)`；目标已存在则自动改名 `name (1).ext`，绝不静默覆盖。

### 4.6 限速

全局令牌桶，所有连接共享（所以是**总**限速而非每连接）；
`rate == 0` 时每个 chunk 只多一次原子读。速率可运行时修改，等待按 ≤200 ms 分片，
暂停时能及时打断。

### 4.7 失败处理

* 5xx / 429 / 网络错误：指数退避重试 8 次（250 ms → 8 s，带抖动），
  流中断则从当前游标续请求；
* 遇到 `200` 回应中间段的 Range：判定服务器忽略 Range，整体回滚为单连接重下一次；
* 4xx（401/403/404）：立即失败，错误信息带 HTTP 状态；
* 连接提前 EOF 超 30 次：任务失败并保留断点，用户可 `retry`。

---

## 5. 浏览器接管

### 5.1 为什么用 Native Messaging

浏览器扩展不能直接连本地 socket；Native Messaging 是唯一有官方支持、不需要本地 HTTP 服务的通道。
Chrome 会校验 `allowed_origins` 中的扩展 ID，Firefox 校验 `allowed_extensions`，
因此**任何网页**都不能调用 host（比"本地 HTTP 端口 + token"安全得多）。

### 5.2 接管策略

| 浏览器 | 手段 | 说明 |
|--------|------|------|
| Chrome / Edge / Brave | `downloads.onDeterminingFilename` | 下载刚创建、文件名确定前触发；取消浏览器下载并把 URL/Referer/Cookie 交给 Tide |
| Firefox | `downloads.onCreated` + `cancel` | 无 `onDeterminingFilename`，会看到一次瞬间的浏览器下载 |
| 通用 | 右键菜单 / Alt+Click / 悬浮按钮 | 明确用户意图，不依赖拦截 API |

扩展侧过滤：`http(s)`、大小 ≥ 阈值（默认 1 MiB）、非 Tide 自己发起的任务，
并用 `storage.local` 记录已接管 URL，避免"取消 → 被再次捕获"的循环。

### 5.3 可靠性

* Service Worker 会被回收：端口 `onDisconnect` 自动重连，并每 20 s `ping` 保活；
* host 崩溃/未安装：扩展显示明确的安装指引（`tide-host install ...`），不静默失败；
* host 与 daemon 解耦：host 退出不影响下载；daemon 不在时 host 会尝试拉起（`ensure_daemon`）。

---

## 6. 常驻与自启

| 平台 | 方式 |
|------|------|
| Linux | systemd user unit `tide.service`（`Restart=on-failure`）+ `~/.config/autostart/tide.desktop` 兜底 |
| macOS | `~/Library/LaunchAgents/dev.tide.daemon.plist`（`KeepAlive`） |
| Windows | `HKCU\...\Run` + Inno Setup 安装器；无窗口启动（`CREATE_NO_WINDOW`） |

其他细节：

* `tide`/`tide-host`/`tide-gui` 在需要时 `ensure_daemon()`：连不上 → 以新进程组启动 `tided` → 100 ms 轮询直到可用。
* daemon 忽略 `SIGHUP`，关终端不会带走下载；`SIGTERM` 触发优雅退出（保存队列与断点）。
* 启动时 `auto_resume`（默认开）把上次中断的任务重新排队——崩溃/重启后自动继续。
* 空闲时只有一个 epoll wait：无轮询、无定时器（ticker 只在有活动任务时存在）。

---

## 7. 体积与性能预算

release profile：`opt-level="z"`、`lto="fat"`、`codegen-units=1`、`panic="abort"`、`strip`。

实测（Linux x86_64，本仓库 `target/release`）：

| 二进制 | 大小 | 职责 |
|--------|------|------|
| `tided`    | 3.0 MB | 常驻守护进程（引擎 + IPC） |
| `tide`     | 898 KB | 命令行客户端 |
| `tide-host`| 870 KB | 浏览器原生消息宿主 + manifest 安装 |
| `tide-gui` | 11 MB  | Wayland 桌面端（Slint + 软件渲染，可选） |

（对应

```bash
cargo build --release -p tided -p tide-cli -p tide-host -p tide-gui
```

，Linux x86_64，含 rustls/TOFU 根证书与全部序列化代码；不链 OpenSSL。
3 MB 的 daemon 已含完整引擎、断点续传与 IPC 服务；GUI 因 Slint 框架（字体渲染、窗口化、组件库）
较大，但按需安装，daemon/CLI/host 保持最小。）

优化手段与预期：

| 手段 | 效果 |
|------|------|
| rustls + webpki-roots（不链 OpenSSL） | 免去 libssl 依赖，少 ~1 MB 动态符号 |
| 关闭 HTTP/2 | 少一个协议栈 |
| `panic=abort` + strip | 少 ~30–40% 调试/展开信息 |
| 不引入 GUI 框架到 daemon | `tided` 保持最小依赖集 |
| musl 静态链接（可选） | 单文件可拷到任意发行版，代价 +~1 MB |

引擎实测（`cargo test -p tide-core --test engine`，服务端**每连接**限速 4 MiB/s：

| 连接数 | 耗时 | 吞吐 | 加速比 |
|--------|------|------|--------|
| 1 | 2.01 s | 3.98 MiB/s | 1× |
| 8 | 0.26 s | 30.3 MiB/s | **7.6×** |

（8 MiB 文件，测试服务器对**每条连接**限速 4 MiB/s。）

这是在"服务器限制单连接速度"的真实场景下的收益；如果服务器本身带宽充足且不限连接，
加速比会趋近 1x，但不会更慢（连接数与分段按需收敛）。

---

## 8. Linux DE/WM 与 Wayland

### 8.1 已实现的适配

* **XDG 规范**：data/config/runtime 目录、`XDG_RUNTIME_DIR`（缺失时回退到私有 tmp 目录）；
* **本地化下载目录**：解析 `~/.config/user-dirs.dirs` 的 `XDG_DOWNLOAD_DIR`，
  中文/自定义 Downloads 目录不会被写死成 `~/Downloads`；
* **托盘**：StatusNotifierItem（D-Bus），KDE/XFCE/Cinnamon/Waybar 原生支持；GNOME 需 AppIndicator 扩展；
  niri/sway 等无内置托盘，靠 Waybar 的 `tray` 模块；
* **打开文件/目录**：`xdg-open`，不依赖 GTK；
* **URL scheme**：`.desktop` 注册 `x-scheme-handler/tide`，`tide://` 链接可唤醒 GUI；
* **自启**：systemd user unit 为主，autostart .desktop 为辅；
* **文件选择器**：走 XDG Desktop Portal（`org.freedesktop.portal.FileChooser`），
  不绑定 GTK/Qt；
* **Wayland 原生**：`backend-winit-wayland` + software renderer，不加载 X11 后端，
  不假设能设置窗口位置、置顶或全局热键（Wayland 协议不提供）。

### 8.2 明确不做的 X11 技巧

| 技巧 | 原因 |
|------|------|
| 全局热键 `XGrabKey` | Wayland 下无效；需要 `org.freedesktop.portal.GlobalShortcuts`（KDE/GNOME 支持，wlroots 系参差） |
| 剪贴板监听抓链接 | Wayland 禁止无焦点读剪贴板；需要 `wlr-data-control` 特权协议，默认关闭 |
| 窗口置顶/定位 | Wayland 无协议；用 layer-shell 会变成"面板"而非普通窗口 |
| 悬浮下载面板贴到浏览器窗口上 | 需要跟踪其他窗口几何，Wayland 不暴露 |

这些功能在 X11 会话仍可用（编译期不做区分，运行期检测 `WAYLAND_DISPLAY`），
但产品上按"Wayland 优先、缺失不报错"处理。

### 8.3 DE 兼容矩阵

| 环境 | 托盘 | 自启 | 门户 | 备注 |
|------|------|------|------|------|
| GNOME 45+ | 需 AppIndicator 扩展 | systemd | ✓ | 无扩展时降级为桌面通知 |
| KDE Plasma 6 | ✓ 原生 SNI | systemd | ✓ | 最佳体验 |
| XFCE 4.18 | ✓（状态栏插件） | autostart | ✓ | |
| Cinnamon / MATE | ✓ | autostart | ✓ | |
| sway / Hyprland / niri | Waybar `tray` 模块 | systemd | ✓ | 无 Waybar 时无托盘，CLI/GUI 正常 |
| X11 任意 WM | ✓ | 两者皆可 | ✓ | |

---

## 9. 安全模型

* socket 目录 0700、socket 0600：只有当前用户能控制 daemon；
* Native Messaging 白名单：只有指定扩展 ID 能调用 host；
* 文件名清洗：去掉 `/ \ : * ? " < > |` 与控制字符、Windows 保留名（`CON`/`NUL`…）、
  截断保留扩展名；永远只写用户指定目录下的单层文件名；
* 不执行 shell、不解析 HTML、不跟随 `file://`；只允许 `http(s)`；
* TLS 使用 rustls + Mozilla 根证书；企业 MITM 代理需要用户显式配置（见路线图）；
* 队列/设置是明文 JSON，不含凭据；Cookie 只保存在内存与 `jobs.json`（用户主动传入时），
  不写日志。

---

## 10. 项目结构

```
crates/
  tide-ipc/    协议类型、NDJSON 分帧、socket/管道、原生消息分帧、路径约定
  tide-core/   引擎：探测、分段、窃取、限速、续传、队列、持久化
  tided/       守护进程：IPC 服务、单实例、信号、优雅退出
  tide-cli/    命令行客户端（add/ls/pause/resume/rm/watch/settings/daemon）
  tide-host/   浏览器原生消息宿主 + 各浏览器 manifest 安装
  tide-gui/    Wayland 桌面端（Slint）
extension/     Chrome/Edge MV3 + Firefox 扩展
packaging/     systemd/desktop/PKGBUILD/deb/rpm/AppImage/macOS/Windows 安装脚本
docs/          DESIGN / IPC / INSTALL / LINUX
scripts/       smoke.sh、range_server.py（带限速的测试服务器）、构建脚本
```

常用命令：

```bash
cargo test -p tide-core          # 引擎单测 + 端到端（含 7.6x 加速验证）
bash scripts/smoke.sh            # 真实 daemon + CLI + native host 全链路
cargo build --release -p tided -p tide-cli -p tide-host
```

---

## 11. 路线图

**P0（本仓库已实现）**
多连接分段下载、动态分段、断点续传、暂停/恢复/重试、全局限速、
CLI、daemon、native messaging、MV3/Firefox 扩展、manifest 安装、Linux/Windows/macOS 打包脚本。

**P1（下一步）**
1. GUI 完整性：任务详情、速度曲线、拖拽 URL、托盘菜单；
2. 视频嗅探（HLS/DASH 分片合并、`m3u8`）——IDM 的核心卖点之一；
3. 代理支持（HTTP/SOCKS5 + PAC），企业根证书导入；
4. 校验和（SHA-256）与"下载后自动打开"；
5. 计划任务/带宽时段策略、按站点规则（线程数/目录）。

**P2**
多源镜像加速（Metalink）、FTP/SFTP、Safari 扩展、
Flatpak/Snap（注意：沙箱内浏览器无法使用 native messaging，需宿主安装 host）、
崩溃安全的 WAL 队列（当前 JSON + rename 已满足单用户规模）。

---

## 12. 已知限制

1. 不支持 HTTP/2 多路复用（刻意取舍，见 §2）；
2. 服务器不支持 Range 时无法多线程，也无法续传；
3. 需要登录/Cookie 的站点由扩展或 `-H "Cookie: ..."` 提供，暂无内置登录态管理；
4. 托盘依赖 StatusNotifier host；纯 Wayland 且无 Waybar 的会话没有托盘图标；
5. 队列为单用户设计，没有多用户隔离；
6. 浏览器商店上架尚未处理（Chrome Web Store / AMO 的审核与 ID 绑定属于发布流程）。
