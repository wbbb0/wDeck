//! Explicit session generations prevent a stale port from driving a new profile.
use super::{
    model::{Action, TaskState},
    native::{Item, Key, Snapshot},
    now_ns,
    session::Service,
    transport::{Event, Peer},
    SECOND,
};
use crate::{
    notices::DownloadAction,
    pages::{self, download::Screen, View},
    Core,
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    profile: Uuid,
    epoch: Uuid,
    downloads: bool,
    capture: bool,
}
pub(super) struct Connection {
    pub peer: Peer,
    pub profile: Uuid,
    pub generation: u64,
    pub downloads: bool,
    pub capture: bool,
    pub snapshot: Snapshot,
}
pub(super) struct Pending {
    port: Uuid,
    id: Uuid,
    deadline: u64,
    action: Action,
    read: bool,
    entry: Option<u64>,
    epoch: u64,
}
impl Service {
    pub fn broadcast(&self) {
        let settings = &self.settings;
        for c in self.peers.values() {
            let show = settings.show && c.downloads && self.enabled();
            let mode = if self.enabled() && c.capture {
                ["off", "ask", "auto"]
                    .get(settings.mode)
                    .copied()
                    .unwrap_or("off")
            } else {
                "off"
            };
            let rules: Vec<_> = settings
                .rules
                .iter()
                .filter(|r| r.enabled && c.capture && self.enabled())
                .map(|r| &r.url)
                .collect();
            if !c.peer.send(json!({"type":"config","lease":self.lease,"generation":c.peer.id(),"show":show,"grant":settings.grant,
     "period": if show && self.visible{500}else{0},"mode":mode,"ready":self.ready && mode!="off","rules":rules})){c.peer.close();}
        }
    }
    fn detach(&mut self, port: Uuid) {
        if let Some(old) = self.peers.remove(&port) {
            old.peer.close();
            self.list.offline(old.profile);
            self.capture.disconnected(port);
            self.commands.retain(|_, v| v.port != port);
            self.dirty = true;
        }
    }
    pub(super) fn connect(
        &mut self,
        db: &rusqlite::Connection,
        peer: Peer,
        hello: Value,
    ) -> Result<()> {
        let id = peer.id();
        self.attach(peer, hello);
        if self.peers.get(&id).is_some_and(|c| c.peer.is_open()) {
            self.hide_hint(db)?;
        }
        Ok(())
    }
    fn attach(&mut self, peer: Peer, hello: Value) {
        let Ok(h) = serde_json::from_value::<Hello>(hello) else {
            self.mismatch = true;
            self.dirty = true;
            peer.close();
            return;
        };
        if h.kind != "hello"
            || h.version != 2
            || h.profile.is_nil()
            || h.epoch.is_nil()
            || !self.enabled()
        {
            self.mismatch = h.version != 2;
            self.dirty = true;
            peer.close();
            return;
        }
        if let Some((&old, _)) = self.peers.iter().find(|(_, c)| c.profile == h.profile) {
            self.detach(old);
        }
        if self.epochs.len() >= 8 && !self.epochs.contains_key(&h.profile) {
            let Some(old) = self
                .epochs
                .keys()
                .copied()
                .find(|p| !self.peers.values().any(|c| c.profile == *p))
            else {
                peer.close();
                return;
            };
            self.epochs.remove(&old);
            self.list.clear_profile(old);
        }
        if self.epochs.insert(h.profile, h.epoch) != Some(h.epoch) || !h.downloads {
            self.list.clear_profile(h.profile);
        }
        if !peer.send(json!({"type":"welcome","version":2,"generation":peer.id()})) {
            peer.close();
            return;
        }
        self.generation += 1;
        self.peers.insert(
            peer.id(),
            Connection {
                peer,
                generation: self.generation,
                profile: h.profile,
                downloads: h.downloads,
                capture: h.capture,
                snapshot: Snapshot::default(),
            },
        );
        self.mismatch = false;
        self.dirty = true;
        self.broadcast();
    }
    fn observe(&mut self, port: Uuid, kind: &str, mut value: Value) -> Result<()> {
        let c = self.peers.get_mut(&port).context("old connection")?;
        if !self.settings.show || !c.downloads || value["grant"] != self.settings.grant.to_string()
        {
            return Ok(());
        }
        let snap = &mut c.snapshot;
        let seq = value["seq"].as_u64().context("sequence")?;
        ensure!(seq == snap.seq + 1 || snap.seq == 0 && kind == "begin" && seq > 0);
        snap.seq = seq;
        let p = c.profile;
        match kind {
            "begin" => {
                ensure!(!snap.scanning);
                snap.scanning = true;
                snap.seen.clear();
                snap.batch.clear();
                snap.overflow = value["overflow"].as_bool().context("overflow")?;
            }
            "end" => {
                ensure!(snap.scanning);
                snap.scanning = false;
                snap.settled = true;
                snap.overflow |= value["overflow"].as_bool().context("overflow")?;
                if value["reconciled"].as_bool().unwrap_or(!snap.overflow) {
                    self.list.retain_profile(p, |key| snap.seen.contains(&key));
                }
                // Account for removals and terminal changes before admitting new active rows.
                snap.batch
                    .sort_by_key(|i| !matches!(i.state.as_str(), "complete" | "cancelled"));
                for item in snap.batch.drain(..) {
                    self.list.record(p, c.generation, item)?;
                }
                snap.seen.clear();
                self.dirty = true;
            }
            "item" => {
                ensure!(snap.scanning || snap.settled);
                let fields = value.as_object_mut().context("item")?;
                for k in ["type", "seq", "generation", "grant"] {
                    fields.remove(k);
                }
                let item: Item = serde_json::from_value(value)?;
                let (identity, _) = item.validate()?;
                if self
                    .settings
                    .hidden
                    .contains(&(p, self.epochs[&p], identity))
                {
                    return Ok(());
                }
                if snap.scanning {
                    ensure!(snap.seen.len() < 264 && snap.seen.insert(identity));
                    snap.batch.push(item);
                } else {
                    let key = self.list.record(p, c.generation, item)?;
                    self.dirty = true;
                    for cmd in self.commands.values_mut().filter(|m| m.port == port) {
                        if self.list.key(cmd.id) == Some((p, key)) {
                            cmd.read = true;
                        }
                    }
                }
            }
            "erase" => {
                ensure!(snap.settled && !snap.scanning);
                let key: Key = serde_json::from_value(value)?;
                self.list.erase(p, key);
                self.dirty = true;
            }
            _ => anyhow::bail!("unknown message"),
        }
        Ok(())
    }
    pub fn expire_commands(&mut self, now: u64) {
        self.commands.retain(|_, cmd| {
            if now < cmd.deadline {
                return true;
            }
            if let Some(t) = self.list.rows.iter_mut().find(|t| t.id == cmd.id) {
                t.pending = false;
                t.error = Some("操作未确认，请在 Firefox 核对".into());
                self.dirty = true;
            }
            false
        })
    }
}
impl Core {
    pub(crate) fn firefox_event(
        &mut self,
        event: std::result::Result<Event, crossbeam_channel::RecvError>,
    ) -> Result<()> {
        match event {
            Ok(Event::Offer(request)) => return self.browser_request(Ok(request)),
            Ok(Event::Connected { peer, hello }) => {
                if self
                    .browser_downloads
                    .service
                    .connect(&self.db, peer, hello)
                    .is_err()
                {
                    self.inform("未能保存 Firefox 扩展提示设置");
                }
            }
            Ok(Event::Disconnected { id }) => self.browser_downloads.service.detach(id),
            Ok(Event::Message { id, message }) => {
                if self.firefox_message(id, message).is_err() {
                    self.browser_downloads.service.detach(id);
                }
            }
            Err(_) => {
                self.browser_downloads.inbox.connections = crossbeam_channel::never();
                self.browser_downloads.service.stop();
            }
        }
        Ok(())
    }
    fn firefox_message(&mut self, id: Uuid, m: Value) -> Result<()> {
        let s = &mut self.browser_downloads.service;
        ensure!(s.enabled() && m["generation"] == id.to_string());
        ensure!(s.peers.get(&id).is_some_and(|c| c.peer.is_open()));
        let kind = m["type"].as_str().context("message")?.to_owned();
        match kind.as_str() {
            "result" => self.firefox_result(id, m),
            "reserve" | "commit" | "query" => self.capture_message(id, &kind, m),
            _ => s.observe(id, &kind, m),
        }
    }
    pub(super) fn browser_control(&mut self, a: Action) -> Result<()> {
        use Action::*;
        let (id, op) = match a {
            Pause(id) => (id, "pause"),
            Resume(id) => (id, "resume"),
            Cancel(id) => (id, "cancel"),
            Locate(id) => (id, "show"),
            Import(id) | Patch(id) => (id, "check"),
            Forget(id) => (id, "forget"),
            _ => anyhow::bail!("unsupported action"),
        };
        let s = &mut self.browser_downloads.service;
        let t = s.list.row(id).context("task")?;
        ensure!(s.enabled() && s.settings.show && !t.pending);
        if op == "forget" {
            ensure!(matches!(
                t.state,
                TaskState::Completed | TaskState::Cancelled
            ));
            let (p, key) = s.list.key(id).context("task")?;
            let mut next = s.settings.clone();
            if next.hidden.len() >= 264 {
                next.hidden.remove(0);
            }
            next.hidden.push((p, s.epochs[&p], key));
            s.save(&self.db, next)?;
            s.list.forget(id);
            s.dirty = true;
            return Ok(());
        }
        ensure!(
            !t.offline
                && match a {
                    Pause(_) => t.pause,
                    Resume(_) => t.resume,
                    Cancel(_) => t.cancel,
                    Locate(_) => t.locate,
                    Import(_) | Patch(_) =>
                        t.exists && !t.name.to_ascii_lowercase().ends_with(".part"),
                    _ => false,
                }
        );
        let (profile, key) = s.list.key(id).context("profile")?;
        let c = s
            .peers
            .values()
            .find(|c| c.profile == profile && c.generation == t.generation)
            .context("port")?;
        ensure!(c.downloads && c.snapshot.settled && !c.snapshot.scanning && s.commands.len() < 16);
        let command = Uuid::new_v4();
        let port = c.peer.id();
        ensure!(c.peer.send(json!({"type":"control","expires":crate::db::now()+4900,"generation":port,"grant":s.settings.grant,"id":key.id,"started":key.started,"command":command,"action":op})));
        s.commands.insert(
            command,
            Pending {
                port,
                id,
                deadline: now_ns() + 5 * SECOND,
                action: a,
                read: false,
                entry: self.pages.tool_entry(pages::DOWNLOADS),
                epoch: self.focus.epoch,
            },
        );
        let t = s.list.rows.iter_mut().find(|t| t.id == id).unwrap();
        t.pending = true;
        t.error = None;
        s.dirty = true;
        Ok(())
    }
    fn firefox_result(&mut self, port: Uuid, m: Value) -> Result<()> {
        let command: Uuid = serde_json::from_value(m["command"].clone())?;
        let s = &mut self.browser_downloads.service;
        if !s.commands.get(&command).is_some_and(|c| c.port == port) {
            return Ok(());
        }
        let cmd = s.commands.remove(&command).unwrap();
        let Some(t) = s.list.rows.iter_mut().find(|t| t.id == cmd.id) else {
            return Ok(());
        };
        t.pending = false;
        s.dirty = true;
        if !cmd.read || m["ok"] != true || now_ns() >= cmd.deadline {
            t.error = Some("操作未确认，请在 Firefox 核对".into());
            return Ok(());
        }
        if matches!(cmd.action, Action::Import(_) | Action::Patch(_))
            && t.exists
            && !t.offline
            && self.pages.tool_entry(pages::DOWNLOADS) == cmd.entry
            && self.focus.valid(cmd.epoch, pages::DOWNLOADS)
        {
            if let Some(View::Download(screen @ Screen::Firefox(id, g, r, _))) =
                self.pages.view(pages::DOWNLOADS)
            {
                if id == t.id && g == t.generation && r == t.revision {
                    let step = crate::file_requests::Step::BrowserFile {
                        screen,
                        patch: matches!(cmd.action, Action::Patch(_)),
                    };
                    self.request_file_pick(pages::DOWNLOADS, step, Default::default())?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn firefox_notice(&mut self) -> Result<()> {
        let s = &mut self.browser_downloads.service;
        let open = s
            .list
            .rows
            .iter()
            .filter(|t| !t.offline && t.state == TaskState::Running)
            .count();
        let pending = s.capture.intents.len();
        let change = if open + pending == 0 {
            s.summary
                .take()
                .is_some_and(|id| self.notices.end_download_summary(&id))
        } else {
            let body = if pending > 0 {
                format!("有 {pending} 项待确认，{open} 项由 Firefox 下载")
            } else {
                format!("Firefox 正在下载 {open} 项")
            };
            let target = s
                .capture
                .intents
                .first()
                .map(|i| i.id)
                .or_else(|| {
                    s.list
                        .rows
                        .iter()
                        .find(|t| !t.offline && t.state == TaskState::Running)
                        .map(|t| t.id)
                })
                .context("missing Firefox summary target")?;
            let actions = vec![DownloadAction::Firefox(target)];
            if let Some(id) = &s.summary {
                self.notices.update_download_summary(id, body, actions)
            } else {
                // Firefox already owns its native banner. Keep just a silent shelf entry.
                let notice = self.notices.download("Firefox 下载", &body, actions);
                s.summary = Some(notice.id);
                true
            }
        };
        if change {
            self.update_notices()?;
        }
        Ok(())
    }
}
