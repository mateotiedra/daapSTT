"use strict";

const HOST_NAME = "com.daapstt.bridge";
const BACKOFF_STEPS_MS = [1000, 2000, 5000];

let port = null;
let reconnectTimer = null;
let backoffIndex = 0;

function scheduleReconnect() {
  if (reconnectTimer !== null) {
    return;
  }
  const delay = BACKOFF_STEPS_MS[Math.min(backoffIndex, BACKOFF_STEPS_MS.length - 1)];
  backoffIndex += 1;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    ensureConnected();
  }, delay);
}

function ensureConnected() {
  if (port !== null) {
    return;
  }
  try {
    const nextPort = chrome.runtime.connectNative(HOST_NAME);
    port = nextPort;
    backoffIndex = 0;

    nextPort.onMessage.addListener((message) => {
      if (message && message.op === "query_target") {
        handleQueryTarget(nextPort, message);
      }
    });

    nextPort.onDisconnect.addListener(() => {
      if (port === nextPort) {
        port = null;
      }
      // Consume runtime.lastError to prevent unchecked error warnings.
      void chrome.runtime.lastError;
      scheduleReconnect();
    });
  } catch (_err) {
    port = null;
    scheduleReconnect();
  }
}

function titleMatches(windowTitle, tabTitle) {
  if (!windowTitle || !tabTitle) {
    return false;
  }
  return windowTitle === tabTitle || windowTitle.startsWith(`${tabTitle} - `);
}

function activeTabOf(win) {
  if (!win || !Array.isArray(win.tabs)) {
    return null;
  }
  return win.tabs.find((tab) => tab.active) || null;
}

async function selectActiveTab(windowTitle) {
  const windows = await chrome.windows.getAll({
    populate: true,
    windowTypes: ["normal", "popup", "app"]
  });

  if (windowTitle) {
    for (const win of windows) {
      const tab = activeTabOf(win);
      if (tab && titleMatches(windowTitle, tab.title)) {
        return tab;
      }
    }
  }

  for (const win of windows) {
    if (win.focused) {
      const tab = activeTabOf(win);
      if (tab) {
        return tab;
      }
    }
  }

  try {
    const lastFocused = await chrome.windows.getLastFocused({ populate: true });
    const tab = activeTabOf(lastFocused);
    if (tab) {
      return tab;
    }
  } catch (_err) {
    // Fall through to null.
  }

  return null;
}

async function queryTabFocusState(tabId) {
  try {
    const response = await chrome.tabs.sendMessage(tabId, { op: "get_focus_state" });
    if (response && typeof response === "object") {
      return {
        document_focused: Boolean(response.document_focused),
        editable_focused: Boolean(response.editable_focused),
        field_kind: typeof response.field_kind === "string" ? response.field_kind : null
      };
    }
  } catch (_err) {
    // Content script is not injected on non-matching tabs.
  }
  return {
    document_focused: false,
    editable_focused: false,
    field_kind: null
  };
}

async function handleQueryTarget(activePort, message) {
  const id = message.id;
  try {
    const tab = await selectActiveTab(
      typeof message.window_title === "string" ? message.window_title : null
    );
    if (!tab || typeof tab.id !== "number" || typeof tab.url !== "string") {
      activePort.postMessage({ id, ok: true, context: null });
      return;
    }

    const focus = await queryTabFocusState(tab.id);
    activePort.postMessage({
      id,
      ok: true,
      context: {
        url: tab.url,
        document_focused: focus.document_focused,
        editable_focused: focus.editable_focused,
        field_kind: focus.field_kind,
        window_title: typeof tab.title === "string" && tab.title.length > 0 ? tab.title : null
      }
    });
  } catch (_err) {
    try {
      activePort.postMessage({ id, ok: false, context: null });
    } catch (_postErr) {
      // Port may have disconnected mid-query.
    }
  }
}

chrome.runtime.onInstalled.addListener(() => ensureConnected());
chrome.runtime.onStartup.addListener(() => ensureConnected());
chrome.tabs.onActivated.addListener(() => ensureConnected());
chrome.windows.onFocusChanged.addListener(() => ensureConnected());

ensureConnected();
