"use strict";

const base = new URL("./", document.currentScript.src);
const byId = id => document.getElementById(id);
const draft = byId("draft");
const send = byId("send");
const feedback = byId("feedback");
const pads = document.querySelectorAll("[data-pad]");
const contacts = new Map();
let active, composing = false, version = 0, focused = true, resume = false;
let draftError = "";
let message = "", warning = false;
const encoder = new TextEncoder();

async function post(path, body, timeout, controller = new AbortController()) {
  const timer = setTimeout(() => controller.abort(), timeout);
  try {
    const response = await fetch(new URL(path, base), {
      method: "POST", mode: "same-origin", credentials: "omit", redirect: "error",
      cache: "no-store", signal: controller.signal, keepalive: path === "leave",
      headers: {"Content-Type": "application/json"}, body: JSON.stringify(body),
    });
    if (!response.ok) throw response.status;
    if (path !== "leave") return await response.json();
  } finally {
    clearTimeout(timer);
  }
}

function inform(text = "", warn = false) {
  message = text;
  warning = warn;
  render();
}

function reason(s) {
  switch (s.reason) {
    case "ready": return "已连接";
    case "local": return s.remainingMs ? "本机优先 · " + Math.ceil(s.remainingMs / 1000) + " 秒" : "本机操作中";
    case "untrusted": return "目标未确认";
    case "disabled": return "等待掌机";
    default: return "暂不可用";
  }
}

function invalid(value) {
  if (/[\p{Cc}\p{Cs}\u2028\u2029]/u.test(value)) return "不支持换行和控制字符";
  if (value.length > 8192 || encoder.encode(value).length > 8192) return "文字超过 8192 字节，请缩短后发送";
  return "";
}

function ready(s) {
  return s && s.connection && focused && !s.cancelling && s.reason === "ready" && s.epoch !== "0";
}

function render() {
  const s = active;
  if (!s?.connection) return;
  const status = reason(s);
  if (byId("status").textContent !== status) byId("status").textContent = status;
  const pointer = ready(s) && s.pointer && !s.sending;
  for (const el of pads) el.disabled = !pointer;
  const error = composing ? "" : draftError;
  const idle = !s.busy && !s.queue.length && !contacts.size;
  send.disabled = !ready(s) || !idle || !s.text || composing || !draft.value || Boolean(error);
  const hint = error || message || (s.sending ? "正在发送…" :
    ready(s) && !s.text ? "请点选输入框，已选中时请关闭后重开" : "连接未加密，请勿发送重要密码");
  if (feedback.textContent !== hint) feedback.textContent = hint;
  feedback.classList.toggle("warn", Boolean(error) || warning);
}

function forget(id) {
  const g = contacts.get(id);
  contacts.delete(id);
  delete g.el.dataset.held;
  if (g.el.hasPointerCapture(id)) g.el.releasePointerCapture(id);
  if (g.kind === "move") byId("mark").hidden = true;
}

function reset(s) {
  for (const id of contacts.keys()) forget(id);
  cancelAnimationFrame(s.frame);
  s.frame = 0;
  s.queue.length = 0;
  s.revision++;
}

function apply(s, state) {
  if (state.connection !== s.connection || typeof state.epoch !== "string") throw Error();
  if (s.epoch !== state.epoch || (s.pointer && !state.pointer) || state.reason !== s.reason) reset(s);
  s.epoch = state.epoch;
  s.reason = state.reason;
  s.text = state.text === true;
  s.pointer = state.pointer === true;
  s.remainingMs = state.remainingMs;
  render();
}

function release(connection) {
  if (connection) post("leave", {connection}, 1000).catch(() => {});
}

function clearDraft() {
  composing = false;
  draftError = "";
  draft.value = "";
  version++;
  message = "";
  warning = false;
}

function leave(error) {
  const s = active;
  active = null;
  if (s) {
    reset(s);
    clearTimeout(s.timer);
    s.ping?.controller.abort();
    release(s.connection);
  }
  clearDraft();
  byId("controls").hidden = byId("leave").hidden = true;
  byId("idle").hidden = false;
  byId("status").textContent = "未连接";
  byId("reason").textContent = error === 409 ? "已有其他页面正在控制" :
    error === 410 && s?.sending ? "连接已失效，请先在掌机核对发送结果，再重新打开地址" :
    error === 410 ? "本次连接已失效，请重新打开掌机上的地址" :
    s?.sending ? "连接已断开，发送结果请在掌机核对" :
    error ? "连接已中断，请检查掌机和网络" : "已断开连接";
  byId("join").hidden = error === 410;
}

async function join() {
  if (active || document.hidden || document.prerendering) return;
  clearDraft();
  const s = active = {seq: 0, revision: 0, queue: [], frame: 0};
  byId("status").textContent = "正在连接";
  byId("reason").textContent = "";
  byId("join").hidden = true;
  try {
    const state = await post("join", {}, 3000);
    if (active !== s) return release(state.connection);
    if (typeof state.connection !== "string" || !/^[1-9][0-9]{0,19}$/.test(state.connection)) throw Error();
    s.connection = state.connection;
    apply(s, state);
    byId("controls").hidden = byId("leave").hidden = false;
    byId("idle").hidden = true;
    schedule(s);
  } catch (error) {
    if (active === s) leave(error);
  }
}

function held() {
  for (const g of contacts.values()) if (g.button) return true;
  return false;
}

function schedule(s) {
  if (!s || s !== active) return;
  const pressing = held();
  if (s.ping) {
    if (!pressing || s.ping.pressing) return;
    // An idle heartbeat may outlive the server's held-button deadline.
    s.ping.controller.abort();
    s.ping = null;
  }
  clearTimeout(s.timer);
  const delay = pressing ? 120 : s.reason === "local" || s.reason === "disabled" ? 300 : 1000;
  s.timer = setTimeout(async () => {
    const revision = s.revision;
    const ping = s.ping = {pressing, controller: new AbortController()};
    try {
      const state = await post("ping", {connection: s.connection}, pressing ? 350 : 1800, ping.controller);
      if (s.ping === ping && s === active && s.revision === revision && !s.cancelling) apply(s, state);
    } catch (error) {
      if (s.ping === ping && s === active) leave(error);
    } finally {
      if (s.ping === ping) {
        s.ping = null;
        schedule(s);
      }
    }
  }, delay);
}

// Cancellation has its own request so a slow batch cannot hold a button down.
async function cancel(s) {
  if (!s?.connection || s !== active || s.cancelling) return;
  reset(s);
  s.cancelling = true;
  render();
  try {
    const state = await post("cancel", {connection: s.connection}, 1000);
    if (s !== active) return;
    s.cancelling = false;
    s.revision++;
    apply(s, state);
    schedule(s);
  } catch (error) {
    if (s === active) leave(error);
  }
}

// One input request at a time. Only adjacent movement can coalesce. Button
// edges flush promptly, and a new text request never waits behind a click.
function queue(action, edge = false) {
  const s = active;
  if (!ready(s) || !s.pointer || s.sending) return;
  const list = s.queue;
  if (!list.length) s.oldest = performance.now();
  const last = list.at(-1);
  const {type, x, y} = action;
  const limit = type === "move" ? 2048 : 32;
  if (!edge && last?.type === type && (type === "move" || last.x * x + last.y * y > 0)
      && Math.abs(last.x + x) <= limit && Math.abs(last.y + y) <= limit) {
    last.x += x;
    last.y += y;
    if (!last.x && !last.y) list.pop();
  } else if (list.length >= 24 || Math.abs(x) > limit || Math.abs(y) > limit) {
    return cancel(s);
  } else {
    list.push(action);
  }
  if (!send.disabled) send.disabled = true;
  if (edge) pump(s, true);
  else frame(s);
}

function frame(s) {
  if (!s.frame && !s.busy) s.frame = requestAnimationFrame(() => {
    s.frame = 0;
    pump(s, false);
  });
}

function pump(s, edge) {
  if (active !== s || s.busy || !ready(s) || !s.pointer) return;
  if (!s.queue.length) return render();
  const now = performance.now();
  if (now - s.oldest > 200) return cancel(s);
  if (!edge && now - s.last < 14) return frame(s);
  let count = 0, x = 0, y = 0;
  for (const action of s.queue) {
    if (action.type === "scroll") {
      x += Math.abs(action.x);
      y += Math.abs(action.y);
      if (x > 32 || y > 32) break;
    }
    if (++count === 8) break;
  }
  s.last = now;
  submit(s, s.queue.splice(0, count));
}

async function submit(s, actions, draftVersion) {
  const text = draftVersion !== undefined;
  const revision = s.revision;
  const seq = ++s.seq;
  s.busy = true;
  s.sending = text;
  render();
  try {
    const state = await post("input/" + s.connection, {connection: s.connection, epoch: s.epoch, seq, actions},
      text ? 12000 : 1000);
    if (active !== s) return;
    if (state.seq !== seq || state.connection !== s.connection) throw Error();
    if (s.revision === revision) apply(s, state);
    if (text) {
      if (state.outcome === "sent") {
        if (version === draftVersion) {
          draft.value = "";
          version++;
          inform("已发送");
        }
      } else {
        inform(state.outcome === "rejected" ? "未发送，请关闭输入框后重开" :
          state.outcome === "partial" ? "仅发送了部分文字，请核对掌机" : "结果不明，请核对掌机", true);
      }
    } else if (s.revision === revision && state.outcome !== "sent") {
      inform("操作未确认，请重新点选", true);
      cancel(s);
    }
    // A ping already in flight must not restore the editor from before this click.
    s.revision++;
  } catch (error) {
    if (s === active) leave(error);
  } finally {
    s.busy = s.sending = false;
    if (active === s) {
      render();
      if (s.queue.length) pump(s, s.queue.some(a => a.type === "button" || a.type === "click"));
    }
  }
}

draft.addEventListener("compositionstart", () => { version++; composing = true; render(); });
draft.addEventListener("compositionend", () => { composing = false; render(); });
draft.oninput = () => { version++; draftError = invalid(draft.value); inform(); };
draft.onkeydown = event => {
  if (event.key === "Enter" && !composing && !event.isComposing) {
    event.preventDefault();
    draft.blur();
  }
};

// Single-line inputs can silently strip newlines before "input" is raised.
function checkInsertion(event, text) {
  const problem = typeof text === "string" ?
    invalid(draft.value.slice(0, draft.selectionStart) + text + draft.value.slice(draft.selectionEnd)) :
    "无法读取原文，请重新输入";
  if (problem) {
    event.preventDefault();
    inform(problem, true);
  }
}
draft.onpaste = e => checkInsertion(e, e.clipboardData?.getData("text/plain") || undefined);
draft.ondrop = e => checkInsertion(e, e.dataTransfer?.getData("text/plain") || undefined);
draft.onbeforeinput = e => {
  if (typeof e.data === "string" && !e.isComposing) checkInsertion(e, e.data);
};
send.onclick = () => {
  render();
  if (!active || send.disabled || invalid(draft.value)) return;
  message = "";
  warning = false;
  submit(active, [{type: "text", text: draft.value}], version);
};

function slide(g, event) {
  const {clientX, clientY} = event;
  const dx = clientX - g.x, dy = clientY - g.y;
  g.x = clientX;
  g.y = clientY;
  if (g.kind === "move") {
    const mark = byId("mark");
    const rect = g.el.getBoundingClientRect();
    mark.hidden = false;
    mark.style.left = clientX - rect.left + "px";
    mark.style.top = clientY - rect.top + "px";
    if (!g.moved && Math.hypot(clientX - g.startX, clientY - g.startY) <= 4) return;
    g.moved = true;
    const x = Math.round(clientX - g.startX), y = Math.round(clientY - g.startY);
    if (x || y) queue({type: "move", x, y});
    g.startX += x;
    g.startY += y;
  } else if (!g.button) {
    const horizontal = g.kind === "horizontal";
    const delta = horizontal ? dx : dy;
    if (delta * g.rest < 0) g.rest = 0;
    g.rest += delta;
    const steps = Math.trunc(g.rest / 13);
    if (steps) {
      g.rest -= steps * 13;
      queue({type: "scroll", x: horizontal ? steps : 0, y: horizontal ? 0 : steps});
    }
  }
}

for (const el of pads) {
  const kind = el.dataset.pad;
  const button = ["left", "middle", "right"].includes(kind);
  el.oncontextmenu = e => e.preventDefault();
  el.onpointerdown = e => {
    if (el.disabled || e.button !== 0 || el.dataset.held || contacts.has(e.pointerId)) return;
    e.preventDefault();
    el.setPointerCapture(e.pointerId);
    if (button) for (const g of contacts.values()) g.chord = true;
    const g = {el, kind, button, chord: held(), rest: 0, start: performance.now(),
      x: e.clientX, y: e.clientY, startX: e.clientX, startY: e.clientY};
    contacts.set(e.pointerId, g);
    el.dataset.held = "true";
    if (button) {
      queue({type: "button", button: kind, down: true}, true);
      schedule(active);
    } else slide(g, e);
    render();
  };
  el.onpointermove = e => {
    const g = contacts.get(e.pointerId);
    if (g?.el === el) slide(g, e);
  };
  el.onpointerup = e => {
    const g = contacts.get(e.pointerId);
    if (g?.el !== el) return;
    slide(g, e);
    if (!contacts.has(e.pointerId)) return;
    forget(e.pointerId);
    if (button) {
      queue({type: "button", button: kind, down: false}, true);
    } else if (kind === "move" && !g.moved && !g.chord && performance.now() - g.start < 320) {
      queue({type: "click", button: "left"}, true);
    }
    render();
  };
  el.onpointercancel = el.onlostpointercapture = e => {
    if (contacts.get(e.pointerId)?.el === el) cancel(active);
  };
  el.onclick = e => {
    // Pointer clicks have already been handled, including the final drag release.
    if (e.detail || e.pointerType || el.disabled || held()) return;
    if (button || kind === "move") queue({type: "click", button: button ? kind : "left"}, true);
    else queue({type: "scroll", x: Number(kind === "horizontal"), y: Number(kind === "vertical")});
  };
  el.onwheel = e => {
    if (el.disabled || button || e.ctrlKey) return;
    e.preventDefault();
    const horizontal = kind === "horizontal" || kind === "move" && Math.abs(e.deltaX) > Math.abs(e.deltaY);
    const delta = Math.sign(horizontal ? e.deltaX || e.deltaY : e.deltaY);
    if (delta) queue({type: "scroll", x: horizontal ? delta : 0, y: horizontal ? 0 : delta});
  };
}

byId("leave").onclick = () => leave();
byId("join").onclick = join;
window.addEventListener("offline", () => { if (active) leave(true); });
window.addEventListener("blur", () => { focused = false; cancel(active); });
window.addEventListener("focus", () => { focused = true; render(); });
function hide() {
  if (active) {
    resume = true;
    leave();
  }
}
function show() {
  if (resume && !document.hidden) {
    resume = false;
    join();
  }
}
window.addEventListener("pagehide", hide);
window.addEventListener("pageshow", show);
document.addEventListener("visibilitychange", () => document.hidden ? hide() : show());
document.addEventListener("prerenderingchange", show);

// Some mobile browsers resize only the visual viewport for their keyboard.
if (window.visualViewport) {
  const fit = () => {
    if (visualViewport.scale === 1) document.body.style.height = visualViewport.height + "px";
  };
  visualViewport.addEventListener("resize", fit);
  fit();
}
if (document.hidden || document.prerendering) resume = true;
else join();
