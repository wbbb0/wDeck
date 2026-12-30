"use strict";
(() => {
  const $ = id => document.getElementById(id);
  const MAX_FILES = 150000, MAX_GROUPS = 2048, MAX_SELECTION = 256, MAX_REPLACEMENTS = 64, PAGE_ROWS = 120;
  const state = { listing: null, trail: [], cursors: [undefined], page: 0, localPage: 0,
    selected: new Map(), jobs: [], running: false, loading: 0, listAbort: null, replacement: null };
  const labels = { root: "文件空间", inbox: "导入区", media: "媒体", games: "游戏", saves: "存档", selection: "选中的媒体" };
  const icons = { dir: "▰", file: "↧", image: "▧", video: "▷" };
  const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
  const allowed = (object, action) => object?.actions?.includes(action) === true;
  const terminal = job => ["done", "cancelled"].includes(job.state);
  function endpoint(kind, id) {
    if (typeof id !== "string" || !/^[A-Za-z0-9_-]+$/.test(id)) throw new Error("文件标识已失效，请刷新目录。");
    return `${kind}/${id}`;
  }
  function uuid() {
    const b = crypto.getRandomValues(new Uint8Array(16)); b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
    const h = Array.from(b, x => x.toString(16).padStart(2, "0")).join("");
    return `${h.slice(0,8)}-${h.slice(8,12)}-${h.slice(12,16)}-${h.slice(16,20)}-${h.slice(20)}`;
  }
  function bytes(value) {
    if (!Number.isFinite(value)) return "—";
    if (value < 1024) return `${value} B`;
    const units = ["KiB", "MiB", "GiB", "TiB"]; let unit = -1;
    do { value /= 1024; unit++; } while (value >= 1024 && unit < units.length - 1);
    return `${value.toFixed(value < 10 ? 1 : 0)} ${units[unit]}`;
  }
  let messageTimer;
  function message(text, persistent = false) {
    clearTimeout(messageTimer); $("message").textContent = text; $("message").hidden = false;
    if (!persistent) messageTimer = setTimeout(() => { $("message").hidden = true; }, 6500);
  }
  async function api(payload, signal, wait = false) {
    let backoff = 700, attempts = 0;
    for (;;) {
      if (signal?.aborted) throw new DOMException("操作已取消", "AbortError");
      const controller = new AbortController(), abort = () => controller.abort();
      signal?.addEventListener("abort", abort, { once: true });
      const timeout = setTimeout(abort, 30000);
      try {
        const response = await fetch("api", { method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload), cache: "no-store", credentials: "omit", redirect: "error", signal: controller.signal });
        if (response.status === 429 && wait && attempts++ < 12) await response.body?.cancel();
        else {
          const data = await response.json().catch(() => ({}));
          if (!response.ok) throw new Error(data.error || (response.status === 429 ? "设备正忙，请稍后重试。" : "服务已停止或文件发生变化，请在掌机重新打开。"));
          return data;
        }
      } catch (error) {
        if (signal?.aborted) throw new DOMException("操作已取消", "AbortError");
        if (error.name === "AbortError" || error instanceof TypeError) throw new Error("连接中断或响应超时。请确认掌机页面仍然打开，再重试。");
        throw error;
      } finally { clearTimeout(timeout); signal?.removeEventListener("abort", abort); }
      await pause(backoff + Math.random() * 250); backoff = Math.min(backoff * 1.5, 8000);
    }
  }
  function el(tag, className, text) {
    const node = document.createElement(tag); if (className) node.className = className;
    if (text !== undefined) node.textContent = text; return node;
  }
  function button(text, action, quiet = true) {
    const node = el("button", quiet ? "quiet" : "", text); node.type = "button";
    node.addEventListener("click", () => Promise.resolve().then(action).catch(error => message(error.message))); return node;
  }
  function download(kind, id) {
    const link = el("a"); link.href = endpoint(kind, id); link.download = ""; link.rel = "noreferrer";
    document.body.append(link); link.click(); link.remove();
  }
  async function downloadItems(items) {
    if (!items.length || !items.every(item => allowed(item, "download"))) return;
    if (items.length === 1 && items[0].kind !== "dir") download("file", items[0].id);
    else download("zip", (await api({ op: "zip", ids: items.map(item => item.id) })).ticket);
  }
  function showQueue(open) { $("transfers").hidden = !open; $("queue-toggle").setAttribute("aria-expanded", String(open)); }
  function resetSelection() { state.selected.clear(); renderSelection(); }
  async function load(id = state.listing?.id || "root", options = {}) {
    const generation = ++state.loading; state.listAbort?.abort(); state.listAbort = new AbortController();
    $("items").setAttribute("aria-busy", "true"); $("refresh").disabled = true;
    try {
      const listing = await api({ op: "list", id, ...(options.cursor ? { cursor: options.cursor } : {}) }, state.listAbort.signal);
      if (generation !== state.loading) return;
      if (!Array.isArray(listing.items) || !Array.isArray(listing.actions)) throw new Error("目录响应不完整，请重试。");
      if (options.trail) state.trail = options.trail;
      if (!state.trail.length || listing.area === "selection") state.trail = [{ id: listing.id, name: listing.name }];
      else state.trail[state.trail.length - 1] = { id: listing.id, name: listing.name };
      state.listing = listing; state.localPage = 0;
      if (options.page !== undefined) state.page = options.page; else { state.page = 0; state.cursors = [undefined]; }
      if (options.page === undefined) resetSelection();
      render();
    } catch (error) {
      if (generation === state.loading && error.name !== "AbortError") {
        message(error.message);
        if (!state.listing) { $("title").textContent = "暂时无法连接"; $("empty").hidden = false;
          $("empty").replaceChildren(el("h2", "", "请在掌机打开远程文件管理"), el("p", "", "然后使用本次显示的地址重新访问。")); }
      }
    } finally { if (generation === state.loading) { $("items").setAttribute("aria-busy", "false"); $("refresh").disabled = false; } }
  }
  function openItem(item) {
    if (allowed(item, "open")) return load(item.id, { trail: [...state.trail, { id: item.id, name: item.name }] });
    if (allowed(item, "preview") && ["image", "video"].includes(item.kind)) return preview(item);
    if (allowed(item, "download")) return downloadItems([item]);
  }
  const thumbnails = new Map();
  let thumbnailQueue = [], thumbnailActive = 0, thumbnailsPaused = false;
  function thumbnailScope(ids) {
    const wanted = new Set(ids);
    for (const [id, entry] of thumbnails) {
      entry.images.clear();
      if (!wanted.has(id)) {
        entry.controller?.abort();
        if (entry.url) URL.revokeObjectURL(entry.url);
        thumbnails.delete(id);
      }
    }
    thumbnailQueue = thumbnailQueue.filter(id => thumbnails.has(id));
  }
  function thumbnail(image, id) {
    let entry = thumbnails.get(id);
    if (!entry) {
      entry = { images: new Set(), url: null, controller: null };
      thumbnails.set(id, entry); thumbnailQueue.push(id);
    }
    entry.images.add(image);
    if (entry.url) image.src = entry.url;
    pumpThumbnails();
  }
  function pumpThumbnails() {
    while (!thumbnailsPaused && thumbnailActive < 2 && thumbnailQueue.length) {
      const id = thumbnailQueue.shift(), entry = thumbnails.get(id);
      if (!entry || entry.url || entry.controller) continue;
      const controller = new AbortController(); entry.controller = controller; thumbnailActive++;
      const timeout = setTimeout(() => controller.abort(), 90000);
      (async () => {
        try {
          for (let attempt = 0; attempt < 8; attempt++) {
            if (controller.signal.aborted) return;
            const response = await fetch(endpoint("thumb", id), { cache: "no-store", credentials: "omit", redirect: "error", signal: controller.signal });
            if (response.status === 429) {
              await response.body?.cancel(); await pause(Math.min(500 * 2 ** attempt, 6000)); continue;
            }
            if (!response.ok) throw new Error("缩图暂不可用");
            const blob = await response.blob();
            if (controller.signal.aborted || thumbnails.get(id) !== entry) return;
            entry.url = URL.createObjectURL(blob);
            for (const image of entry.images) image.src = entry.url;
            return;
          }
          throw new Error("设备正忙，可刷新重试缩图");
        } catch (error) {
          if (!controller.signal.aborted) for (const image of entry.images) image.alt = error.message;
        } finally {
          clearTimeout(timeout); entry.controller = null; thumbnailActive--;
          if (!entry.url && thumbnails.get(id) === entry) thumbnails.delete(id);
          pumpThumbnails();
        }
      })();
    }
  }
  function pauseThumbnails() {
    thumbnailsPaused = true; thumbnailQueue = [];
    for (const [id, entry] of thumbnails) if (!entry.url) { entry.controller?.abort(); thumbnails.delete(id); }
  }
  function preview(item) {
    pauseThumbnails();
    $("viewer-title").textContent = item.name;
    const media = document.createElement(item.kind === "video" ? "video" : "img");
    if (item.kind === "video") { media.controls = true; media.preload = "metadata"; media.playsInline = true; } else media.alt = item.name;
    media.src = endpoint("preview", item.id);
    media.addEventListener("error", () => { $("viewer-content").append(el("p", "", "浏览器无法预览此文件，可以下载原件。")); }, { once: true });
    $("viewer-content").replaceChildren(media);
    if (allowed(item, "download")) $("viewer-content").append(button("下载原件", () => download("file", item.id)));
    $("viewer").showModal();
  }
  $("viewer").addEventListener("close", () => {
    const media = $("viewer-content").querySelector("video");
    if (media) { media.pause(); media.removeAttribute("src"); media.load(); } $("viewer-content").replaceChildren();
    thumbnailsPaused = false; renderItems(); pumpThumbnails();
  });
  function toggleItem(item, checked) {
    if (checked && state.selected.size >= MAX_SELECTION) { message(`每批最多选择 ${MAX_SELECTION} 项；可分批下载。`); renderItems(); return; }
    if (checked) state.selected.set(item.id, item); else state.selected.delete(item.id); renderSelection(); renderItems();
  }
  function renderItems() {
    const listing = state.listing; if (!listing) return;
    const grid = $("items"); grid.replaceChildren(); grid.className = ["media", "selection"].includes(listing.area) ? "items cards" : "items";
    const first = state.localPage * PAGE_ROWS;
    thumbnailScope(listing.items.slice(first, first + PAGE_ROWS).filter(item => ["image", "video"].includes(item.kind) && allowed(item, "preview")).map(item => item.id));
    for (const item of listing.items.slice(first, first + PAGE_ROWS)) {
      const row = el("article", `file-row${state.selected.has(item.id) ? " selected" : ""}`);
      const checkbox = el("input", "select-box"); checkbox.type = "checkbox"; checkbox.checked = state.selected.has(item.id);
      checkbox.setAttribute("aria-label", `选择 ${item.name}`); checkbox.addEventListener("change", () => toggleItem(item, checkbox.checked));
      if ((item.actions || []).some(action => ["download", "rename", "move", "trash", "replace"].includes(action))) row.append(checkbox);
      const icon = el("div", "file-icon", icons[item.kind] || icons.file);
      if (["image", "video"].includes(item.kind) && allowed(item, "preview")) {
        const image = document.createElement("img"); image.alt = ""; image.loading = "lazy"; image.decoding = "async";
        image.addEventListener("error", () => image.remove(), { once: true }); icon.append(image); thumbnail(image, item.id);
      }
      row.append(icon); const info = el("div", "file-info"), title = button(item.name, () => openItem(item)); title.className = "file-title";
      if (!(item.actions || []).some(action => ["open", "preview", "download"].includes(action))) title.disabled = true;
      info.append(title, el("p", "", [item.kind === "dir" ? "文件夹" : bytes(item.size), item.note].filter(Boolean).join(" · "))); row.append(info);
      const actions = el("div", "row-actions");
      if (allowed(item, "replace")) actions.append(button("回传", () => chooseReplacement([item], listing.id)));
      else if (allowed(item, "download") && item.kind !== "dir") actions.append(button("下载", () => download("file", item.id)));
      row.append(actions); grid.append(row);
    }
    $("empty").hidden = listing.items.length > 0; $("previous").disabled = state.page === 0 && state.localPage === 0;
    $("next").disabled = first + PAGE_ROWS >= listing.items.length && !listing.next;
    $("page-label").textContent = listing.items.length ? `本页 ${first + 1}–${Math.min(first + PAGE_ROWS, listing.items.length)} 项` : "";
  }
  function render() {
    const listing = state.listing;
    $("title").textContent = listing.name; $("area-label").textContent = labels[listing.area] || "文件空间";
    const restoreNote = listing.area === "saves" ? "每次最多回传 64 个已有文件；仅替换所选目标，不新增文件。需在掌机确认恢复，伴随文件须整组选齐。" : "";
    $("note").textContent = [listing.note, restoreNote].filter(Boolean).join(" · "); $("note").hidden = !$("note").textContent;
    $("space").textContent = Number.isFinite(listing.free) ? `可用 ${bytes(listing.free)}` : "";
    $("breadcrumbs").replaceChildren();
    if (listing.area !== "selection") state.trail.forEach((entry, index) => {
      if (index) $("breadcrumbs").append(el("span", "", "/"));
      $("breadcrumbs").append(button(entry.name, () => load(entry.id, { trail: state.trail.slice(0, index + 1) })));
    });
    const actions = $("directory-actions"); actions.replaceChildren();
    if (allowed(listing, "upload")) {
      const chooseFiles = bundle => {
        const input = $("file-input");
        if (bundle) input.dataset.bundle = "true";
        else delete input.dataset.bundle;
        input.accept = listing.area === "media" ? "image/png,image/jpeg,video/mp4" : "";
        input.click();
      };
      actions.append(button("上传文件", () => chooseFiles(false), false));
      if (listing.area === "inbox") {
        actions.append(button("上传文件夹", () => $("folder-input").click()));
        actions.append(button("分卷成组上传", () => chooseFiles(true)));
      }
    }
    if (allowed(listing, "mkdir")) actions.append(button("新建文件夹", () => edit("mkdir", [])));
    if (listing.area === "selection") actions.append(button("下载全部", async () => download("zip", (await api({ op: "zip", ids: [], all: true })).ticket), false));
    if (listing.items.some(item => allowed(item, "download"))) actions.append(button("选择本页", () => {
      const items = listing.items.slice(state.localPage * PAGE_ROWS, (state.localPage + 1) * PAGE_ROWS).filter(item => allowed(item, "download"));
      if (items.filter(item => !state.selected.has(item.id)).length + state.selected.size > MAX_SELECTION) return message(`每批最多选择 ${MAX_SELECTION} 项。`);
      for (const item of items) state.selected.set(item.id, item); renderSelection(); renderItems();
    }));
    renderItems();
  }
  function renderSelection() {
    const items = [...state.selected.values()]; $("selection").hidden = !items.length; $("selected-count").textContent = `已选 ${items.length} 项`;
    const actions = $("selection-actions"); actions.replaceChildren();
    if (items.length && items.every(item => allowed(item, "download"))) actions.append(button("下载", () => downloadItems(items), false));
    if (items.length && items.every(item => allowed(item, "replace"))) actions.append(button("回传", () => chooseReplacement(items, state.listing.id)));
    if (items.length === 1 && allowed(items[0], "rename")) actions.append(button("改名", () => edit("rename", items)));
    if (items.length && items.every(item => allowed(item, "move"))) actions.append(button("移动", () => edit("move", items)));
    if (items.length && items.every(item => allowed(item, "trash"))) actions.append(button("回收", () => edit("trash", items)));
  }
  function prompt(title, note, value = null, confirm = "确定") {
    return new Promise(resolve => {
      const dialog = $("editor"), input = $("edit-input");
      $("edit-title").textContent = title; $("edit-note").textContent = note;
      input.hidden = value === null; $("input-label").hidden = value === null;
      input.value = value || ""; input.required = value !== null; $("edit-confirm").textContent = confirm;
      const finish = result => { $("edit-form").removeEventListener("submit", submit); dialog.removeEventListener("close", close); dialog.close(); resolve(result); };
      const submit = event => { event.preventDefault(); if (value !== null && !input.value.trim()) return; finish(value === null ? true : input.value.trim()); };
      const close = () => finish(null);
      $("edit-form").addEventListener("submit", submit); dialog.addEventListener("close", close, { once: true }); dialog.showModal();
      if (value !== null) { input.focus(); input.select(); }
    });
  }
  async function destination() {
    const origin = state.listing;
    let current = origin.id, path = state.trail.slice(1), cursors = [undefined], page = 0;
    if (!path.length) path = [{ id: current, name: origin.name }];
    for (;;) {
      const listing = await api({ op: "list", id: current, ...(cursors[page] ? { cursor: cursors[page] } : {}) });
      if (listing.area !== origin.area) throw new Error("只能在同一区域内移动。");
      const dialog = $("editor"), holder = el("div", "destination");
      $("edit-title").textContent = "移动到"; $("edit-note").textContent = listing.name;
      $("edit-input").hidden = true; $("edit-input").required = false; $("input-label").hidden = true; $("edit-confirm").textContent = "移到这里";
      const choice = await new Promise(resolve => {
        let settled = false;
        const finish = value => { if (settled) return; settled = true; dialog.removeEventListener("close", close); $("edit-form").removeEventListener("submit", submit); holder.remove(); dialog.close(); resolve(value); };
        const close = () => finish(null), submit = event => { event.preventDefault(); finish({ target: current }); };
        if (path.length > 1) holder.append(button("↑ 上级目录", () => finish({ up: true })));
        for (const item of listing.items.filter(item => item.kind === "dir" && allowed(item, "open"))) holder.append(button(item.name, () => finish({ child: item })));
        if (page) holder.append(button("上一页", () => finish({ page: page - 1 })));
        if (listing.next) holder.append(button("下一页", () => { cursors[page + 1] = listing.next; finish({ page: page + 1 }); }));
        $("edit-note").after(holder); dialog.addEventListener("close", close, { once: true }); $("edit-form").addEventListener("submit", submit); dialog.showModal();
      });
      if (!choice || choice.target) return choice?.target;
      if (choice.page !== undefined) { page = choice.page; continue; }
      page = 0; cursors = [undefined];
      if (choice.up) { path.pop(); current = path[path.length - 1].id; }
      else { current = choice.child.id; path.push({ id: current, name: choice.child.name }); }
    }
  }
  async function edit(action, items) {
    const directory = state.listing; let name, parent;
    if (action === "move") { parent = await destination(); if (!parent) return; }
    else if (action === "trash") { if (!await prompt("移到回收站？", `将回收所选的 ${items.length} 项。`, null, "回收")) return; }
    else { name = await prompt(action === "mkdir" ? "新建文件夹" : "重新命名", "", action === "mkdir" ? "" : items[0].name); if (!name) return; }
    const result = await api({ op: "edit", request: uuid(), action, ids: items.map(item => item.id),
      ...(parent || action === "mkdir" ? { parent: parent || directory.id } : {}), ...(name ? { name } : {}) });
    message(result.message || "已完成"); if (state.listing.id === directory.id) await load(directory.id);
  }
  // File handles and compact descriptors stay out of the DOM; only group summaries are rendered.
  function descriptor(file, path = file.name) { return { path, size: file.size, file }; }
  function stripOuter(entries) {
    const name = entries[0].path.split("/")[0];
    return { name, directory: true, files: entries.map(entry => ({ ...entry, path: entry.path.slice(name.length + 1) })).filter(entry => entry.path) };
  }
  async function picked(files, folder, bundle, listing = state.listing) {
    if (!allowed(listing, "upload")) throw new Error("此目录不允许上传。");
    if (files.length > MAX_FILES) throw new Error(`一次最多处理 ${MAX_FILES.toLocaleString()} 项，请拆分目录。`);
    const entries = [];
    for (let index = 0; index < files.length; index++) {
      const file = files[index]; entries.push(descriptor(file, folder ? file.webkitRelativePath : file.name));
      if (index % 64 === 63) await pause(0);
    }
    if (!entries.length) return;
    let groups;
    if (bundle) {
      const name = await prompt("分卷放入同一个文件夹", "选中同组全部分卷；文件完整传入后再在掌机导入。", "分卷文件");
      if (!name) return; groups = [{ name, directory: true, files: entries }];
    } else if (folder) groups = [stripOuter(entries)];
    else groups = entries.map(entry => ({ name: entry.path, directory: false, files: [entry] }));
    enqueue(groups, listing);
  }
  function enqueue(groups, listing) {
    const retained = state.jobs.filter(job => !terminal(job));
    if (retained.length + groups.length > MAX_GROUPS || retained.reduce((n, job) => n + job.files.length, 0) + groups.reduce((n, group) => n + group.files.length, 0) > MAX_FILES)
      throw new Error("等待中的文件过多，请等待当前队列完成或分批选择。");
    const prepared = groups.map(group => {
      const size = group.files.reduce((n, entry) => n + entry.size, 0);
      if (!Number.isSafeInteger(size)) throw new Error("这组文件过大，请拆分后上传。");
      if (group.files.length >= 16384) message("此目录超过普通移动或回收的条目上限。导入时请选择复制，或先分目录处理。", true);
      return { ...group, bytes: size, parent: listing.id, parentName: listing.name, request: uuid(), group: null,
        manifestOffset: 0, state: "queued", received: 0, completed: 0, sent: new Map(), controller: null,
        note: "等待上传", cancelling: false, cancelRequested: false };
    });
    state.jobs = [...retained, ...state.jobs.filter(terminal).slice(-8), ...prepared];
    showQueue(true); renderQueue(); runQueue();
  }
  async function dropped(transfer, listing) {
    if (!allowed(listing, "upload")) throw new Error("此目录不允许上传。");
    const items = Array.from(transfer.items || []), groups = []; let total = 0;
    const roots = items.map(item => item.webkitGetAsEntry?.()).filter(Boolean);
    if (!roots.length) return picked(Array.from(transfer.files), false, false, listing);
    if (listing.area !== "inbox" && roots.some(root => root.isDirectory)) throw new Error("此区域只接收单个文件，请选择文件上传。");
    for (const root of roots) {
      const entries = [], pending = [{ entry: root, path: root.name, depth: 0 }];
      while (pending.length) {
        const { entry, path, depth } = pending.pop();
        if (++total > MAX_FILES || depth > 64) throw new Error("目录条目或深度达到上限，请拆分后上传。");
        if (entry.isFile) { const file = await new Promise((resolve, reject) => entry.file(resolve, reject)); entries.push(descriptor(file, path)); }
        else {
          entries.push({ path, size: 0, directory: true }); const reader = entry.createReader();
          for (;;) {
            const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject)); if (!batch.length) break;
            if (pending.length + entries.length + batch.length > MAX_FILES) throw new Error("目录条目过多，请拆分后上传。");
            for (const child of batch) pending.push({ entry: child, path: `${path}/${child.name}`, depth: depth + 1 }); await pause(0);
          }
        }
        if (total % 64 === 0) await pause(0);
      }
      groups.push(root.isDirectory ? stripOuter(entries) : { name: root.name, directory: false, files: entries });
    }
    enqueue(groups, listing);
  }
  function beginPayload(job) {
    return { op: "begin", request: job.request, parent: job.parent, name: job.name,
      directory: job.directory, count: job.files.length, bytes: job.bytes };
  }
  function sendFile(ticket, entry, job, index) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest(); let stall;
      const abort = () => xhr.abort(), touch = () => { clearTimeout(stall); stall = setTimeout(() => xhr.abort(), 90000); };
      const signal = job.controller.signal;
      const clean = () => { clearTimeout(stall); signal.removeEventListener("abort", abort); job.sent.delete(index); };
      xhr.open("PUT", endpoint("put", ticket)); xhr.setRequestHeader("Content-Type", "application/octet-stream");
      xhr.upload.addEventListener("progress", event => { job.sent.set(index, event.loaded); touch(); scheduleQueue(); });
      xhr.addEventListener("load", () => {
        clean(); let result; try { result = JSON.parse(xhr.responseText); } catch { result = {}; }
        if (xhr.status >= 200 && xhr.status < 300) resolve(result); else reject(new Error(result.error || "文件上传未确认。"));
      });
      xhr.addEventListener("error", () => { clean(); reject(new Error("传输中断。")); });
      xhr.addEventListener("abort", () => { clean(); reject(new Error(job.cancelling ? "已请求取消" : "传输停滞，请重试。")); });
      signal.addEventListener("abort", abort, { once: true });
      if (signal.aborted) { clean(); reject(new Error("已取消")); return; }
      touch(); xhr.send(entry.file);
    });
  }
  function updateJob(job, status) {
    if (!status || typeof status.state !== "string") throw new Error("传输状态不完整，请重试查询。");
    job.received = Math.max(job.received, Number(status.received) || 0);
    job.completed = Math.max(job.completed, Number(status.completed) || 0);
    if (status.message) job.note = status.message;
    if (["done", "cancelled", "failed"].includes(status.state)) job.state = status.state;
    if (status.state === "publishing") { job.state = "publishing"; job.note = status.message || "正在发布，等待设备确认"; }
    scheduleQueue(); return status;
  }
  async function processJob(job) {
    job.controller = new AbortController(); const signal = job.controller.signal;
    job.state = "listing"; job.note = "登记文件清单"; renderQueue();
    if (!job.group) { job.beginSent = true; job.group = (await api(beginPayload(job), signal, true)).group; }
    const previous = updateJob(job, await api({ op: "status", group: job.group }, signal, true));
    if (previous.state === "done" || previous.state === "cancelled") return;
    if (previous.state === "failed") throw new Error(previous.message || "这组文件已失败，请取消后重新上传。");
    if (previous.state === "listing") {
      for (let offset = job.manifestOffset; offset < job.files.length; offset += 64) {
        const files = job.files.slice(offset, offset + 64).map(({ path, size, directory, target }) =>
          ({ path, size, ...(directory ? { directory: true } : {}), ...(target ? { target } : {}) }));
        await api({ op: "manifest", group: job.group, offset, files }, signal, true);
        job.manifestOffset = offset + files.length; await pause(0);
      }
      updateJob(job, await api({ op: "seal", group: job.group }, signal, true));
    }
    if (job.state !== "publishing") {
      if (terminal(job)) return;
      if (job.state === "failed") throw new Error(job.note || "清单未通过核对");
      job.state = "uploading"; job.note = "正在传输"; let next = 0, failure;
      const worker = async () => {
        while (next < job.files.length && !failure && !signal.aborted) {
          const index = next++, entry = job.files[index]; if (entry.directory) continue;
          try {
            const slot = await api({ op: "slot", group: job.group, index }, signal, true); if (slot.done) continue;
            try { updateJob(job, await sendFile(slot.ticket, entry, job, index)); }
            catch (error) {
              if (signal.aborted) throw error;
              // Reconcile an uncertain PUT before another attempt can send its body.
              const receipt = await api({ op: "slot", group: job.group, index }, signal, true);
              if (!receipt.done) throw error;
            }
            if (job.state === "failed" || job.state === "cancelled") throw new Error(job.note || "上传已结束");
          } catch (error) { failure = error; }
        }
      };
      await Promise.all([worker(), worker()]);
      if (failure) throw failure;
      if (signal.aborted) throw new DOMException("已取消", "AbortError");
      updateJob(job, await api({ op: "finish", group: job.group }, signal, true));
    }
    let polls = 0;
    while (!["done", "cancelled", "failed"].includes(job.state)) {
      job.note = "等待设备确认发布"; scheduleQueue(); await pause(Math.min(1200 + polls++ * 200, 5000));
      updateJob(job, await api({ op: "status", group: job.group }, signal, true));
      if (polls >= 120) throw new Error("发布仍未确认。可以稍后重试查询，不会再次传送已收妥文件。");
    }
    if (job.state === "failed") throw new Error(job.note || "发布失败");
  }
  async function runQueue() {
    if (state.running) return; state.running = true;
    try {
      for (;;) {
        const job = state.jobs.find(candidate => candidate.state === "queued"); if (!job) break;
        try {
          if (job.cancelRequested) await cancelJob(job); else await processJob(job);
          if (job.state === "done") { job.note = job.restore ? "待恢复 · 请在掌机确认" : "已完成 · 设备已确认"; job.files = []; if (state.listing?.id === job.parent) await load(job.parent); }
          if (job.state === "cancelled") job.files = [];
        } catch (error) { if (!job.cancelling && !terminal(job)) { job.state = "interrupted"; job.note = error.message; } }
        finally {
          job.controller = null; job.sent.clear();
          state.jobs = [...state.jobs.filter(candidate => !terminal(candidate)), ...state.jobs.filter(terminal).slice(-8)];
          renderQueue();
        }
      }
    } finally { state.running = false; renderQueue(); }
  }
  async function cancelJob(job) {
    if (job.cancelling || terminal(job)) return;
    job.cancelRequested = true; job.cancelling = true; job.controller?.abort(); job.note = "正在取消并核对结果"; renderQueue();
    try {
      // Reuse the begin request identity if its response was lost; never leave an unknown group behind.
      if (!job.group && job.beginSent) job.group = (await api(beginPayload(job))).group;
      if (job.group) {
        const status = updateJob(job, await api({ op: "cancel", group: job.group }));
        if (!["done", "cancelled", "failed"].includes(status.state)) { job.state = "interrupted"; job.note = "取消尚未确认，请重试查询。"; }
        else { job.state = status.state === "done" ? "done" : "cancelled"; job.note = status.state === "done" ? "已发布，保留完成结果" : "已取消"; job.files = []; }
      } else { job.state = "cancelled"; job.note = "已取消"; job.files = []; }
    } catch (error) { job.state = "interrupted"; job.note = `取消结果待核对：${error.message}`; }
    finally { job.cancelling = false; renderQueue(); }
  }
  let queueFrame = false;
  function scheduleQueue() {
    if (queueFrame) return; queueFrame = true; setTimeout(() => { queueFrame = false; renderQueue(); }, 150);
  }
  function renderQueue() {
    const active = state.jobs.filter(job => !terminal(job)); $("queue-count").textContent = String(active.length);
    const list = $("queue-list"); list.replaceChildren();
    const shown = [...active, ...state.jobs.filter(terminal).slice(-8).reverse()].slice(0, 24);
    if (!shown.length) list.append(el("p", "muted", "还没有传输任务。"));
    for (const job of shown) {
      const row = el("article", "transfer"); row.append(el("strong", "", job.name), el("p", "", `到 ${job.parentName} · ${bytes(job.bytes)}`));
      const progress = document.createElement("progress"); progress.max = Math.max(job.bytes, 1);
      progress.value = job.state === "done" ? progress.max : Math.min(job.bytes, job.received + [...job.sent.values()].reduce((a, b) => a + b, 0));
      progress.setAttribute("aria-label", `${job.name} 上传进度`); row.append(progress, el("p", "", job.note));
      if (job.state === "interrupted") row.append(button("重试 / 查询", () => { if (job.controller || job.cancelling) return; job.state = "queued"; job.note = "等待核对"; renderQueue(); runQueue(); }));
      if (!terminal(job)) { const cancel = button("取消", () => cancelJob(job)); cancel.disabled = job.cancelling; row.append(cancel); }
      list.append(row);
    }
    if (active.length > 24) list.append(el("p", "muted", `另有 ${active.length - 24} 组等待；按加入顺序处理。`));
  }
  $("refresh").addEventListener("click", () => load());
  $("queue-toggle").addEventListener("click", () => showQueue($("transfers").hidden));
  $("queue-close").addEventListener("click", () => showQueue(false));
  $("clear-complete").addEventListener("click", () => { state.jobs = state.jobs.filter(job => !terminal(job)); renderQueue(); });
  $("deselect").addEventListener("click", () => { resetSelection(); renderItems(); });
  $("edit-cancel").addEventListener("click", () => $("editor").close());
  $("viewer-close").addEventListener("click", () => $("viewer").close());
  $("next").addEventListener("click", () => {
    if ((state.localPage + 1) * PAGE_ROWS < state.listing.items.length) { state.localPage++; renderItems(); }
    else if (state.listing.next) { const page = state.page + 1; state.cursors[page] = state.listing.next; load(state.listing.id, { page, cursor: state.listing.next }); }
  });
  $("previous").addEventListener("click", () => {
    if (state.localPage > 0) { state.localPage--; renderItems(); }
    else if (state.page > 0) { const page = state.page - 1; load(state.listing.id, { page, cursor: state.cursors[page] }); }
  });
  for (const [id, folder] of [["file-input", false], ["folder-input", true]]) $(id).addEventListener("change", async event => {
    const input = event.target, bundle = input.dataset.bundle === "true", files = Array.from(input.files), listing = state.listing;
    delete input.dataset.bundle; input.value = "";
    try { await picked(files, folder, bundle, listing); } catch (error) { message(error.message); }
  });
  $("file-input").addEventListener("cancel", () => { delete $("file-input").dataset.bundle; });
  function validateReplacement(items) {
    if (!items.length || items.length > MAX_REPLACEMENTS) throw new Error("每次最多回传 64 个已有文件，请缩小选择范围后重试。");
    if (items.some(item => item.kind === "dir" || !allowed(item, "replace")) || new Set(items.map(item => item.id)).size !== items.length)
      throw new Error("只能替换当前允许回传的已有文件，请刷新后重新选择。");
    if (items.length > 1 && new Set(items.map(item => item.name)).size !== items.length)
      throw new Error("所选文件有重名，请逐项回传；成组文件请保持完整。");
  }
  function replacementEntries(files, items) {
    validateReplacement(items);
    if (files.length !== items.length) throw new Error("请选择与待回传清单数量一致的文件。");
    const matched = new Set();
    return files.map(file => {
      const item = items.length === 1 ? items[0] : items.find(candidate => candidate.name === file.name);
      if (!item || matched.has(item.id)) throw new Error("文件名与所选存档不一致，请重新选择完整文件组。");
      matched.add(item.id);
      return { ...descriptor(file, item.name), target: item.id };
    });
  }
  function chooseReplacement(items, parent) {
    validateReplacement(items);
    state.replacement = { items, parent };
    $("replacement-input").multiple = items.length > 1;
    $("replacement-input").click();
  }
  $("replacement-input").addEventListener("change", event => {
    const files = Array.from(event.target.files), replacement = state.replacement;
    event.target.value = ""; state.replacement = null;
    if (!files.length || !replacement) return;
    try {
      const items = replacement.items;
      const entries = replacementEntries(files, items);
      enqueue([{ name: items.length === 1 ? items[0].name : "存档回传", directory: false, restore: true, files: entries }],
        { id: replacement.parent, name: "存档 · 待恢复" });
    } catch (error) { message(error.message); }
  });
  let dragging = 0;
  document.addEventListener("dragover", event => { if ([...(event.dataTransfer?.types || [])].includes("Files")) event.preventDefault(); });
  document.addEventListener("drop", event => event.preventDefault());
  $("drop-zone").addEventListener("dragenter", event => { event.preventDefault(); dragging++; if (allowed(state.listing, "upload")) $("drop-zone").classList.add("drag"); });
  $("drop-zone").addEventListener("dragleave", () => { if (--dragging <= 0) { dragging = 0; $("drop-zone").classList.remove("drag"); } });
  $("drop-zone").addEventListener("drop", async event => {
    event.preventDefault(); dragging = 0; $("drop-zone").classList.remove("drag"); const listing = state.listing;
    try { await dropped(event.dataTransfer, listing); } catch (error) { message(error.message); }
  });
  renderQueue(); load("root");
})();
