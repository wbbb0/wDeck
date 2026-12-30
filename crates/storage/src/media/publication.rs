use super::*;
use std::io::{BufReader, Seek};

#[derive(Serialize, Deserialize, Debug)]
pub(super) struct Record {
    pub metadata: Metadata,
    pub jpeg: bool,
    pub folder: Stamp,
    pub image: Stamp,
    pub json: Stamp,
}

impl Record {
    pub(super) fn name(&self) -> String {
        format!("wDeck-{}", self.metadata.uuid.simple())
    }
    pub(super) fn image(&self) -> String {
        format!("{}.{}", self.name(), if self.jpeg { "jpg" } else { "png" })
    }
    pub(super) fn json(&self) -> String {
        format!("{}.json", self.name())
    }
    fn linked(&self, dir: &Dir) -> Result<()> {
        ensure!(
            pair(dir, &self.image(), &self.json()),
            "incomplete media package"
        );
        let image = regular(dir, &self.image())?;
        let json = regular(dir, &self.json())?;
        ensure!(
            Stamp::of(&image.metadata()?).same_after_remount(self.image)
                && Stamp::of(&json.metadata()?).same_after_remount(self.json)
                && Stamp::of(&dir.metadata()?).same_after_rename(self.folder),
            "media package changed"
        );
        Ok(())
    }
}

pub struct Prepared {
    store: OpenLibrary,
    stage: Dir,
    pub(super) record: Record,
    cancel: Cancellation,
    published: bool,
}

impl Library {
    /// Serialize a single external file publication with capture and recovery.
    /// Prepare and validate the file before entering this short critical section.
    pub fn with_external_publish<T>(
        &self,
        cancel: &Cancellation,
        publish: impl FnOnce(&Dir) -> T,
    ) -> Result<T> {
        cancel.check()?;
        let store = self.open()?;
        store.lock()?;
        store.check_capacity(MAX_INDEX, cancel)?;
        cancel.check()?;
        Ok(publish(&store.root.open()?))
    }

    pub fn prepare(
        &self,
        png: &Path,
        shot: Shot,
        format: Format,
        cancel: &Cancellation,
    ) -> Result<Prepared> {
        let store = self.open()?;
        let stage = store
            .dir
            .ensure_child(OsStr::new(".wdeck-staging"), 0o700)?;
        stage.check_private()?;
        store.dir.sync()?;
        // Unnamed files vanish on process death before a durable intent exists.
        let mut image = stage.create_unnamed_file(0o600)?;
        let metadata = codec::encode(png, shot, format, cancel, &mut image)?;
        let reader = image::ImageReader::new(BufReader::new(&image)).with_guessed_format()?;
        ensure!(
            reader.into_dimensions()? == (metadata.width, metadata.height),
            "invalid encoded image"
        );
        let mut json = stage.create_unnamed_file(0o600)?;
        let bytes = serde_json::to_vec(&metadata)?;
        json.write_all(&bytes)?;
        json.sync_all()?;
        json.rewind()?;
        let mut check = Vec::new();
        (&json).take(MAX_RECORD).read_to_end(&mut check)?;
        ensure!(check == bytes, "invalid capture sidecar");
        cancel.check()?;
        store.lock()?;
        let name = format!("wDeck-{}", metadata.uuid.simple());
        let folder = stage.mkdir(OsStr::new(&name), 0o700)?;
        folder.check_private()?;
        let record = Record {
            metadata,
            jpeg: matches!(format, Format::Jpeg(_)),
            folder: Stamp::of(&folder.metadata()?),
            image: Stamp::of(&image.metadata()?),
            json: Stamp::of(&json.metadata()?),
        };
        // The initial stamps identify the inodes even if only one link was made.
        if let Err(error) = write_record(&store.pending, &name, &record) {
            if stage
                .child(OsStr::new(&name))
                .and_then(|d| d.identity())
                .ok()
                == Some(folder.identity()?)
            {
                let _ = stage.unlink(OsStr::new(&name), true);
            }
            return Err(error);
        }
        let mut prepared = Prepared {
            store,
            stage,
            record,
            cancel: cancel.clone(),
            published: false,
        };
        let record = &mut prepared.record;
        folder.link_unnamed_file(&image, OsStr::new(&record.image()))?;
        folder.link_unnamed_file(&json, OsStr::new(&record.json()))?;
        folder.sync()?;
        prepared.stage.sync()?;
        record.folder = Stamp::of(&folder.metadata()?);
        record.image = Stamp::of(&image.metadata()?);
        record.json = Stamp::of(&json.metadata()?);
        record.linked(&folder)?;
        write_record(&prepared.store.pending, &format!("{name}.ready"), record)?;
        cancel.check()?;
        Ok(prepared)
    }
}

impl Prepared {
    #[cfg(test)]
    pub(super) fn commit(self) -> Result<Entry> {
        self.commit_with_check(|| Ok(()))
    }

    pub fn commit_with_check(mut self, authorize: impl FnOnce() -> Result<()>) -> Result<Entry> {
        let name = self.record.name();
        let leaf = OsStr::new(&name);
        self.store.check_capacity(MAX_INDEX, &self.cancel)?;
        authorize()?;
        let dir = self.store.root.open()?;
        let stage = dir.child(OsStr::new(".wdeck-staging"))?;
        ensure!(
            stage.identity()? == self.stage.identity()?,
            "capture stage changed"
        );
        self.record.linked(&stage.child(leaf)?)?;
        self.cancel.check()?;
        stage.rename_noreplace(leaf, &dir, leaf)?;
        self.published = true;
        dir.sync()?;
        stage.sync()?;
        self.store.finish(&self.record)
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.store.discard(&self.record, &self.stage);
        }
    }
}

impl OpenLibrary {
    // Count without allocating/sorting a full listing for a capture. Private
    // staging and bookkeeping must not use the last visible slot themselves.
    fn check_capacity(&self, max: usize, cancel: &Cancellation) -> Result<()> {
        let count = |dir: &Dir, exempt: &[&str]| -> Result<usize> {
            let mut total = 0;
            for item in dir.read_dir()? {
                cancel.check()?;
                let name = item?.file_name();
                if !exempt.iter().any(|n| name == *n) {
                    total += 1;
                    ensure!(total < max, "media capacity reached");
                }
            }
            Ok(total)
        };
        count(&self.dir, &[".wdeck-staging"])?;
        count(&self.index, &["origin", "pending"])?;
        Ok(())
    }

    fn lock(&self) -> Result<()> {
        // Different scans may run while a capture waits for Session approval.
        // A short, nonblocking lock keeps recovery off a live worker's stage.
        if unsafe { libc::flock(self.pending.raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn clear(&self, name: &str) -> Result<()> {
        let ready = format!("{name}.ready");
        if self.pending.has_name(OsStr::new(&ready))? {
            self.pending.unlink(OsStr::new(&ready), false)?;
        }
        self.pending.unlink(OsStr::new(name), false)?;
        self.pending.sync()?;
        Ok(())
    }

    fn finish(&self, record: &Record) -> Result<Entry> {
        let name = record.name();
        let folder = self.dir.child(OsStr::new(&name))?;
        record.linked(&folder)?;
        self.dir.sync()?;
        self.root.open()?;
        let entry = self.owned(record)?;
        ensure!(entry.can_trash(), "media package changed during commit");
        let target = OsStr::new(&name);
        if self.index.has_name(target)? {
            let old: Record = read_record(&self.index, &name)?;
            ensure!(
                serde_json::to_vec(&old)? == serde_json::to_vec(record)?,
                "media index conflict"
            );
        } else {
            write_record(&self.index, &name, record)?;
        }
        self.clear(&name)?;
        Ok(entry)
    }

    fn discard(&self, record: &Record, stage: &Dir) -> Result<()> {
        let name = record.name();
        let leaf = OsStr::new(&name);
        if stage.has_name(leaf)? {
            let folder = stage.child(leaf)?;
            folder.check_private()?;
            ensure!(
                folder.metadata()?.ino() == record.folder.object().1,
                "capture stage replaced"
            );
            let mut known = Vec::new();
            for item in folder.entries(2)? {
                let item = item.to_str().context("invalid staged capture")?;
                let stamp = if item == record.image() {
                    record.image
                } else {
                    ensure!(item == record.json(), "unknown capture file");
                    record.json
                };
                let current = Stamp::of(&regular(&folder, item)?.metadata()?);
                ensure!(current.same_after_rename(stamp), "staged capture changed");
                known.push((item.to_owned(), current));
            }
            for (item, stamp) in known {
                ensure!(
                    Stamp::of(&regular(&folder, &item)?.metadata()?) == stamp,
                    "staged capture changed"
                );
                folder.unlink(OsStr::new(&item), false)?;
            }
            folder.sync()?;
            ensure!(
                stage.child(leaf)?.identity()? == folder.identity()?,
                "capture stage changed"
            );
            stage.unlink(leaf, true)?;
            stage.sync()?;
        }
        self.clear(&name)
    }

    pub(super) fn recover(&self, cancel: &Cancellation) -> Result<()> {
        if self.lock().is_err() {
            return Ok(());
        }
        for entry in self.pending.entries(128)? {
            cancel.check()?;
            let Some(name) = entry.to_str().filter(|name| !name.ends_with(".ready")) else {
                continue;
            };
            let Ok(record) = read_record::<Record>(&self.pending, name) else {
                continue;
            };
            if record.name() != name {
                continue;
            }
            if self.dir.has_name(&entry)? {
                if let Ok(ready) = read_record::<Record>(&self.pending, &format!("{name}.ready")) {
                    if ready.name() == name {
                        let _ = self.finish(&ready);
                    }
                } else if self.index.has_name(&entry)? && self.owned(&record).is_ok() {
                    let _ = self.clear(name);
                }
            } else if let Ok(stage) = self.dir.child(OsStr::new(".wdeck-staging")) {
                let _ = self.discard(&record, &stage);
            }
        }
        // Release before the potentially long scan.
        if unsafe { libc::flock(self.pending.raw_fd(), libc::LOCK_UN) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn capacity_counts_publications_and_reserved_index_slots_separately() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let library = Library::new(tmp.path().join("gallery"), tmp.path().to_owned());
        let store = library.open()?;
        let cancel = Cancellation::default();
        store.dir.mkdir(OsStr::new(".wdeck-staging"), 0o700)?;
        store.check_capacity(1, &cancel)?;
        let name = OsStr::new("file.mp4");
        store.dir.create_file(name, 0o600)?;
        assert!(store.check_capacity(1, &cancel).is_err());
        assert_eq!(library.scan(&cancel)?.len(), 1);
        store.dir.unlink(name, false)?;
        store.index.create_file(name, 0o600)?;
        assert!(store.check_capacity(1, &cancel).is_err());
        store.check_capacity(2, &cancel)?;
        Ok(())
    }

    #[test]
    fn lost_worker_recovers_only_published_pairs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let png = temp.path().join("in.png");
        image::RgbImage::new(2, 2).save(&png)?;
        let library = Library::new(temp.path().join("gallery"), temp.path().to_owned());
        let cancel = Cancellation::default();
        let shot = Shot {
            captured_ms: 7,
            game: None,
        };
        let mut aborted = library.prepare(&png, shot.clone(), Format::Png, &cancel)?;
        // Suppress Drop as if the process died before the publication rename.
        aborted.published = true;
        drop(aborted);
        assert!(library.scan(&cancel)?.is_empty());
        let mut renamed = library.prepare(&png, shot.clone(), Format::Png, &cancel)?;
        let name = renamed.record.name();
        renamed
            .stage
            .rename_noreplace(OsStr::new(&name), &renamed.store.dir, OsStr::new(&name))?;
        renamed.published = true;
        drop(renamed);
        let found = library.scan(&cancel)?;
        assert_eq!(found.len(), 1);
        assert!(found[0].can_trash());
        assert!(library.scan(&cancel)?[0].matches(&found[0]));
        let collision = library.prepare(&png, shot, Format::Png, &cancel)?;
        let occupied = library.root.join(collision.record.name());
        fs::write(&occupied, b"unrelated")?;
        assert!(collision.commit().is_err());
        assert_eq!(fs::read(occupied)?, b"unrelated");
        assert_eq!(
            fs::read_dir(library.root.join(".wdeck-staging"))?.count(),
            0
        );
        fs::rename(&library.root, temp.path().join("detached"))?;
        assert!(library.scan(&cancel).is_err());
        assert!(!library.root.exists());
        fs::create_dir(&library.root)?;
        assert!(library.scan(&cancel).is_err());
        assert!(found[0].open().is_err());
        Ok(())
    }
}
