use super::{Client, LoginRevision, Reader};
use crate::{
    save::{contains, Action, SavePath, OBJECT_LIMIT},
    DirectoryListing, NetworkError as Error, Result,
};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use wdeck_protocol::RemoteItem;

/// Worker-only handle tied to one selected directory and one authenticated
/// generation. Operations share the connection's cancellable transfer lane.
#[derive(Clone)]
pub struct SaveRemote {
    client: Client,
    login: LoginRevision,
    base: Vec<String>,
}

impl Client {
    pub fn save_remote(&self, base: &[String]) -> Result<SaveRemote> {
        let scope = SavePath::new(base, &[])?;
        scope.directory(&self.0.endpoint)?;
        let login = self.login_revision();
        if !login.current() {
            return Err(Error::Cancelled);
        }
        Ok(SaveRemote {
            client: self.clone(),
            login,
            base: scope.base,
        })
    }
}

impl SaveRemote {
    fn transfer<T>(
        &self,
        stop: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> Result<T>,
    ) -> Result<T> {
        self.client
            .transfer(None, &|| stop() || !self.login.current(), action)
    }

    /// Walk by exact, regular entries in fresh listings. Missing a user-
    /// selected ancestor is an error, never permission to reconstruct it.
    fn directory(
        &self,
        reader: &mut Reader,
        parts: &[String],
        create: bool,
    ) -> Result<Option<DirectoryListing>> {
        let mut listing = reader.list(&[])?;
        for (i, name) in parts.iter().enumerate() {
            if !contains(&listing, name, true)? {
                if i < self.base.len() {
                    return Err(Error::Missing);
                }
                if !create {
                    return Ok(None);
                }
                let dir = SavePath::new(&self.base, &parts[self.base.len() + 1..i + 1])?;
                reader.pipe.make_save_directory(dir, reader.stopped)?;
                // Another device may have won mkdir. Verify its type too.
                if !contains(&reader.list(&parts[..i])?, name, true)? {
                    return Err(Error::Changed);
                }
            }
            listing = reader.list(&parts[..=i])?;
        }
        Ok(Some(listing))
    }

    pub fn list(&self, path: &[String], stop: &dyn Fn() -> bool) -> Result<Vec<RemoteItem>> {
        let dir = SavePath::new(&self.base, path)?.directory(&self.client.0.endpoint)?;
        self.transfer(stop, |reader| {
            let Some(listing) = self.directory(reader, dir.parts(), false)? else {
                return Ok(Vec::new());
            };
            let mut items = listing.complete()?;
            items.retain(|item| !item.name.starts_with(".wdeck-"));
            Ok(items)
        })
    }

    pub fn read(
        &self,
        path: &[String],
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<u8>>> {
        if path.is_empty() {
            return Err(Error::Invalid);
        }
        let file = SavePath::new(&self.base, path)?.directory(&self.client.0.endpoint)?;
        let (name, parent) = file.parts().split_last().ok_or(Error::Invalid)?;
        // The launch path can set a shorter overall deadline in stop. The
        // download budget is renewed only by actual payload bytes.
        let progress = Cell::new(Instant::now());
        let timed_out = Cell::new(false);
        let stopped = || {
            if stop() {
                return true;
            }
            if progress.get().elapsed() >= Duration::from_secs(3) {
                timed_out.set(true);
            }
            timed_out.get()
        };
        let result = self.transfer(&stopped, |reader| {
            let Some(listing) = self.directory(reader, parent, false)? else {
                return Ok(None);
            };
            if !contains(&listing, name, false)? {
                return Ok(None);
            }
            let mut data = Vec::new();
            reader
                .read_fresh(
                    file.parts(),
                    limit.min(OBJECT_LIMIT) as u64,
                    |_| true,
                    |bytes| {
                        progress.set(Instant::now());
                        data.extend_from_slice(bytes);
                        Ok(())
                    },
                )
                .map_err(|e| e.downcast_ref::<Error>().copied().unwrap_or(Error::Offline))?;
            Ok(Some(data))
        });
        match result {
            Err(Error::Cancelled) if timed_out.get() && self.login.current() => Err(Error::Timeout),
            other => other,
        }
    }

    /// True for a new immutable object. A false result requires the caller to
    /// read and verify the existing data before relying on it.
    pub fn put(&self, path: &[String], data: &[u8], stop: &dyn Fn() -> bool) -> Result<bool> {
        self.write(path, data, Action::Put, stop)
    }

    /// The sync engine supplies the stable ID of this device under leases/.
    pub fn heartbeat(&self, path: &[String], data: &[u8], stop: &dyn Fn() -> bool) -> Result<()> {
        self.write(path, data, Action::Heartbeat, stop)?
            .then_some(())
            .ok_or(Error::Changed)
    }

    pub fn test(&self, stop: &dyn Fn() -> bool) -> Result<()> {
        self.write(&[], uuid::Uuid::new_v4().as_bytes(), Action::Test, stop)?
            .then_some(())
            .ok_or(Error::Changed)
    }

    fn write(
        &self,
        path: &[String],
        data: &[u8],
        action: Action,
        stop: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let scope = SavePath::new(&self.base, path)?;
        scope.validate_write(action, data.len())?;
        let file = scope.directory(&self.client.0.endpoint)?;
        let parent = if action == Action::Test {
            file.parts()
        } else {
            &file.parts()[..file.parts().len() - 1]
        };
        self.transfer(stop, |reader| {
            let listing = self
                .directory(reader, parent, true)?
                .ok_or(Error::Changed)?;
            if let Some(name) = path.last() {
                if contains(&listing, name, false)? && action == Action::Put {
                    return Ok(false);
                }
            }
            if action != Action::Test && self.client.0.endpoint.protocol.is_smb() {
                contains(&listing, ".wdeck-publish", false)?;
            }
            reader
                .pipe
                .publish_save(scope, action, data, reader.stopped)
        })
    }
}
