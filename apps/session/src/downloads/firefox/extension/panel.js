"use strict";

const element = id => document.getElementById(id);
const send = message => browser.runtime.sendMessage(message);
const choosing = location.hash === "#choose";
let latest = 0;
let timer;
let deciding = false;
let focused = false;
let permissionNotice = "";
document.body.classList.toggle("choice", choosing);
element("settings").hidden = choosing;

function permission(button, granted, request) {
  button.disabled = false;
  button.textContent = granted ? "撤销" : "允许";
  button.onclick = async () => {
    button.disabled = true;
    try {
      const ok = granted ? await browser.permissions.remove(request)
        : await browser.permissions.request(request);
      permissionNotice = ok ? "" : "权限未更改。";
    } catch {
      permissionNotice = "无法更改权限，请在 Firefox 中检查扩展设置。";
    }
    refresh();
  };
}

function settings(state) {
  element("status").textContent = state.connected ? "已连接到本机" : "等待 wDeck 连接";
  element("retry").hidden = state.connected;
  element("pending").hidden = !state.query;
  element("query").disabled = !state.connected;
  element("result").textContent = permissionNotice || state.notice;
  permission(element("downloads"), state.downloads, {permissions: ["downloads"]});
  element("sharing").textContent = state.downloads && state.show
    ? "已在 wDeck 中显示本次授权后的下载。"
    : "允许后，在 wDeck 下载设置中开启“显示 Firefox 下载”。";
  const modes = {auto: "自动", ask: "每次询问"};
  const mode = modes[state.mode];
  element("mode").textContent = !mode
    ? "在 wDeck 中添加公开直链并选择下载方式。"
    : mode + (state.ready ? " · 右键点击已授权的同源直链。" : " · 请先打开 wDeck 下载管理。");
  const rows = state.sites.map(site => {
    const row = document.createElement("div");
    row.className = "row";
    const label = document.createElement("span");
    label.textContent = site.label;
    const button = document.createElement("button");
    permission(button, site.allowed, {origins: [site.pattern]});
    button.setAttribute("aria-label", button.textContent + " " + site.label);
    row.append(label, button);
    return row;
  });
  element("origins").replaceChildren(...rows);
}

async function decide(by) {
  if (deciding) return;
  deciding = true;
  element("firefox").disabled = element("wdeck").disabled = true;
  try {
    if (by === "firefox" && !await browser.permissions.request({permissions: ["downloads"]})) {
      deciding = false;
      element("result").textContent = "未获下载权限。你仍可返回原页使用 Firefox 下载。";
      return refresh();
    }
    element("result").textContent = await send({type: "choose", by});
  } catch {
    element("result").textContent = "无法确认结果，请检查下载列表。";
  }
  element("hint").textContent = "可以关闭此标签页。";
}

function chooser(state) {
  if (deciding) return;
  clearTimeout(timer);
  const item = state.choice;
  element("choose").hidden = !item;
  if (!item) {
    element("result").textContent = "选择已过期，请返回原页。";
    return;
  }
  element("site").textContent = item.origin;
  element("file").textContent = item.name;
  element("firefox").disabled = false;
  element("wdeck").disabled = !item.ready || state.query;
  element("hint").textContent = (state.downloads ? "" : "使用 Firefox 需允许下载权限。") +
    "30 秒内选择，关闭页面不会开始下载。";
  if (!focused) element("firefox").focus();
  focused = true;
  timer = setTimeout(refresh, Math.max(1, item.until - Date.now()));
}

async function refresh(retry = false) {
  const id = ++latest;
  try {
    const state = await send({type: "status", retry: retry === true});
    if (id !== latest) return;
    if (choosing) chooser(state);
    else settings(state);
  } catch {
    element("result").textContent = "连接已断开，请重新打开扩展。";
  }
}

element("retry").onclick = () => refresh(true);
element("firefox").onclick = () => decide("firefox");
element("wdeck").onclick = () => decide("wdeck");
for (const type of ["query", "dismiss"]) {
  element(type).onclick = async () => {
    permissionNotice = "";
    element(type).disabled = true;
    await send({type}).catch(() => {});
    element(type).disabled = false;
    refresh();
  };
}
const events = browser.runtime.connect({name: "panel"});
events.onMessage.addListener(message => {
  if (message.type === "refresh") refresh();
});
refresh(true);
