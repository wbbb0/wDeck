use super::{last_error, Error, Provider, Ptr, Result, Smb};
use crate::{save::contains, ReadFailure, SaveDirectory, SaveTarget};
use libc::{c_char, c_int, c_void};
use std::ffi::CStr;

pub(super) type Write = unsafe extern "C" fn(Ptr, Ptr, *const c_void, usize) -> isize;
pub(super) type Mkdir = unsafe extern "C" fn(Ptr, *const c_char, libc::mode_t) -> c_int;
pub(super) type Unlink = unsafe extern "C" fn(Ptr, *const c_char) -> c_int;
pub(super) type Rename = unsafe extern "C" fn(Ptr, *const c_char, Ptr, *const c_char) -> c_int;

#[derive(Clone, Copy)]
pub(super) struct SaveOps {
    pub write: Write,
    pub mkdir: Mkdir,
    pub unlink: Unlink,
    pub rename: Rename,
    pub share_mode: unsafe extern "C" fn(Ptr, c_int),
}

impl Smb {
    pub(super) fn mkdir_save(&mut self, dir: &SaveDirectory) -> Result<()> {
        let ops = self.saves.ok_or(Error::Unavailable)?;
        let url = self.url(dir.parts())?;
        if unsafe { (ops.mkdir)(self.ctx, url.as_ptr(), 0o700) } != 0
            && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST)
        {
            return Err(last_error());
        }
        Ok(())
    }

    fn stage(&self, ops: SaveOps, url: &CStr, mut data: &[u8]) -> Result<()> {
        unsafe {
            let file = (self.open)(
                self.ctx,
                url.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o600,
            );
            if file.is_null() {
                return Err(last_error());
            }
            let result = (|| {
                while !data.is_empty() {
                    let n = (ops.write)(
                        self.ctx,
                        file,
                        data.as_ptr().cast(),
                        data.len().min(crate::CHUNK),
                    );
                    if n <= 0 {
                        return Err(last_error());
                    }
                    data = data.get(n as usize..).ok_or(Error::Changed)?;
                }
                Ok(())
            })();
            let closed = (self.close)(self.ctx, file);
            let result = result.and_then(|()| {
                if closed == 0 {
                    Ok(())
                } else {
                    Err(last_error())
                }
            });
            if result.is_err() {
                (ops.unlink)(self.ctx, url.as_ptr());
            }
            result
        }
    }

    // libsmbclient rename can replace its destination. Serialize cooperating
    // publishers in this directory with a server-held deny-all handle, then
    // recheck the final name under that handle. The empty marker persists;
    // the lock itself is released on close or connection loss.
    fn publish_lock(&self, ops: SaveOps, parent: &[String]) -> Result<Ptr> {
        const DENY_ALL: c_int = 1;
        const DENY_NONE: c_int = 4;
        let mut path = parent.to_vec();
        path.push(".wdeck-publish".into());
        let url = self.url(&path)?;
        for attempt in 0..=10 {
            let (file, error) = unsafe {
                (ops.share_mode)(self.ctx, DENY_ALL);
                let file = (self.open)(self.ctx, url.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600);
                let error = match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EBUSY | libc::EAGAIN | libc::ETXTBSY) => Error::Busy,
                    errno => super::smb_error(errno),
                };
                (ops.share_mode)(self.ctx, DENY_NONE);
                (file, error)
            };
            if !file.is_null() {
                return Ok(file);
            }
            if error != Error::Busy || attempt == 10 {
                return Err(error);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Err(Error::Busy)
    }

    pub(super) fn write_save(
        &mut self,
        target: &SaveTarget,
        data: &[u8],
        commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        let ops = self.saves.ok_or(Error::Unavailable)?;
        let temporary = self.url(target.temporary())?;
        let destination = self.url(target.parts())?;
        let (name, parent) = target.parts().split_last().ok_or(Error::Invalid)?;
        self.stage(ops, &temporary, data)?;
        let mut lock = None;
        let published = (|| {
            if !target.is_probe() {
                lock = Some(self.publish_lock(ops, parent)?);
            }
            let exists = contains(&self.list(parent)?, name, false)?;
            if exists && !target.replace() {
                return Ok(false);
            }
            if !exists {
                // A hidden or aliased destination must never be overwritten.
                match self.stat(target.parts()) {
                    Err(ReadFailure::Operation {
                        error: Error::Missing,
                        ..
                    }) => (),
                    Err(ReadFailure::Operation { error, .. }) => return Err(error),
                    _ => return Err(Error::Changed),
                }
            }
            commit()?;
            if unsafe { (ops.rename)(self.ctx, temporary.as_ptr(), self.ctx, destination.as_ptr()) }
                != 0
            {
                return Err(last_error());
            }
            Ok(true)
        })();
        let release = match lock {
            Some(file) if unsafe { (self.close)(self.ctx, file) } != 0 => Err(last_error()),
            _ => Ok(()),
        };
        if published != Ok(true) {
            if unsafe { (ops.unlink)(self.ctx, temporary.as_ptr()) } != 0 && published.is_ok() {
                return Err(last_error());
            }
        } else if target.is_probe() {
            let verified = target.verify_probe(self, data);
            if unsafe { (ops.unlink)(self.ctx, destination.as_ptr()) } != 0 {
                return Err(last_error());
            }
            verified?;
        }
        release?;
        published
    }
}
