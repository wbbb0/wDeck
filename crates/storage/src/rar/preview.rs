//! Best-effort notices from an isolated extractor. A datagram carries only a
//! little-endian file length and a relative path, never a descriptor or data.
use super::*;
use crate::{names::path_key, EntryKind, ENTRY_PREVIEW_LIMIT};
use std::os::{
    fd::OwnedFd,
    unix::{fs::MetadataExt, net::UnixDatagram},
};

const MAX_NOTICE: usize = 8 + 4095; // Same path limit as path_key.

pub(super) fn report(path: &Path, length: u64) {
    let mut data = length.to_le_bytes().to_vec();
    data.extend_from_slice(path.as_os_str().as_bytes());
    // No receiver, a full queue or a cancelled import must not stall UnRAR.
    unsafe {
        libc::send(
            libc::STDOUT_FILENO,
            data.as_ptr().cast(),
            data.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        );
    }
}

pub(super) struct Receiver {
    socket: UnixDatagram,
    remaining: usize,
    seen: HashSet<PathBuf>,
}

impl Receiver {
    pub(super) fn attach(command: &mut Command) -> std::io::Result<Self> {
        let (socket, sender) = UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        sender.set_nonblocking(true)?;
        command.stdout(Stdio::from(OwnedFd::from(sender)));
        Ok(Self {
            socket,
            remaining: ENTRY_PREVIEW_LIMIT,
            seen: HashSet::new(),
        })
    }

    pub(super) fn drain(&mut self, output: &Dir, options: &WorkOptions, cancel: &Cancellation) {
        // One extra byte distinguishes a truncated packet from a valid path.
        let mut data = [0; MAX_NOTICE + 1];
        while self.remaining > 0 && !cancel.is_cancelled() {
            let Ok(n) = self.socket.recv(&mut data) else {
                break;
            };
            self.remaining -= 1;
            if (9..=MAX_NOTICE).contains(&n) {
                // Invalid notices are dropped. The full scan decides publication.
                let _ = self.accept(output, options, &data[..n]);
            }
        }
    }

    fn accept(&mut self, output: &Dir, options: &WorkOptions, data: &[u8]) -> Result<()> {
        let length = u64::from_le_bytes(data[..8].try_into().unwrap());
        let path = Path::new(std::str::from_utf8(&data[8..])?);
        path_key(path, options.limits.depth)?;
        let (Some(kind), Some(notify)) = (EntryKind::from_name(path), &options.on_entry) else {
            return Ok(());
        };
        if length > options.limits.bytes || self.seen.contains(path) {
            return Ok(());
        }
        let (parent, name) = output.path_parent(path, false)?;
        let file = parent.read(&name)?;
        let metadata = file.metadata()?;
        if metadata.is_file() && metadata.nlink() == 1 && metadata.len() == length {
            self.seen.insert(path.to_owned());
            notify(crate::EntryPreview::new(path, kind, parent, &metadata));
        }
        Ok(())
    }

    pub(super) fn invalidate(&self, options: &WorkOptions) {
        if let Some(reset) = options
            .on_entry_reset
            .as_ref()
            .filter(|_| !self.seen.is_empty())
        {
            reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        sync::{mpsc, Arc},
    };

    #[test]
    fn extractor_notices_are_untrusted_bounded_and_optional() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let output = tmp.path().join("output");
        fs::create_dir(&output)?;
        fs::write(tmp.path().join("outside.exe"), b"x")?;
        symlink("../outside.exe", output.join("link.exe"))?;
        fs::hard_link(tmp.path().join("outside.exe"), output.join("hard.exe"))?;
        fs::create_dir(output.join("dir.exe"))?;
        fs::write(output.join("game.nup"), b"x")?;
        fs::write(output.join("other.txt"), b"x")?;
        let root = Dir::open(&output)?;
        let (socket, sender) = UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        let mut receiver = Receiver {
            socket,
            remaining: ENTRY_PREVIEW_LIMIT,
            seen: HashSet::new(),
        };
        let (tx, rx) = mpsc::channel();
        let options = WorkOptions {
            on_entry: Some(Arc::new(move |entry| tx.send(entry).unwrap())),
            ..Default::default()
        };
        let token = Cancellation::default();
        let notice = |name: &str, len: u64| {
            sender.send(&[len.to_le_bytes().as_slice(), name.as_bytes()].concat())
        };
        for name in [
            "../outside.exe",
            "/outside.exe",
            "link.exe",
            "hard.exe",
            "dir.exe",
            "other.txt",
            "missing.exe",
        ] {
            notice(name, 1)?;
        }
        notice("game.nup", 2)?;
        sender.send(&[0; MAX_NOTICE + 1])?;
        receiver.drain(&root, &options, &token);
        assert!(rx.try_recv().is_err());
        notice("game.nup", 1)?;
        notice("game.nup", 1)?;
        receiver.drain(&root, &options, &token);
        let entry = rx.try_recv()?;
        assert!(entry.open().is_ok() && rx.try_recv().is_err());
        fs::rename(output.join("game.nup"), output.join("old"))?;
        fs::write(output.join("game.nup"), b"y")?;
        assert!(entry.open().is_err());

        let available = receiver.remaining;
        for i in 0..ENTRY_PREVIEW_LIMIT {
            let name = format!("{i}.jar");
            fs::write(output.join(&name), b"x")?;
            notice(&name, 1)?;
            receiver.drain(&root, &options, &token);
        }
        assert_eq!(rx.try_iter().count(), available);
        Ok(())
    }
}
