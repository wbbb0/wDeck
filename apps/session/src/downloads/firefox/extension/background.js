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
  const link = {contexts: ["link"], targetUrlPatterns: ["http://*/*", "https://*/*"]};
  browser.menus.create({...link, id: menuId, title});
  browser.menus.create({...link, id: captureMenu, title: "选择下载方式…", visible: false});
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
  if (!publicTab(tab)) return;
  if (info.menuItemId === menuId) {
    // The original one-shot offer never schedules work, even after a lost reply.
    const accepted = await offer(info.linkUrl).catch(() => false);
    await badge(tab.id, accepted ? "" : "未确认接收，请检查 wDeck 或复制链接手动添加");
  } else if (info.menuItemId === captureMenu) {
    await captureClick(info, tab).catch(() => badge(tab.id, "未确认下载，请检查 wDeck"));
  }
});

let current;
let attempts = 0;
let retryTimer;
let opening;
let revision = 0;
const retries = [3000, 15000, 60000];

// Only notify open extension pages. Broadcasting with no receivers can
// generate rejected messages in Firefox's extension process.
const panels = new Set();
function ownPanel(sender) {
  return sender?.id === browser.runtime.id && !sender.tab?.incognito &&
    [panelUrl, panelUrl + "#choose"].includes(sender.url);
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
    conn.list?.stop();
    captureDisconnected(conn);
    conn.port.disconnect();
  }
  changed();
  if (conn && Date.now() - conn.opened > 60000) attempts = 0;
  if (retry && attempts < retries.length) {
    retryTimer = setTimeout(connect, retries[attempts++]);
  }
}

function receive(conn, message) {
  if (conn !== current) return;
  if (!conn.generation) {
    if (message?.type !== "welcome" || message.version !== 2 || !validId(message.generation)) {
      return lost(conn, false);
    }
    conn.generation = message.generation;
    return;
  }
  if (message?.generation !== conn.generation) return;
  if (message.type === "config") {
    if (!validId(message.grant) || !validId(message.lease) ||
        ![0, 500, 2000].includes(message.period) ||
        !["off", "ask", "auto"].includes(message.mode) || !Array.isArray(message.rules) ||
        typeof message.ready !== "boolean" || typeof message.show !== "boolean") {
      return lost(conn, false);
    }
    clearTimeout(conn.timeout);
    const previous = conn.config;
    if (previous && (previous.lease !== message.lease || previous.mode !== message.mode ||
        previous.ready !== message.ready ||
        JSON.stringify(previous.rules) !== JSON.stringify(message.rules))) sitesChanged();
    conn.config = message;
    if (conn.list && (!message.show || conn.list.grant !== message.grant)) {
      conn.list.stop();
      conn.list = null;
    }
    if (message.show && conn.downloads) {
      if (!conn.list) {
        conn.list = new DownloadList(conn, message.grant);
        conn.list.start().catch(() => lost(conn));
      }
      conn.list.subscribe(message.period);
    } else {
      forgetDownloads();
    }
    changed();
  } else if (message.type === "control") {
    conn.list?.control(message).catch(() => lost(conn));
  } else {
    captureReply(conn, message);
  }
}

async function openPort(stamp) {
  const [stored, downloads] = await Promise.all([
    browser.storage.local.get(["profile", "epoch", "downloads"]),
    browser.permissions.contains({permissions: ["downloads"]}),
  ]);
  if (stamp !== revision) return;
  const profile = validId(stored.profile) ? stored.profile : crypto.randomUUID();
  const epoch = stored.downloads === downloads && validId(stored.epoch)
    ? stored.epoch : crypto.randomUUID();
  if (profile !== stored.profile || epoch !== stored.epoch) {
    await browser.storage.local.set({profile, epoch, downloads});
  }
  if (stamp !== revision) return;
  const port = browser.runtime.connectNative(host);
  const conn = current = {
    port, epoch, downloads, seq: 0, opened: Date.now(),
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
  port.onMessage.addListener(message => receive(conn, message));
  port.onDisconnect.addListener(() => lost(conn));
  port.postMessage({type: "hello", version: 2, profile, epoch, downloads, capture: true});
}

function connect() {
  if (current || opening) return;
  clearTimeout(retryTimer);
  const stamp = revision;
  opening = openPort(stamp).catch(() => {
    if (stamp === revision) lost(current);
  }).finally(() => {
    opening = undefined;
    if (stamp !== revision) connect();
  });
}

function permissionsChanged(event) {
  if (event.permissions?.includes("downloads")) {
    revision++;
    lost(current, false);
    forgetDownloads();
    browser.storage.local.remove("epoch").catch(() => {});
    listenDownloads();
    attempts = 0;
    connect();
  }
  if (event.origins?.length) {
    sitesChanged();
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
    return panelStatus(sender);
  }
  return panelAction(message, sender);
});

listenDownloads();
connect();
