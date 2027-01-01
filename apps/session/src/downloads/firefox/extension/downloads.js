"use strict";

// Keep only identities admitted by onCreated. Never enumerate Firefox history.
// A grant covers one wDeck opt-in and an epoch covers one Firefox permission.
const activeLimit = 64;
const historyLimit = 200;
const maxTracked = activeLimit + historyLimit;
const validNumber = n => Number.isSafeInteger(n) && n >= 0;
const live = item => item.state !== "complete" && item.state !== "cancelled";
const utf8 = new TextEncoder();
const early = new Map();
let missed = false;

function identity(item) {
  const started = Date.parse(item?.startTime);
  if (item?.incognito === false && validNumber(item.id) && validNumber(started) && started) {
    return started;
  }
}

function describe(item, started) {
  let state = item.state;
  // Firefox can report USER_CANCELED for pause too. The paused flag and
  // resumability distinguish that interruption from a final cancellation.
  if (state !== "complete" && item.paused === true) state = "paused";
  else if (state === "in_progress") state = "active";
  else if (state === "interrupted" && item.error === "USER_CANCELED") {
    state = item.canResume === true ? "paused" : "cancelled";
  }
  if (!["active", "paused", "complete", "interrupted", "cancelled"].includes(state)) return;
  // A truncated name could turn a .zip.part into an apparently usable .zip.
  // Never use a display substitute as evidence of file identity.
  const leaf = item.filename?.split("/").pop() || "";
  const exact = leaf && leaf !== "." && leaf !== ".." && leaf.trim() === leaf &&
    !/[\\\p{Cc}\p{Cf}\p{Cs}]/u.test(leaf) && utf8.encode(leaf).length <= 512;
  return {
    type: "item", id: item.id, started, name: exact ? leaf : "下载文件",
    received: validNumber(item.bytesReceived) ? item.bytesReceived : 0,
    total: validNumber(item.totalBytes) ? item.totalBytes : null, state,
    resumable: item.canResume === true, exists: item.exists === true && Boolean(exact), private: false,
  };
}

function forgetDownloads() {
  early.clear();
  missed = false;
  browser.storage.local.remove("admitted").catch(() => {});
}

function created(item) {
  const started = identity(item);
  if (!started) return;
  if (current?.list) {
    current.list.admit(item.id, started);
  } else if (!current?.config) {
    // A suspended event page can wake on this event before its port has reopened.
    if (early.size < maxTracked) early.set(item.id, started);
    else missed = true;
    connect();
  }
}

function updated({id, state}) {
  current?.list?.refresh(id, state);
}

function erased(id) {
  early.delete(id);
  current?.list?.erase(id);
}

function listenDownloads() {
  const api = browser.downloads;
  if (!api) return;
  api.onCreated.addListener(created);
  api.onChanged.addListener(updated);
  api.onErased.addListener(erased);
}

class DownloadList {
  constructor(conn, grant) {
    this.conn = conn;
    this.grant = grant;
    this.items = new Map();
    this.dirty = new Set();
    this.commands = new Set();
    // Drop wake-up events unless this was a reconnect under the same grant.
    this.initial = true;
    this.duringStart = new Map();
    this.overflow = false;
  }

  active() {
    return current === this.conn && this.conn.list === this;
  }

  stop() {
    clearTimeout(this.timer);
    clearTimeout(this.drain);
    for (const ref of this.items.values()) ref.wake?.();
  }

  send(data) {
    if (this.active()) this.conn.send({...data, seq: ++this.conn.seq, grant: this.grant});
  }

  async start() {
    const {admitted} = await browser.storage.local.get("admitted");
    if (!this.active()) return;
    if (admitted?.epoch === this.conn.epoch && admitted.grant === this.grant) {
      for (const [id, started, attempt] of admitted.refs) {
        if (!early.has(id)) this.track(id, started, attempt);
      }
      this.overflow ||= admitted.overflow;
      for (const [id, started] of early) this.track(id, started);
      this.overflow ||= missed;
    }
    for (const [id, started] of this.duringStart) this.track(id, started);
    this.duringStart.clear();
    early.clear();
    missed = false;
    this.initial = false;
    this.snapshot = true;
    this.flush();
  }

  track(id, started, attempt = started) {
    if (!validNumber(id) || !validNumber(started) || !started) return;
    if (this.items.size >= maxTracked && !this.items.has(id)) {
      const old = [...this.items.values()].find(r => r.item && !live(r.item));
      if (old) this.erase(old.id);
      else {
        if (!this.overflow) this.overflow = this.snapshot = true;
        return;
      }
    }
    this.items.set(id, {id, started, attempt, version: 0});
    this.dirty.add(id);
  }

  admit(id, started) {
    if (this.initial) {
      if (this.duringStart.size < maxTracked) this.duringStart.set(id, started);
      else this.overflow = true;
      return;
    }
    const old = this.items.get(id);
    if (old?.started === started) return;
    if (old) this.erase(id);
    this.track(id, started);
    this.save();
    this.flush();
  }

  save() {
    if (this.saving) return;
    this.saving = true;
    queueMicrotask(() => {
      this.saving = false;
      if (!this.active()) return;
      const refs = Array.from(this.items.values(), r => r.started === r.attempt
        ? [r.id, r.started] : [r.id, r.started, r.attempt]);
      const admitted = {grant: this.grant, epoch: this.conn.epoch, overflow: this.overflow, refs};
      browser.storage.local.set({admitted}).catch(() => lost(this.conn));
    });
  }

  erase(id) {
    this.duringStart.delete(id);
    const ref = this.items.get(id);
    if (!ref) return;
    ref.wake?.();
    this.items.delete(id);
    this.dirty.delete(id);
    if (!this.snapshot && ref.item) this.send({type: "erase", id, started: ref.started});
    this.save();
    this.schedule();
  }

  refresh(id, state) {
    const ref = this.items.get(id);
    if (ref) {
      // Firefox restarts its startTime clock on resume. Only a transition
      // witnessed on a bound reference can admit a changed attempt time.
      if (ref.item?.resumable && state?.previous === "interrupted" && state.current === "in_progress") {
        ref.restarted = true;
        ref.wake?.();
      }
      ref.version++;
      this.dirty.add(id);
      this.flush();
    }
  }

  async read(ref) {
    const version = ref.version;
    const [item] = await browser.downloads.search({id: ref.id});
    const attempt = identity(item);
    if (!this.active() || this.items.get(ref.id) !== ref || ref.version !== version ||
        !attempt || item.id !== ref.id) return;
    if (attempt !== ref.attempt) {
      if (!ref.restarted) return;
      ref.attempt = attempt;
      this.save();
    }
    ref.restarted = false;
    return describe(item, ref.started);
  }

  apply(ref, item, force = false) {
    if (!this.active() || this.items.get(ref.id) !== ref) return;
    if (!item) return this.erase(ref.id);
    const old = ref.item;
    if (old?.state === "complete" && item.state !== "complete") return;
    ref.item = item;
    if (!old || live(old) !== live(item)) {
      const group = [...this.items.values()].filter(r => r.item && live(r.item) === live(item));
      if (live(item) && group.length > activeLimit) {
        if (!this.overflow) this.overflow = this.snapshot = true;
        this.erase(ref.id);
        return;
      }
      if (!live(item)) {
        // The map also records completion order for bounded history eviction.
        this.items.delete(ref.id);
        this.items.set(ref.id, ref);
        if (group.length > historyLimit) this.erase(group.find(r => r !== ref).id);
        this.save();
      }
    }
    if (!this.snapshot && (force || !old || Object.keys(item).some(k => old[k] !== item[k]))) {
      this.send(item);
    }
  }

  flush() {
    if (this.initial || this.running || this.drain || !this.active()) return;
    this.running = true;
    this.reconcile().catch(() => lost(this.conn)).finally(() => {
      this.running = false;
      if (!this.active()) return;
      if (this.snapshot) {
        const overflow = this.overflow || this.dirty.size > 0;
        this.send({type: "begin", overflow});
        for (const ref of this.items.values()) if (ref.item) this.send(ref.item);
        // A past capacity warning does not make the current admitted set incomplete.
        this.send({type: "end", overflow, reconciled: this.dirty.size === 0});
        this.snapshot = false;
        this.save();
      }
      if (this.dirty.size) {
        this.drain = setTimeout(() => {
          this.drain = null;
          this.flush();
        }, 25);
      }
      this.schedule();
    });
  }

  async reconcile() {
    // A complete snapshot authorizes pruning rows missing from it. Settle
    // changed reads first, then flag overflow if events continue to race.
    for (let pass = 0; pass < 3 && this.active(); pass++) {
      await this.readBatch();
      if (!this.snapshot || !this.dirty.size) break;
    }
  }

  async readBatch() {
    const refs = Array.from(this.dirty, id => this.items.get(id));
    this.dirty.clear();
    for (let index = 0; this.active() && index < refs.length; index += 8) {
      await Promise.all(refs.slice(index, index + 8).map(async ref => {
        if (this.items.get(ref.id) !== ref) return;
        const version = ref.version;
        const item = await this.read(ref);
        // Neither an event nor an explicit control can be overwritten by an older sample.
        if (ref.version === version) this.apply(ref, item);
      }));
    }
  }

  subscribe(period) {
    if (period === this.period) return;
    this.period = period;
    this.schedule();
  }

  schedule() {
    clearTimeout(this.timer);
    if (!this.active() || !this.period || this.running) return;
    const active = [...this.items.values()].filter(r => r.item?.state === "active");
    if (!active.length) return;
    this.timer = setTimeout(() => {
      for (const ref of active) if (this.items.get(ref.id) === ref) this.dirty.add(ref.id);
      this.flush();
    }, Math.max(this.period, Math.ceil(active.length * 1000 / 96)));
  }

  async resume(ref) {
    // Firefox's promise can settle at the end of the *transfer*. A real
    // resumed state event permits an immediate readback instead of a retry.
    let timeout;
    const transition = new Promise(resolve => {
      ref.wake = resolve;
      timeout = setTimeout(resolve, 3000);
    });
    try {
      await Promise.race([browser.downloads.resume(ref.id), transition]);
    } finally {
      clearTimeout(timeout);
      delete ref.wake;
    }
  }

  async control({command, grant, action, id, started, expires}) {
    if (grant !== this.grant || !validId(command) || this.commands.has(command)) return;
    this.commands.add(command);
    if (this.commands.size > 128) this.commands.delete(this.commands.values().next().value);
    const ref = this.items.get(id);
    let ok = false;
    const fresh = () => {
      const now = Date.now();
      return validNumber(expires) && now <= expires && expires - now <= 5000;
    };
    if (ref?.item && ref.started === started && !this.snapshot && !ref.busy && fresh()) {
      ref.busy = true;
      ref.version++;
      try {
        const item = await this.read(ref);
        if (item && this.active() && this.items.get(id) === ref && fresh()) {
          const complete = item.state === "complete" && item.exists;
          const allowed = (action === "pause" && item.state === "active") ||
            (action === "resume" && item.resumable && ["paused", "interrupted"].includes(item.state)) ||
            (action === "cancel" && ["active", "paused"].includes(item.state)) || (action === "show" && complete);
          if (allowed && action === "resume") await this.resume(ref);
          else if (allowed) await browser.downloads[action](id);
          ok = allowed || (action === "check" && complete);
        }
      } catch {
        // A rejected operation can still have affected state. Read it once.
      }
      if (!this.active()) return;
      const version = ++ref.version;
      const item = await this.read(ref);
      ref.busy = false;
      if (!item || !fresh() || ref.version !== version ||
          (action === "pause" && item.state !== "paused") ||
          (action === "cancel" && item.state !== "cancelled") ||
          (action === "resume" && !["active", "complete"].includes(item.state)) ||
          (action === "check" && (item.state !== "complete" || !item.exists))) ok = false;
      if (ref.version === version) this.apply(ref, item, true);
    }
    if (this.active()) this.conn.send({type: "result", command, ok});
  }
}
