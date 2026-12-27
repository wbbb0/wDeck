//! Optional isolated repair process. No archive paths, credentials or decoder
//! messages are returned to the caller, only the shared worker status codes.
mod record;
mod volumes;

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use wdeck_storage::{recovery_worker_entry, RecoveryStep};

fn regular(path: &Path, write: bool) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn main() {
    std::process::exit(recovery_worker_entry(|step, first, limits, password| {
        let root = Path::new("/output");
        match step {
            RecoveryStep::Record => record::repair(root, password, limits),
            RecoveryStep::Volumes => volumes::repair(root, first, limits),
        }
    }))
}
