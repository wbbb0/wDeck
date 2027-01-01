"use strict";

// This menu owns the entire gesture. No page listener, navigation interception,
// or request cancellation ever races the browser for the same transfer.
const captureMenu = "wdeck-capture";
const permissionFor = url => url.protocol + "//" + url.hostname + "/*";
const siteAllowed = url => browser.permissions.contains({origins: [permissionFor(url)]});
const unresolved = "未确认接收。请在扩展中查询结果，避免重复下载。";
let choice;
let expiry;
let exchange;
let policy = 0;
let shown;
let notice = "";

function rule(link) {
  if (typeof link !== "string" || link.length > 1024 || /[@;?#\\\s]/.test(link)) return;
  try {
    const url = new URL(link);
    if (/^https?:$/.test(url.protocol) && url.href === link && url.hostname &&
        url.port !== "0" && !url.pathname.endsWith("/")) return url;
  } catch {}
}

function candidate(info, tab) {
  const config = current?.config;
  if (!publicTab(tab) || info.frameId !== 0 || info.frameUrl || !config?.ready ||
      config.mode === "off" || !config.rules.includes(info.linkUrl)) return;
  const url = rule(info.linkUrl);
  if (!url || !info.pageUrl) return;
  try {
    const page = new URL(info.pageUrl);
    if (page.origin === url.origin && !page.username && !page.password &&
        /^https?:$/.test(page.protocol)) return url;
  } catch {}
}

browser.menus.onShown.addListener((info, tab) => {
  // Firefox withholds page data here unless permission for this site exists.
  const visible = Boolean(candidate(info, tab));
  shown = visible ? {tab: tab.id, policy, link: info.linkUrl, until: Date.now() + 30000} : null;
  const title = current?.config?.mode === "auto" ? "按规则用 wDeck 下载" : "选择下载方式…";
  browser.menus.update(captureMenu, {visible, title}).catch(() => {});
  browser.menus.refresh().catch(() => {});
});

function sitesChanged() {
  shown = null;
  policy++;
}

function captureDisconnected(conn) {
  if (exchange?.conn === conn) exchange.finish();
  sitesChanged();
}

function captureReply(conn, message) {
  if (exchange?.conn === conn && exchange.request === message.request &&
      exchange.reply === message.type) exchange.finish(message);
}

function askHost(conn, data, reply) {
  if (exchange) return;
  return new Promise(resolve => {
    const finish = message => {
      clearTimeout(timer);
      exchange = null;
      resolve(message);
    };
    const timer = setTimeout(finish, 4000);
    exchange = {conn, request: data.request, reply, finish};
    if (!conn.send(data) && exchange?.finish === finish) finish();
  });
}

async function eligible(action) {
  const tab = await browser.tabs.get(action.source).catch(() => null);
  return publicTab(tab) && tab.url === action.page && await siteAllowed(action.url) &&
    current === action.conn && policy === action.policy && Date.now() < action.until &&
    current.config.ready && current.config.lease === action.lease &&
    current.config.mode === action.mode &&
    current.config.rules.includes(action.url.href);
}

async function report(reply) {
  if (!reply || !["queued", "pending", "rejected"].includes(reply.status)) {
    notice = unresolved;
  } else {
    await browser.storage.local.remove("handoff");
    notice = {
      queued: "已加入 wDeck 下载队列。",
      pending: "请在 wDeck 下载管理中确认。",
      rejected: "wDeck 未接收。请返回原页选择下载方式。",
    }[reply.status];
  }
  changed();
  return notice;
}

let sending = false;
async function transfer(action) {
  if (sending || exchange) return "上一次操作尚未结束，请稍后重试。";
  sending = true;
  try {
    if ((await browser.storage.local.get("handoff")).handoff) return unresolved;
    if (!await eligible(action)) return "规则或页面已变化，请返回原页重新选择。";
    const conn = action.conn;
    const request = crypto.randomUUID();
    // Persist only a correlation key. Never replay the original link on reconnect.
    await browser.storage.local.set({handoff: request});
    if (!await eligible(action)) return report({status: "rejected"});
    const response = await askHost(conn, {
      type: "reserve", request, url: action.url.href, origin: action.url.origin,
      lease: action.lease, expires: Date.now() + 3500,
    }, "reserved");
    if (!response) return await report();
    if (response.ok !== true) return await report({status: "rejected"});
    if (!await eligible(action)) return await report();
    return await report(await askHost(conn, {
      type: "commit", request, lease: action.lease, expires: Date.now() + 3500,
    }, "committed"));
  } finally {
    sending = false;
  }
}

async function captureClick(info, tab) {
  const url = candidate(info, tab);
  const binding = shown;
  shown = null;
  if (!url || binding?.tab !== tab.id || binding.policy !== policy ||
      binding.link !== info.linkUrl || Date.now() >= binding.until ||
      (info.button !== undefined && info.button !== 0) || info.modifiers?.length) {
    return badge(tab.id, "未执行，请返回原页重新选择");
  }
  const action = {
    url, source: tab.id, page: info.pageUrl, mode: current.config.mode, conn: current,
    policy, lease: current.config.lease, until: Date.now() + 30000,
  };
  if (action.mode === "auto") {
    const result = await transfer(action);
    notice = result;
    changed();
    return badge(tab.id, result === "已加入 wDeck 下载队列。" ? "" : result);
  }
  if (!await eligible(action)) return badge(tab.id, "规则或页面已变化，请重新选择");
  const page = browser.tabs.create({url: panelUrl + "#choose", active: true});
  choice = {...action, pageId: page.then(t => t.id)};
  clearTimeout(expiry);
  expiry = setTimeout(() => {
    choice = null;
    changed();
  }, 30000);
  await choice.pageId;
  changed();
}

async function matchingChoice(sender) {
  const action = choice;
  if (action && publicTab(sender.tab) && sender.tab.id === await action.pageId &&
      choice === action && Date.now() < action.until) return action;
}

async function panelStatus(sender) {
  const [action, permissions, {handoff}] = await Promise.all([
    matchingChoice(sender), browser.permissions.getAll(), browser.storage.local.get("handoff"),
  ]);
  const config = current?.config;
  const sites = new Map();
  for (const link of config?.rules || []) {
    const url = rule(link);
    if (url) sites.set(permissionFor(url), url.origin);
  }
  for (const origin of permissions.origins) {
    if (/^https?:\/\/[^/*]+\/\*$/.test(origin) && !sites.has(origin)) {
      sites.set(origin, origin.slice(0, -2));
    }
  }
  return {
    connected: Boolean(config), show: config?.show, ready: config?.ready, mode: config?.mode,
    downloads: permissions.permissions.includes("downloads"), notice, query: validId(handoff),
    sites: Array.from(sites, ([pattern, label]) => ({
      pattern, label, allowed: permissions.origins.includes(pattern),
    })),
    choice: action && {origin: action.url.origin, name: action.url.pathname.split("/").pop(),
      until: action.until, ready: action.conn === current && action.policy === policy},
  };
}

async function panelAction(message, sender) {
  if (message?.type === "choose") {
    const action = await matchingChoice(sender);
    if (!action || choice !== action) return "选择已过期，请返回原页。";
    choice = null;
    clearTimeout(expiry);
    if (message.by === "wdeck") return transfer(action);
    if (message.by === "firefox") {
      // An explicit browser download of this dedicated link. No submitted
      // request is ever retried, redirected, or turned back into a navigation.
      const source = await browser.tabs.get(action.source).catch(() => null);
      if (!publicTab(source) || source.url !== action.page || !await siteAllowed(action.url) ||
          Date.now() >= action.until) return "页面或授权已变化，请返回原页。";
      await browser.downloads.download({url: action.url.href});
      return "已交给 Firefox 下载。";
    }
  }
  if (message?.type === "query" && current?.config && !sending && !exchange) {
    const {handoff} = await browser.storage.local.get("handoff");
    if (validId(handoff) && current?.config && !sending && !exchange) {
      sending = true;
      try {
        return await report(await askHost(current, {type: "query", request: handoff}, "committed"));
      } finally {
        sending = false;
      }
    }
  }
  if (message?.type === "dismiss" && !sending && !exchange) {
    await browser.storage.local.remove("handoff");
    notice = "";
    changed();
  }
}
