# Tide Download Manager — 轻量、高速、可续传的下载管理器

![license](https://img.shields.io/badge/license-MIT-blue)
![rust](https://img.shields.io/badge/rust-1.80+-orange)
![platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)
![version](https://img.shields.io/badge/version-0.4.0--dev-blue)

Tide Download Manager 是 IDM / NDM 同类的下载管理器：**浏览器插件接管下载 → 后台 daemon 多连接分段下载 →
断点续传 → 下载完成自动收尾**。核心引擎约 3 MB、常驻后台，原生 Wayland GUI 适配各类 Linux DE/WM，并支持 Windows / macOS 桌面端。

```
浏览器 (Chrome/Edge/Firefox)
   │ native messaging
   ▼
tide-host ──► tided（常驻守护进程，多连接分段下载）
   ▲              │ 断点信息写在目标文件旁 *.tidepart / *.tidemeta
tide ══════════╝   ▼
tide-gui        ~/Downloads/文件.part ─► 完成时 rename
```

> [!WARNING]
> **插件暂未上传应用商店，当前软件无法正常使用浏览器接管功能。**
>
> 浏览器扩展尚未发布到 Chrome Web Store / Edge Add-ons / Firefox AMO。
> 在插件上架之前，软件虽然可以通过命令行添加下载任务，但**浏览器下载接管功能不可用**——
> 插件无法与后台宿主（`tide-host`）建立原生消息通道，点击插件图标会显示未连接。
>
> 插件上架后将在此处更新安装说明；如急需使用，可关注后续的商店发布公告。

## 特性

| | |
|---|---|
| ⚡ 多连接分段 | 8 MiB 文件在每连接限速 4 MiB/s 的服务器上实测 **7.6× 加速**（8 连接 0.26 s vs 单连接 2.0 s） |
| 🔄 动态分段 | 连接数恒定，最慢的连接会被其他连接以"工作窃取"方式接管（128 段上限） |
| 💾 断点续传 | 暂停/崩溃/断电后 `resume` 从游标继续；ETag / If-Range 防拼接坏数据 |
| 🖥 浏览器接管 | Chrome/Edge/Brave/Firefox MV3 扩展 + Native Messaging（凭扩展 ID 白名单，任何网页无法调用）— **待商店上架** |
| 💤 常驻后台 | `tided` 单实例守护进程；systemd user unit / launchd / 注册表自启；空闲仅一个 epoll wait |
| 🪶 体积小 | release 构建：`tided` 3.0 MB / `tide` 898 KB / `tide-host` 869 KB；不链 OpenSSL |
| 🖥 跨平台 GUI | Slint + winit 桌面端：Linux 用原生 Wayland（无 X11 依赖）、Windows/macOS 用系统原生窗口，统一软件渲染 |
| 🎨 可定制外观 | GUI 支持跟随系统/浅色/深色三种模式，8 种主题色可选，设置可持久化 |
| 🛡 安全 | socket 0600、文件名清洗、只写用户指定目录、不执行 shell |

## 快速开始

```bash
# 1. 构建
cargo build --release -p tided -p tide-cli -p tide-host -p tide-gui

# 2. 启动守护进程并通过命令行下载（当前可用方式）
./target/release/tided &
./target/release/tide add "https://example.com/big-file.zip" -c 8
./target/release/tide ls          # 进度
./target/release/tide watch       # 实时刷新

# 3. 启动桌面端（Linux Wayland / Windows / macOS）
./target/release/tide-gui
```

CLI 子命令：

```
tide add <url> [-c 连接数] [-d 目录] [--start/--no-start] [-H "Header: value"]
tide ls / watch / pause <id> / resume <id> / retry <id> /
tide rm <id> [--delete-files] / stats / settings / ping /
tide daemon start|stop|status
tide open <id>            # 打开已下载文件
```

> 提示：GUI 顶部显示的版本号来自当前连接的 daemon（`tided`），升级后需重启 daemon 才会显示新版本。

## 浏览器扩展

`extension/` 目录是可加载的 MV3 扩展（Chrome/Edge/Brave 共用一份，Firefox 一份）。
**当前扩展尚未上传应用商店，浏览器接管功能暂不可用。**

扩展权限最小化：`downloads`、`nativeMessaging`、`storage`（仅本机，不上传任何数据）。

接管策略：Chrome 系用 `downloads.onDeterminingFilename`（下载创建时无缝接管）；
Firefox 用 `onCreated` + `cancel`（会闪一次浏览器下载）；另有右键菜单 / Alt+点击 / 悬浮按钮兜底。
插件自动过滤 < 1 MiB 的下载、非 http(s) 的链接、以及 Tide 自己发起的任务。

待插件上架商店后，浏览器安装扩展即可自动获得原生宿主权限；如需本地开发调试，
可参照 [extension/README.md](./extension/README.md) 手动加载并用
`tide-host install --browser <浏览器> --extension-id <扩展ID>` 注册原生宿主。

## 安装为系统服务

完整安装（systemd 自启、桌面图标、MIME、卸载）见 [docs/INSTALL.md](./docs/INSTALL.md)；
Linux DE/WM 适配细节与 Wayland 说明见 [docs/LINUX.md](./docs/LINUX.md)。

```bash
bash packaging/linux/install.sh          # 用户级安装到 ~/.local/，含 systemd user unit
bash packaging/linux/deb/build-deb.sh    # 或打 .deb
# 或 macOS: bash packaging/macos/build-app.sh   Windows: packaging/windows/install.ps1
```

## 构建

```bash
# 开发工具链（仓库内，无需系统 Rust）
bash packaging/scripts/dev-setup.sh

# 测试：引擎端到端（含加速/续传/回退断言）
cargo test -p tide-ipc -p tide-core

# 全链路冒烟：真实 daemon + CLI + 浏览器宿主 + 限速 HTTP 服务器
bash scripts/smoke.sh
```

`tide-gui`（Slint 桌面端）单独构建：

```bash
cargo build --release -p tide-gui
```

## 目录结构

```
crates/tide-ipc/   协议、路径、socket/管道、native messaging 分帧
crates/tide-core/  下载引擎（探测/分段/窃取/限速/续传/队列）
crates/tided/      常驻守护进程
crates/tide-cli/   命令行客户端
crates/tide-host/  浏览器宿主 + manifest 安装/卸载
crates/tide-gui/   Slint 跨平台桌面端（Linux Wayland / Windows / macOS）
extension/         Chrome MV3 + Firefox 扩展
packaging/         systemd/desktop/PKGBUILD/deb/rpm/AppImage/macOS/Windows
docs/              DESIGN（设计）/ IPC（协议）/ INSTALL / LINUX
scripts/           smoke.sh（冒烟）、range_server.py（可控速测试服务器）
```

## 设计要点（详见 [docs/DESIGN.md](./docs/DESIGN.md)）

1. **为什么多连接会快**：单主机下载受限于单 TCP 拥塞窗口。8 条 HTTP/1.1 连接 = 8 个窗口；
   HTTP/2 多路复用共用 1 个窗口，所以刻意 `http1_only`。
2. **动态分段**：初始按连接数均分，连接提前完成就"偷"最大剩余段的上半段，连接数恒定。
3. **续传可靠**：断点信息旁挂 `<目标>.tidemeta`（≤1 次/秒落盘），恢复时校验总长 + ETag，
   `If-Range` 防止服务器端内容变化后拼出坏文件；完成时 `rename` 原子收尾，绝不清空已有同名文件。
4. **单实例**：socket bind 原子抢锁；CLI/GUI/扩展按需拉起 daemon，崩溃自动恢复 + `auto_resume`。
5. **跨平台 GUI**：GUI 用 Slint + winit 软件渲染；Linux 选 Wayland 后端（不加载 X11），Windows/macOS 用系统原生窗口；Linux 托盘走 SNI。

## 路线图

已实现：多连接/动态分段/续传/暂停/限速/CLI/daemon/host/扩展/跨平台打包、GUI 多主题色与关于页。
下一步：浏览器扩展上架应用商店、GUI 托盘菜单与速度曲线、HLS/DASH 视频嗅探合并、代理与 PAC、
校验和与自动打开、按站点规则。详见 [docs/DESIGN.md#路线图](./docs/DESIGN.md)。

## 已知限制

- **插件未上架商店，浏览器接管功能暂不可用**（见顶部警告）。
- 服务器不支持 Range 时退化为单连接且无法续传；
- 需要登录态/Cookie 的站点由扩展或 `-H "Cookie: ..."` 提供；
- Wayland 无内置托盘（依赖 SNI host，如 KDE/gnome-ext/appindicator/Waybar）；
- HTTP/2 多路复用不支持（刻意取舍）。

## 许可证

MIT，见 [LICENSE](./LICENSE)。
