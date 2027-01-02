//! A reservation is volatile. Only the extension's confirmation after blocking
//! the original request can create a recoverable or runnable download.
use super::{model::Intent, now_ns, session::Service, Link};
use crate::{db, pages, Core};
use anyhow::{ensure, Context, Result};
use crossbeam_channel::Receiver;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use wdeck_storage::downloads::Destination;

mod input;

const LIMIT: usize = 16;

// Keep the legacy handoff table layout and clear details even if a previous
// version recovers or discards a confirmed download during rollback.
pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS firefox_handoff_details(
        id TEXT PRIMARY KEY NOT NULL, origin TEXT NOT NULL, name TEXT NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS firefox_handoff_resolved AFTER UPDATE OF result ON firefox_handoffs
    WHEN NEW.result!='pending' BEGIN DELETE FROM firefox_handoff_details WHERE id=OLD.id; END;
    CREATE TRIGGER IF NOT EXISTS firefox_handoff_deleted AFTER DELETE ON firefox_handoffs
    BEGIN DELETE FROM firefox_handoff_details WHERE id=OLD.id; END;",
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    lease: Uuid,
    expires: i64,
    origin: String,
    original: String,
    url: String,
    name: String,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    Reserve(Offer),
    Commit { lease: Uuid, expires: i64 },
    Abort { lease: Uuid, expires: i64 },
    Query {},
}

struct Ticket {
    port: Uuid,
    profile: Uuid,
    intent: Intent,
    url: String,
    until: u64,
    owner: String,
    entry: Option<u64>,
    directory: Option<Destination>,
}
struct Check {
    ticket: Option<Ticket>,
    rx: Receiver<Option<Destination>>,
}
struct Permit {
    ticket: Ticket,
    dest: Destination,
}
#[derive(Default)]
pub(super) struct Capture {
    pub intents: Vec<Intent>,
    #[cfg(test)]
    interrupt: Option<bool>,
    #[cfg(test)]
    drop_reply: bool,
    #[cfg(test)]
    reserved_count: u64,
    check: Option<Check>,
    permit: Option<Permit>,
}
fn status(db: &Connection, id: Uuid, profile: Uuid) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT CASE WHEN profile=?2 THEN result ELSE 'unknown' END
             FROM firefox_handoffs WHERE id=?1",
            params![id.to_string(), profile.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}
fn confirm(db: &Connection, t: &Ticket) -> Result<()> {
    let tx = db::try_write(db)?;
    tx.execute(
        "DELETE FROM firefox_handoffs WHERE result!='pending' AND rowid NOT IN
 (SELECT rowid FROM firefox_handoffs WHERE result!='pending' ORDER BY rowid DESC LIMIT 128)",
        [],
    )?;
    ensure!(
        tx.query_row(
            "SELECT count(*) FROM firefox_handoffs WHERE result='pending'",
            [],
            |r| r.get::<_, i64>(0)
        )? < LIMIT as i64
    );
    let id = t.intent.id.to_string();
    ensure!(
        tx.execute(
            "INSERT INTO firefox_handoffs(id,profile,url,result) VALUES(?1,?2,?3,'pending')",
            params![id, t.profile.to_string(), t.url],
        )? == 1
    );
    ensure!(
        tx.execute(
            "INSERT INTO firefox_handoff_details(id,origin,name) VALUES(?1,?2,?3)",
            params![id, t.intent.origin, t.intent.name],
        )? == 1
    );
    tx.commit()?;
    Ok(())
}
impl Capture {
    pub fn load(db: &Connection) -> Result<Self> {
        let mut out = Self::default();
        let mut q = db.prepare(
            "SELECT h.id,h.url,d.origin,d.name FROM firefox_handoffs h
             LEFT JOIN firefox_handoff_details d ON d.id=h.id
             WHERE h.result='pending' ORDER BY h.rowid DESC LIMIT ?1",
        )?;
        let mut r = q.query([LIMIT as i64])?;
        while let Some(row) = r.next()? {
            let id = row.get::<_, String>(0)?.parse()?;
            let link = Link::parse(&row.get::<_, String>(1)?)?;
            let origin = row.get::<_, Option<String>>(2)?.unwrap_or(link.site);
            let name = row.get::<_, Option<String>>(3)?.unwrap_or(link.name);
            out.intents.push(Intent { id, origin, name });
        }
        Ok(out)
    }
    fn revoke(&mut self, matches: impl Fn(&Ticket) -> bool) {
        if let Some(c) = &mut self.check {
            // Keep the receiver until the worker exits to bound concurrent checks.
            c.ticket.take_if(|t| matches(t));
        }
        self.permit.take_if(|p| matches(&p.ticket));
    }
    pub fn invalidate(&mut self) {
        self.revoke(|_| true);
    }
    pub fn disconnected(&mut self, port: Uuid) {
        self.revoke(|t| t.port == port);
    }
    fn expire(&mut self) {
        if self.check.is_some() || self.permit.is_some() {
            let now = now_ns();
            self.revoke(|t| t.until <= now);
        }
    }
}
impl Service {
    fn reply(&self, port: Uuid, value: Value) {
        if let Some(c) = self.peers.get(&port) {
            if !c.peer.send(value) {
                c.peer.close();
            }
        }
    }
    fn reserved(&self, p: Uuid, id: Uuid, ok: bool) {
        self.reply(
            p,
            json!({"type":"reserved","request":id,"generation":p,"ok":ok}),
        );
    }
}
impl Core {
    fn live_ticket(&self, t: &Ticket) -> bool {
        let s = &self.browser_downloads.service;
        now_ns() < t.until
            && s.enabled()
            && s.ready
            && self.capture_ready()
            && s.peers
                .get(&t.port)
                .is_some_and(|c| c.profile == t.profile && c.peer.is_open())
            && self.downloads.config.directory == t.directory
            && self.pages.management_task(pages::DOWNLOADS) == Some(t.owner.as_str())
            && self.pages.tool_entry(pages::DOWNLOADS) == t.entry
    }

    pub(super) fn capture_message(&mut self, port: Uuid, mut m: Value) -> Result<()> {
        let fields = m.as_object_mut().context("command")?;
        let id: Uuid = serde_json::from_value(fields.remove("request").context("request")?)?;
        ensure!(id.get_version_num() == 4);
        fields.remove("generation");
        let command: Command = serde_json::from_value(m)?;
        let s = &self.browser_downloads.service;
        let profile = s.peers.get(&port).context("port")?.profile;
        let valid = |lease: Uuid, expires: i64| {
            lease == s.lease
                && s.entry == self.pages.tool_entry(pages::DOWNLOADS)
                && (1..=4000).contains(&expires.saturating_sub(db::now()))
        };
        let mut outcome = status(&self.db, id, profile)?;
        match command {
            Command::Reserve(offer) => {
                let ok = outcome.is_none()
                    && valid(offer.lease, offer.expires)
                    && self.begin_reservation(port, profile, id, offer).is_ok();
                if !ok {
                    self.browser_downloads.service.reserved(port, id, false);
                }
                return Ok(());
            }
            Command::Abort { lease, expires } => {
                if valid(lease, expires) {
                    self.browser_downloads
                        .service
                        .capture
                        .revoke(|t| t.port == port && t.intent.id == id);
                }
                return Ok(());
            }
            Command::Commit { lease, expires } if outcome.is_none() && valid(lease, expires) => {
                let permit = self
                    .browser_downloads
                    .service
                    .capture
                    .permit
                    .take_if(|p| p.ticket.intent.id == id && p.ticket.port == port);
                if let Some(p) = permit.filter(|p| self.live_ticket(&p.ticket)) {
                    self.commit_capture(p)?;
                    #[cfg(test)]
                    if std::mem::take(&mut self.browser_downloads.service.capture.drop_reply) {
                        self.browser_downloads.service.peers[&port].peer.close();
                        return Ok(());
                    }
                    outcome = status(&self.db, id, profile)?;
                }
            }
            _ => (),
        }
        let result = outcome.as_deref().unwrap_or("unknown");
        self.browser_downloads.service.reply(
            port,
            json!({"type":"committed","request":id,"generation":port,
            "ok":matches!(result,"queued"|"pending"),"status":result}),
        );
        Ok(())
    }
    fn commit_capture(&mut self, p: Permit) -> Result<()> {
        let t = p.ticket;
        confirm(&self.db, &t)?;
        let id = t.intent.id;
        let s = &mut self.browser_downloads.service;
        s.dirty = true;
        // Until add_owned atomically consumes the receipt, even a failed
        // enqueue or process exit leaves a recoverable, confirmed intent.
        s.capture.intents.insert(0, t.intent);
        if !s.ask_location
            && self.downloads.duplicate(&t.url, &p.dest)?.is_none()
            && self.admit_task()
        {
            let name = &self.browser_downloads.service.capture.intents[0].name;
            if self
                .downloads
                .add_owned(&self.db, &t.url, name, p.dest, false, Some(id))
                .is_ok()
            {
                self.finish_intent(id);
                self.downloads.schedule(&self.db);
            }
        }
        Ok(())
    }
    fn begin_reservation(
        &mut self,
        port: Uuid,
        profile: Uuid,
        id: Uuid,
        offer: Offer,
    ) -> Result<()> {
        let Offer {
            origin,
            original,
            url,
            name,
            expires,
            ..
        } = offer;
        input::origin(&origin)?;
        input::address(&original)?;
        input::address(&url)?;
        let intent = Intent {
            id,
            name: input::filename(&name, &url)?,
            origin,
        };
        let remaining = expires.saturating_sub(db::now()).clamp(0, 3500) as u64;
        let ticket = Ticket {
            port,
            profile,
            url,
            intent,
            until: now_ns().saturating_add(remaining * 1_000_000),
            directory: self.downloads.config.directory.clone(),
            owner: self
                .pages
                .management_task(pages::DOWNLOADS)
                .context("owner")?
                .into(),
            entry: self.pages.tool_entry(pages::DOWNLOADS),
        };

        ensure!(self.live_ticket(&ticket));
        let cap = &mut self.browser_downloads.service.capture;
        cap.expire();
        ensure!(cap.check.is_none() && cap.permit.is_none() && cap.intents.len() < LIMIT);
        let directory = ticket.directory.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("capture-check".into())
            .spawn(move || {
                let result = (|| {
                    wdeck_proxy::network::route(wdeck_proxy::Scope::Wdeck).ok()?;
                    let d = match directory {
                        Some(v) => v,
                        None => Destination::suggested().ok()?,
                    };
                    (d.available().ok()? > 0).then_some(d)
                })();
                let _ = tx.send(result);
            })?;
        cap.check = Some(Check {
            ticket: Some(ticket),
            rx,
        });
        Ok(())
    }
    pub(super) fn poll_captures(&mut self) -> Result<()> {
        let cap = &mut self.browser_downloads.service.capture;
        cap.expire();
        let Some(check) = &cap.check else {
            return Ok(());
        };
        let result = match check.rx.try_recv() {
            Ok(d) => d,
            Err(crossbeam_channel::TryRecvError::Empty) => return Ok(()),
            Err(_) => None,
        };
        let Some(t) = cap.check.take().unwrap().ticket else {
            return Ok(());
        };
        let (p, id) = (t.port, t.intent.id);
        if let Some(dest) = result.filter(|_| self.live_ticket(&t)) {
            // Decline before the browser cancels if storage is already busy or read-only.
            if self.downloads.duplicate(&t.url, &dest)?.is_none()
                && db::try_write(&self.db).and_then(|tx| tx.rollback()).is_ok()
            {
                self.browser_downloads.service.capture.permit = Some(Permit { ticket: t, dest });
                #[cfg(test)]
                {
                    let probe = &mut self.browser_downloads.service.capture;
                    probe.reserved_count += 1;
                    if let Some(disconnect) = probe.interrupt.take() {
                        probe.invalidate();
                        if disconnect {
                            self.probe_disconnect();
                        } else {
                            self.freeze_downloads().map_err(anyhow::Error::msg)?;
                            self.pause_for_exit();
                            self.browser_downloads.service.reserved(p, id, false);
                        }
                        return Ok(());
                    }
                }
                self.browser_downloads.service.reserved(p, id, true);
                return Ok(());
            }
        }
        self.browser_downloads.service.reserved(p, id, false);
        Ok(())
    }
    pub(super) fn resolve_intent(&mut self, id: Uuid, recover: bool) -> Result<()> {
        ensure!(self.downloads.accepting());
        let url: String = self.db.query_row(
            "SELECT url FROM firefox_handoffs WHERE id=?1 AND result='pending'",
            [id.to_string()],
            |r| r.get(0),
        )?;
        self.browser_downloads.service.capture.invalidate();
        if recover {
            return self.browser_intent_form(id, url);
        }
        let tx = db::try_write(&self.db)?;
        ensure!(tx.execute("UPDATE firefox_handoffs SET result='rejected',url=NULL WHERE id=?1 AND result='pending'",[id.to_string()])? == 1);
        tx.commit()?;
        self.finish_intent(id);
        Ok(())
    }
    pub(crate) fn finish_intent(&mut self, id: Uuid) {
        self.browser_downloads
            .service
            .capture
            .intents
            .retain(|i| i.id != id);
        self.browser_downloads.service.dirty = true;
    }
}

#[cfg(test)]
impl Core {
    pub(crate) fn probe_capture_status(&self) -> (usize, bool) {
        let s = &self.browser_downloads.service;
        (
            usize::from(s.capture.permit.is_some()),
            s.ready && s.peers.values().any(|c| c.peer.is_open()),
        )
    }
    pub(crate) fn probe_interrupt(&mut self, disconnect: bool) {
        self.browser_downloads.service.capture.interrupt = Some(disconnect);
    }
    pub(crate) fn probe_drop_reply(&mut self) {
        self.browser_downloads.service.capture.drop_reply = true;
    }
    pub(crate) fn probe_reserved_count(&self) -> u64 {
        self.browser_downloads.service.capture.reserved_count
    }
    pub(crate) fn probe_disconnect(&self) {
        for c in self.browser_downloads.service.peers.values() {
            c.peer.close();
        }
    }
}
