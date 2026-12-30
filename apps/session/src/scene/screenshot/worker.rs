use super::*;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

const RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Work {
    pub screen: Screen,
    pub runtime: PathBuf,
    pub library: media::Library,
    pub shot: media::Shot,
    pub format: media::Format,
    pub cancel: Cancellation,
    pub due: Instant,
}

impl Work {
    pub(super) fn spawn(self) -> std::io::Result<Receiver<Report>> {
        let (tx, rx) = bounded(1);
        thread::Builder::new()
            .name("screenshot".into())
            .spawn(move || {
                // Never log media paths, window titles or metadata.
                let result = self.execute(&tx).ok().map(Box::new);
                let _ = tx.send(Report::Finished(result));
            })?;
        Ok(rx)
    }

    fn execute(self, tx: &Sender<Report>) -> Result<media::Entry> {
        self.cancel.check()?;
        let request_by = self.due + MAX_DELAY;
        let deadline = self.due + DEADLINE;
        ensure!(Instant::now() <= request_by);
        let temp = Temporary::create(&self.runtime)?;
        let capture = perf::Screenshot::open().context("unavailable compositor")?;
        let interrupt = capture.interrupt()?;
        let mode = match self.screen.subject {
            Subject::Public(..) => perf::ScreenshotMode::FullComposition,
            Subject::Game { .. } => perf::ScreenshotMode::BasePlane,
        };
        let check_window = || {
            self.cancel.check()?;
            let s = self.screen;
            ensure!(platform::screenshot_matches(
                None, s.window, s.app_id, s.pid, s.start
            ));
            Ok::<_, anyhow::Error>(())
        };
        check_window()?;
        temp.check_empty()?;
        ask(tx, request_by, |reply| Report::Request(interrupt, reply))?;
        self.cancel.check()?;
        ensure!(Instant::now() <= request_by);
        capture
            .take(&temp.png, mode, Instant::now() + RECEIPT_TIMEOUT)
            .map_err(anyhow::Error::msg)?;
        check_window()?;
        temp.check_written()?;
        ask(tx, deadline, Report::Received)?;
        let prepared = self
            .library
            .prepare(&temp.png, self.shot, self.format, &self.cancel)?;
        drop(temp);
        prepared.commit_with_check(|| {
            check_window()?;
            ask(tx, deadline, Report::Commit)
        })
    }
}

fn ask(
    tx: &Sender<Report>,
    deadline: Instant,
    report: impl FnOnce(Sender<()>) -> Report,
) -> Result<()> {
    let (reply, permit) = bounded(1);
    ensure!(Instant::now() <= deadline && tx.try_send(report(reply)).is_ok());
    permit.recv_deadline(deadline)?;
    Ok(())
}

/// The compositor broadcasts the name and can keep writing after disconnect.
/// Never reuse a name or recursively remove a possibly replaced directory.
struct Temporary {
    png: PathBuf,
    directory: PathBuf,
    identity: (u64, u64),
}

fn owned(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid does not take pointers or retain any state.
    meta.uid() == unsafe { libc::geteuid() }
}

fn private(path: &Path) -> Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir() && owned(&meta) && meta.mode() & 0o777 == 0o700);
    Ok((meta.dev(), meta.ino()))
}

impl Temporary {
    fn create(runtime: &Path) -> Result<Self> {
        ensure!(runtime.is_absolute());
        private(runtime)?;
        let directory = runtime.join(Uuid::new_v4().simple().to_string());
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self {
            identity: private(&directory)?,
            png: directory.join(format!("{}.png", Uuid::new_v4().simple())),
            directory,
        })
    }

    fn check_empty(&self) -> Result<()> {
        ensure!(private(&self.directory)? == self.identity);
        ensure!(fs::symlink_metadata(&self.png)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
        Ok(())
    }

    fn check_written(&self) -> Result<()> {
        ensure!(private(&self.directory)? == self.identity);
        let meta = fs::symlink_metadata(&self.png)?;
        ensure!(meta.is_file() && owned(&meta) && meta.nlink() == 1 && meta.len() > 0);
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if private(&self.directory).ok() != Some(self.identity) {
            return;
        }
        // Close the path before looking for a late write. If the compositor
        // already created the file, the directory cannot be removed yet.
        if fs::remove_dir(&self.directory).is_ok()
            || private(&self.directory).ok() != Some(self.identity)
        {
            return;
        }
        if fs::symlink_metadata(&self.png).is_ok_and(|m| owned(&m) && m.is_file() && m.nlink() == 1)
        {
            let _ = fs::remove_file(&self.png);
        }
        let _ = fs::remove_dir(&self.directory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn late_writes_cannot_recreate_cancelled_paths_or_touch_a_new_request() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let first = Temporary::create(root.path())?;
        first.check_empty()?;
        let late = first.png.clone();
        fs::write(&late, b"partial")?;
        first.check_written()?;
        drop(first);
        let next = Temporary::create(root.path())?;
        assert!(fs::write(late, b"late").is_err());
        next.check_empty()?;
        Ok(())
    }

    #[test]
    fn foreign_links_and_directory_replacements_are_never_followed_or_removed() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let temp = Temporary::create(root.path())?;
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"untouched")?;
        symlink(&foreign, &temp.png)?;
        assert!(temp.check_empty().is_err());
        assert!(temp.check_written().is_err());
        fs::remove_file(&temp.png)?;
        fs::hard_link(&foreign, &temp.png)?;
        assert!(temp.check_written().is_err());
        fs::rename(&temp.directory, root.path().join("moved"))?;
        fs::DirBuilder::new().mode(0o700).create(&temp.directory)?;
        let path = temp.png.clone();
        fs::write(&path, b"replacement")?;
        assert!(temp.check_written().is_err());
        drop(temp);
        assert_eq!(fs::read(path)?, b"replacement");
        assert_eq!(fs::read(foreign)?, b"untouched");
        Ok(())
    }
}
