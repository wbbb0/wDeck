//! Pipeline small-file durability with the next read. Only completed output
//! handles cross the thread boundary. The owner keeps traversal, byte limits,
//! hashing, progress and network credentials on the original I/O worker.
use crate::fs::Dir;
use std::fs::File;
use std::io;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread::JoinHandle;

struct Output(File, Option<Dir>);

impl Output {
    fn flush(self) -> io::Result<()> {
        self.0.sync_all()?;
        if let Some(parent) = self.1 {
            parent.sync()?;
        }
        Ok(())
    }
}

struct Worker {
    tx: SyncSender<Output>,
    handle: JoinHandle<io::Result<()>>,
}

#[derive(Default)]
struct Lane {
    worker: Option<Worker>,
}

impl Lane {
    fn submit(&mut self, output: Output) -> io::Result<()> {
        if self.worker.is_none() {
            let (tx, rx) = sync_channel::<Output>(0);
            let worker = std::thread::Builder::new()
                .name("import-sync".into())
                .spawn(move || {
                    for output in rx {
                        output.flush()?;
                    }
                    Ok(())
                });
            let Ok(worker) = worker else {
                return output.flush();
            };
            self.worker = Some(Worker { tx, handle: worker });
        }
        if self.worker.as_ref().unwrap().tx.send(output).is_err() {
            self.finish()?;
            return Err(io::Error::other("import sync stopped"));
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        let Some(Worker { tx, handle }) = self.worker.take() else {
            return Ok(());
        };
        drop(tx);
        handle
            .join()
            .map_err(|_| io::Error::other("import sync failed"))?
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        // On cancellation or an earlier error, join before staging is unlocked.
        let _ = self.finish();
    }
}

// Independent fsync calls can share a filesystem transaction. Rendezvous
// channels bound the backlog to one active file per lane, no queued data.
#[derive(Default)]
pub(super) struct FlushQueue {
    lanes: [Lane; 2],
    next: usize,
}

impl FlushQueue {
    pub(super) fn submit(&mut self, file: File, parent: Option<Dir>, bytes: u64) -> io::Result<()> {
        let output = Output(file, parent);
        if bytes >= 4 * 1024 * 1024 {
            return output.flush();
        }
        let lane = &mut self.lanes[self.next];
        self.next ^= 1;
        lane.submit(output)
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        let a = self.lanes[0].finish();
        a.and(self.lanes[1].finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deferred_error_must_reach_the_owner() -> io::Result<()> {
        let mut queue = FlushQueue::default();
        queue.submit(File::open("/dev/null")?, None, 1)?;
        assert!(queue.finish().is_err());
        assert!(queue.lanes.iter().all(|lane| lane.worker.is_none()));
        Ok(())
    }
}
