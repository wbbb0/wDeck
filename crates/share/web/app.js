"use strict";
(() => {
  // Resolve every operation against the script delivered with this page, even
  // when the address bar contains only the permanent root.
  const prefix = document.currentScript.getAttribute("src").replace(/app\.js$/, "");
  const $ = id => document.getElementById(id);
  const MAX_FILES = 150000, MAX_GROUPS = 2048, QUEUE_ROWS = 24, MAX_SELECTION = 256, MAX_REPLACEMENTS = 64, PAGE_ROWS = 120;
  const state = { listing: null, trail: [], cursors: [undefined], page: 0, localPage: 0,
    selected: new Map(), jobs: [], queuePage: 0, running: false, closed: false, loading: null, replacement: null };
  const labels = { root: "文件空间", inbox: "导入区", media: "媒体", games: "游戏", saves: "存档", selection: "选中的媒体" };
  const icons = { dir: "▰", file: "↧", image: "▧", video: "▷" };
  function pause(ms, signal) {
    return new Promise(resolve => {
      const timer = setTimeout(done, ms);
      function done() {
        clearTimeout(timer); signal?.removeEventListener("abort", done); resolve();
      }
      if (signal?.aborted) done(); else signal?.addEventListener("abort", done, { once: true });
    });
  }
  const allowed = (object, action) => object?.actions?.includes(action) === true;
  const archived = job => job.state === "done" || job.state === "cancelled";
  const terminal = job => archived(job) || job.state === "failed";
  const uncertain = job => job.state === "interrupted" && (job.finishSent || job.cancelRequested);
  function endpoint(kind, id) {
    if (typeof id !== "string" || !/^[A-Za-z0-9_-]+$/.test(id)) throw new Error("文件标识已失效，请刷新目录。");
    return `${prefix}${kind}/${id}`;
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
    if (state.expired && text !== expiredMessage) return;
    clearTimeout(messageTimer); $("message").textContent = text; $("message").hidden = false;
    if (!persistent) messageTimer = setTimeout(() => { $("message").hidden = true; }, 6500);
  }
  const expiredMessage = "本次共享已结束，请刷新网页进入新的共享。";
  function checkRound(status) {
    if (status !== 410 || state.expired) return;
    state.expired = true;
    closePage();
    message(expiredMessage, true);
  }
  async function api(payload, signal, wait = false) {
    let backoff = 700, attempts = 0;
    for (;;) {
      if (state.expired) throw new Error(expiredMessage);
      if (signal?.aborted) throw new DOMException("操作已取消", "AbortError");
      const controller = new AbortController(), abort = () => controller.abort();
      signal?.addEventListener("abort", abort, { once: true });
      const timeout = setTimeout(abort, 30000);
      try {
        const response = await fetch(prefix + "api", { method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload), cache: "no-store", credentials: "omit", redirect: "error", signal: controller.signal });
        checkRound(response.status);
        if (state.expired) throw new Error(expiredMessage);
        const data = await response.json().catch(() => ({}));
        // Only an explicit group receipt settles a rejected manifest. Check
        // it before deciding whether a busy request can be retried.
        if (payload.op === "manifest" && data?.receipt?.state === "failed") return data.receipt;
        if (response.status !== 429 || !wait || attempts++ >= 12) {
          if (!response.ok) {
            const error = new Error(data?.error || (response.status === 429 ? "设备正忙，请稍后重试。" : "服务已停止或文件发生变化，请在掌机重新打开。"));
            error.http = response.status; error.op = payload.op; throw error;
          }
          return data;
        }
      } catch (error) {
        if (signal?.aborted) throw new DOMException("操作已取消", "AbortError");
        if (error.name === "AbortError" || error instanceof TypeError) throw new Error("连接中断或响应超时。请确认掌机页面仍然打开，再重试。");
        throw error;
      } finally { clearTimeout(timeout); signal?.removeEventListener("abort", abort); }
      await pause(backoff + Math.random() * 250, signal); backoff = Math.min(backoff * 1.5, 8000);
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
  function showQueue(open) {
    $("transfers").hidden = !open;
    $("queue-toggle").setAttribute("aria-expanded", String(open));
    if (open) renderQueue();
  }
  function resetSelection() { state.selected.clear(); renderSelection(); }
  async function load(id = state.listing?.id || "root", options = {}) {
    const previous = state.loading;
    previous?.controller.abort();
    const request = { id, controller: new AbortController(), changed: new Set() };
    // A superseding navigation may still fail and leave the old directory visible.
    const visible = state.listing?.id;
    if (visible !== id && previous?.changed.has(visible)) request.changed.add(visible);
    state.loading = request;
    $("items").setAttribute("aria-busy", "true"); $("refresh").disabled = true;
    try {
      const listing = await api({ op: "list", id, ...(options.cursor ? { cursor: options.cursor } : {}) }, request.controller.signal);
      if (state.loading !== request || request.controller.signal.aborted) return;
      if (!Array.isArray(listing.items) || !Array.isArray(listing.actions)) throw new Error("目录响应不完整，请重试。");
      if (options.trail) state.trail = options.trail;
      if (!state.trail.length || listing.area === "selection") state.trail = [{ id: listing.id, name: listing.name }];
      else state.trail[state.trail.length - 1] = { id: listing.id, name: listing.name };
      state.listing = listing; state.localPage = 0;
      if (options.page !== undefined) state.page = options.page; else { state.page = 0; state.cursors = [undefined]; }
      if (options.page === undefined) resetSelection();
      render();
    } catch (error) {
      if (state.loading === request && error.name !== "AbortError") {
        message(error.message);
        if (!state.listing) { $("title").textContent = "暂时无法连接"; $("empty").hidden = false;
          $("empty").replaceChildren(el("h2", "", "请在掌机打开远程文件管理"), el("p", "", "然后使用本次显示的地址重新访问。")); }
      }
    } finally {
      if (state.loading === request) {
        state.loading = null;
        $("items").setAttribute("aria-busy", "false"); $("refresh").disabled = false;
        if (!state.closed && !request.controller.signal.aborted && request.changed.has(state.listing?.id)) load();
      }
    }
  }
  function refreshAfterChange(id) {
    if (state.closed) return;
    // Only the current and incoming directories can remain visible. Coalesce
    // all changes to either one without interrupting the user's navigation.
    if (state.loading) {
      if (id === state.listing?.id || id === state.loading.id) state.loading.changed.add(id);
    } else if (id === state.listing?.id) return load(id);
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
    while (!state.expired && !thumbnailsPaused && thumbnailActive < 2 && thumbnailQueue.length) {
      const id = thumbnailQueue.shift(), entry = thumbnails.get(id);
      if (!entry || entry.url || entry.controller) continue;
      const controller = new AbortController(); entry.controller = controller; thumbnailActive++;
      const timeout = setTimeout(() => controller.abort(), 90000);
      (async () => {
        try {
          for (let attempt = 0; attempt < 8; attempt++) {
            if (state.expired || controller.signal.aborted) return;
            const response = await fetch(endpoint("thumb", id), { cache: "no-store", credentials: "omit", redirect: "error", signal: controller.signal });
            checkRound(response.status);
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
    message(result.message || "已完成"); await refreshAfterChange(directory.id);
  }
  // File handles and compact descriptors stay out of the DOM; only group summaries are rendered.
  function descriptor(file, path = file.name) { return { path, size: file.size, file }; }
  function stripOuter(entries) {
    const name = entries[0].path.split("/")[0];
    return { name, directory: true, files: entries.map(entry => ({ ...entry, path: entry.path.slice(name.length + 1) })).filter(entry => entry.path) };
  }
  // Keep the destination with its full path before yielding to a picker or a
  // directory reader. Navigation can replace the current listing meanwhile.
  function uploadTarget({ id, name, actions }) {
    return { id, name, actions, trail: state.trail.slice() };
  }
  async function picked(files, folder, bundle, target) {
    if (!allowed(target, "upload")) throw new Error("此目录不允许上传。");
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
    enqueue(groups, target);
  }
  function trimQueue() {
    const retained = state.jobs.filter(job => !archived(job));
    state.jobs = [...retained, ...state.jobs.filter(archived).slice(0, Math.min(8, MAX_GROUPS - retained.length))];
  }
  function enqueue(groups, { id, name, trail }) {
    const retained = state.jobs.filter(job => !archived(job));
    const files = list => list.reduce((n, group) => n + group.files.length, 0);
    if (retained.length + groups.length > MAX_GROUPS || files(retained) + files(groups) > MAX_FILES) {
      showQueue(true);
      throw new Error("队列已满，请移除不再需要的记录、等待上传完成或分批选择。");
    }
    const prepared = groups.map(group => {
      const size = group.files.reduce((n, entry) => n + entry.size, 0);
      if (!Number.isSafeInteger(size)) throw new Error("这组文件过大，请拆分后上传。");
      if (group.files.length >= 16384) message("此目录超过普通移动或回收的条目上限。导入时请选择复制，或先分目录处理。", true);
      return { ...group, trail, bytes: size, parent: id, parentName: name, request: uuid(), group: null,
        manifestOffset: 0, state: "queued", received: 0, completed: 0, sent: new Map(), controller: null,
        note: "等待上传", cancelRequested: false };
    });
    state.jobs.push(...prepared); trimQueue();
    showQueue(true); runQueue();
  }
  async function dropped(transfer, listing) {
    if (!allowed(listing, "upload")) throw new Error("此目录不允许上传。");
    const target = uploadTarget(listing), items = Array.from(transfer.items || []), groups = []; let total = 0;
    const roots = items.map(item => item.webkitGetAsEntry?.()).filter(Boolean);
    if (!roots.length) return picked(Array.from(transfer.files), false, false, target);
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
    enqueue(groups, target);
  }
  function beginPayload(job) {
    return { op: "begin", request: job.request, parent: job.parent, name: job.name,
      directory: job.directory, count: job.count, bytes: job.bytes };
  }
  const current = (job, controller) => job.controller === controller && !controller.signal.aborted && !terminal(job);
  function releaseFiles(job) {
    job.files = []; job.sent.clear();
  }
  function sendFile(ticket, entry, job, index, controller) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest(), signal = controller.signal;
      let stall, settled = false;
      const abort = () => xhr.abort(), touch = () => { clearTimeout(stall); stall = setTimeout(abort, 90000); };
      const progress = event => {
        if (settled || !current(job, controller)) return;
        job.sent.set(index, event.loaded); touch(); scheduleQueue();
      };
      const clean = () => {
        settled = true; clearTimeout(stall); signal.removeEventListener("abort", abort);
        xhr.upload.removeEventListener("progress", progress);
        if (job.controller === controller) job.sent.delete(index);
      };
      xhr.open("PUT", endpoint("put", ticket)); xhr.setRequestHeader("Content-Type", "application/octet-stream");
      xhr.upload.addEventListener("progress", progress);
      xhr.addEventListener("load", () => {
        clean(); let result; try { result = JSON.parse(xhr.responseText); } catch { result = {}; }
        checkRound(xhr.status);
        if (xhr.status >= 200 && xhr.status < 300) resolve(result); else reject(new Error(result.error || "文件上传未确认。"));
      });
      xhr.addEventListener("error", () => { clean(); reject(new Error("传输中断。")); });
      xhr.addEventListener("abort", () => { clean(); reject(new Error("传输停滞，请重试。")); });
      signal.addEventListener("abort", abort, { once: true });
      if (signal.aborted) { clean(); reject(new DOMException("已中止", "AbortError")); return; }
      touch();
      try { xhr.send(entry.file); } catch (error) { clean(); reject(error); }
    });
  }
  // Only the current attempt can settle a group. Cancellation is an intent,
  // not evidence that the device rolled back publication.
  function updateJob(job, status, controller, reason) {
    if (!current(job, controller)) return;
    if (!["listing", "ready", "publishing", "done", "cancelled", "failed"].includes(status?.state))
      throw new Error("传输状态不完整，请重试查询。");
    job.received = Math.max(job.received, Number(status.received) || 0);
    job.completed = Math.max(job.completed, Number(status.completed) || 0);
    if (terminal(status)) {
      job.state = status.state;
      if (job.state === "failed") job.note = status.message || reason || "上传失败，请查看目标。";
      else if (job.state === "cancelled") job.note = "已取消";
      else job.note = job.restore ? "待恢复 · 请在掌机确认" : job.cancelRequested ? "已发布，保留完成结果" : "已完成 · 设备已确认";
      releaseFiles(job);
      controller.abort();
    } else if (status.state === "publishing") {
      job.finishSent = true; releaseFiles(job);
      job.state = "publishing"; job.note = status.message || "正在发布，等待设备确认";
    }
    scheduleQueue();
    return status.state;
  }
  async function processJob(job, controller = new AbortController(), cancelNow = false) {
    if (terminal(job)) return;
    job.controller = controller;
    const live = () => current(job, controller);
    const merge = (status, reason) => updateJob(job, status, controller, reason);
    const request = async (op, fields = {}) => {
      const data = await api({ op, group: job.group, ...fields }, controller.signal, true);
      if (!live()) throw new DOMException("已中止", "AbortError");
      return data;
    };
    job.count ??= job.files.length;
    if (job.cancelRequested) {
      releaseFiles(job);
      if (!job.group && !job.beginSent) { merge({ state: "cancelled" }); return; }
    }
    job.state = job.cancelRequested ? "cancelling" : job.finishSent ? "publishing" : "listing";
    job.note = job.cancelRequested ? "正在核对取消结果" : job.finishSent ? "正在核对发布结果" : "登记文件清单";
    renderQueue();
    if (!job.group) {
      job.beginSent = true;
      const started = await api(beginPayload(job), controller.signal, true);
      if (!live()) return;
      if (!started?.group) throw new Error("设备未返回上传组，请重试查询。");
      job.group = started.group;
    }
    const poll = async () => {
      for (let i = 0; live() && i < 120; i++) {
        await pause(Math.min(1200 + i * 200, 5000), controller.signal);
        if (!live()) return;
        if (merge(await request("status")) !== "publishing") break;
      }
      if (live()) throw new Error("设备尚未确认结果，请稍后查询。");
    };
    async function upload() {
      job.state = "uploading"; job.note = "正在传输"; renderQueue();
      let next = 0, failure;
      const worker = async () => {
        while (live() && next < job.files.length && !failure) {
          const index = next++, entry = job.files[index]; if (entry.directory) continue;
          try {
            const slot = await request("slot", { index });
            if (slot.done || !live() || job.finishSent) continue;
            try { merge(await sendFile(slot.ticket, entry, job, index, controller)); }
            catch (error) {
              if (!live()) return;
              // Only the original slot can prove that an uncertain PUT landed.
              const receipt = await request("slot", { index });
              if (!receipt.done) throw error;
            }
          } catch (error) { failure = error; }
        }
      };
      await Promise.all([worker(), worker()]);
      if (failure) throw failure;
    }
    let phase = cancelNow ? null : merge(await request("status"));
    if (!live()) return;
    if (phase === "publishing") return poll();
    try {
      if (job.cancelRequested) {
        phase = merge(await request("cancel"));
      } else {
        if (phase === "listing") {
          if (job.finishSent) throw new Error("清单状态已变化，请核对目标。");
          for (let offset = job.manifestOffset; offset < job.files.length && live(); offset += 64) {
            const files = job.files.slice(offset, offset + 64).map(({ path, size, directory, target }) =>
              ({ path, size, ...(directory ? { directory: true } : {}), ...(target ? { target } : {}) }));
            const receipt = await request("manifest", { offset, files });
            if (receipt?.state) phase = merge(receipt);
            if (phase !== "listing") break;
            job.manifestOffset = offset + files.length; await pause(0);
          }
          if (!live()) return;
          if (phase === "listing") phase = merge(await request("seal"));
        }
        if (live() && phase === "ready") {
          if (!job.finishSent) {
            await upload();
            if (!live()) return;
            if (job.finishSent) return poll();
          }
          // Every slot has been acknowledged. A retry can only query or finish.
          job.finishSent = true; releaseFiles(job);
          job.state = "publishing"; job.note = "等待设备确认发布"; renderQueue();
          phase = merge(await request("finish"));
        }
      }
    } catch (error) {
      if (!live()) return;
      // A dropped finish/cancel reply can mask a committed result.
      phase = merge(await request("status"), error.message);
      if (live() && phase !== "publishing") throw error;
    }
    if (live()) return poll();
  }
  async function attempt(job, cancelNow = false) {
    const controller = new AbortController();
    try {
      await processJob(job, controller, cancelNow);
    } catch (error) {
      if (!current(job, controller)) return;
      if (error.op === "begin" && [400, 409, 507].includes(error.http)) {
        updateJob(job, { state: "failed", message: error.message }, controller);
      } else {
        job.state = "interrupted";
        job.note = (job.cancelRequested ? "取消结果待核对：" : job.finishSent ? "发布结果待核对：" : "传输中断：") + error.message;
      }
    } finally {
      if (job.controller === controller) {
        job.controller = null; job.sent.clear(); trimQueue(); renderQueue();
        if (job.state === "done") await refreshAfterChange(job.parent);
      }
    }
  }
  async function runQueue() {
    if (state.running || state.closed) return; state.running = true;
    try {
      while (!state.closed) {
        const job = state.jobs.find(candidate => candidate.state === "queued"); if (!job) break;
        await attempt(job);
      }
    } finally { state.running = false; }
  }
  async function cancelJob(job) {
    if (job.cancelRequested || terminal(job) || state.closed) return;
    job.cancelRequested = true; job.controller?.abort();
    await attempt(job, true);
  }
  const cards = new Map();
  let queueFrame = false;
  function scheduleQueue() {
    if (queueFrame || $("transfers").hidden) return;
    queueFrame = true;
    setTimeout(() => {
      queueFrame = false;
      for (const [job, card] of cards) updateCard(job, card);
    }, 150);
  }
  function retry(job) {
    if (state.expired || job.state !== "interrupted" || job.controller || !state.jobs.includes(job)) return;
    job.state = "queued"; job.note = "等待核对"; renderQueue(); runQueue();
  }
  function removeRecord(job) {
    if (job.controller || !(job.state === "failed" || job.state === "interrupted")) return;
    releaseFiles(job);
    state.jobs = state.jobs.filter(other => other !== job); renderQueue();
  }
  function createCard(job) {
    const row = el("article", "transfer"), progress = el("progress"), note = el("p"), actions = el("div");
    progress.max = Math.max(job.bytes, 1); progress.setAttribute("aria-label", `${job.name} 上传进度`);
    row.append(el("strong", "", job.name), el("p", "", `到 ${job.parentName} · ${bytes(job.bytes)}`), progress, note, actions);
    return { row, progress, note, actions };
  }
  function updateCard(job, card) {
    const { progress, note, actions } = card;
    progress.value = job.state === "done" ? progress.max : Math.min(job.bytes, job.received + [...job.sent.values()].reduce((a, b) => a + b, 0));
    const text = job.state === "failed" ? `失败 · ${job.note}` : job.note;
    if (note.textContent !== text) note.textContent = text;
    // Keep the same cancel control (including keyboard focus) across phases.
    const mode = job.state === "interrupted" || terminal(job) ? job.state : job.cancelRequested ? "stopping" : "active";
    if (card.mode === mode) return;
    card.mode = mode;
    const controls = [];
    if (job.state === "interrupted")
      controls.push(button(uncertain(job) ? "查询结果" : "重试 / 查询", () => retry(job)));
    if (!terminal(job) && !job.cancelRequested) controls.push(button("取消", () => cancelJob(job)));
    if (job.state === "failed" || uncertain(job)) {
      controls.push(button("查看目标", () => {
        if (globalThis.getComputedStyle?.($("transfers")).position === "fixed") showQueue(false);
        return load(job.parent, { trail: job.trail?.slice() });
      }));
    }
    if (job.state === "failed" || job.state === "interrupted")
      controls.push(button("移除记录", () => removeRecord(job)));
    actions.replaceChildren(...controls);
  }
  function renderQueue() {
    const list = $("queue-list"), scroll = list.scrollTop, focus = document.activeElement;
    const counts = { running: 0, queued: 0, interrupted: 0, uncertain: 0, failed: 0, done: 0, cancelled: 0 };
    const active = [], others = [];
    for (const job of state.jobs) {
      const category = uncertain(job) ? "uncertain" : Object.hasOwn(counts, job.state) ? job.state : "running";
      counts[category]++;
      if (category !== "running") others.push(job);
      else if (job.cancelRequested) active.push(job);
      else active.unshift(job); // The single FIFO sender precedes cancellation checks.
    }
    $("queue-count").textContent = String(state.jobs.length - counts.done - counts.cancelled);
    const labels = { running: "进行中", queued: "等待", interrupted: "中断", uncertain: "待核对", failed: "失败", done: "完成", cancelled: "已取消" };
    $("queue-summary").textContent = Object.entries(counts).filter(([, count]) => count)
      .map(([key, count]) => `${labels[key]} ${count}`).join(" · ");
    // Leave at least one paged row even during a burst of cancel requests.
    others.unshift(...active.splice(QUEUE_ROWS - 1));
    const size = QUEUE_ROWS - active.length, pages = Math.max(1, Math.ceil(others.length / size));
    state.queuePage = Math.max(0, Math.min(state.queuePage, pages - 1));
    const first = state.queuePage * size;
    const shown = [...active, ...others.slice(first, first + size)];
    $("queue-pages").hidden = pages === 1;
    $("queue-previous").disabled = state.queuePage === 0;
    $("queue-next").disabled = state.queuePage + 1 === pages;
    $("queue-page").textContent = `${state.queuePage + 1} / ${pages}`;
    $("clear-complete").hidden = !counts.done && !counts.cancelled;
    for (const job of cards.keys()) if (!shown.includes(job)) cards.delete(job);
    const rows = shown.map(job => {
      if (!cards.has(job)) cards.set(job, createCard(job));
      const card = cards.get(job); updateCard(job, card);
      card.row.className = job === active[0] ? "transfer current" : "transfer";
      return card.row;
    });
    if (!rows.length) rows.push(el("p", "muted", "还没有传输任务。"));
    if (rows.length !== list.children.length || rows.some((row, i) => row !== list.children[i])) {
      list.replaceChildren(...rows);
      if (focus?.isConnected && document.activeElement !== focus) focus.focus({ preventScroll: true });
      list.scrollTop = scroll;
    }
  }
  for (const [id, delta] of [["queue-previous", -1], ["queue-next", 1]]) {
    $(id).addEventListener("click", () => {
      state.queuePage += delta; renderQueue(); $("queue-list").scrollTop = 0;
      if ($(id).disabled) $(delta > 0 ? "queue-previous" : "queue-next").focus();
    });
  }
  function closePage() {
    state.closed = true; state.loading?.controller.abort();
    for (const job of state.jobs) {
      if (terminal(job) || !job.controller) continue;
      job.controller.abort(); job.controller = null; job.sent.clear();
      job.state = "interrupted"; job.note = "连接已关闭，请重新核对结果。";
    }
  }
  globalThis.addEventListener?.("pagehide", closePage);
  globalThis.addEventListener?.("pageshow", event => {
    if (event.persisted && !state.expired) { state.closed = false; renderQueue(); runQueue(); }
  });
  $("refresh").addEventListener("click", () => load());
  $("queue-toggle").addEventListener("click", () => showQueue($("transfers").hidden));
  $("queue-close").addEventListener("click", () => showQueue(false));
  $("clear-complete").addEventListener("click", () => { state.jobs = state.jobs.filter(job => !archived(job)); renderQueue(); });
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
  for (const [id, folder] of [["file-input", false], ["folder-input", true]]) {
    const input = $(id);
    let target;
    const reset = () => { target = null; delete input.dataset.bundle; input.value = ""; };
    input.addEventListener("click", () => { target = uploadTarget(state.listing); });
    input.addEventListener("cancel", reset);
    input.addEventListener("change", async () => {
      const files = Array.from(input.files), bundle = input.dataset.bundle === "true";
      const destination = target || uploadTarget(state.listing);
      reset();
      try { await picked(files, folder, bundle, destination); } catch (error) { message(error.message); }
    });
  }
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
    state.replacement = { items, target: uploadTarget({ id: parent, name: "存档 · 待恢复" }) };
    $("replacement-input").multiple = items.length > 1;
    $("replacement-input").click();
  }
  $("replacement-input").addEventListener("cancel", () => { state.replacement = null; });
  $("replacement-input").addEventListener("change", event => {
    const files = Array.from(event.target.files), replacement = state.replacement;
    event.target.value = ""; state.replacement = null;
    if (!files.length || !replacement) return;
    try {
      const items = replacement.items;
      const entries = replacementEntries(files, items);
      enqueue([{ name: items.length === 1 ? items[0].name : "存档回传", directory: false, restore: true, files: entries }],
        replacement.target);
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
