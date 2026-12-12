"use strict";

/*
 * Tide browser extension background script.
 *
 * Runs unchanged as:
 *   - a Chromium MV3 service worker (no DOM, event driven), and
 *   - a Firefox MV3 event page (background.scripts).
 *
 * It speaks the native-messaging protocol documented in docs/IPC.md section 5
 * by piping through the `tide-host` native host.  The browser never talks to
 * the daemon socket directly.
 */

const api = globalThis.browser ?? globalThis.chrome;
const actionApi = api.action ?? api.browserAction;
const hasBrowserNamespace = typeof globalThis.browser !== "undefined";

const HOST_NAME = "com.tide.dm";
const KEEPALIVE_MS = 20000; // IPC.md §5: ping every 20 s
const POLL_MS = 2000;
const CONNECT_TIMEOUT_MS = 5000;
const REQUEST_TIMEOUT_MS = 10000;
const ADD_TIMEOUT_MS = 20000;
const RECONNECT_BASE_MS = 1000;
const RECONNECT_MAX_MS = 30000;
const ACTIVE_STATUSES = new Set(["queued", "connecting", "downloading"]);
const DEFAULT_PREFS = Object.freeze({
  autoCapture: true,
  minSizeMb: 1,
  connections: 8,
  theme: "system", // "system" | "light" | "dark"
});

const MENU_LINK = "tide-download-link";
const MENU_PAGE = "tide-download-page";

const state = {
  port: null,
  conn: "offline", // "offline" | "connecting" | "online"
  daemon: false,
  hostAvailable: null, // null = unknown, true = host answered, false = not installed
  hostVersion: null,
  protocol: null,
  lastError: null, // { code, message, at }
  jobs: [],
  stats: { speed_bps: 0, active_jobs: 0, downloaded_bytes: 0 },
  prefs: { ...DEFAULT_PREFS },
  prefsReady: false,
  nativeSettings: null,
};

const cancelledIds = new Map(); // download id -> timestamp (avoid capture loops)
const evaluatedIds = new Map(); // downloads already judged by onDeterminingFilename
const submittedJobs = new Map(); // job id -> { filename, notified }
const selfInitiatedUrls = new Map(); // url -> timestamp (our own fallback downloads)

let reconnectTimer = null;
let keepaliveTimer = null;
let pollTimer = null;
let connectAttempts = 0;
let connectInFlight = false;
let pongThisConnection = false;
let pollInFlight = false;
let lastDaemonProbe = 0;
let activeRequest = null;
let requestQueue = Promise.resolve();
let connWaiters = [];
let prefsLoading = null;
let lastBadgeText = null;
let lastBadgeTitle = null;

/* ------------------------------------------------------------------ */
/* Small helpers                                                       */
/* ------------------------------------------------------------------ */

function nativeError(code, message) {
  const err = new Error(message || code);
  err.code = code;
  return err;
}

function errorPayload(err) {
  if (!err) return { code: "internal", message: "未知错误" };
  return {
    code: typeof err.code === "string" ? err.code : "internal",
    message: err.message ? String(err.message) : String(err),
  };
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function readRuntimeError() {
  try {
    const err = api.runtime.lastError;
    return err && err.message ? String(err.message) : null;
  } catch (_err) {
    return null;
  }
}

/**
 * Call a Chrome callback-style API and turn it into a promise.  Firefox's
 * promise API is used directly on that side; this keeps Chromium working even
 * on versions where a given downloads method has no Promise return value.
 */
function callbackApi(target, methodName, ...args) {
  const method = target && target[methodName];
  if (typeof method !== "function") {
    return Promise.reject(new Error(`API ${methodName} 不可用`));
  }
  return new Promise((resolve, reject) => {
    try {
      method.call(target, ...args, (result) => {
        const err = readRuntimeError();
        if (err) reject(new Error(err));
        else resolve(result);
      });
    } catch (err) {
      reject(err);
    }
  });
}

function downloadsCancel(id) {
  if (hasBrowserNamespace) return api.downloads.cancel(id);
  return callbackApi(api.downloads, "cancel", id);
}

function downloadsSearch(query) {
  if (hasBrowserNamespace) return api.downloads.search(query);
  return callbackApi(api.downloads, "search", query);
}

function downloadsStart(options) {
  if (hasBrowserNamespace) return api.downloads.download(options);
  return callbackApi(api.downloads, "download", options);
}

function isHttpUrl(value) {
  if (typeof value !== "string" || value.length === 0) return false;
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch (_err) {
    return false;
  }
}

function basename(value) {
  if (typeof value !== "string" || value.length === 0) return "";
  const parts = value.split(/[\\/]/);
  return parts[parts.length - 1] || "";
}

function safeFilename(value) {
  let name = basename(value).replace(/[\u0000-\u001f\u007f]/g, "").trim();
  if (name === "." || name === "..") name = "";
  return name.slice(0, 255);
}

function filenameFromUrl(value) {
  if (typeof value !== "string") return "";
  try {
    const url = new URL(value);
    const last = url.pathname.split("/").filter(Boolean).pop() || "";
    return safeFilename(decodeURIComponent(last));
  } catch (_err) {
    return "";
  }
}

function cleanHeaderValue(value, max) {
  return String(value)
    .replace(/[\r\n]+/g, " ")
    .trim()
    .slice(0, max);
}

function buildHeaders({ referrer, cookie } = {}) {
  const headers = {};
  if (isHttpUrl(referrer)) {
    const value = cleanHeaderValue(referrer, 2048);
    if (value) headers.Referer = value;
  }
  if (typeof cookie === "string" && cookie.length > 0) {
    const value = cleanHeaderValue(cookie, 8192);
    if (value) headers.Cookie = value;
  }
  return headers;
}

function buildAddParams({ url, filename, referrer, cookie } = {}) {
  const params = { type: "add", url };
  const name = safeFilename(filename || "");
  if (name) params.filename = name;
  const headers = buildHeaders({ referrer, cookie });
  if (Object.keys(headers).length > 0) params.headers = headers;
  const connections = normalizeConnections(Number(state.prefs.connections));
  if (connections) params.connections = connections;
  return params;
}

// Connection counts are presets: a multiple of 4 within [4, 32]. Returns 0 for
// an unusable value so the caller can omit the field and let the daemon choose.
function normalizeConnections(value) {
  if (!Number.isFinite(value)) return 0;
  if (value <= 4) return 4;
  if (value >= 32) return 32;
  const step = 4;
  return Math.round(value / step) * step;
}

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

function formatSpeed(bps) {
  return `${formatBytes(bps)}/s`;
}

function setLastError(code, message) {
  state.lastError = {
    code: typeof code === "string" && code ? code : "internal",
    message: message ? String(message) : "未知错误",
    at: Date.now(),
  };
  console.debug("[Tide]", code, message);
}

function clearTransientError() {
  const code = state.lastError && state.lastError.code;
  if (
    code === "native_host_missing" ||
    code === "disconnected" ||
    code === "daemon_offline" ||
    code === "daemon_missing" ||
    code === "timeout"
  ) {
    state.lastError = null;
  }
}

function looksLikeMissingHost(message) {
  if (!message) return false;
  return /native messaging host|no such native|not installed|not found|forbidden|access to the specified/i.test(
    message,
  );
}

/* ------------------------------------------------------------------ */
/* Preferences                                                         */
/* ------------------------------------------------------------------ */

function normalizePrefs(raw) {
  const prefs = { ...DEFAULT_PREFS };
  if (!raw || typeof raw !== "object") return prefs;
  if (typeof raw.autoCapture === "boolean") prefs.autoCapture = raw.autoCapture;
  const min = Number(raw.minSizeMb);
  if (Number.isFinite(min) && min >= 0) prefs.minSizeMb = Math.min(min, 1024 * 1024);
  const connections = normalizeConnections(Number(raw.connections));
  if (connections) prefs.connections = connections;
  const theme = typeof raw.theme === "string" ? raw.theme : "system";
  if (theme === "light" || theme === "dark" || theme === "system") prefs.theme = theme;
  return prefs;
}

function loadPrefs() {
  if (prefsLoading) return prefsLoading;
  prefsLoading = (async () => {
    try {
      const got = await api.storage.local.get({ prefs: DEFAULT_PREFS });
      state.prefs = normalizePrefs(got && got.prefs);
    } catch (_err) {
      state.prefs = { ...DEFAULT_PREFS };
    } finally {
      state.prefsReady = true;
    }
    return state.prefs;
  })();
  prefsLoading.finally(() => {
    prefsLoading = null;
  });
  return prefsLoading;
}

async function savePrefs(patch) {
  if (!state.prefsReady) await loadPrefs();
  state.prefs = normalizePrefs({ ...state.prefs, ...(patch || {}) });
  try {
    await api.storage.local.set({ prefs: state.prefs });
  } catch (err) {
    throw nativeError("io", `设置保存失败：${err && err.message ? err.message : err}`);
  }
  return state.prefs;
}

/* ------------------------------------------------------------------ */
/* Tracked jobs (notifications survive a service-worker restart)       */
/* ------------------------------------------------------------------ */

async function loadTrackedJobs() {
  try {
    const got = await api.storage.local.get({ trackedJobs: [] });
    const list = Array.isArray(got && got.trackedJobs) ? got.trackedJobs : [];
    for (const item of list.slice(-100)) {
      if (item && typeof item.id === "string") {
        submittedJobs.set(item.id, {
          filename: typeof item.filename === "string" ? item.filename : "",
          notified: item.notified === true,
        });
      }
    }
  } catch (_err) {
    /* storage unavailable, notifications still work within this worker life */
  }
}

function saveTrackedJobs() {
  const tracked = [...submittedJobs.entries()]
    .slice(-100)
    .map(([id, value]) => ({ id, filename: value.filename, notified: value.notified }));
  try {
    const result = api.storage.local.set({ trackedJobs: tracked });
    if (result && typeof result.catch === "function") result.catch(() => {});
  } catch (_err) {
    /* extension context gone; best effort */
  }
}

function rememberSubmitted(job) {
  if (!job || typeof job.id !== "string") return;
  const existing = submittedJobs.get(job.id);
  if (existing) {
    if (!existing.filename && job.filename) existing.filename = job.filename;
    saveTrackedJobs();
    return;
  }
  submittedJobs.set(job.id, {
    filename: typeof job.filename === "string" ? job.filename : "",
    notified: false,
  });
  while (submittedJobs.size > 100) {
    const first = submittedJobs.keys().next();
    if (first.done) break;
    submittedJobs.delete(first.value);
  }
  saveTrackedJobs();
  checkCompletionNotifications();
}

/* ------------------------------------------------------------------ */
/* Native port                                                         */
/* ------------------------------------------------------------------ */

function connectNative() {
  if (state.port || connectInFlight) return;
  connectInFlight = true;
  pongThisConnection = false;
  state.conn = "connecting";
  let port;
  try {
    port = api.runtime.connectNative(HOST_NAME);
  } catch (err) {
    connectInFlight = false;
    state.conn = "offline";
    state.hostAvailable = false;
    const message = `无法启动原生宿主 ${HOST_NAME}：${
      err && err.message ? err.message : err
    }`;
    setLastError(
      "native_host_missing",
      message,
    );
    flushConnWaiters(nativeError("native_host_missing", message));
    scheduleReconnect();
    return;
  }
  connectInFlight = false;
  state.port = port;
  try {
    port.onMessage.addListener(onNativeMessage);
    port.onDisconnect.addListener(() => onNativeDisconnect(port));
  } catch (err) {
    onNativeDisconnect(port);
    setLastError("disconnected", `无法监听原生宿主：${err && err.message ? err.message : err}`);
    return;
  }
  try {
    port.postMessage({ type: "ping" });
  } catch (_err) {
    // onDisconnect fires next; the disconnect handler classifies/reconnects.
  }
}

function onNativeDisconnect(port) {
  if (state.port !== port) return;
  const message = readRuntimeError();
  const hadPong = pongThisConnection;
  state.port = null;
  stopTimers();
  state.conn = "offline";
  state.daemon = false;
  state.jobs = [];
  state.stats = { speed_bps: 0, active_jobs: 0, downloaded_bytes: 0 };
  void updateBadge();

  if (!hadPong) {
    if (looksLikeMissingHost(message) || !message) {
      state.hostAvailable = false;
      setLastError(
        "native_host_missing",
        message
          ? `原生宿主 ${HOST_NAME} 未安装或未授权：${message}`
          : `原生宿主 ${HOST_NAME} 未安装，请运行 tide-host install。`,
      );
    } else {
      setLastError("disconnected", `无法连接原生宿主 ${HOST_NAME}：${message}`);
    }
  } else {
    setLastError(
      "disconnected",
      message
        ? `与 tide-host 的连接已断开：${message}`
        : "与 tide-host 的连接已断开（宿主已退出）",
    );
  }

  const failure = nativeError(
    (state.lastError && state.lastError.code) || "disconnected",
    (state.lastError && state.lastError.message) || "与 tide-host 的连接已断开",
  );
  if (activeRequest) activeRequest.reject(failure);
  flushConnWaiters(failure);
  scheduleReconnect();
}

function stopTimers() {
  if (keepaliveTimer) {
    clearInterval(keepaliveTimer);
    keepaliveTimer = null;
  }
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function clearReconnectTimer() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  connectAttempts += 1;
  const exponent = Math.min(connectAttempts - 1, 10);
  const delay = Math.min(RECONNECT_BASE_MS * 2 ** exponent, RECONNECT_MAX_MS);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectNative();
  }, delay);
}

function onPong(message) {
  pongThisConnection = true;
  state.conn = "online";
  state.hostAvailable = true;
  state.daemon = message.daemon === true;
  state.hostVersion =
    typeof message.version === "string" ? message.version : state.hostVersion;
  state.protocol =
    typeof message.protocol === "number" ? message.protocol : state.protocol;
  connectAttempts = 0;
  clearReconnectTimer();
  clearTransientError();
  startKeepalive();
  if (state.daemon) {
    startPolling();
  } else {
    stopPolling();
    if (state.jobs.length > 0) {
      state.jobs = [];
      state.stats = { speed_bps: 0, active_jobs: 0, downloaded_bytes: 0 };
    }
  }
  flushConnWaiters(null);
  void updateBadge();
}

function startKeepalive() {
  if (keepaliveTimer) return;
  keepaliveTimer = setInterval(() => {
    if (!state.port) return;
    nativeRequest({ type: "ping" }, { expect: ["pong"], timeoutMs: 6000 }).catch((err) => {
      if (
        err &&
        (err.code === "timeout" ||
          err.code === "disconnected" ||
          err.code === "native_host_missing")
      ) {
        recyclePort();
      }
    });
  }, KEEPALIVE_MS);
}

function recyclePort() {
  const port = state.port;
  if (!port) return;
  try {
    port.disconnect();
  } catch (_err) {
    onNativeDisconnect(port);
  }
}

function startPolling() {
  if (pollTimer) return;
  pollTimer = setInterval(() => {
    void pollJobs();
  }, POLL_MS);
  void pollJobs();
}

function stopPolling() {
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function waitForConnection(timeoutMs) {
  if (state.conn === "online") return Promise.resolve();
  if (state.hostAvailable === false) {
    return Promise.reject(
      nativeError(
        "native_host_missing",
        (state.lastError && state.lastError.message) ||
          `未找到原生宿主 ${HOST_NAME}，请先运行 tide-host install。`,
      ),
    );
  }
  connectNative();
  if (state.conn === "online") return Promise.resolve();
  if (state.hostAvailable === false) {
    return Promise.reject(
      nativeError(
        "native_host_missing",
        (state.lastError && state.lastError.message) ||
          `未找到原生宿主 ${HOST_NAME}，请先运行 tide-host install。`,
      ),
    );
  }
  return new Promise((resolve, reject) => {
    const waiter = { resolve, reject, timer: null };
    waiter.timer = setTimeout(() => {
      removeConnWaiter(waiter);
      reject(nativeError("timeout", "连接 tide-host 超时"));
    }, timeoutMs);
    connWaiters.push(waiter);
  });
}

function removeConnWaiter(waiter) {
  const index = connWaiters.indexOf(waiter);
  if (index >= 0) connWaiters.splice(index, 1);
  if (waiter.timer) {
    clearTimeout(waiter.timer);
    waiter.timer = null;
  }
}

function flushConnWaiters(error) {
  const waiters = connWaiters;
  connWaiters = [];
  for (const waiter of waiters) {
    if (waiter.timer) {
      clearTimeout(waiter.timer);
      waiter.timer = null;
    }
    if (error) waiter.reject(error);
    else waiter.resolve();
  }
}

function onNativeMessage(message) {
  if (!message || typeof message !== "object" || typeof message.type !== "string") return;
  const type = message.type;

  if (type === "pong") {
    onPong(message);
  } else if (type === "jobs") {
    applyJobs(message);
  } else if (type === "added") {
    if (message.job) {
      applyJob(message.job);
      rememberSubmitted(message.job);
    }
  } else if (type === "error") {
    setLastError(
      message.code || "internal",
      message.message || "tide-host 返回了错误",
    );
  }
  // Unknown message types are ignored on purpose (IPC.md §6).

  if (!activeRequest) return;
  if (type === "error") {
    activeRequest.reject(
      nativeError(message.code || "internal", message.message || "tide-host 返回了错误"),
    );
    return;
  }
  if (activeRequest.expect.includes(type)) {
    activeRequest.resolve(message);
  }
}

/* ------------------------------------------------------------------ */
/* Serialized request/response over the port                           */
/* ------------------------------------------------------------------ */

function nativeRequest(message, options = {}) {
  const task = requestQueue.then(
    () => performRequest(message, options),
    () => performRequest(message, options),
  );
  requestQueue = task.then(
    () => undefined,
    () => undefined,
  );
  return task;
}

async function performRequest(message, options) {
  const expect = Array.isArray(options.expect) ? options.expect : [];
  const timeoutMs = options.timeoutMs || REQUEST_TIMEOUT_MS;

  await waitForConnection(CONNECT_TIMEOUT_MS);

  if (options.requireDaemon) {
    if (!state.daemon) {
      // The host answers ping with the current daemon state; probe once so a
      // daemon started since the last 20 s keepalive is noticed promptly.
      try {
        await sendRaw({ type: "ping" }, ["pong"], 4000);
      } catch (_err) {
        /* fall through to the daemon_offline error */
      }
    }
    if (!state.daemon) {
      throw nativeError("daemon_offline", "tide 守护进程未运行（tide-host 已连接）");
    }
  }

  if (!state.port) {
    throw nativeError("native_host_missing", `原生宿主 ${HOST_NAME} 未连接`);
  }
  return sendRaw(message, expect, timeoutMs);
}

function sendRaw(message, expect, timeoutMs) {
  return new Promise((resolve, reject) => {
    const port = state.port;
    if (!port) {
      reject(nativeError("native_host_missing", "原生宿主未连接"));
      return;
    }
    const request = {
      expect,
      timer: null,
      resolve(value) {
        cleanupRequest(request);
        resolve(value);
      },
      reject(error) {
        cleanupRequest(request);
        reject(error);
      },
    };
    request.timer = setTimeout(() => {
      request.reject(
        nativeError("timeout", `等待 tide-host 响应超时（${message.type}）`),
      );
    }, timeoutMs);
    activeRequest = request;
    try {
      port.postMessage(message);
    } catch (err) {
      request.reject(
        nativeError(
          "disconnected",
          `无法向 tide-host 发送消息：${err && err.message ? err.message : err}`,
        ),
      );
    }
  });
}

function cleanupRequest(request) {
  if (activeRequest === request) activeRequest = null;
  if (request.timer) {
    clearTimeout(request.timer);
    request.timer = null;
  }
}

/* ------------------------------------------------------------------ */
/* Jobs, badge and notifications                                       */
/* ------------------------------------------------------------------ */

function sanitizeJobs(raw) {
  if (!Array.isArray(raw)) return [];
  return raw.filter(
    (job) =>
      job &&
      typeof job === "object" &&
      typeof job.id === "string" &&
      typeof job.status === "string",
  );
}

function normalizeStats(raw, jobs) {
  let speed = 0;
  for (const job of jobs) {
    const value = Number(job.speed_bps);
    if (Number.isFinite(value) && value > 0) speed += value;
  }
  const active = jobs.filter((job) => ACTIVE_STATUSES.has(job.status)).length;
  const out = { speed_bps: speed, active_jobs: active, downloaded_bytes: 0 };
  if (raw && typeof raw === "object") {
    if (Number.isFinite(Number(raw.speed_bps))) out.speed_bps = Number(raw.speed_bps);
    if (Number.isFinite(Number(raw.active_jobs))) out.active_jobs = Number(raw.active_jobs);
    if (Number.isFinite(Number(raw.downloaded_bytes))) {
      out.downloaded_bytes = Number(raw.downloaded_bytes);
    }
  }
  return out;
}

function applyJobs(message) {
  const jobs = sanitizeJobs(message.jobs);
  state.jobs = jobs;
  state.stats = normalizeStats(message.stats, jobs);
  void updateBadge();
  checkCompletionNotifications();
}

function applyJob(job) {
  if (!job || typeof job.id !== "string" || typeof job.status !== "string") return;
  const index = state.jobs.findIndex((entry) => entry.id === job.id);
  if (index >= 0) state.jobs[index] = job;
  else state.jobs.push(job);
  state.stats = normalizeStats(state.stats, state.jobs);
  void updateBadge();
  checkCompletionNotifications();
}

function removeJobLocally(id) {
  state.jobs = state.jobs.filter((job) => job.id !== id);
  state.stats = normalizeStats(state.stats, state.jobs);
  void updateBadge();
}

async function updateBadge() {
  if (!actionApi || typeof actionApi.setBadgeText !== "function") return;
  const active = state.jobs.filter((job) => ACTIVE_STATUSES.has(job.status)).length;
  const text = active > 0 ? (active > 99 ? "99+" : String(active)) : "";
  const speed = Number(state.stats.speed_bps) || 0;
  const title =
    active > 0 ? `Tide · ${active} 个任务 · ${formatSpeed(speed)}` : "Tide · 空闲";
  try {
    if (text !== lastBadgeText) {
      await actionApi.setBadgeText({ text });
      if (typeof actionApi.setBadgeBackgroundColor === "function") {
        await actionApi.setBadgeBackgroundColor({ color: "#e8590c" });
      }
      lastBadgeText = text;
    }
    if (title !== lastBadgeTitle) {
      await actionApi.setTitle({ title });
      lastBadgeTitle = title;
    }
  } catch (_err) {
    /* action unavailable while the extension is reloading */
  }
}

function notify(title, message, notificationId) {
  if (!api.notifications || typeof api.notifications.create !== "function") return;
  const options = {
    type: "basic",
    iconUrl: api.runtime.getURL("icons/icon128.png"),
    title,
    message,
  };
  try {
    const result = notificationId
      ? api.notifications.create(notificationId, options)
      : api.notifications.create(options);
    if (result && typeof result.catch === "function") result.catch(() => {});
  } catch (_err) {
    /* notifications are best effort */
  }
}

function checkCompletionNotifications() {
  for (const job of state.jobs) {
    const tracked = submittedJobs.get(job.id);
    if (!tracked || tracked.notified) continue;
    if (job.status === "completed") {
      tracked.notified = true;
      saveTrackedJobs();
      notify(
        "Tide 下载完成",
        `${job.filename || job.url || job.id} 已下载完成`,
        `tide-job-${job.id}`,
      );
    } else if (job.status === "failed") {
      tracked.notified = true;
      saveTrackedJobs();
      const reason = job.error ? `：${job.error}` : "";
      notify(
        "Tide 下载失败",
        `${job.filename || job.url || job.id}${reason}`,
        `tide-job-${job.id}`,
      );
    }
  }
}

async function pollJobs() {
  if (pollInFlight) return;
  if (!state.port || state.conn !== "online" || !state.daemon) return;
  pollInFlight = true;
  try {
    const message = await nativeRequest(
      { type: "list" },
      { expect: ["jobs"], timeoutMs: 6000 },
    );
    applyJobs(message);
  } catch (err) {
    if (!err) return;
    if (err.code === "daemon_offline" || err.code === "daemon_missing") {
      state.daemon = false;
      stopPolling();
      state.jobs = [];
      state.stats = { speed_bps: 0, active_jobs: 0, downloaded_bytes: 0 };
      void updateBadge();
    } else if (
      err.code !== "timeout" &&
      err.code !== "disconnected" &&
      err.code !== "native_host_missing"
    ) {
      setLastError(err.code, err.message);
    }
  } finally {
    pollInFlight = false;
  }
}

/* ------------------------------------------------------------------ */
/* Handoff to Tide                                                     */
/* ------------------------------------------------------------------ */

async function handoff({
  url,
  filename,
  referrer,
  cookie,
  notifyOnError,
  source,
} = {}) {
  if (!isHttpUrl(url)) {
    throw nativeError("invalid_params", "仅支持 http(s) 链接");
  }
  const params = buildAddParams({ url, filename, referrer, cookie });
  try {
    const message = await nativeRequest(params, {
      expect: ["added"],
      timeoutMs: ADD_TIMEOUT_MS,
      requireDaemon: true,
    });
    if (message.ok === false) {
      throw nativeError(
        message.code || "internal",
        message.message || "tide-host 拒绝了该下载任务",
      );
    }
    if (message.job) {
      applyJob(message.job);
      rememberSubmitted(message.job);
    }
    return message.job || null;
  } catch (err) {
    setLastError(err.code, err.message);
    if (notifyOnError) {
      notify("Tide 添加失败", `${err.message}（来源：${source || "扩展"}）`);
    }
    throw err;
  }
}

function isSelfInitiated(url) {
  if (typeof url !== "string") return false;
  const at = selfInitiatedUrls.get(url);
  if (!at) return false;
  if (Date.now() - at > 120000) {
    selfInitiatedUrls.delete(url);
    return false;
  }
  return true;
}

/* ------------------------------------------------------------------ */
/* Auto capture                                                        */
/* ------------------------------------------------------------------ */

function minimumCaptureBytes() {
  const mb = Number(state.prefs.minSizeMb);
  return (Number.isFinite(mb) && mb > 0 ? mb : 0) * 1024 * 1024;
}

function shouldIntercept(item) {
  if (!item || typeof item !== "object") return false;
  if (!state.prefsReady) {
    void loadPrefs();
    return false; // decide with real settings on the next download
  }
  if (!state.prefs.autoCapture) return false;
  if (typeof item.id !== "number" && typeof item.id !== "string") return false;
  if (!isHttpUrl(item.url)) return false;
  if (item.state === "complete" || item.state === "interrupted") return false;
  if (item.byExtensionId && item.byExtensionId === api.runtime.id) return false;
  if (item.byExtensionId) return false; // never fight another extension
  if (cancelledIds.has(String(item.id))) return false;
  if (isSelfInitiated(item.url) || isSelfInitiated(item.finalUrl)) return false;

  let size = Number(item.fileSize);
  if (!(Number.isFinite(size) && size > 0)) size = Number(item.totalBytes);
  // Unknown size (no Content-Length) cannot be compared with the threshold;
  // still hand it to Tide, which is better suited for streamed downloads.
  if (Number.isFinite(size) && size > 0 && size < minimumCaptureBytes()) return false;
  return true;
}

async function interceptDownload(item) {
  const key = String(item.id);
  if (cancelledIds.has(key)) return;
  cancelledIds.set(key, Date.now());
  pruneMap(cancelledIds, 5 * 60 * 1000);

  const cancelled = await cancelDownload(item.id);
  if (!cancelled) {
    // The browser finished (or lost) the download before we could cancel it.
    // Ignore quietly: adding it now would duplicate the file.
    return;
  }
  await submitCaptured(item);
}

async function cancelDownload(id) {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      await downloadsCancel(id);
      return true;
    } catch (_err) {
      const current = await searchDownload(id);
      if (!current) {
        if (attempt < 2) {
          await sleep(60);
          continue;
        }
        return false;
      }
      if (current.state === "complete" || current.state === "interrupted") {
        return false; // race: download already finished, ignore quietly
      }
      if (attempt === 2) return false;
      await sleep(80);
    }
  }
  return false;
}

async function searchDownload(id) {
  try {
    const items = await downloadsSearch({ id });
    return Array.isArray(items) && items[0] ? items[0] : null;
  } catch (_err) {
    return null;
  }
}

async function submitCaptured(item) {
  const url = isHttpUrl(item.finalUrl) ? item.finalUrl : item.url;
  // The downloads API exposes the referrer but never request cookies, so a
  // Cookie header is only attached for content-script handoffs (Alt+click /
  // media button), where document.cookie is readable.
  const params = buildAddParams({
    url,
    filename: item.filename,
    referrer: item.referrer,
  });
  try {
    const message = await nativeRequest(params, {
      expect: ["added"],
      timeoutMs: ADD_TIMEOUT_MS,
      requireDaemon: true,
    });
    if (message.ok === false) {
      throw nativeError(
        message.code || "internal",
        message.message || "tide-host 拒绝了该下载任务",
      );
    }
    if (message.job) {
      applyJob(message.job);
      rememberSubmitted(message.job);
    }
  } catch (err) {
    setLastError(err.code, err.message);
    await restoreBrowserDownload(item, err);
  }
}

async function restoreBrowserDownload(item, err) {
  const url = isHttpUrl(item.finalUrl) ? item.finalUrl : item.url;
  if (!isHttpUrl(url)) {
    notify("Tide 添加失败", err.message);
    return;
  }
  selfInitiatedUrls.set(url, Date.now());
  pruneMap(selfInitiatedUrls, 120000);
  const filename = safeFilename(item.filename || "") || filenameFromUrl(url);
  const options = { url, conflictAction: "uniquify" };
  if (filename) options.filename = filename;
  try {
    await downloadsStart(options);
    notify("Tide 不可用，已交回浏览器", `${filename || url}：${err.message}`);
  } catch (fallbackError) {
    notify(
      "下载失败",
      `${filename || url}：Tide 错误：${err.message}；浏览器回退也失败：${
        fallbackError && fallbackError.message ? fallbackError.message : fallbackError
      }`,
    );
  }
}

function pruneMap(map, maxAgeMs) {
  const cutoff = Date.now() - maxAgeMs;
  for (const [key, at] of map) {
    if (!(at >= cutoff)) map.delete(key);
  }
}

/* ------------------------------------------------------------------ */
/* Context menus                                                       */
/* ------------------------------------------------------------------ */

function createMenu(properties) {
  try {
    if (hasBrowserNamespace) {
      const result = api.contextMenus.create(properties);
      if (result && typeof result.catch === "function") result.catch(() => {});
    } else {
      api.contextMenus.create(properties, () => {
        void readRuntimeError(); // duplicate ids on repeated startup are fine
      });
    }
  } catch (_err) {
    /* contextMenus unavailable, e.g. during extension shutdown */
  }
}

function ensureMenus() {
  if (!api.contextMenus || typeof api.contextMenus.create !== "function") return;
  createMenu({
    id: MENU_LINK,
    title: "用 Tide 下载",
    contexts: ["link", "image", "video", "audio"],
  });
  createMenu({
    id: MENU_PAGE,
    title: "用 Tide 下载此页",
    contexts: ["page"],
  });
}

function onMenuClicked(info, tab) {
  const url = info.linkUrl || info.srcUrl || info.pageUrl || (tab && tab.url);
  if (!isHttpUrl(url)) {
    notify("Tide", "此项目不是 HTTP(S) 下载链接。");
    return;
  }
  const referrer = info.pageUrl || (tab && tab.url) || "";
  void handoff({
    url,
    referrer,
    notifyOnError: true,
    source: "右键菜单",
  }).catch(() => {});
}

/* ------------------------------------------------------------------ */
/* UI message router                                                   */
/* ------------------------------------------------------------------ */

function stateSnapshot() {
  return {
    version: api.runtime.getManifest().version,
    conn: state.conn,
    daemon: state.daemon,
    hostAvailable: state.hostAvailable,
    hostVersion: state.hostVersion,
    protocol: state.protocol,
    lastError: state.lastError,
    jobs: state.jobs,
    stats: state.stats,
    prefs: state.prefs,
    prefsReady: state.prefsReady,
    nativeSettings: state.nativeSettings,
    extensionId: api.runtime.id,
    hostName: HOST_NAME,
    keepaliveMs: KEEPALIVE_MS,
    pollMs: POLL_MS,
  };
}

function ensureConnectedSoon() {
  if (state.port || connectInFlight || reconnectTimer) return;
  state.lastError = null;
  connectNative();
}

function maybeRecheckDaemon() {
  if (state.conn !== "online" || state.daemon) return;
  const now = Date.now();
  if (now - lastDaemonProbe < 3000) return;
  lastDaemonProbe = now;
  nativeRequest({ type: "ping" }, { expect: ["pong"], timeoutMs: 4000 }).catch(() => {});
}

function resetConnection() {
  connectAttempts = 0;
  clearReconnectTimer();
  if (state.port) {
    const port = state.port;
    state.port = null;
    try {
      port.disconnect();
    } catch (_err) {
      /* ignore */
    }
    stopTimers();
    state.conn = "offline";
    state.daemon = false;
    if (activeRequest) {
      activeRequest.reject(nativeError("disconnected", "连接已被手动重置"));
    }
    flushConnWaiters(nativeError("disconnected", "连接已被手动重置"));
  }
  state.hostAvailable = null;
  state.lastError = null;
  connectNative();
}

function extractSettings(message) {
  const candidate =
    (message && message.settings) || (message && message.result) || null;
  return candidate && typeof candidate === "object" ? candidate : null;
}

async function handleUiMessage(message) {
  const op = message.op;
  switch (op) {
    case "state": {
      ensureConnectedSoon();
      maybeRecheckDaemon();
      return stateSnapshot();
    }
    case "ping": {
      await nativeRequest({ type: "ping" }, { expect: ["pong"], timeoutMs: 6000 });
      return stateSnapshot();
    }
    case "list": {
      const response = await nativeRequest(
        { type: "list" },
        { expect: ["jobs"], requireDaemon: true, timeoutMs: 8000 },
      );
      applyJobs(response);
      return stateSnapshot();
    }
    case "add": {
      const url = typeof message.url === "string" ? message.url : "";
      if (!isHttpUrl(url)) throw nativeError("invalid_params", "请输入 http(s) 链接");
      const job = await handoff({
        url,
        filename: message.filename,
        referrer: message.referrer,
        cookie: message.cookie,
        notifyOnError: false,
        source: message.source || "popup",
      });
      return { job, state: stateSnapshot() };
    }
    case "handoff": {
      const url = typeof message.url === "string" ? message.url : "";
      if (!isHttpUrl(url)) throw nativeError("invalid_params", "仅支持 http(s) 链接");
      const job = await handoff({
        url,
        filename: message.filename,
        referrer: message.referrer,
        cookie: message.cookie,
        notifyOnError: false,
        source: "content",
      });
      return { job };
    }
    case "pause":
    case "resume": {
      const id = typeof message.id === "string" ? message.id : "";
      if (!id) throw nativeError("invalid_params", "缺少任务 id");
      const response = await nativeRequest(
        { type: op, id },
        { expect: ["ok"], requireDaemon: true, timeoutMs: 8000 },
      );
      if (response.ok === false) {
        throw nativeError(response.code || "internal", response.message || "操作失败");
      }
      if (response.result && typeof response.result === "object") {
        applyJob(response.result);
      }
      return stateSnapshot();
    }
    case "remove": {
      const id = typeof message.id === "string" ? message.id : "";
      if (!id) throw nativeError("invalid_params", "缺少任务 id");
      const response = await nativeRequest(
        { type: "remove", id },
        { expect: ["ok"], requireDaemon: true, timeoutMs: 8000 },
      );
      if (response.ok === false) {
        throw nativeError(response.code || "internal", response.message || "操作失败");
      }
      removeJobLocally(id);
      return stateSnapshot();
    }
    case "settings": {
      const response = await nativeRequest(
        { type: "settings" },
        { expect: ["ok"], requireDaemon: true, timeoutMs: 8000 },
      );
      const settings = extractSettings(response);
      if (settings) state.nativeSettings = settings;
      return { settings, prefs: state.prefs, state: stateSnapshot() };
    }
    case "open": {
      await nativeRequest(
        { type: "open" },
        { expect: ["ok"], requireDaemon: false, timeoutMs: 8000 },
      );
      return { opened: true };
    }
    case "open-file":
    case "open-dir": {
      const id = typeof message.id === "string" ? message.id : "";
      if (!id) throw nativeError("invalid_params", "缺少任务 id");
      const hostOp = op === "open-file" ? "open_file" : "open_dir";
      await nativeRequest(
        { type: hostOp, id },
        { expect: ["ok"], requireDaemon: true, timeoutMs: 8000 },
      );
      return { opened: true };
    }
    case "set-settings": {
      const patch = message.settings;
      if (!patch || typeof patch !== "object") {
        throw nativeError("invalid_params", "缺少设置内容");
      }
      const response = await nativeRequest(
        { type: "set-settings", settings: patch },
        { expect: ["settings"], requireDaemon: true, timeoutMs: 8000 },
      );
      const settings = extractSettings(response);
      if (settings) state.nativeSettings = settings;
      return { settings, state: stateSnapshot() };
    }
    case "set-prefs": {
      const prefs = await savePrefs(message.prefs || {});
      return { prefs };
    }
    case "connect": {
      resetConnection();
      return stateSnapshot();
    }
    default:
      throw nativeError("unsupported", `未知操作：${op}`);
  }
}

api.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (!message || message.type !== "tide") return false;
  handleUiMessage(message).then(
    (data) => {
      try {
        sendResponse({ ok: true, data });
      } catch (_err) {
        /* popup closed before we answered */
      }
    },
    (err) => {
      try {
        sendResponse({ ok: false, error: errorPayload(err) });
      } catch (_err) {
        /* popup closed before we answered */
      }
    },
  );
  return true;
});

/* ------------------------------------------------------------------ */
/* Browser event wiring                                                */
/* ------------------------------------------------------------------ */

function registerCapture() {
  if (!api.downloads) return;
  if (api.downloads.onDeterminingFilename) {
    // Chromium: fired after headers are known and before the file is written.
    api.downloads.onDeterminingFilename.addListener((item, suggest) => {
      let intercept = false;
      try {
        if (state.prefsReady) {
          // Remember that this download was judged with real settings so the
          // onCreated safety net cannot re-judge it with incomplete metadata
          // (e.g. a fileSize that became unknown again).
          evaluatedIds.set(String(item.id), Date.now());
          pruneMap(evaluatedIds, 5 * 60 * 1000);
        }
        intercept = shouldIntercept(item);
      } catch (err) {
        console.debug("[Tide] capture decision failed:", err);
      }
      try {
        suggest(); // keep the browser default; we cancel right away
      } catch (_err) {
        /* download already gone */
      }
      if (intercept) void interceptDownload(item);
    });
  }
  if (api.downloads.onCreated) {
    // Firefox has no onDeterminingFilename and cancels right after creation.
    // On Chromium this is a safety net for downloads seen before the service
    // worker finished loading its preferences from storage.
    api.downloads.onCreated.addListener((item) => {
      void handleCreatedDownload(item);
    });
  }
}

async function handleCreatedDownload(item) {
  try {
    if (evaluatedIds.has(String(item.id))) return;
    if (!state.prefsReady) await loadPrefs();
    if (evaluatedIds.has(String(item.id))) return;
    if (cancelledIds.has(String(item.id))) return;
    if (!shouldIntercept(item)) return;
    await interceptDownload(item);
  } catch (err) {
    console.debug("[Tide] capture decision failed:", err);
  }
}

api.runtime.onInstalled.addListener(() => {
  ensureMenus();
  void loadPrefs();
  void updateBadge();
  ensureConnectedSoon();
});

api.runtime.onStartup.addListener(() => {
  ensureMenus();
  void loadPrefs();
  ensureConnectedSoon();
});

if (api.contextMenus && api.contextMenus.onClicked) {
  api.contextMenus.onClicked.addListener((info, tab) => {
    if (info.menuItemId !== MENU_LINK && info.menuItemId !== MENU_PAGE) return;
    onMenuClicked(info, tab);
  });
}

if (api.notifications && api.notifications.onClicked) {
  api.notifications.onClicked.addListener((notificationId) => {
    try {
      const result = api.notifications.clear(notificationId);
      if (result && typeof result.catch === "function") result.catch(() => {});
    } catch (_err) {
      /* ignore */
    }
    nativeRequest({ type: "open" }, { expect: ["ok"], timeoutMs: 8000 }).catch(() => {});
  });
}

if (api.storage && api.storage.onChanged) {
  api.storage.onChanged.addListener((changes, area) => {
    if (area !== "local" || !changes || !changes.prefs) return;
    state.prefs = normalizePrefs(changes.prefs.newValue);
    state.prefsReady = true;
  });
}

registerCapture();

async function init() {
  await Promise.all([loadPrefs(), loadTrackedJobs()]);
  updateBadge();
  ensureConnectedSoon();
}

void init();
