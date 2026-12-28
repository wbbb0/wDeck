//! Preparation, vault installation and rollback run on the same network
//! worker. Only the Session actor may commit a new catalog entry.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub(super) generation: u64,
    pub(super) epoch: u64,
    pub(super) browser: u64,
    pub(super) request: Option<u64>,
}

impl Request {
    fn bound(self, core: &Core) -> bool {
        match self.request {
            Some(request) => core.network_provider(request, self.epoch, self.browser),
            None => {
                core.files_tasks.network_browser(self.epoch, self.browser)
                    && core
                        .network
                        .calls
                        .provider(self.epoch, self.browser)
                        .is_none()
            }
        }
    }

    pub(super) fn current(self, core: &Core) -> bool {
        core.ui.epoch(Role::Files) == Some(self.epoch)
            && core.accepts_page_reply(Role::Files, self.generation)
            && self.bound(core)
    }
}

pub(super) fn network_error(error: anyhow::Error) -> NetworkError {
    error
        .downcast_ref::<NetworkError>()
        .copied()
        .unwrap_or(NetworkError::Unavailable)
}

impl Core {
    pub(super) fn create_network(
        &mut self,
        ticket: Ticket,
        info: ConnectionInfo,
        login: ConnectionLogin,
        request: Request,
    ) -> wdeck_remote::Result<()> {
        if self.network.items.len() >= wdeck_remote::MAX_CONNECTIONS {
            return Err(NetworkError::Limit);
        }
        let pool = self.network.pool.clone();
        let tx = self.network.tx.clone();
        self.network
            .queue(ticket, None, false, Effect::Create(request), move |stop| {
                let prepared = pool.prepare_new(info, login.password, stop)?;
                pool.publish_with(prepared, stop, |info| {
                    let (vote, decision) = bounded(1);
                    tx.send((ticket, Ok(Reply::Prepared(Box::new(info.clone()), vote))))
                        .map_err(|_| NetworkError::Cancelled)?;
                    // A decision may already be committed. Do not time it out or
                    // reinterpret a late cancel while waiting for the actor.
                    decision.recv().unwrap_or(Err(NetworkError::Cancelled))
                })?;
                Ok(Reply::Published)
            })?;
        self.network.bind(ticket, request.browser, None);
        Ok(())
    }

    pub(super) fn complete_creation(
        &mut self,
        ticket: Ticket,
        request: Request,
        mut pending: Pending,
        result: wdeck_remote::Result<Reply>,
    ) {
        if let Ok(Reply::Prepared(info, vote)) = result {
            let decision = if pending.revoked
                || pending.cancel.load(Ordering::Acquire)
                || !request.current(self)
            {
                Err(NetworkError::Cancelled)
            } else if pending.started.elapsed() >= QUERY_LIMIT {
                Err(NetworkError::Timeout)
            } else {
                self.commit_creation(&info).map_err(network_error)
            };
            // Keep the write guard through the worker's actual final reply,
            // including directory cleanup when publication was refused.
            pending.effect = Effect::Finishing;
            self.network.pending.insert(ticket, pending);
            let _ = vote.send(decision);
            if decision.is_ok() {
                // A new key must be in the picker's catalog before it can locate
                // the returned row. Replacement follows a different order.
                self.broadcast_network(true);
                if self
                    .saved_network(ticket.2, Ok(info.key), request.request)
                    .is_err()
                {
                    self.inform("无法返回导入器，请重新打开");
                }
            }
            return;
        }
        self.creation_error(ticket, &pending, result);
    }

    pub(super) fn creation_error(
        &mut self,
        ticket: Ticket,
        pending: &Pending,
        result: wdeck_remote::Result<Reply>,
    ) {
        if !pending.revoked && self.ui.epoch(ticket.0) == Some(ticket.1) {
            if let Err(error) = result {
                let _ = self.saved_network(ticket.2, Err(error), None);
            }
        }
    }

    fn commit_creation(&mut self, info: &ConnectionInfo) -> Result<()> {
        // The login probe held no write reservation. Recheck after its reply.
        ensure!(self.admit_task(), NetworkError::Busy);
        let mut items = self.network.items.clone();
        ensure!(
            items.len() < wdeck_remote::MAX_CONNECTIONS,
            NetworkError::Limit
        );
        ensure!(
            !items.iter().any(|item| item.key == info.key),
            NetworkError::Changed
        );
        items.push(info.clone());
        self.store_network(items)
    }

    pub(super) fn saved_network(
        &mut self,
        serial: u64,
        result: wdeck_remote::Result<String>,
        request: Option<u64>,
    ) -> Result<()> {
        self.ui.emit(
            Role::Files,
            Event::Network(NetworkEvent::Saved {
                serial,
                result: result.clone(),
            }),
        );
        if let (Some(request), Ok(key)) = (request, result) {
            self.finish_network_add(request, Ok(key), true)?;
        }
        Ok(())
    }
}
