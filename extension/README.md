# Tide 浏览器扩展

把浏览器下载交给 Tide 的原生扩展。**无构建步骤、无 npm、无外部网络资源**：源码就是最终产物（普通 classic script，`manifest_version: 3`），同时支持 Chromium（Chrome / Edge / Brave）与 Firefox 115+。

下载请求经过 `tide-host` 原生消息宿主转发给 `tided`，扩展本身不接触 Unix socket。协议见 [`docs/IPC.md`](../docs/IPC.md) 第 5 节。

## 功能

- **自动接管下载**：Chromium 用 `downloads.onDeterminingFilename`，Firefox 用 `downloads.onCreated`；取消浏览器自带下载并交给 Tide。
- **右键菜单**：「用 Tide 下载」支持链接 / 图片 / 视频 / 音频，「用 Tide 下载此页」支持页面链接。
- **Alt+单击**（macOS 为 **Cmd+单击**）链接直接交给 Tide。
- **浮动按钮**：鼠标悬停 `<video>` / `<audio>` 时出现小的 “Tide” 按钮（Shadow DOM，页面 CSS 无法破坏），仅自动接管开启时显示。
- **工具栏弹窗**：连接状态、总速度、任务列表、暂停 / 继续 / 删除、添加 URL、自动接管 / 最小大小 / 连接数设置；360 px 宽度，支持深色模式。
- **徽标与通知**：徽标显示进行中任务数（橙色）；自己提交的任务完成或失败时发送桌面通知（按 job id 去重，Service Worker 重启后仍去重）。

## 目录

```
extension/
├── manifest.chrome.json    # Chromium MV3：service_worker
├── manifest.firefox.json   # Firefox MV3：background.scripts + gecko.id
├── background.js           # 两种浏览器共用的后台（SW / event page）
├── content.js              # Alt/Cmd+单击 + 媒体浮动按钮
├── popup.html / popup.js / popup.css
├── icons/
│   ├── generate.py         # 仅用 zlib/struct 生成并校验 PNG
│   └── icon16/32/48/128.png
├── package.py              # 可选：生成 dist/{chrome,firefox} 与 zip
├── .gitignore              # 忽略 dist/
└── README.md
```

## 安装

浏览器只认扩展根目录下的 `manifest.json`，而本目录保存两份带浏览器后缀的清单。用 `package.py` 生成可直接加载的目录（只是复制文件 + 重命名清单，不编译任何代码）：

```bash
cd extension
python3 package.py
# dist/chrome/   + dist/tide-chrome.zip
# dist/firefox/  + dist/tide-firefox.zip
```

如果不想运行脚本，也可以手动准备一个目录：

```bash
cp -r extension /tmp/tide-chrome
cp /tmp/tide-chrome/manifest.chrome.json /tmp/tide-chrome/manifest.json
# Firefox 同理，用 manifest.firefox.json
```

### Chrome / Edge / Brave

1. 打开 `chrome://extensions`（Edge 为 `edge://extensions`，Brave 为 `brave://extensions`），开启「开发者模式」。
2. 「加载已解压的扩展程序」，选择 `extension/dist/chrome`。
3. 在扩展卡片上复制 **扩展 ID**（32 位小写字母）。
4. 安装 `tide-host` 后注册原生宿主：

   ```bash
   tide-host install --browser chrome --extension-id <EXTENSION_ID>
   ```

   Edge / Brave 使用同一份 Chromium 原生宿主清单，但 `allowed_origins` 里的 ID 必须对应各浏览器中该扩展的 ID；如果三个浏览器里 ID 不同，分别为各自浏览器再执行一次安装命令（或手动在清单的 `allowed_origins` 中加入多个 `chrome-extension://<ID>/`）。
5. 回到扩展页点「重新加载」，然后点工具栏图标。宿主和守护进程都就绪时弹窗显示「已连接」。

> Chrome 未打包扩展的 ID 由目录的绝对路径决定。移动/重命名扩展目录后 ID 会变，需要重新执行 `tide-host install --extension-id ...`。

### Firefox

1. 打开 `about:debugging#/runtime/this-firefox`。
2. 「临时载入附加组件」→ 选择 `extension/dist/firefox/manifest.json`（选择该文件即可，Firefox 会读取同目录的清单）。
3. 注册原生宿主。Firefox 清单使用固定的 `browser_specific_settings.gecko.id = "tide@example.invalid"`，不需要扩展 ID：

   ```bash
   tide-host install --browser firefox
   ```
4. 临时附加组件在 Firefox 重启后消失，重启后需重新载入。要长期安装，需要用 `tide@example.invalid` 这个 ID 签名（AMO 未列出/自签名均可），签名包的 native host 配置不变。

## 原生宿主清单

Chrome / Chromium 使用 `allowed_origins`：

```json
{
  "name": "com.tide.dm",
  "description": "Tide download manager native host",
  "path": "/usr/local/bin/tide-host",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://<EXTENSION_ID>/"]
}
```

Firefox 使用 `allowed_extensions`（没有 `allowed_origins`）：

```json
{
  "name": "com.tide.dm",
  "description": "Tide download manager native host",
  "path": "/usr/local/bin/tide-host",
  "type": "stdio",
  "allowed_extensions": ["tide@example.invalid"]
}
```

`path` 必须是可执行文件的绝对路径。宿主名固定为 `com.tide.dm`，与 `background.js` 中的 `HOST_NAME` 一致。常见位置：

| 平台 | Chrome | Firefox |
| --- | --- | --- |
| Linux | `~/.config/google-chrome/NativeMessagingHosts/com.tide.dm.json`（Chromium：`~/.config/chromium/...`） | `~/.mozilla/native-messaging-hosts/com.tide.dm.json` |
| macOS | `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.tide.dm.json` | `~/Library/Application Support/Mozilla/NativeMessagingHosts/com.tide.dm.json` |
| Windows | 注册表 `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.tide.dm` 指向清单文件 | 注册表 `HKCU\Software\Mozilla\NativeMessagingHosts\com.tide.dm` |

`tide-host install` 会处理上述路径/注册表与 `allowed_origins` / `allowed_extensions` 差异。

## 使用

### 自动接管

默认开启，最小文件大小 1 MB（弹窗「设置」里可改，0 表示不限制）。命中条件：

- 自动接管开启；
- URL 是 `http:` / `https:`；
- 不是扩展自己发起的下载（`byExtensionId` 是本扩展，或 URL 在内部回退标记里）；
- 不是其他扩展发起的下载（避免与别的下载扩展互相抢）；
- 已知文件大小 ≥ 最小大小。**大小未知（服务器无 `Content-Length`）时仍然接管**——下载管理器比浏览器更适合处理这种情况；最小大小设置只对已知大小生效。

Chromium 在 `onDeterminingFilename` 中先调用 `suggest()` 保留默认文件名，然后 `downloads.cancel()`，再向宿主发 `add`；Firefox 在 `onCreated` 中直接取消。取消后若 Tide 添加失败（宿主未安装、守护进程未运行等），扩展会通过 `downloads.download()` 把下载交回浏览器，并弹通知说明原因，避免用户丢文件。若 `cancel()` 失败且浏览器已经下载完成，则静默忽略，避免重复下载。

### 手动交给 Tide

- 右键链接/图片/视频/音频 →「用 Tide 下载」；
- 右键页面 →「用 Tide 下载此页」；
- **Alt+单击**链接（macOS：**Cmd+单击**）；
- 悬停 `<video>` / `<audio>`，点右上角浮动的「Tide」按钮（只处理直链；`blob:` / `data:` 会提示无法获取）；
- 弹窗顶部输入 URL →「添加」。

标题 / 请求头：自动接管会带上下载项里的 `Referer`；Alt+单击和浮动按钮会把页面的 `document.cookie`（不含 HttpOnly）作为 `Cookie`、当前页面 URL 作为 `Referer` 一起交给 Tide。自动接管拿不到 Cookie——Chromium/Firefox 的 downloads API 不暴露页面 Cookie，且本扩展没有申请 `cookies` 权限。

## 与 `tide-host` 的协议约定

扩展 → 宿主（只使用 `docs/IPC.md` 第 5 节定义的字段）：

```json
{"type":"ping"}
{"type":"add","url":"https://example.com/f.zip","filename":"f.zip",
 "headers":{"Referer":"https://example.com/","Cookie":"a=b"},"connections":8}
{"type":"list"}
{"type":"pause","id":"..."} / {"type":"resume","id":"..."} / {"type":"remove","id":"..."}
{"type":"settings"}
{"type":"open"}
```

宿主 → 扩展：`pong`、`added`、`jobs`、`ok`、`error`。扩展会忽略未知字段和未知类型（含未知 `event`）。

`tide-host` 实现必须满足：

1. **端口建立后立刻先发一条 `pong`**：`{"type":"pong","version":"0.4.0","daemon":true|false,"protocol":1}`。扩展据此判断「宿主已安装」还是「宿主缺失」。
2. 守护进程未运行不代表宿主应退出：保持连接并回 `pong` 且 `"daemon": false`，弹窗才能区分「原生宿主未安装」与「守护进程未运行」。
3. 对每个请求**按发送顺序回一条响应**（原生消息没有请求 id）：`ping→pong`、`add→added`、`list→jobs`、`settings→ok`（`result` 为 `Settings`）、`pause/resume/remove/open→ok`；失败用 `{"type":"error","code":"...","message":"..."}`。`add` 也接受 `{"type":"added","ok":false,...}` 表示失败。
4. 扩展每 **20 秒**发一次 `ping`；6 秒无 `pong` 即主动断开重连。重连采用 1s→2s→4s…最长 30s 的指数退避。宿主可能同时看到多个短连接，需要能处理客户端随时断开/重连。
5. 宿主不得向 stdout 写日志（stdout 属于协议）。
6. `JobView.id` 为字符串，`status` 必须是 `queued|connecting|downloading|paused|completed|failed`。
7. `add` 返回的 `job` 会被用于徽标、通知和任务列表；即使宿主只回 `jobs`，扩展也能通过每 2 秒的 `list` 更新。

## 故障排查

| 现象 | 处理 |
| --- | --- |
| 弹窗显示「原生宿主未安装」/ 后台报 `Specified native messaging host not found` | 确认原生宿主清单文件名和宿主名都是 `com.tide.dm`；`path` 指向可执行文件且当前用户可执行；Chrome 的 `allowed_origins` 与扩展 ID 完全一致（含结尾 `/`）；Firefox 的 `allowed_extensions` 为 `tide@example.invalid`。原生宿主清单在浏览器启动时读取，**安装后要重启浏览器**（或至少重新加载扩展）。 |
| Firefox 能装但 Chrome 不行（或反之） | 两个浏览器的清单字段不同：Chrome 用 `allowed_origins`，Firefox 用 `allowed_extensions`；路径也不同（见上表）。分别执行 `tide-host install --browser ...`。 |
| 弹窗「守护进程未运行」但 `tide-host` 已装 | 启动 `tided`（或 Tide GUI），然后点「重试连接」。宿主应保持连接并用 `pong.daemon=false` 报告状态；如果宿主直接退出，扩展只能显示「无法连接」。 |
| 端口反复断开 | 查看扩展后台日志（`chrome://extensions` → 该扩展「Service Worker」；Firefox `about:debugging` →「检查」）和 `tide-host` 的 stderr。扩展会在 30 秒内自动重连。 |
| 自动接管不生效 | 检查弹窗里的开关与最小大小；`file://`、`blob:`、`data:` 不会接管；其他扩展发起的下载会被跳过；无痕窗口需手动允许扩展。 |
| 下载在 Firefox 里闪一下才消失 | Firefox 没有 `onDeterminingFilename`，只能在 `onCreated` 后取消，下载面板会短暂出现该条目。文件很小或服务器响应很快时，取消可能晚于下载完成，此时扩展静默忽略以免重复下载。 |
| 任务完成通知重复/缺失 | 通知按 job id 去重，并持久化在 `storage.local`；相同 id 不会重复通知。若从未收到通知，检查系统通知权限。 |

## 开发与验证

```bash
cd extension

# 清单必须是合法 JSON
python3 -m json.tool manifest.chrome.json >/dev/null
python3 -m json.tool manifest.firefox.json >/dev/null

# 每个 JS 文件都要通过语法检查（Node 26）
node --check background.js
node --check content.js
node --check popup.js

# 重新生成并校验 PNG（脚本会解析 IHDR、校验 CRC、解压 IDAT）
python3 icons/generate.py

# 生成 dist 目录与 zip
python3 package.py
```

约定：

- 不用打包器、不用 npm、不引入外部网络资源；`popup.html` 没有内联 `<script>`，所有脚本都是 classic script。
- `background.js` 里不能出现 `window` / `document` / `localStorage`（MV3 Service Worker）；页面相关代码只能放在 `content.js` / `popup.js`。
- 扩展状态保存在 `api.storage.local`（`prefs`、`trackedJobs`）。
- 修改扩展后到扩展管理页点「重新加载」；Firefox 需重新临时载入。

## 已知限制

- 仅支持 `http(s)` 链接，不处理磁力链、FTP、HLS/DASH 清单（媒体浮动按钮只把当前媒体直链交给 Tide）。
- Firefox 的下载面板可能闪现被接管的下载（见上）。
- Alt+单击把非 HttpOnly 的 `document.cookie` 交给本地 Tide；若不需要可在 `content.js` 的 `readCookie()` 处去掉。
- Chrome MV3 Service Worker 被回收后，扩展会在下一次事件（弹窗打开、下载、右键菜单）时重新建立端口；任务列表来自 daemon，不会丢失。
