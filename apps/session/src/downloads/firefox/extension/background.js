"use strict";

const host = "wdeck.downloads";
const title = "用 wDeck 下载";
const menuId = "wdeck-download";
const panelUrl = browser.runtime.getURL("panel.html");
const validId = id => typeof id === "string" &&
  /^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(id);
const publicTab = tab => tab?.incognito === false && Number.isSafeInteger(tab.id) && tab.id >= 0;

browser.runtime.onInstalled.addListener(async () => {
  // Firefox retains menu IDs across a temporary reload or extension upgrade.
  await browser.menus.removeAll();
  browser.menus.create({
    id: menuId, title, contexts: ["link"], targetUrlPatterns: ["http://*/*", "https://*/*"],
  });
});

async function offer(link) {
  if (typeof link !== "string" || link.length > 16384 || !/^https?:\/\//i.test(link)) {
    return false;
  }
  const url = new URL(link);
  if (url.username || url.password || !url.hostname) return false;
  url.hash = "";
  const message = {url: url.href};
  if (new TextEncoder().encode(JSON.stringify(message)).length >= 16384) return false;
  const response = await browser.runtime.sendNativeMessage(host, message);
  return response?.accepted === true;
}

async function badge(tabId, problem) {
  await Promise.allSettled([
    browser.action.setBadgeText({tabId, text: problem ? "!" : ""}),
    browser.action.setTitle({tabId, title: problem || title}),
  ]);
}

browser.menus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== menuId || !publicTab(tab)) return;
  // The original one-shot offer never schedules work, even after a lost reply.
  const accepted = await offer(info.linkUrl).catch(() => false);
  await badge(tab.id, accepted ? "" : "未确认接收，请检查 wDeck 或复制链接手动添加");
});

let current;
let attempts = 0;
let retryTimer;
let opening;
const retries = [3000, 15000, 60000];

const panels = new Set();
function ownPanel(sender) {
  return sender?.id === browser.runtime.id && !sender.tab?.incognito && sender.url === panelUrl;
}

browser.runtime.onConnect.addListener(port => {
  if (port.name !== "panel" || !ownPanel(port.sender)) return;
  panels.add(port);
  port.onDisconnect.addListener(() => panels.delete(port));
});

function changed() {
  for (const port of panels) {
    try {
      port.postMessage({type: "refresh"});
    } catch {
      panels.delete(port);
    }
  }
}

function lost(conn, retry = true) {
  if (conn !== current) return;
  current = undefined;
  if (conn) {
    clearTimeout(conn.timeout);
    conn.finish();
    captureDisconnected(conn);
    conn.port.disconnect();
    if (Date.now() - conn.opened > 60000) attempts = 0;
  }
  changed();
  if (retry && attempts < retries.length) {
    retryTimer = setTimeout(connect, retries[attempts++]);
  }
}

function receive(conn, message) {
  if (conn !== current) return;
  if (!conn.generation) {
    if (message?.type !== "welcome" || message.version !== 3 || !validId(message.generation)) {
      return lost(conn, false);
    }
    conn.generation = message.generation;
    return;
  }
  if (message?.generation !== conn.generation) return;
  if (message.type !== "config") return captureReply(conn, message);
  if (!validId(message.lease) || typeof message.ready !== "boolean") return lost(conn, false);
  clearTimeout(conn.timeout);
  const first = !conn.config;
  if (!first && (conn.config.lease !== message.lease || conn.config.ready !== message.ready)) {
    invalidateCapture();
  }
  conn.config = message;
  conn.finish(conn);
  changed();
  if (first) reconcile().catch(() => {});
}

async function openPort() {
  const stored = await browser.storage.local.get(["profile", "epoch", "downloads", "captureVersion"]);
  const profile = validId(stored.profile) ? stored.profile : crypto.randomUUID();
  // A v2 site grant covered an explicit menu, not automatic interception.
  // Also handle a downgrade that recreated the old permission epoch.
  if (stored.epoch !== undefined || stored.downloads !== undefined ||
      (stored.profile && stored.captureVersion !== 3)) {
    const {origins} = await browser.permissions.getAll();
    if (origins.length) {
      await browser.permissions.remove({origins});
      if ((await browser.permissions.getAll()).origins.length) return;
    }
    await browser.storage.local.remove(["admitted", "downloads", "epoch"]);
  }
  if (profile !== stored.profile || stored.captureVersion !== 3) {
    await browser.storage.local.set({profile, captureVersion: 3});
  }
  const port = browser.runtime.connectNative(host);
  const conn = current = {
    port, opened: Date.now(),
    timeout: setTimeout(() => lost(conn), 5000),
    send(data) {
      if (conn !== current || !conn.generation) return false;
      try {
        port.postMessage({...data, generation: conn.generation});
        return true;
      } catch {
        lost(conn);
        return false;
      }
    },
  };
  conn.ready = new Promise(resolve => { conn.finish = resolve; });
  port.onMessage.addListener(message => receive(conn, message));
  port.onDisconnect.addListener(() => lost(conn));
  port.postMessage({type: "hello", version: 3, profile});
  return conn;
}

function connect() {
  if (current) return current.ready;
  if (!opening) {
    clearTimeout(retryTimer);
    opening = openPort().catch(() => lost(current)).finally(() => { opening = undefined; });
  }
  return opening.then(conn => conn?.ready);
}

function permissionsChanged(event) {
  if (event.origins?.length || event.permissions?.some(p => capturePermissions.includes(p))) {
    invalidateCapture();
    listenCapture();
    changed();
  }
}

browser.permissions.onAdded.addListener(permissionsChanged);
browser.permissions.onRemoved.addListener(permissionsChanged);
browser.runtime.onStartup.addListener(connect);
browser.runtime.onMessage.addListener((message, sender) => {
  if (!ownPanel(sender)) return;
  if (message?.type === "status") {
    if (message.retry && !current) {
      attempts = 0;
      connect();
    }
    return panelStatus();
  }
  if (message?.type === "query") return reconcile();
  if (message?.type === "dismiss") return dismissReceipt();
  if (typeof capturePauses === "undefined") return;
  if (message?.type === "pauseStatus") return capturePauses.status(message.origin);
  if (message?.type === "pause") return capturePauses.action(message);
});

listenCapture();
connect();
