//! The extension owns an explicit, dedicated browser command. No request is
//! cancelled on the web page. Only its second, generation-bound message can
//! convert a durable inert intent into a runnable queue row.
use super::{model::Intent, now_ns, session::Service, Link};
use crate::{db, pages, Core};
use anyhow::{ensure, Context, Result};
use crossbeam_channel::Receiver;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;
use wdeck_storage::downloads::Destination;

#[cfg(test)]
mod experiment;

struct Ticket {
    port: Uuid,
    profile: Uuid,
    id: Uuid,
    url: String,
    origin: String,
    until: u64,
    owner: String,
    entry: Option<u64>,
    directory: Option<Destination>,
}
struct Check {
    ticket: Ticket,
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
    experiment: bool,
    check: Option<Check>,
    permit: Option<Permit>,
}
fn label(id: Uuid, url: &str) -> Result<Intent> {
    let l = Link::parse(url)?;
    Ok(Intent {
        id,
        name: l.name,
        origin: l.site,
    })
}
fn status(db: &Connection, id: Uuid, profile: Uuid) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT result FROM firefox_handoffs WHERE id=?1 AND profile=?2",
            params![id.to_string(), profile.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}
fn reserve(db: &Connection, t: &Ticket) -> Result<()> {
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
        )? < 16
    );
    tx.execute(
        "INSERT INTO firefox_handoffs(id,profile,url,result) VALUES(?1,?2,?3,'pending')",
        params![t.id.to_string(), t.profile.to_string(), t.url],
    )?;
    tx.commit()?;
    Ok(())
}
impl Capture {
    pub fn load(db: &Connection) -> Result<Self> {
        let mut out = Self::default();
        let mut q=db.prepare("SELECT id,url FROM firefox_handoffs WHERE result='pending' ORDER BY rowid DESC LIMIT 16")?;
        let mut r = q.query([])?;
        while let Some(row) = r.next()? {
            out.intents.push(label(
                row.get::<_, String>(0)?.parse()?,
                &row.get::<_, String>(1)?,
            )?);
        }
        Ok(out)
    }
    pub fn invalidate(&mut self) {
        self.permit = None;
        if let Some(c) = &mut self.check {
            c.ticket.until = 0;
        }
    }
    pub fn disconnected(&mut self, port: Uuid) {
        if self.permit.as_ref().is_some_and(|p| p.ticket.port == port) {
            self.permit = None;
        }
        if let Some(c) = self.check.as_mut().filter(|c| c.ticket.port == port) {
            c.ticket.until = 0;
        }
    }
    fn expire(&mut self) {
        if self
            .permit
            .as_ref()
            .is_some_and(|p| p.ticket.until <= now_ns())
        {
            self.permit = None;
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
            && self.capture_ready()
            && s.peers
                .get(&t.port)
                .is_some_and(|c| c.profile == t.profile && c.capture && c.peer.is_open())
            && s.settings.allows(&t.url, &t.origin)
            && self.downloads.config.directory == t.directory
            && self.pages.management_task(pages::DOWNLOADS) == Some(t.owner.as_str())
            && self.pages.tool_entry(pages::DOWNLOADS) == t.entry
    }
    pub(super) fn capture_message(&mut self, port: Uuid, kind: &str, m: Value) -> Result<()> {
        let id: Uuid = serde_json::from_value(m["request"].clone())?;
        ensure!(id.get_version_num() == 4);
        let service = &self.browser_downloads.service;
        let c = service.peers.get(&port).context("port")?;
        ensure!(c.capture);
        let profile = c.profile;
        let valid = m["lease"] == service.lease.to_string()
            && service.entry == self.pages.tool_entry(pages::DOWNLOADS)
            && m["expires"]
                .as_i64()
                .is_some_and(|e| (1..=4000).contains(&e.saturating_sub(db::now())));
        #[cfg(test)]
        if valid && kind == "commit" && service.capture.experiment {
            self.probe_confirm(port, id, profile)?;
        }
        let previous = status(&self.db, id, profile)?;
        if kind == "reserve" {
            if !valid
                || previous.is_some()
                || self.begin_reservation(port, id, profile, &m).is_err()
            {
                self.browser_downloads.service.reserved(port, id, false);
            }
            return Ok(());
        }
        if valid && kind == "commit" && previous.as_deref() == Some("pending") {
            let permit = self
                .browser_downloads
                .service
                .capture
                .permit
                .take_if(|p| p.ticket.id == id && p.ticket.port == port);
            if let Some(p) = permit {
                if self.live_ticket(&p.ticket)
                    && !self.browser_downloads.service.settings.ask_location
                    && self.downloads.duplicate(&p.ticket.url, &p.dest)?.is_none()
                    && self.admit_task()
                    && self
                        .downloads
                        .add_owned(&self.db, &p.ticket.url, "", p.dest, true, Some(id))
                        .is_ok()
                {
                    self.browser_downloads
                        .service
                        .capture
                        .intents
                        .retain(|i| i.id != id);
                    self.downloads.schedule(&self.db);
                }
            }
            self.browser_downloads.service.dirty = true;
        }
        let outcome = status(&self.db, id, profile)?.unwrap_or_else(|| "unknown".into());
        self.browser_downloads.service.reply(
            port,
            json!({"type":"committed","request":id,"generation":port,
    "ok":matches!(outcome.as_str(),"queued"|"pending"),"status":outcome}),
        );
        Ok(())
    }
    fn begin_reservation(&mut self, port: Uuid, id: Uuid, profile: Uuid, m: &Value) -> Result<()> {
        let url = m["url"].as_str().context("url")?.to_owned();
        ensure!(super::model::rule_url(&url)? == url);
        let directory = self.downloads.config.directory.clone();
        let ticket = Ticket {
            port,
            profile,
            id,
            url,
            origin: m["origin"].as_str().context("origin")?.to_owned(),
            owner: self
                .pages
                .management_task(pages::DOWNLOADS)
                .context("owner")?
                .into(),
            entry: self.pages.tool_entry(pages::DOWNLOADS),
            directory: directory.clone(),
            until: now_ns().saturating_add(
                (m["expires"]
                    .as_i64()
                    .context("expires")?
                    .saturating_sub(db::now())
                    .clamp(0, 3000) as u64)
                    * 1_000_000,
            ),
        };
        ensure!(self.live_ticket(&ticket));
        let cap = &mut self.browser_downloads.service.capture;
        cap.expire();
        ensure!(cap.check.is_none() && cap.permit.is_none() && cap.intents.len() < 16);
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
        cap.check = Some(Check { ticket, rx });
        Ok(())
    }
    pub(super) fn poll_captures(&mut self) -> Result<()> {
        let cap = &mut self.browser_downloads.service.capture;
        if cap.permit.is_some() {
            cap.expire();
        }
        let Some(check) = &cap.check else {
            return Ok(());
        };
        let result = match check.rx.try_recv() {
            Ok(d) => d,
            Err(crossbeam_channel::TryRecvError::Empty) => return Ok(()),
            Err(_) => None,
        };
        let t = cap.check.take().unwrap().ticket;
        let (p, id) = (t.port, t.id);
        if let Some(dest) = result.filter(|_| self.live_ticket(&t)) {
            #[cfg(test)]
            if self.browser_downloads.service.capture.experiment
                && self.downloads.duplicate(&t.url, &dest)?.is_none()
            {
                self.browser_downloads.service.capture.permit = Some(Permit { ticket: t, dest });
                self.browser_downloads.service.reserved(p, id, true);
                return Ok(());
            }
            if self.downloads.duplicate(&t.url, &dest)?.is_none() && reserve(&self.db, &t).is_ok() {
                let c = &mut self.browser_downloads.service.capture;
                c.intents.insert(0, label(id, &t.url)?);
                c.permit = Some(Permit { ticket: t, dest });
                self.browser_downloads.service.dirty = true;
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
        tx.execute("UPDATE firefox_handoffs SET result='rejected',url=NULL WHERE id=?1 AND result='pending'",[id.to_string()])?;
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
