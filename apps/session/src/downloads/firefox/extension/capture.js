"use strict";

// Only main-frame requests are observed. No bodies, cookies or request headers
// are requested. The native side never receives the source page's path.
const requests = new Map();
const utf8 = new TextEncoder();
const blockedText = /[\\\p{Cc}\p{Cf}\p{Cs}]/u;
const formats = /\.(?:zip|rar|7z|exe|iso|msi|tar|tgz|gz|bz2|xz|zst|deb|rpm|appimage)$/i;
const protectedFile = /\.(?:xpi|crx|[cm]?js|html?|xhtml|svgz?|css|xml|pdf|woff2?|ttf|otf|eot|ttc|png|apng|jpe?g|gif|webp|avif|ico|bmp|tiff?|heic|heif|jxl)$/i;
const packageType = /^application\/(?:zip|x-zip-compressed|x-rar-compressed|vnd\.rar|x-7z-compressed|x-iso9660-image|x-msdownload|x-msdos-program|x-dosexec|vnd\.microsoft\.portable-executable|x-tar|gzip|x-gzip|x-bzip2|x-xz|zstd)$/;
let transfer;
let exchange;
let notice = "";
let reconciling;

function address(value) {
  if (typeof value !== "string" || value.length > 4096 || blockedText.test(value)) return;
  try {
    const url = new URL(value);
    if (/^https?:$/.test(url.protocol) && url.hostname && url.port !== "0" &&
        !url.username && !url.password) return url;
  } catch {}
}

function downloadUrl(value) {
  const url = address(value);
  if (!url || url.href !== value || value.includes("#") || value.endsWith("?")) return;
  if (url.search) {
    const seen = new Set();
    for (const field of url.search.slice(1).split("&")) {
      const key = field.split("=")[0];
      if (seen.has(key) || !/^(?:(?:download|dl|raw)=(?:0|1|true|false)|(?:version|v)=\d{1,6}(?:\.\d{1,6}){0,3}|lang=[A-Za-z]{2,3}(?:-[A-Za-z]{2})?)$/.test(field)) return;
      seen.add(key);
    }
  }
  try {
    const path = decodeURIComponent(url.pathname);
    if (!/%2f/i.test(url.pathname) && !blockedText.test(path) && !protectedFile.test(path)) return url;
  } catch {}
}

function leaf(value) {
  return value && value !== "." && value !== ".." && value.trim() === value &&
    !value.includes("/") && !blockedText.test(value) && !protectedFile.test(value) &&
    utf8.encode(value).length <= 255;
}

function dispositionName(value) {
  // Prefer RFC 5987 UTF-8. An ambiguous or invalid name must not silently
  // change the extension or turn a remote path into a local file name.
  const parts = value.split(";").slice(1);
  let plain, encoded;
  for (const part of parts) {
    const field = part.trim();
    if (!field) continue;
    const pair = /^(filename\*?)\s*=\s*(.*)$/i.exec(field);
    if (!pair) return;
    let name = pair[2];
    if (pair[1].endsWith("*")) {
      const match = /^UTF-8'[a-z-]*'(.+)$/i.exec(name);
      if (!match || encoded) return;
      try { name = decodeURIComponent(match[1]); } catch { return; }
      encoded = name;
    } else {
      if (plain) return;
      if (name.startsWith('"') && name.endsWith('"')) name = name.slice(1, -1);
      plain = name;
    }
    if (!leaf(name) || name.includes('"')) return;
  }
  return encoded || plain || "";
}

function candidate(d, url) {
  if (d.statusCode !== 200 || d.fromCache || !Array.isArray(d.responseHeaders)) return;
  let content, disposition;
  for (const h of d.responseHeaders) {
    const key = h.name.toLowerCase();
    if (key === "content-type") {
      if (content !== undefined || !h.value) return;
      content = h.value.split(";")[0].trim().toLowerCase();
    } else if (key === "content-disposition") {
      if (disposition !== undefined || !h.value || h.value.length > 2048) return;
      disposition = h.value.trim();
    }
  }
  if (disposition && !/^attachment(?:\s*;|$)/i.test(disposition)) return;
  const archive = packageType.test(content);
  if (content && !archive && content !== "application/octet-stream") return;
  const suggested = dispositionName(disposition || "");
  if (suggested === undefined) return;
  const name = suggested || decodeURIComponent(url.pathname.split("/").pop());
  if (name && !leaf(name)) return;
  if (!disposition && (!formats.test(name) || !archive && content !== "application/octet-stream")) return;
  return name;
}

function mainNavigation(d) {
  return d.incognito === false && d.method === "GET" && d.type === "main_frame" &&
    d.frameId === 0 && Number.isSafeInteger(d.tabId) && d.tabId >= 0;
}

function same(run, d) {
  return mainNavigation(d) && d.tabId === run.tab && d.url === run.url &&
    address(d.originUrl)?.origin === run.origin;
}

function pattern(url) {
  return url.protocol + "//" + url.hostname + "/*";
}

function beforeRequest(d) {
  const previous = requests.get(d.requestId);
  if (previous) {
    if (previous.ignore) return;
    if (previous.redirect && same(previous, d)) previous.redirect = false;
    else release(previous);
    return;
  }
  if (!mainNavigation(d) || typeof capturePauses === "undefined") return;
  const source = address(d.originUrl);
  const target = downloadUrl(d.url);
  if (!source || !target) return;
  const now = Date.now();
  for (const run of requests.values()) {
    if (run !== transfer && now - run.start > 60000) release(run);
  }
  if (requests.size >= 32) return;
  const origin = source.origin;
  requests.set(d.requestId, {
    id: d.requestId, start: now, origin, original: d.url, url: d.url, tab: d.tabId,
    hosts: new Set([pattern(source), pattern(target)]), hops: 0,
    pause: capturePauses.snapshot(origin).catch(() => null),
  });
}

function redirect(d) {
  const run = requests.get(d.requestId);
  const next = downloadUrl(d.redirectUrl);
  if (!run || run.ignore || run === transfer || !same(run, d) || !next || ++run.hops > 5 ||
      (d.url.startsWith("https:") && next.protocol !== "https:")) {
    // A disallowed redirect must not reappear as a fresh, eligible request.
    if (run) release(run);
    if (requests.size < 32) requests.set(d.requestId, {id: d.requestId, start: Date.now(), ignore: true});
    return;
  }
  run.hosts.add(pattern(next));
  run.redirect = true;
  run.url = d.redirectUrl;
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

function command(run, type) {
  return {type, request: run.request, lease: run.lease, expires: Date.now() + 3500};
}

function forget(run) {
  requests.delete(run.id);
  run.pause?.then(token => capturePauses.forget(token));
}

function release(run) {
  if (requests.get(run.id) !== run) return;
  forget(run);
  if (run !== transfer) return;
  transfer = undefined;
  run.unblock?.(false);
  clearTimeout(run.timer);
  if (run.request) {
    if (exchange?.request === run.request) exchange.finish();
    run.conn.send(command(run, "abort"));
  }
  if (run.saving) {
    reconciling = true;
    run.saving.then(() => browser.storage.local.remove("handoff"))
      .catch(() => {}).finally(() => { reconciling = false; });
  }
  if (run.armed) {
    notice = "下载已中断，未确认接管。";
    badge(run.tab, notice);
    changed();
  }
}

function invalidateCapture(origins) {
  for (const run of requests.values()) {
    if (!origins || origins.some(pattern => run.hosts?.has(pattern) || pattern.includes("://*") ||
        pattern === "<all_urls>")) release(run);
  }
}

function captureDisconnected(conn) {
  if (exchange?.conn === conn) exchange.finish();
  invalidateCapture();
}


function live(run) {
  return transfer === run && run.conn === current && current?.config?.ready &&
    current.config.lease === run.lease && capturePauses.valid(run.token);
}

async function allowed(run) {
  const [tab, granted] = await Promise.all([
    browser.tabs.get(run.tab),
    browser.permissions.contains({origins: [...run.hosts]}),
  ]);
  return granted && publicTab(tab) && address(tab.url)?.origin === run.origin &&
    Date.now() < run.until && live(run);
}

async function reserve(run, name) {
  const [token, conn, stored] = await Promise.all([
    run.pause, connect(), browser.storage.local.get("handoff"),
  ]);
  if (!token || transfer !== run || !conn?.config?.ready || validId(stored.handoff)) return false;
  run.token = token;
  run.conn = conn;
  run.lease = conn.config.lease;
  if (!await allowed(run) || !live(run)) return false;
  run.request = crypto.randomUUID();
  const result = await askHost(conn, {
    ...command(run, "reserve"), origin: run.origin, original: run.original, url: run.url, name,
  }, "reserved");
  if (result?.ok !== true || !live(run) || Date.now() >= run.until) return false;
  // Persist only a correlation ID. Cancel only once we can query that ID
  // after a restart, and recheck the tab, site and lease after the write.
  run.saving = browser.storage.local.set({handoff: run.request});
  await run.saving;
  return allowed(run);
}

async function decide(run, name) {
  transfer = run;
  run.until = Date.now() + 500;
  const expired = new Promise(resolve => { run.unblock = resolve; run.timer = setTimeout(resolve, 500); });
  const ok = await Promise.race([reserve(run, name), expired]).catch(() => false);
  clearTimeout(run.timer);
  if (!ok || Date.now() >= run.until || !live(run)) {
    release(run);
    return {};
  }
  run.armed = true;
  run.timer = setTimeout(() => release(run), 1500);
  return {cancel: true};
}

function headers(d) {
  const run = requests.get(d.requestId);
  if (!run || run.ignore) return;
  if (!same(run, d) || run.redirect || Date.now() - run.start > 60000) return release(run);
  if (d.statusCode >= 300 && d.statusCode < 400) return;
  if (transfer || reconciling || (!current && !opening)) return release(run);
  const name = candidate(d, new URL(d.url));
  if (name === undefined) return release(run);
  return decide(run, name);
}

async function report(result) {
  if (result && ["queued", "pending", "rejected"].includes(result.status) &&
      result.ok === (result.status !== "rejected")) {
    await browser.storage.local.remove("handoff");
    notice = result.status === "rejected" ? "wDeck 未接收这次下载。" : "";
  } else {
    notice = "未确认接收，请查询本次下载结果。";
  }
  changed();
}

async function confirm(run) {
  clearTimeout(run.timer);
  forget(run);
  let result = await askHost(run.conn, command(run, "commit"), "committed");
  if (run.conn === current && (!result || result.status === "unknown")) {
    result = await askHost(run.conn, {type: "query", request: run.request}, "committed");
  }
  await report(result);
  if (notice) badge(run.tab, notice);
}

function failed(d) {
  const run = requests.get(d.requestId);
  if (!run) return;
  // Returning cancel is not confirmation. A tab close, a normal completion
  // or a response that already started must never unlock a second transfer.
  if (!run.armed || d.error !== "NS_ERROR_ABORT" || !same(run, d) || !live(run)) return release(run);
  confirm(run).catch(() => {
    release(run);
    badge(run.tab, "未确认接收，请检查 wDeck");
  }).finally(() => {
    if (transfer === run) transfer = undefined;
    changed();
    if (run.conn !== current && current?.config) reconcile().catch(() => {});
  });
}

function finished(d) {
  const run = requests.get(d.requestId);
  if (run) release(run);
}

browser.tabs.onRemoved.addListener(id => {
  for (const run of requests.values()) {
    if (run.tab === id) release(run);
  }
});

function listenCapture() {
  const api = browser.webRequest;
  // Firefox only primes event-page listeners registered synchronously at
  // startup. Site access remains opt-in, including after a v2 upgrade.
  if (!api || typeof capturePauses === "undefined") return;
  const filter = {urls: ["http://*/*", "https://*/*"], types: ["main_frame"]};
  api.onBeforeRequest.addListener(beforeRequest, filter);
  api.onBeforeRedirect.addListener(redirect, filter);
  api.onHeadersReceived.addListener(headers, filter, ["blocking", "responseHeaders"]);
  api.onResponseStarted.addListener(finished, filter);
  api.onCompleted.addListener(finished, filter);
  api.onErrorOccurred.addListener(failed, filter);
}

async function panelStatus() {
  const {handoff} = await browser.storage.local.get("handoff");
  const config = current?.config;
  return {connected: Boolean(config), ready: Boolean(config?.ready), notice,
    query: !transfer && validId(handoff)};
}

async function reconcile() {
  if (transfer || reconciling || !current?.config) return;
  reconciling = true;
  try {
    const {handoff} = await browser.storage.local.get("handoff");
    if (validId(handoff) && current?.config) {
      await report(await askHost(current, {type: "query", request: handoff}, "committed"));
    }
  } finally {
    reconciling = false;
  }
}

async function dismissReceipt() {
  if (transfer || reconciling) return;
  reconciling = true;
  try {
    await browser.storage.local.remove("handoff");
    notice = "";
    changed();
  } finally {
    reconciling = false;
  }
}
