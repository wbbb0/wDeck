"use strict";

// Only bundled into a disposable XPI, scoped to the two fixture origins.
const {base, cdn, cases, profile, epoch, observe, blocking} = fixture;
const origin = new URL(base).origin;
const requests = new Map();
const filter = {urls: ["http://127.0.0.1/*"]};
const boot = crypto.randomUUID();
let counter = 0;

function trace(step, run, data = {}) {
  const event = {step, at: Date.now(), boot, name: run?.name, key: run?.key, ...data};
  return fetch(base + "trace", {
    method: "POST", credentials: "omit", body: JSON.stringify(event),
  }).catch(() => {});
}

const pending = new Map();
let channel;
let paused = false;

browser.runtime.onMessage.addListener((msg, sender) => {
  if (sender.id !== browser.runtime.id || sender.url !== browser.runtime.getURL("control.html")) return;
  if (msg === "pause") paused = true;
  if (msg === "resume") paused = false;
  if (msg === "idle" && channel) {
    channel.port.disconnect();
    channel = null;
  }
  trace(msg);
});

function send(data) {
  channel.port.postMessage({...data, generation: channel.generation});
}

function connect() {
  if (channel) return channel.ready;
  const port = browser.runtime.connectNative("wdeck.downloads");
  let accept;
  const conn = channel = {port, ready: new Promise(resolve => { accept = resolve; })};
  port.onDisconnect.addListener(() => {
    if (channel !== conn) return;
    channel = null;
    accept(false);
    for (const resolve of pending.values()) resolve(null);
    trace("offline");
  });
  port.onMessage.addListener(msg => {
    if (channel !== conn) return;
    if (msg.type === "welcome" && msg.version === 2) conn.generation = msg.generation;
    if (!conn.generation || conn.generation !== msg.generation) return;
    if (msg.type === "config") {
      conn.config = msg;
      accept(true);
      trace("config", null, {ready: msg.ready, ruleCount: msg.rules.length});
    } else {
      pending.get(msg.request)?.(msg);
    }
  });
  port.postMessage({type: "hello", version: 2, profile, epoch, capture: true, downloads: false});
  return conn.ready;
}

function call(run, type, fields = {}) {
  const expected = type === "reserve" ? "reserved" : "committed";
  return new Promise(resolve => {
    pending.set(run.request, msg => {
      if (msg && msg.type !== expected) return;
      pending.delete(run.request);
      resolve(msg);
    });
    send({type, request: run.request, expires: Date.now() + 3500, lease: run.lease, ...fields});
  });
}

function deadline(promise, ms) {
  let timer;
  const expired = new Promise(resolve => { timer = setTimeout(() => resolve(null), ms); });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

function abort(run) {
  run.released = true;
  pending.get(run.request)?.(null);
  if (run.conn === channel && channel) {
    send({type: "abort", request: run.request, lease: run.lease, expires: Date.now() + 3500});
  }
}

browser.webRequest.onBeforeRequest.addListener(d => {
  if (d.incognito !== false || !d.url.startsWith(base) && !d.url.startsWith(cdn)) return;
  const name = d.url.slice(d.url.startsWith(base) ? base.length : cdn.length);
  if (name === "cdn" && requests.has(d.requestId)) {
    trace("follow", requests.get(d.requestId));
    return;
  }
  if (!cases.includes(name) || requests.size >= 32) return;
  const run = {
    key: ++counter, name, source: d.originUrl === base, tab: d.tabId, request: crypto.randomUUID(),
  };
  requests.set(d.requestId, run);
  trace("before", run, {source: run.source, resource: d.type, method: d.method, top: d.frameId === 0});
}, filter);

browser.webRequest.onBeforeRedirect.addListener(d => {
  const run = requests.get(d.requestId);
  if (!run) return;
  run.redirected = true;
  trace("redirect", run, {cdn: d.redirectUrl === cdn + "cdn"});
}, filter);

function eligible(run, d) {
  const attachment = d.responseHeaders.some(h =>
    h.name.toLowerCase() === "content-disposition" && /^attachment(?:;|$)/i.test(h.value));
  trace("headers", run, {attachment, status: d.statusCode, source: d.originUrl === base});
  return run.source && !run.redirected && d.tabId === run.tab && d.tabId >= 0 &&
    d.frameId === 0 && d.type === "main_frame" && d.method === "GET" &&
    d.incognito === false && d.statusCode === 200 && attachment && d.url === base + run.name;
}

browser.tabs.onRemoved.addListener(id => {
  for (const run of requests.values()) {
    if (run.tab === id) {
      run.closed = true;
      trace("tab-closed", run);
    }
  }
});

async function reserve(run, d) {
  if (!await connect() || run.released || run.closed || !channel?.config.ready ||
      !channel.config.rules.includes(d.url)) return false;
  run.lease = channel.config.lease;
  run.conn = channel;
  const reply = await call(run, "reserve", {url: d.url, origin});
  if (reply?.type !== "reserved" || !reply.ok) return false;
  trace("held", run);
  if (["close", "disconnect"].includes(run.name)) {
    await fetch(base + "gate", {credentials: "omit"});
  }
  return !run.closed && !run.released && channel === run.conn &&
    channel?.config.lease === run.lease && channel.config.ready;
}

browser.webRequest.onHeadersReceived.addListener(async d => {
  const run = requests.get(d.requestId);
  if (!run || !eligible(run, d)) return {};
  if (paused) {
    trace("paused", run);
    return {};
  }
  if (observe) {
    if (run.name !== "tiny") return {};
    await new Promise(resolve => setTimeout(resolve, 100));
  } else {
    const ok = await deadline(reserve(run, d), run.name === "close" ? 1500 : 500).catch(() => false);
    if (!ok || run.name === "legacy" || requests.get(d.requestId) !== run) {
      if (run.name !== "legacy") abort(run);
      trace("pass", run, {timeout: ok === null});
      if (run.name === "delay" || run.name === "legacy") {
        setTimeout(async () => {
          const result = await deadline(call(run, "query"), 3000);
          trace("query", run, {status: result?.status});
        }, 1100);
      }
      return {};
    }
  }
  run.armed = true;
  trace("cancel", run);
  return {cancel: true};
}, filter, blocking ? ["blocking", "responseHeaders"] : ["responseHeaders"]);

browser.webRequest.onResponseStarted.addListener(d => {
  const run = requests.get(d.requestId);
  if (run) {
    run.started = true;
    trace("started", run);
  }
}, filter);

browser.webRequest.onCompleted.addListener(d => {
  const run = requests.get(d.requestId);
  if (!run) return;
  requests.delete(d.requestId);
  if (run.armed && !observe) abort(run);
  trace("complete", run);
}, filter);

async function confirm(run, d) {
  // NS_ERROR_ABORT is Firefox-specific. A generic failure or the return from
  // the blocking listener alone is insufficient. The fixture independently
  // checks the browser's download directory and original server traffic.
  if (!run.armed || run.closed || run.started || run.tab !== d.tabId || d.url !== base + run.name ||
      d.error !== "NS_ERROR_ABORT" || run.conn !== channel ||
      !channel?.config.ready || channel.config.lease !== run.lease) {
    abort(run);
    return;
  }
  const reply = await deadline(call(run, "commit"), 4000);
  if (run.name === "lost") {
    // Discard the response before the client can use it. Recover by query,
    // never by issuing another commit or another browser transfer.
    channel.port.disconnect();
    channel = null;
    await connect();
    const result = await deadline(call(run, "query"), 3000);
    trace("query", run, {status: result?.status});
  } else {
    trace("commit", run, {status: reply?.status});
  }
}

browser.webRequest.onErrorOccurred.addListener(d => {
  const run = requests.get(d.requestId);
  if (!run) return;
  requests.delete(d.requestId);
  trace("error", run, {error: d.error});
  if (!observe) confirm(run, d).catch(() => trace("failed", run));
}, filter);

trace("boot");
if (!observe) connect();
