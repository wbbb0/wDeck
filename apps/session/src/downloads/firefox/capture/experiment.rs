//! Experiment only. Delay durable, recoverable intent until confirmation.
use super::*;
use crate::downloads::firefox::transport::Event;

impl Core {
    pub(super) fn probe_confirm(&mut self, port: Uuid, id: Uuid, profile: Uuid) -> Result<()> {
        if let Some(p) = &self.browser_downloads.service.capture.permit {
            let t = &p.ticket;
            if t.port == port
                && t.id == id
                && t.profile == profile
                && self.live_ticket(t)
                && status(&self.db, id, profile)?.is_none()
            {
                reserve(&self.db, t)?;
                let intent = label(id, &t.url)?;
                self.browser_downloads
                    .service
                    .capture
                    .intents
                    .insert(0, intent);
            }
        }
        Ok(())
    }

    pub(crate) fn probe_capture_status(&self) -> (usize, bool) {
        let s = &self.browser_downloads.service;
        (
            usize::from(s.capture.experiment && s.capture.permit.is_some()),
            s.ready && !s.peers.is_empty(),
        )
    }

    pub(crate) fn probe_disconnect(&self) {
        for c in self.browser_downloads.service.peers.values() {
            c.peer.close();
        }
    }

    pub(crate) fn probe_pump(&mut self, legacy: &mut bool, delay: &mut bool) -> Result<()> {
        let Ok(event) = self.browser_downloads.inbox.connections.try_recv() else {
            return Ok(());
        };
        if let Event::Message { id, message } = &event {
            let cap = &mut self.browser_downloads.service.capture;
            match message["type"].as_str() {
                Some("reserve") => {
                    if std::mem::take(delay) {
                        std::thread::sleep(std::time::Duration::from_millis(900));
                    }
                    if cap.permit.is_none() && cap.check.is_none() {
                        cap.experiment = !std::mem::take(legacy);
                    }
                }
                Some("abort") if cap.experiment => {
                    let request: Uuid = serde_json::from_value(message["request"].clone())?;
                    let matches = |t: &Ticket| t.id == request && t.port == *id;
                    cap.check.take_if(|c| matches(&c.ticket));
                    cap.permit.take_if(|p| matches(&p.ticket));
                    return Ok(());
                }
                _ => {}
            }
        }
        self.firefox_event(Ok(event))
    }
}
