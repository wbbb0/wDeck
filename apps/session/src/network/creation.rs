//! Only a save with an explicit password needs online validation. Keep the
//! database, shared slot and credential invisible until the worker succeeds.
use super::*;

pub(super) struct Request {
    generation: u64,
    import: Option<(u64, uuid::Uuid, bool)>,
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
        from_import: bool,
    ) -> wdeck_remote::Result<()> {
        if self.network.items.len() >= wdeck_remote::MAX_CONNECTIONS {
            return Err(NetworkError::Limit);
        }
        let request = Request {
            generation: self.focus.epoch,
            import: if from_import {
                Some(self.network.add.ok_or(NetworkError::Changed)?)
            } else {
                None
            },
        };
        let pool = self.network.pool.clone();
        self.network
            .queue(ticket, None, false, Effect::Create(request), move |stop| {
                pool.prepare_new(info, login.password, stop)
                    .map(|connection| Reply::Created(Box::new(connection)))
            })
    }

    pub(super) fn complete_creation(
        &mut self,
        ticket: Ticket,
        request: Request,
        cancelled: bool,
        result: wdeck_remote::Result<Reply>,
    ) {
        let current = self.focus.valid(request.generation, Role::Files)
            && request
                .import
                .is_none_or(|origin| self.network.add == Some(origin))
            && self.control.leaving.is_none();
        let result = if cancelled || !current {
            Err(NetworkError::Cancelled)
        } else {
            result.and_then(|reply| match reply {
                Reply::Created(prepared) => self.commit_creation(*prepared).map_err(network_error),
                _ => Err(NetworkError::Invalid),
            })
        };
        if self
            .saved_network(ticket.2, result, request.import.is_some())
            .is_err()
        {
            self.inform("无法返回导入器，请重新打开");
        }
    }

    fn commit_creation(&mut self, prepared: wdeck_remote::NewConnection) -> Result<String> {
        // The login probe held no write reservation. Recheck after its reply.
        ensure!(self.admit_task(), NetworkError::Busy);
        let mut items = self.network.items.clone();
        ensure!(
            items.len() < wdeck_remote::MAX_CONNECTIONS,
            NetworkError::Limit
        );
        let info = prepared.info().clone();
        ensure!(
            !items.iter().any(|item| item.key == info.key),
            NetworkError::Changed
        );
        items.push(info.clone());
        let tx = self.db.unchecked_transaction()?;
        persist_connections(&tx, &items)?;
        self.network.pool.publish_new(prepared)?;
        if let Err(error) = tx.commit() {
            self.network.pool.remove(&info)?;
            return Err(error.into());
        }
        self.update_network_catalog(items);
        self.broadcast_network(true);
        Ok(info.key)
    }

    pub(super) fn saved_network(
        &mut self,
        serial: u64,
        result: wdeck_remote::Result<String>,
        from_import: bool,
    ) -> Result<()> {
        self.ui.emit(
            Role::Files,
            Event::Network(NetworkEvent::Saved {
                serial,
                result: result.clone(),
            }),
        );
        if from_import {
            if let Ok(key) = result {
                self.finish_add(Some(key))?;
            }
        }
        Ok(())
    }
}
