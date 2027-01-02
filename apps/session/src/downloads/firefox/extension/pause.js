"use strict";

// Only the background owns this profile's pause records. Deadlines use wall
// time so suspension and browser restarts need no alarms.
const capturePauses = (() => {
  const key = "capturePauses";
  const limit = 128;
  const choices = [0, 5, 15, 30, 60, 120];
  const pending = new Map();
  // Only live navigations need revocation. Preference eviction must not affect
  // an unrelated request whose browser response has already been cancelled.
  const captures = new Set();
  let records, loading, serial = Promise.resolve();
  const globalDefault = blank();
  let empty = blank();

  function blank() {
    return {minutes: 0, until: 0, revision: crypto.randomUUID()};
  }

  function site(value) {
    if (typeof value !== "string" || value.length > 1024) return false;
    try {
      const url = new URL(value);
      return ["http:", "https:"].includes(url.protocol) && url.origin === value;
    } catch {
      return false;
    }
  }

  function validate(row) {
    if (!choices.includes(row?.minutes) || !Number.isSafeInteger(row.until) ||
        row.until < -1 || (row.until === -1 && row.minutes !== 0) ||
        (row.until > 0 && !row.minutes) || typeof row.revision !== "string" ||
        row.revision.length !== 36) throw Error("暂停记录无效");
  }

  async function load() {
    const data = (await browser.storage.local.get(key))[key];
    if (data === undefined) return new Map();
    if (!Array.isArray(data) || data.length > limit + 1) throw Error("暂停记录无效");
    const result = new Map();
    for (const [id, row] of data) {
      if ((id !== "all" && !site(id)) || result.has(id)) throw Error("暂停范围无效");
      validate(row);
      result.set(id, row);
    }
    if (result.size - Number(result.has("all")) > limit) throw Error("暂停记录过多");
    return result;
  }

  function ready() {
    return loading ??= load().then(data => { records = data; }, error => {
      loading = undefined;
      throw error;
    });
  }

  function row(id) {
    return records.get(id) || (id === "all" ? globalDefault : empty);
  }

  function active(item, now) {
    return item.until === -1 || item.until > now;
  }

  function valid(token) {
    if (!captures.has(token) || !records || pending.get("all") || pending.get(token.origin)) return false;
    const now = Date.now();
    return !active(row("all"), now) && !active(row(token.origin), now);
  }

  async function snapshot(origin) {
    if (!site(origin) || pending.get("all") || pending.get(origin)) return null;
    await ready();
    if (captures.size >= 32) return null;
    const token = {origin};
    captures.add(token);
    if (valid(token)) return token;
    captures.delete(token);
    return null;
  }

  // The storage API has no compare-and-set. Serialize panel writes and
  // expiry cleanup, and reject stale snapshots from another open popup.
  function enqueue(operation) {
    const result = serial.then(ready).then(operation);
    serial = result.catch(() => {});
    return result;
  }

  function cleaned(now) {
    const next = new Map(records);
    for (const [id, item] of next) {
      if (item.until > 0 && item.until <= now) {
        next.set(id, {...item, until: 0});
      }
    }
    return next;
  }

  function status(origin) {
    return enqueue(async () => {
      const now = Date.now();
      if ([...records.values()].some(item => item.until > 0 && item.until <= now)) {
        const next = cleaned(now);
        await browser.storage.local.set({[key]: [...next]});
        records = next;
      }
      return {all: row("all"), site: site(origin) ? row(origin) : null};
    });
  }

  async function action(message) {
    const {scope, origin, minutes, checked, revision} = message;
    const id = scope === "all" ? "all" : scope === "site" && site(origin) ? origin : null;
    if (!id || !choices.includes(minutes) || typeof checked !== "boolean") {
      throw Error("暂停设置无效");
    }
    if (pending.has(id) || pending.size >= 16) throw Error("暂停设置正在保存");
    pending.set(id, checked);
    try {
      await enqueue(async () => {
        if (row(id).revision !== revision) throw Error("暂停设置已变化");
        const now = Date.now();
        const next = cleaned(now);
        const until = !checked ? 0 : minutes ? now + 60000 * minutes : -1;
        next.delete(id);
        let evicted = false;
        if (id !== "all" && next.size - Number(next.has("all")) >= limit) {
          const victim = [...next].find(([name, item]) => name !== "all" && !item.until);
          if (!victim) throw Error("暂停的网站过多，请先恢复部分网站");
          next.delete(victim[0]);
          evicted = true;
        }
        if (checked) {
          for (const token of captures) {
            if (id === "all" || token.origin === id) captures.delete(token);
          }
        }
        next.set(id, {minutes, until, revision: crypto.randomUUID()});
        await browser.storage.local.set({[key]: [...next]});
        records = next;
        // Reject stale edits made from a popup opened before eviction.
        if (evicted) empty = blank();
      });
    } finally {
      pending.delete(id);
    }
    changed();
    return true;
  }

  return {snapshot, valid, status, action, forget: token => captures.delete(token)};
})();
