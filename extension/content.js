"use strict";

/*
 * Tide content script.
 *
 *  - Alt+click (Cmd+click on macOS) on a link hands the URL to Tide instead of
 *    letting the browser navigate/download it.
 *  - Hovering a <video>/<audio> element shows a small floating "Tide" button
 *    that hands the media URL to Tide.  The button lives in a closed Shadow
 *    DOM so page CSS cannot break or restyle it.
 */

(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  if (!api || !api.runtime || !api.runtime.id) return;
  if (globalThis.__tideContentLoaded) return;
  globalThis.__tideContentLoaded = true;

  const IS_MAC = /Mac|iPhone|iPad|iPod/i.test(
    (navigator.userAgentData && navigator.userAgentData.platform) ||
      navigator.platform ||
      navigator.userAgent ||
      "",
  );
  const BUTTON_WIDTH = 72;
  const BUTTON_HEIGHT = 26;
  const TOAST_ID = "__tide_toast_host__";
  const MEDIA_HOST_ID = "__tide_media_button_host__";

  let autoCapture = true;
  let activeMedia = null;
  let hideTimer = null;
  let mediaHost = null;
  let mediaShadow = null;
  let mediaButton = null;
  let anchor = { x: 0, y: 0 };
  let positionPending = false;
  let toastHost = null;
  let toastRoot = null;
  let toastEl = null;
  let toastTimer = null;

  /* ---------------------------------------------------------------- */
  /* Extension messaging / storage (Chrome callback vs Firefox promise) */
  /* ---------------------------------------------------------------- */

  const hasBrowserNamespace = typeof globalThis.browser !== "undefined";

  function sendToBackground(message) {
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
          if (err) reject(new Error(err.message || "消息发送失败"));
          else resolve(response);
        });
      } catch (err) {
        reject(err);
      }
    });
  }

  function storageGet(keys) {
    if (hasBrowserNamespace) {
      try {
        return Promise.resolve(api.storage.local.get(keys));
      } catch (err) {
        return Promise.reject(err);
      }
    }
    return new Promise((resolve, reject) => {
      try {
        api.storage.local.get(keys, (value) => {
          const err = api.runtime.lastError;
          if (err) reject(new Error(err.message || "读取设置失败"));
          else resolve(value);
        });
      } catch (err) {
        reject(err);
      }
    });
  }

  async function refreshAutoCapture() {
    try {
      const got = await storageGet({ prefs: { autoCapture: true } });
      autoCapture = !(got && got.prefs && got.prefs.autoCapture === false);
    } catch (_err) {
      autoCapture = true;
    }
    if (!autoCapture) hideMediaButton();
  }

  void refreshAutoCapture();

  try {
    if (api.storage && api.storage.onChanged) {
      api.storage.onChanged.addListener((changes, area) => {
        if (area !== "local" || !changes || !changes.prefs) return;
        const prefs = changes.prefs.newValue || {};
        autoCapture = prefs.autoCapture !== false;
        if (!autoCapture) hideMediaButton();
      });
    }
  } catch (_err) {
    /* storage events unavailable */
  }

  /* ---------------------------------------------------------------- */
  /* Toasts                                                            */
  /* ---------------------------------------------------------------- */

  function ensureToast() {
    if (toastHost && toastHost.isConnected) return;
    toastHost = document.createElement("div");
    toastHost.id = TOAST_ID;
    toastHost.style.cssText = [
      "all:initial!important",
      "position:fixed!important",
      "left:50%!important",
      "bottom:24px!important",
      "transform:translateX(-50%)!important",
      "z-index:2147483647!important",
      "display:none!important",
      "pointer-events:none!important",
    ].join(";");
    toastRoot = toastHost.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = `
      :host { all: initial; }
      .toast {
        max-width: min(480px, 80vw);
        padding: 8px 14px;
        border-radius: 8px;
        background: #1f2328;
        color: #ffffff;
        font: 500 13px/1.4 -apple-system, BlinkMacSystemFont, "Segoe UI",
          "PingFang SC", "Microsoft YaHei", sans-serif;
        box-shadow: 0 4px 16px rgba(0, 0, 0, 0.28);
        opacity: 0.96;
        text-align: center;
        user-select: none;
      }
      .toast.error { background: #c92a2a; }
    `;
    toastEl = document.createElement("div");
    toastEl.className = "toast";
    toastEl.setAttribute("role", "status");
    toastEl.setAttribute("aria-live", "polite");
    // Essential styling is applied inline as well: even on pages whose CSP
    // blocks <style> elements the toast stays readable (CSSOM is always
    // allowed).  The shadow <style> only adds polish such as error colours.
    toastEl.style.cssText = [
      "max-width:min(480px,80vw)",
      "padding:8px 14px",
      "border-radius:8px",
      "background:#1f2328",
      "color:#ffffff",
      "font:500 13px/1.4 -apple-system,BlinkMacSystemFont,'Segoe UI','PingFang SC','Microsoft YaHei',sans-serif",
      "box-shadow:0 4px 16px rgba(0,0,0,.28)",
      "opacity:.96",
      "text-align:center",
      "user-select:none",
    ].join(";");
    toastRoot.append(style, toastEl);
    (document.documentElement || document.body).appendChild(toastHost);
  }

  function showToast(text, isError) {
    ensureToast();
    if (toastEl) {
      toastEl.textContent = String(text);
      toastEl.className = isError ? "toast error" : "toast";
      toastEl.style.background = isError ? "#c92a2a" : "#1f2328";
    }
    toastHost.style.setProperty("display", "block", "important");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      if (toastHost) toastHost.style.setProperty("display", "none", "important");
    }, 3200);
  }

  /* ---------------------------------------------------------------- */
  /* Handoff                                                           */
  /* ---------------------------------------------------------------- */

  function readCookie() {
    try {
      return typeof document.cookie === "string" ? document.cookie : "";
    } catch (_err) {
      return "";
    }
  }

  function filenameFromUrl(value) {
    try {
      const url = new URL(value);
      const last = url.pathname.split("/").filter(Boolean).pop() || "";
      return decodeURIComponent(last).slice(0, 255);
    } catch (_err) {
      return "";
    }
  }

  function errorText(response) {
    const code = response && response.error && response.error.code;
    const message = (response && response.error && response.error.message) || "添加失败";
    if (code === "native_host_missing") {
      return "Tide 原生宿主未安装：请运行 tide-host install。";
    }
    if (code === "daemon_offline" || code === "daemon_missing") {
      return "Tide 守护进程未运行。";
    }
    return message;
  }

  async function handoff({ url, referrer, cookie, filename }) {
    try {
      const response = await sendToBackground({
        type: "tide",
        op: "handoff",
        url,
        referrer,
        cookie,
        filename,
      });
      if (response && response.ok) {
        const job = response.data && response.data.job;
        showToast(`已添加到 Tide${job && job.filename ? `：${job.filename}` : ""}`);
      } else {
        showToast(errorText(response), true);
      }
    } catch (_err) {
      showToast("Tide 不可用，请检查扩展与 tide-host。", true);
    }
  }

  /* ---------------------------------------------------------------- */
  /* Alt/Cmd+click on links                                            */
  /* ---------------------------------------------------------------- */

  function onClick(event) {
    if (event.defaultPrevented || event.button !== 0) return;
    if (!(event.altKey || (IS_MAC && event.metaKey))) return;
    const target = event.target;
    const node = target instanceof Element ? target : target && target.parentElement;
    const link = node && node.closest ? node.closest("a[href]") : null;
    if (!link) return;
    const rawHref = (link.getAttribute("href") || "").trim();
    if (!rawHref || rawHref.startsWith("#")) return;
    let url = "";
    try {
      url = link.href;
    } catch (_err) {
      return;
    }
    if (!/^https?:\/\//i.test(url)) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    void handoff({
      url,
      referrer: location.href,
      cookie: readCookie(),
      filename: filenameFromUrl(url),
    });
  }

  document.addEventListener("click", onClick, true);

  /* ---------------------------------------------------------------- */
  /* Floating media download button                                    */
  /* ---------------------------------------------------------------- */

  function ensureMediaHost() {
    if (mediaHost && mediaHost.isConnected) return;
    mediaHost = document.createElement("div");
    mediaHost.id = MEDIA_HOST_ID;
    mediaHost.style.cssText = [
      "all:initial!important",
      "position:fixed!important",
      "left:0!important",
      "top:0!important",
      `width:${BUTTON_WIDTH}px!important`,
      `height:${BUTTON_HEIGHT}px!important`,
      "z-index:2147483647!important",
      "display:none!important",
      "pointer-events:none!important",
      "margin:0!important",
      "padding:0!important",
      "border:0!important",
      "background:transparent!important",
    ].join(";");

    mediaShadow = mediaHost.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = `
      :host { all: initial; }
      button {
        display: flex;
        align-items: center;
        justify-content: center;
        gap: 4px;
        width: 100%;
        height: 100%;
        margin: 0;
        padding: 0 8px;
        border: 0;
        border-radius: 6px;
        background: #e8590c;
        color: #ffffff;
        font: 600 12px/1 -apple-system, BlinkMacSystemFont, "Segoe UI",
          "PingFang SC", "Microsoft YaHei", sans-serif;
        letter-spacing: 0.2px;
        cursor: pointer;
        opacity: 0.92;
        box-shadow: 0 1px 4px rgba(0, 0, 0, 0.3);
        user-select: none;
      }
      button::before {
        content: "\\2193";
        font-size: 13px;
        line-height: 1;
      }
      button:hover { opacity: 1; background: #f76707; }
      button:active { transform: translateY(1px); }
      button:focus-visible { outline: 2px solid #ffffff; outline-offset: 2px; }
    `;
    mediaButton = document.createElement("button");
    mediaButton.type = "button";
    mediaButton.title = "用 Tide 下载此媒体";
    mediaButton.textContent = "Tide";
    mediaButton.style.cssText = [
      "display:flex",
      "align-items:center",
      "justify-content:center",
      "gap:4px",
      "width:100%",
      "height:100%",
      "margin:0",
      "padding:0 8px",
      "border:0",
      "border-radius:6px",
      "background:#e8590c",
      "color:#ffffff",
      "font:600 12px/1 -apple-system,BlinkMacSystemFont,'Segoe UI','PingFang SC','Microsoft YaHei',sans-serif",
      "letter-spacing:.2px",
      "cursor:pointer",
      "opacity:.92",
      "box-shadow:0 1px 4px rgba(0,0,0,.3)",
      "user-select:none",
    ].join(";");
    mediaButton.addEventListener("click", onMediaButtonClick);
    mediaButton.addEventListener("pointerenter", cancelHide);
    mediaButton.addEventListener("pointerleave", scheduleHide);
    mediaShadow.append(style, mediaButton);

    mediaHost.addEventListener("pointerenter", cancelHide);
    mediaHost.addEventListener("pointerleave", scheduleHide);
    mediaHost.addEventListener(
      "click",
      (event) => {
        event.preventDefault();
        event.stopPropagation();
      },
      true,
    );

    (document.documentElement || document.body).appendChild(mediaHost);
  }

  function mediaUrl(element) {
    try {
      if (element.currentSrc && /^https?:\/\//i.test(element.currentSrc)) {
        return element.currentSrc;
      }
      if (element.src && /^https?:\/\//i.test(element.src)) return element.src;
      const source = element.querySelector("source[src]");
      if (source && source.src) return source.src;
    } catch (_err) {
      /* ignore */
    }
    return "";
  }

  function positionMediaButton() {
    if (!mediaHost || !activeMedia) return;
    if (!activeMedia.isConnected) {
      hideMediaButton();
      return;
    }
    const rect = activeMedia.getBoundingClientRect();
    let left;
    let top;
    if (rect.width >= 8 && rect.height >= 8) {
      left = rect.right - BUTTON_WIDTH - 10;
      top = rect.top + 10;
    } else {
      left = anchor.x + 14;
      top = anchor.y + 14;
    }
    const maxLeft = Math.max(8, window.innerWidth - BUTTON_WIDTH - 8);
    const maxTop = Math.max(8, window.innerHeight - BUTTON_HEIGHT - 8);
    left = Math.min(Math.max(8, left), maxLeft);
    top = Math.min(Math.max(8, top), maxTop);
    mediaHost.style.setProperty("left", `${Math.round(left)}px`, "important");
    mediaHost.style.setProperty("top", `${Math.round(top)}px`, "important");
  }

  function schedulePosition() {
    if (positionPending || !activeMedia) return;
    positionPending = true;
    requestAnimationFrame(() => {
      positionPending = false;
      positionMediaButton();
    });
  }

  function showMediaButton(media, event) {
    if (!autoCapture) return;
    ensureMediaHost();
    activeMedia = media;
    if (event) anchor = { x: event.clientX, y: event.clientY };
    positionMediaButton();
    mediaHost.style.setProperty("display", "block", "important");
    mediaHost.style.setProperty("pointer-events", "auto", "important");
    cancelHide();
  }

  function hideMediaButton() {
    if (hideTimer) {
      clearTimeout(hideTimer);
      hideTimer = null;
    }
    activeMedia = null;
    if (mediaHost) {
      mediaHost.style.setProperty("display", "none", "important");
      mediaHost.style.setProperty("pointer-events", "none", "important");
    }
  }

  function cancelHide() {
    if (hideTimer) {
      clearTimeout(hideTimer);
      hideTimer = null;
    }
  }

  function scheduleHide() {
    cancelHide();
    hideTimer = setTimeout(() => {
      hideTimer = null;
      hideMediaButton();
    }, 400);
  }

  function onMediaButtonClick(event) {
    event.preventDefault();
    event.stopPropagation();
    if (!activeMedia) return;
    const url = mediaUrl(activeMedia);
    if (!/^https?:\/\//i.test(url)) {
      showToast("无法获取媒体直链，请用右键菜单或 Alt+单击链接。", true);
      return;
    }
    void handoff({
      url,
      referrer: location.href,
      cookie: readCookie(),
      filename: filenameFromUrl(url),
    });
  }

  function onPointerOver(event) {
    if (!autoCapture) return;
    const target = event.target;
    const node = target instanceof Element ? target : target && target.parentElement;
    const media = node && node.closest ? node.closest("video,audio") : null;
    if (!media) return;
    if (media === activeMedia) {
      cancelHide();
      return;
    }
    showMediaButton(media, event);
  }

  function onPointerOut(event) {
    if (!activeMedia) return;
    const related = event.relatedTarget;
    if (related instanceof Node) {
      if (activeMedia.contains(related)) return;
      if (mediaHost && (mediaHost === related || mediaHost.contains(related))) return;
      if (mediaButton && related === mediaHost) return;
    }
    scheduleHide();
  }

  document.addEventListener("pointerover", onPointerOver, true);
  document.addEventListener("pointerout", onPointerOut, true);
  window.addEventListener("scroll", schedulePosition, true);
  window.addEventListener("resize", schedulePosition);
})();
