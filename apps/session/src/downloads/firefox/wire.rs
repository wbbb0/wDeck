//! Only v3 ports may attest that Firefox blocked the original transfer.
use super::{
    session::Service,
    transport::{Event, Peer, MAX_PEERS},
};
use crate::{notices::DownloadAction, Core};
use anyhow::{ensure, Result};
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
}
pub(super) struct Connection {
    pub peer: Peer,
    pub profile: Uuid,
}
impl Service {
    pub fn broadcast(&self) {
        for c in self.peers.values() {
            if !c.peer.send(
                json!({"type":"config","lease":self.lease,"generation":c.peer.id(),
            "ready":self.ready && self.enabled()}),
            ) {
                c.peer.close();
            }
        }
    }
    fn detach(&mut self, port: Uuid) {
        if let Some(old) = self.peers.remove(&port) {
            old.peer.close();
            self.capture.disconnected(port);
            self.dirty = true;
        }
    }
    pub(super) fn connect(
        &mut self,
        db: &rusqlite::Connection,
        peer: Peer,
        hello: Value,
    ) -> Result<()> {
        self.dirty = true;
        let Ok(h) = serde_json::from_value::<Hello>(hello) else {
            self.mismatch = true;
            peer.close();
            return Ok(());
        };
        if h.kind != "hello" || h.version != 3 || h.profile.is_nil() || !self.enabled() {
            self.mismatch = h.version != 3;
            peer.close();
            return Ok(());
        }
        if let Some((&old, _)) = self.peers.iter().find(|(_, c)| c.profile == h.profile) {
            self.detach(old);
        }
        if self.peers.len() >= MAX_PEERS
            || !peer.send(json!({"type":"welcome","version":3,"generation":peer.id()}))
        {
            peer.close();
            return Ok(());
        }
        let id = peer.id();
        self.peers.insert(
            id,
            Connection {
                peer,
                profile: h.profile,
            },
        );
        self.mismatch = false;
        self.broadcast();
        if self.peers[&id].peer.is_open() {
            self.hide_hint(db)?;
        }
        Ok(())
    }
}
impl Core {
    pub(crate) fn firefox_event(
        &mut self,
        event: std::result::Result<Event, crossbeam_channel::RecvError>,
    ) -> Result<()> {
        match event {
            Ok(Event::Offer(request)) => return self.browser_request(request),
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
            Err(_) => self.browser_downloads.listener_lost(),
        }
        Ok(())
    }
    fn firefox_message(&mut self, id: Uuid, m: Value) -> Result<()> {
        let s = &mut self.browser_downloads.service;
        ensure!(s.enabled() && m["generation"] == id.to_string());
        ensure!(s.peers.get(&id).is_some_and(|c| c.peer.is_open()));
        self.capture_message(id, m)
    }
    pub(super) fn firefox_notice(&mut self) -> Result<()> {
        let s = &mut self.browser_downloads.service;
        let change = if let Some(first) = s.capture.intents.first() {
            let body = format!("有 {} 项待确认", s.capture.intents.len());
            let actions = vec![DownloadAction::Firefox(first.id)];
            if let Some(id) = &s.summary {
                self.notices.update_download_summary(id, body, actions)
            } else {
                let notice = self.notices.download("Firefox 下载", &body, actions);
                s.summary = Some(notice.id);
                true
            }
        } else {
            s.summary
                .take()
                .is_some_and(|id| self.notices.end_download_summary(&id))
        };
        if change {
            self.update_notices()?;
        }
        Ok(())
    }
}
