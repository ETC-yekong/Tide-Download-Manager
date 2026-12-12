"use strict";

/*
 * Tide popup.  Plain classic script: no bundler, no inline handlers, no eval.
 * Everything is rendered with DOM APIs (textContent), never innerHTML.
 */

const api = globalThis.browser ?? globalThis.chrome;
const hasBrowserNamespace = typeof globalThis.browser !== "undefined";

const ACTIVE_STATUSES = new Set(["queued", "connecting", "downloading"]);
const KNOWN_STATUSES = new Set([
  "queued",
  "connecting",
  "downloading",
  "paused",
  "completed",
  "failed",
]);
const STATUS_TEXT = {
  queued: "排队中",
  connecting: "连接中",
  downloading: "下载中",
  paused: "已暂停",
  completed: "已完成",
  failed: "失败",
};
const ERROR_TEXT = {
  native_host_missing: "原生宿主未安装或未授权。",
  daemon_offline: "tide 守护进程未运行。",
  daemon_missing: "tide 守护进程未运行。",
  timeout: "tide-host 响应超时。",
  disconnected: "与 tide-host 的连接已断开。",
  not_found: "任务不存在。",
  invalid_params: "参数无效。",
  unsupported: "宿主不支持此操作。",
  invalid_state: "任务状态不允许此操作。",
  io: "读写失败。",
  protocol: "协议错误。",
  internal: "宿主内部错误。",
};
const CONN_ERROR_CODES = new Set([
  "native_host_missing",
  "daemon_offline",
  "daemon_missing",
  "disconnected",
  "timeout",
]);

const els = {
  conn: document.getElementById("conn"),
  connText: document.getElementById("conn-text"),
  version: document.getElementById("version"),
  trouble: document.getElementById("trouble"),
  troubleTitle: document.getElementById("trouble-title"),
  troubleText: document.getElementById("trouble-text"),
  troubleCmd: document.getElementById("trouble-cmd"),
  troubleFoot: document.getElementById("trouble-foot"),
  copyCmd: document.getElementById("copy-cmd"),
  retry: document.getElementById("retry"),
  error: document.getElementById("error"),
  errorText: document.getElementById("error-text"),
  errorClose: document.getElementById("error-close"),
  statSpeed: document.getElementById("stat-speed"),
  statActive: document.getElementById("stat-active"),
  statDone: document.getElementById("stat-done"),
  addBtn: document.getElementById("add-btn"),
  addModal: document.getElementById("add-modal"),
  addUrl: document.getElementById("add-url"),
  addSubmit: document.getElementById("add-submit"),
  addCancel: document.getElementById("add-cancel"),
  jobList: document.getElementById("job-list"),
  jobEmpty: document.getElementById("job-empty"),
  refresh: document.getElementById("refresh"),
  autoCapture: document.getElementById("auto-capture"),
  minSize: document.getElementById("min-size"),
  connections: document.getElementById("connections"),
  speedLimit: document.getElementById("speed-limit"),
  dirEdit: document.getElementById("dir-edit"),
  downloadDir: document.getElementById("download-dir"),
  autoResume: document.getElementById("auto-resume"),
  notifyOnComplete: document.getElementById("notify-on-complete"),
  themeSeg: document.getElementById("theme-seg"),
  open: document.getElementById("open"),
  hostMeta: document.getElementById("host-meta"),
  toast: document.getElementById("toast"),
};

let latest = null;
let refreshInFlight = false;
let settingsInitialized = false;
let nativeSettingsRequested = false;
let errorDismissedAt = 0;
let toastTimer = null;
let currentCommand = "";
let pollTimer = null;

/* ------------------------------------------------------------------ */
/* Messaging                                                           */
/* ------------------------------------------------------------------ */

function sendMessage(message) {
  if (hasBrowserNamespace) {
    try {
      return Promise.resolve(api.runtime.sendMessage(message));
    } catch (err) {
      return Promise.reject(err);
    }
  }
  return new Promise((resolve, reject) => {
    try {
      api.runtime.sendMessage(message, (response) => {
        const err = api.runtime.lastError;
        if (err) reject(new Error(err.message || "扩展后台无响应"));
        else resolve(response);
      });
    } catch (err) {
      reject(err);
    }
  });
}

async function call(op, extra) {
  const response = await sendMessage({ type: "tide", op, ...(extra || {}) });
  if (!response) throw new Error("扩展后台没有响应");
  if (!response.ok) {
    const error = new Error(
      (response.error && response.error.message) || "操作失败",
    );
    error.code = response.error && response.error.code;
    throw error;
  }
  return response.data;
}

function humanError(err) {
  if (!err) return "未知错误";
  const prefix = ERROR_TEXT[err.code] || "";
  const message = err.message ? String(err.message) : "";
  if (prefix && message && !message.includes(prefix)) return `${prefix} ${message}`;
  return message || prefix || "操作失败";
}

/* ------------------------------------------------------------------ */
/* Formatting                                                          */
/* ------------------------------------------------------------------ */

function formatBytes(value) {
  let n = Number(value);
  if (!Number.isFinite(n) || n < 0) n = 0;
  if (n < 1024) return `${Math.round(n)} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let idx = -1;
  do {
    n /= 1024;
    idx += 1;
  } while (n >= 1024 && idx < units.length - 1);
  const digits = n >= 100 ? 0 : n >= 10 ? 1 : 2;
  return `${n.toFixed(digits)} ${units[idx]}`;
}

function formatSpeed(value) {
  return `${formatBytes(value)}/s`;
}

function formatEta(value) {
  const n = Number(value);
  if (!Number.isFinite(n) || n <= 0) return "";
  const total = Math.round(n);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  const pad = (v) => String(v).padStart(2, "0");
  if (hours > 0) return `剩余 ${hours}:${pad(minutes)}:${pad(seconds)}`;
  return `剩余 ${minutes}:${pad(seconds)}`;
}

function jobTitle(job) {
  return job.filename || job.url || job.id;
}

function progressPercent(job) {
  if (job.status === "completed") return 100;
  const total = Number(job.total_bytes);
  const done = Number(job.downloaded_bytes);
  if (Number.isFinite(total) && total > 0 && Number.isFinite(done)) {
    return Math.max(0, Math.min(100, (done / total) * 100));
  }
  return null;
}

function sizeText(job) {
  const done = Number(job.downloaded_bytes) || 0;
  const total = Number(job.total_bytes) || 0;
  if (total > 0) return `${formatBytes(done)} / ${formatBytes(total)}`;
  if (job.status === "queued") return "等待开始";
  if (job.status === "completed") return formatBytes(done);
  return `${formatBytes(done)} · 大小未知`;
}

function createEl(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

/* ------------------------------------------------------------------ */
/* Rendering                                                           */
/* ------------------------------------------------------------------ */

function connView(data) {
  if (data.hostAvailable === false) {
    return { cls: "conn-error", text: "原生宿主未安装" };
  }
  if (data.conn === "online" && data.daemon) {
    return { cls: "conn-on", text: "已连接" };
  }
  if (data.conn === "online") {
    return { cls: "conn-warn", text: "守护进程未运行" };
  }
  if (data.conn === "connecting") {
    return { cls: "conn-idle", text: "连接中…" };
  }
  if (data.conn === "offline" && data.hostAvailable === null) {
    return { cls: "conn-idle", text: "连接中…" };
  }
  return { cls: "conn-error", text: "已断开" };
}

function renderConn(data) {
  const view = connView(data);
  els.conn.className = `conn ${view.cls}`;
  els.connText.textContent = view.text;
}

function displayVersion(version) {
  const value = String(version || "");
  if (value.endsWith("-dev")) return `v${value.slice(0, -4)} (dev)`;
  return `v${value}`;
}

function renderMeta(data) {
  if (data.version) els.version.textContent = displayVersion(data.version);
  const parts = [];
  if (data.conn === "online" && data.hostVersion) {
    parts.push(`tide-host ${displayVersion(data.hostVersion)}`);
  }
  if (data.protocol) parts.push(`proto ${data.protocol}`);
  els.hostMeta.textContent = parts.join(" · ");
  if (data.nativeSettings && typeof data.nativeSettings.download_dir === "string") {
    els.downloadDir.textContent = data.nativeSettings.download_dir || "—";
  }
}

function renderStats(data) {
  const jobs = Array.isArray(data.jobs) ? data.jobs : [];
  const active = jobs.filter((job) => ACTIVE_STATUSES.has(job.status)).length;
  const completed = jobs.filter((job) => job.status === "completed").length;
  let speed = Number(data.stats && data.stats.speed_bps);
  if (!Number.isFinite(speed) || speed < 0) {
    speed = jobs.reduce((sum, job) => {
      const value = Number(job.speed_bps);
      return sum + (Number.isFinite(value) && value > 0 ? value : 0);
    }, 0);
  }
  els.statSpeed.textContent = formatSpeed(speed);
  els.statActive.textContent = String(active);
  els.statDone.textContent = String(completed);
}

function statusChip(status) {
  if (KNOWN_STATUSES.has(status)) {
    return createEl("span", `status status-${status}`, STATUS_TEXT[status] || status);
  }
  return createEl("span", "status", status);
}

function actionButton(action, label, danger) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = danger ? "btn btn-mini danger" : "btn btn-mini";
  button.dataset.act = action;
  button.textContent = label;
  return button;
}

function createJobRow(job) {
  const row = document.createElement("li");
  row.className = "job";
  row.dataset.id = job.id;

  const head = createEl("div", "job-head");
  const name = createEl("span", "job-name", jobTitle(job));
  name.title = job.dest || job.url || job.id;
  const percent = progressPercent(job);
  const percentText = createEl(
    "span",
    "job-pct",
    percent === null ? "—" : `${percent.toFixed(percent >= 100 ? 0 : 1)}%`,
  );
  head.append(name, percentText);

  const bar = createEl("div", "bar");
  const fill = createEl("div", "bar-fill");
  if (percent === null) {
    fill.style.width = "35%";
    if (job.status === "downloading" || job.status === "connecting") {
      bar.classList.add("indeterminate");
    }
  } else {
    fill.style.width = `${percent}%`;
  }
  bar.append(fill);

  const meta = createEl("div", "job-meta");
  meta.append(statusChip(job.status));
  const speed = Number(job.speed_bps);
  if (Number.isFinite(speed) && speed > 0 && job.status !== "completed") {
    meta.append(createEl("span", "job-speed", formatSpeed(speed)));
  }
  meta.append(createEl("span", "job-size", sizeText(job)));
  if (job.status === "downloading") {
    const eta = formatEta(job.eta_secs);
    if (eta) meta.append(createEl("span", "job-eta", eta));
  }
  if (job.status === "failed" && job.error) {
    const error = createEl("span", "job-error", job.error);
    error.title = job.error;
    meta.append(error);
  }

  const actions = createEl("div", "job-actions");
  if (job.status === "completed") {
    actions.append(actionButton("open-file", "打开文件", false));
    actions.append(actionButton("open-dir", "打开位置", false));
  } else if (job.status === "paused") {
    actions.append(actionButton("resume", "继续", false));
  } else if (ACTIVE_STATUSES.has(job.status)) {
    actions.append(actionButton("pause", "暂停", false));
  }
  actions.append(actionButton("remove", "删除", true));

  row.append(head, bar, meta, actions);
  return row;
}

function renderJobs(data) {
  const jobs = Array.isArray(data.jobs) ? data.jobs : [];
  const scrollTop = els.jobList.scrollTop;
  els.jobList.textContent = "";
  if (jobs.length === 0) {
    els.jobEmpty.classList.remove("hidden");
    return;
  }
  els.jobEmpty.classList.add("hidden");
  const fragment = document.createDocumentFragment();
  for (const job of jobs) {
    if (!job || typeof job.id !== "string") continue;
    fragment.append(createJobRow(job));
  }
  els.jobList.append(fragment);
  els.jobList.scrollTop = scrollTop;
}

function syncSettings(prefs, force) {
  if (!prefs) return;
  if (settingsInitialized && !force) return;
  els.autoCapture.checked = prefs.autoCapture !== false;
  const min = Number(prefs.minSizeMb);
  els.minSize.value = String(Number.isFinite(min) && min >= 0 ? min : 1);
  const connections = Number(prefs.connections);
  const preset = [4, 8, 12, 16, 20, 24, 28, 32].includes(connections)
    ? connections
    : 8;
  els.connections.value = String(preset);
  applyTheme(prefs.theme || "system");
  settingsInitialized = true;
}

function applyTheme(theme) {
  const root = document.documentElement;
  if (theme === "light" || theme === "dark") {
    root.dataset.theme = theme;
  } else {
    delete root.dataset.theme;
  }
  for (const button of els.themeSeg.querySelectorAll("button[data-theme]")) {
    button.classList.toggle("active", button.dataset.theme === theme);
  }
}

function syncNativeSettings(settings) {
  const daemonControl = Boolean(
    latest && latest.conn === "online" && latest.daemon,
  );
  for (const node of document.querySelectorAll(".native-setting")) {
    node.disabled = !daemonControl;
  }
  if (!settings || typeof settings !== "object") return;
  const speed = Number(settings.speed_limit_bps);
  if (document.activeElement !== els.speedLimit) {
    els.speedLimit.value = String(
      Number.isFinite(speed) && speed > 0 ? Math.round(speed / 1024) : "0",
    );
  }
  els.autoResume.checked = settings.auto_resume !== false;
  els.notifyOnComplete.checked = settings.notify_on_complete !== false;
  if (typeof settings.download_dir === "string") {
    els.downloadDir.textContent = settings.download_dir || "—";
  }
}

function renderTrouble(data) {
  const hostMissing =
    data.hostAvailable === false ||
    (data.lastError && data.lastError.code === "native_host_missing");
  const daemonDown = data.conn === "online" && !data.daemon;
  const lastError = data.lastError || null;
  const disconnected =
    !hostMissing &&
    !daemonDown &&
    (data.conn === "offline" || data.conn === "disconnected") &&
    lastError &&
    CONN_ERROR_CODES.has(lastError.code);
  const connecting = data.conn === "connecting" && !hostMissing;

  if (connecting || (!hostMissing && !daemonDown && !disconnected)) {
    els.trouble.classList.add("hidden");
    return false;
  }

  els.trouble.classList.remove("hidden");
  els.copyCmd.classList.add("hidden");
  els.troubleCmd.classList.add("hidden");
  currentCommand = "";

  if (hostMissing) {
    const command = isFirefox()
      ? "tide-host install --browser firefox"
      : `tide-host install --browser chrome --extension-id ${
          data.extensionId || "<扩展 ID>"
        }`;
    els.troubleTitle.textContent = "原生宿主未安装";
    els.troubleText.textContent =
      "Tide 扩展通过原生消息宿主 com.tide.dm 与下载器通信。安装 Tide 后运行下面的命令，然后点「重试连接」。";
    els.troubleCmd.textContent = command;
    els.troubleCmd.classList.remove("hidden");
    els.copyCmd.classList.remove("hidden");
    currentCommand = command;
    els.troubleFoot.textContent = data.extensionId
      ? `扩展 ID：${data.extensionId}（Chrome/Edge 需要传这个 ID；Firefox 使用固定 ID tide@example.invalid）`
      : "";
    return true;
  }

  if (daemonDown) {
    els.troubleTitle.textContent = "守护进程未运行";
    els.troubleText.textContent =
      "tide-host 已就绪，但 tide 守护进程没有运行。启动 tided 或 Tide 图形界面后重试。";
    els.troubleFoot.textContent = "端口保持连接；守护进程启动后会自动恢复。";
    return true;
  }

  els.troubleTitle.textContent = "无法连接 tide-host";
  els.troubleText.textContent =
    (lastError && lastError.message) || "原生消息端口已断开。";
  els.troubleFoot.textContent =
    "扩展会自动重连（指数退避，最长 30 秒）。如果反复失败，请确认 tide-host 路径与原生宿主清单。";
  return true;
}

function renderError(data, troubleVisible) {
  const error = data.lastError;
  if (!error || error.at <= errorDismissedAt) {
    els.error.classList.add("hidden");
    return;
  }
  if (troubleVisible && CONN_ERROR_CODES.has(error.code)) {
    els.error.classList.add("hidden");
    return;
  }
  els.errorText.textContent = `${humanError(error)}（${error.code}）`;
  els.error.classList.remove("hidden");
}

function render(data) {
  latest = data;
  renderConn(data);
  const troubleVisible = renderTrouble(data);
  renderError(data, troubleVisible);
  renderStats(data);
  renderJobs(data);
  renderMeta(data);
  if (data.prefsReady) syncSettings(data.prefs, false);
  syncNativeSettings(data.nativeSettings);
  if (data.conn === "online" && data.daemon && !nativeSettingsRequested) {
    void loadNativeSettings();
  }
}

/* ------------------------------------------------------------------ */
/* Data loading                                                        */
/* ------------------------------------------------------------------ */

async function refresh() {
  if (refreshInFlight) return;
  refreshInFlight = true;
  try {
    const data = await call("state");
    if (data && typeof data === "object") render(data);
  } catch (err) {
    els.conn.className = "conn conn-error";
    els.connText.textContent = "扩展后台无响应";
    els.errorText.textContent = `无法联系扩展后台：${err.message || err}`;
    els.error.classList.remove("hidden");
  } finally {
    refreshInFlight = false;
  }
}

async function loadNativeSettings() {
  nativeSettingsRequested = true;
  try {
    const data = await call("settings");
    if (data && data.settings) {
      if (latest) latest.nativeSettings = data.settings;
      syncNativeSettings(data.settings);
    }
  } catch (_err) {
    // settings are informational only; never block the popup on them
  }
}

/* ------------------------------------------------------------------ */
/* Feedback                                                            */
/* ------------------------------------------------------------------ */

function showToast(text, isError) {
  els.toast.textContent = String(text);
  els.toast.classList.toggle("error", Boolean(isError));
  els.toast.classList.remove("hidden");
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    els.toast.classList.add("hidden");
  }, 2400);
}

function isHttpUrl(value) {
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch (_err) {
    return false;
  }
}

function isFirefox() {
  // Chromium's UA contains "KHTML, like Gecko" and "Gecko/20100101" on Edge
  // too, so matching /gecko/ misidentifies every Chromium browser as Firefox
  // and the popup then prints the wrong `tide-host install --browser firefox`
  // hint. Firefox is the only engine that puts "Firefox/<version>" in its UA.
  return /firefox\/\d/i.test(navigator.userAgent || "");
}

async function copyText(text) {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    showToast("命令已复制");
    return;
  } catch (_err) {
    /* fall back to execCommand for older engines */
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  try {
    const ok = document.execCommand("copy");
    showToast(ok ? "命令已复制" : "复制失败，请手动选择命令", !ok);
  } catch (_err) {
    showToast("复制失败，请手动选择命令", true);
  } finally {
    area.remove();
  }
}

/* ------------------------------------------------------------------ */
/* Event handlers                                                      */
/* ------------------------------------------------------------------ */

els.jobList.addEventListener("click", async (event) => {
  const target = event.target;
  const button =
    target instanceof Element ? target.closest("button[data-act]") : null;
  if (!button) return;
  const row = button.closest("[data-id]");
  if (!row) return;
  const id = row.dataset.id;
  const action = button.dataset.act;
  if (!id || !action) return;

  if (action === "remove") {
    const job =
      latest && Array.isArray(latest.jobs)
        ? latest.jobs.find((entry) => entry.id === id)
        : null;
    if (!window.confirm(`删除任务「${job ? jobTitle(job) : id}」？（不删除已下载文件）`)) {
      return;
    }
  }

  button.disabled = true;
  try {
    if (action === "open-file" || action === "open-dir") {
      await call(action, { id });
      showToast(action === "open-file" ? "已请求打开文件" : "已请求打开所在位置");
      await refresh();
      return;
    }
    await call(action, { id });
    showToast(
      action === "pause" ? "已暂停" : action === "resume" ? "已继续" : "已删除",
    );
    await refresh();
  } catch (err) {
    showToast(humanError(err), true);
    button.disabled = false;
  }
});

function openAddModal() {
  els.addModal.classList.remove("hidden");
  els.addUrl.value = "";
  els.addSubmit.disabled = false;
  els.addSubmit.textContent = "添加";
  els.addUrl.focus();
}

function closeAddModal() {
  els.addModal.classList.add("hidden");
}

els.addBtn.addEventListener("click", openAddModal);
els.addCancel.addEventListener("click", closeAddModal);
els.addModal.addEventListener("click", (event) => {
  if (event.target === els.addModal) closeAddModal();
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !els.addModal.classList.contains("hidden")) {
    closeAddModal();
  }
});

async function submitDownload() {
  const url = els.addUrl.value.trim();
  if (!isHttpUrl(url)) {
    showToast("请输入 HTTP(S) 下载链接", true);
    els.addUrl.focus();
    return;
  }
  els.addSubmit.disabled = true;
  els.addSubmit.textContent = "添加中…";
  try {
    await call("add", { url, source: "popup" });
    closeAddModal();
    showToast("已添加到 Tide");
    await refresh();
  } catch (err) {
    showToast(humanError(err), true);
    els.addSubmit.disabled = false;
    els.addSubmit.textContent = "添加";
  } finally {
    els.addSubmit.disabled = false;
    els.addSubmit.textContent = "添加";
  }
}

els.addSubmit.addEventListener("click", () => {
  void submitDownload();
});
els.addUrl.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    void submitDownload();
  }
});

els.autoCapture.addEventListener("change", () => {
  void persistPrefs({ autoCapture: els.autoCapture.checked });
});

els.minSize.addEventListener("change", () => {
  const value = Number(els.minSize.value);
  if (!Number.isFinite(value) || value < 0) {
    showToast("最小文件大小必须是非负数", true);
    if (latest) syncSettings(latest.prefs, true);
    return;
  }
  void persistPrefs({ minSizeMb: value });
});

els.connections.addEventListener("change", () => {
  const value = Number(els.connections.value);
  if (![4, 8, 12, 16, 20, 24, 28, 32].includes(value)) {
    showToast("连接数需在 4 到 32 之间且为 4 的倍数", true);
    if (latest) syncSettings(latest.prefs, true);
    return;
  }
  void persistPrefs({ connections: value });
});

els.themeSeg.addEventListener("click", (event) => {
  const target = event.target;
  const button =
    target instanceof Element ? target.closest("button[data-theme]") : null;
  if (!button) return;
  const theme = button.dataset.theme;
  applyTheme(theme);
  void persistPrefs({ theme });
});

async function setNativeSetting(patch, successText) {
  try {
    const data = await call("set-settings", { settings: patch });
    if (data && data.settings) {
      if (latest) latest.nativeSettings = data.settings;
      syncNativeSettings(data.settings);
    }
    showToast(successText);
  } catch (err) {
    showToast(humanError(err), true);
  }
}

els.speedLimit.addEventListener("change", () => {
  const value = Number(els.speedLimit.value);
  if (!Number.isFinite(value) || value < 0) {
    showToast("限速必须是非负数", true);
    if (latest) syncNativeSettings(latest.nativeSettings);
    return;
  }
  const kb = Math.round(value);
  void setNativeSetting(
    { speed_limit_bps: kb * 1024 },
    kb > 0 ? `已设置全局限速 ${kb} KB/s` : "已取消限速",
  );
});

els.autoResume.addEventListener("change", () => {
  void setNativeSetting(
    { auto_resume: els.autoResume.checked },
    els.autoResume.checked ? "已开启自动继续" : "已关闭自动继续",
  );
});

els.notifyOnComplete.addEventListener("change", () => {
  void setNativeSetting(
    { notify_on_complete: els.notifyOnComplete.checked },
    els.notifyOnComplete.checked ? "已开启完成通知" : "已关闭完成通知",
  );
});

els.dirEdit.addEventListener("click", () => {
  const current =
    latest && latest.nativeSettings && latest.nativeSettings.download_dir
      ? latest.nativeSettings.download_dir
      : "";
  const dir = window.prompt("新的下载目录（绝对路径）：", current);
  if (dir === null) return;
  if (!dir.trim()) {
    showToast("下载目录不能为空", true);
    return;
  }
  void setNativeSetting({ download_dir: dir.trim() }, "下载目录已更新");
});

async function persistPrefs(patch) {
  try {
    const data = await call("set-prefs", { prefs: patch });
    if (data && data.prefs) {
      if (latest) latest.prefs = data.prefs;
      syncSettings(data.prefs, true);
    }
    showToast("设置已保存");
  } catch (err) {
    showToast(humanError(err), true);
    if (latest) syncSettings(latest.prefs, true);
  }
}

els.refresh.addEventListener("click", async () => {
  els.refresh.disabled = true;
  try {
    const data = await call("list");
    if (data && typeof data === "object") render(data);
    showToast("已刷新");
  } catch (err) {
    showToast(humanError(err), true);
  } finally {
    els.refresh.disabled = false;
  }
});

els.retry.addEventListener("click", async () => {
  els.retry.disabled = true;
  try {
    await call("connect");
    showToast("正在重新连接…");
  } catch (err) {
    showToast(humanError(err), true);
  } finally {
    els.retry.disabled = false;
  }
});

els.copyCmd.addEventListener("click", () => {
  void copyText(currentCommand);
});

els.open.addEventListener("click", async () => {
  els.open.disabled = true;
  try {
    await call("open");
    showToast("已请求打开 Tide");
  } catch (err) {
    showToast(humanError(err), true);
  } finally {
    els.open.disabled = false;
  }
});

els.errorClose.addEventListener("click", () => {
  errorDismissedAt = Date.now();
  els.error.classList.add("hidden");
});

/* ------------------------------------------------------------------ */
/* Boot                                                                */
/* ------------------------------------------------------------------ */

void refresh();
pollTimer = setInterval(() => {
  void refresh();
}, 1500);

window.addEventListener("unload", () => {
  if (pollTimer) clearInterval(pollTimer);
  if (toastTimer) clearTimeout(toastTimer);
});
