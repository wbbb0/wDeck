"use strict";

const element = id => document.getElementById(id);
const send = message => browser.runtime.sendMessage(message);
const rows = ["all", "site"].map(scope => {
  const root = element(scope);
  root.append(element("picker").content.cloneNode(true));
  const input = root.querySelector("input");
  const select = root.querySelector("select");
  const row = {scope, input, select, clock: root.querySelector(".clock"),
    digits: root.querySelector(".clock span"), name: scope === "all" ? "全部网站" : "当前网站"};
  input.onchange = select.onchange = () => save(row);
  return row;
});

let latest = 0;
let context = null;
let timer;
let message = "";
let changingPermission = false;

async function current() {
  try {
    const [tab] = await browser.tabs.query({active: true, currentWindow: true});
    const url = new URL(tab.url);
    if (Number.isInteger(tab.id) && tab.id >= 0 && !tab.incognito && ["http:", "https:"].includes(url.protocol) &&
        !url.username && !url.password && url.origin.length <= 1024) {
      return {tab: tab.id, origin: url.origin, pattern: url.protocol + "//" + url.hostname + "/*"};
    }
  } catch {
    // Firefox withholds URLs for protected pages and after activeTab expires.
  }
  return null;
}

function duration(seconds) {
  const pad = n => String(n).padStart(2, "0");
  return (seconds >= 3600 ? pad(Math.floor(seconds / 3600)) + ":" : "") +
    pad(Math.floor(seconds / 60) % 60) + ":" + pad(seconds % 60);
}

function tick() {
  clearTimeout(timer);
  if (document.hidden) return;
  const now = Date.now();
  let next = Infinity;
  for (const row of rows) {
    if (!row.data || row.clock.hidden) continue;
    const diff = row.data.until - now;
    if (diff <= 0) {
      render(row, {...row.data, until: 0});
      continue;
    }
    const text = duration(Math.ceil(diff / 1000));
    if (row.digits.textContent !== text) {
      row.digits.textContent = text;
      row.select.setAttribute("aria-label", row.name + "暂停剩余 " + text + "，更改时长");
    }
    next = Math.min(next, (diff - 1) % 1000 + 1);
  }
  if (Number.isFinite(next)) timer = setTimeout(tick, next + 3);
}

function render(row, data) {
  row.data = data;
  row.input.disabled = row.select.disabled = !data || Boolean(row.editing);
  row.input.checked = Boolean(data?.until);
  row.clock.hidden = !(data?.until > 0);
  // A running countdown covers the native select. Leaving it unselected
  // lets the user restart the same interval with a single choice.
  if (row.clock.hidden) {
    row.select.value = String(data?.minutes ?? 0);
    row.select.setAttribute("aria-label", row.name + "的暂停时长");
    row.digits.textContent = "";
  } else {
    row.select.selectedIndex = -1;
  }
}

async function save(row) {
  if (row.editing || !row.data) return;
  const site = context;
  const change = {type: "pause", scope: row.scope, origin: site?.origin,
    revision: row.data.revision, checked: row.input.checked,
    minutes: row.select.value === "" ? row.data.minutes : Number(row.select.value)};
  row.editing = true;
  message = "";
  row.input.disabled = row.select.disabled = true;
  try {
    if (row.scope === "site") {
      const active = await current();
      if (!active || site?.tab !== active.tab || site.origin !== active.origin) return;
    }
    if (await send(change) !== true) message = "设置未更改，请重新打开扩展。";
  } catch {
    message = "未能保存暂停设置，请核对当前状态。";
  } finally {
    row.editing = false;
    refresh();
  }
}

function request(site) {
  return {origins: [site.pattern]};
}

function permission(site, granted) {
  const button = element("grant");
  element("access").hidden = !site;
  button.disabled = !site || changingPermission;
  if (!site) return;
  element("permission").textContent = granted ? "已允许" : "需要 Firefox 授权访问本站";
  button.textContent = granted ? "撤销权限" : "允许捕获";
  button.onclick = async () => {
    if (site !== context || changingPermission) return;
    changingPermission = button.disabled = true;
    message = "";
    try {
      if (granted) await browser.permissions.remove(request(site));
      else await browser.permissions.request(request(site));
      if (await browser.permissions.contains(request(site)) === granted) message = "权限未更改。";
    } catch {
      message = "无法更改权限，请在 Firefox 中检查扩展设置。";
    } finally {
      changingPermission = false;
      refresh();
    }
  };
}

async function refresh(retry = false) {
  const id = ++latest;
  if (document.hidden) return;
  const site = await current();
  if (id !== latest) return;
  const [state, pauses, granted] = await Promise.all([
    send({type: "status", retry}).catch(() => null),
    send({type: "pauseStatus", origin: site?.origin}).catch(() => null),
    site && browser.permissions.contains(request(site)).catch(() => null),
  ]);
  if (id !== latest) return;
  context = site;
  element("status").textContent = state?.connected ? "已连接" : "未连接";
  element("status").classList.toggle("connected", Boolean(state?.connected));
  element("offline").hidden = Boolean(state?.connected);
  element("origin").textContent = site?.origin || "当前页面不支持自动捕获";
  for (const row of rows) render(row, pauses?.[row.scope]);
  tick();
  permission(granted === null ? null : site, granted);
  element("pending").hidden = !state?.query;
  element("query").disabled = !state?.connected;
  element("result").textContent = !pauses ? "无法读取暂停设置，请重新打开扩展。"
    : message || state?.notice || (state?.connected && !state.ready ? "wDeck 暂时无法接收下载。" : "");
}

element("retry").onclick = () => refresh(true);
for (const type of ["query", "dismiss"]) {
  element(type).onclick = async () => {
    message = "";
    element(type).disabled = true;
    await send({type}).catch(() => { message = "无法核实交接结果，请检查下载列表。"; });
    element(type).disabled = false;
    refresh();
  };
}
const events = browser.runtime.connect({name: "panel"});
events.onMessage.addListener(event => {
  if (event.type === "refresh") refresh();
});
document.addEventListener("visibilitychange", () => {
  clearTimeout(timer);
  refresh();
});
function tabChanged() {
  context = null;
  rows[1].input.disabled = rows[1].select.disabled = element("grant").disabled = true;
  refresh();
}
browser.tabs.onActivated.addListener(tabChanged);
browser.tabs.onUpdated.addListener((_, change, tab) => {
  if (tab.active && ("url" in change || change.status === "complete")) tabChanged();
});
refresh(true);
