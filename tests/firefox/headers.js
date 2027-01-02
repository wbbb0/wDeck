"use strict";

// Passive in the Session suite. The standalone browser-only control has no
// native permission and is the only mode which ever returns a decision.
const {base, cdn, cases, observe, blocking} = fixture;
const requests = new Map();
const filter = {urls: ["http://127.0.0.1/*"]};
let counter = 0;

function trace(step, run, data = {}) {
  const event = {step, at: Date.now(), name: run?.name, key: run?.key, ...data};
  return fetch(base + "trace", {
    method: "POST", credentials: "omit", body: JSON.stringify(event),
  }).catch(() => {});
}

browser.webRequest.onBeforeRequest.addListener(d => {
  if (d.incognito !== false || !d.url.startsWith(base) && !d.url.startsWith(cdn)) return;
  const name = d.url.slice(d.url.startsWith(base) ? base.length : cdn.length).split("?")[0];
  if (name === "cdn" && requests.has(d.requestId)) {
    trace("follow", requests.get(d.requestId));
    return;
  }
  if (!cases.includes(name) || requests.size >= 32) return;
  const run = {key: ++counter, name};
  requests.set(d.requestId, run);
  trace("before", run, {
    source: d.originUrl === base, resource: d.type, method: d.method, top: d.frameId === 0,
  });
}, filter);

browser.webRequest.onBeforeRedirect.addListener(d => {
  const run = requests.get(d.requestId);
  if (run) trace("redirect", run, {cdn: d.redirectUrl === cdn + "cdn"});
}, filter);

browser.webRequest.onHeadersReceived.addListener(d => {
  const run = requests.get(d.requestId);
  if (!run) return;
  const attachment = d.responseHeaders.some(h =>
    h.name.toLowerCase() === "content-disposition" && /^attachment(?:;|$)/i.test(h.value));
  trace("headers", run, {attachment, status: d.statusCode, source: d.originUrl === base});
  if (observe && run.name === "tiny") {
    return new Promise(resolve => setTimeout(() => {
      trace("cancel", run);
      resolve({cancel: true});
    }, 100));
  }
}, filter, blocking ? ["blocking", "responseHeaders"] : ["responseHeaders"]);

for (const [step, event] of [
  ["started", "onResponseStarted"], ["complete", "onCompleted"], ["error", "onErrorOccurred"],
]) {
  browser.webRequest[event].addListener(d => {
    const run = requests.get(d.requestId);
    if (!run) return;
    if (step !== "started") requests.delete(d.requestId);
    trace(step, run, {error: d.error});
  }, filter);
}

trace("boot");
