//! Local half of a download. Only this module opens the job's private room.
//! The reader supplies components and byte slices, never local destination paths.
use super::*;
use std::{collections::HashSet, io::Write};

pub fn input_path(
    root: &Path,
    id: JobId,
    mode: ImportMode,
    directory: bool,
    name: &str,
) -> Result<PathBuf> {
    let room = root.join(STAGING).join(id.to_string());
    component_key(name)?;
    match (mode, directory) {
        (ImportMode::Copy, true) => Ok(room.join(PAYLOAD)),
        (ImportMode::Copy, false) => Ok(room.join(PAYLOAD).join(name)),
        (ImportMode::ExtractRar, false) => {
            let first = crate::rar::normalized_first(name)?;
            Ok(room.join("received").join(first))
        }
        _ => Err(problem(
            Issue::Unsupported,
            "network inputs require copy or extraction",
        )),
    }
}
pub struct Sink<'a> {
    dir: &'a Dir,
    options: &'a WorkOptions,
    cancel: &'a Cancellation,
    keys: HashSet<String>,
    flush: crate::flush::FlushQueue,
    bytes: u64,
}
impl Sink<'_> {
    fn claim(&mut self, path: &Path) -> Result<(Dir, OsString)> {
        self.cancel.check()?;
        let limits = self.options.limits;
        if self.keys.len() >= limits.entries {
            return Err(problem(Issue::Limit, "too many items"));
        }
        if !self.keys.insert(path_key(path, limits.depth)?) {
            return Err(problem(Issue::Conflict, "conflicting download names"));
        }
        Ok(self.dir.path_parent(path, false)?)
    }
    pub fn directory(&mut self, path: &Path) -> Result<()> {
        let (dir, name) = self.claim(path)?;
        dir.mkdir(&name, 0o755)?.sync()?;
        dir.sync()?;
        Ok(())
    }
    pub fn file(
        &mut self,
        path: &Path,
        stream: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let (dir, name) = self.claim(path)?;
        let mut output = dir.create_file(&name, 0o600)?;
        let limits = self.options.limits;
        let mut reserved_remaining = 0;
        let start = self.bytes;
        stream(&mut |chunk| {
            self.cancel.check()?;
            self.bytes = self
                .bytes
                .checked_add(chunk.len() as u64)
                .filter(|v| *v <= limits.bytes)
                .ok_or_else(|| problem(Issue::Limit, "download too large"))?;
            let chunk_size = chunk.len() as u64;
            if reserved_remaining < chunk_size {
                // Check a full window up front. Near the reserve, check each
                // write individually so even a small final file can finish.
                let window = chunk_size.max(4 * 1024 * 1024);
                reserved_remaining =
                    if crate::tree::check_space(&dir, window, limits.keep_free_bytes).is_ok() {
                        window
                    } else {
                        crate::tree::check_space(&dir, chunk_size, limits.keep_free_bytes)?;
                        chunk_size
                    };
            }
            reserved_remaining -= chunk_size;
            output.write_all(chunk)?;
            self.options
                .progress(WorkPhase::Copy, self.bytes, self.keys.len());
            Ok(())
        })?;
        self.options.copied_entry(path, &dir, &output);
        self.flush.submit(output, Some(dir), self.bytes - start)?;
        Ok(())
    }
}
pub fn prepare(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    fetch: impl FnOnce(&mut Sink) -> Result<()>,
) -> Result<Prepared> {
    if !matches!(job.state, JobState::Pending | JobState::Waiting) {
        return Err(problem(Issue::Busy, "not preparing"));
    }
    options.limits.validate()?;
    validate_plan(&job.plan, false)?;
    let mode = job.plan.mode;
    let archive = mode == ImportMode::ExtractRar;
    let root = job
        .plan
        .library_root
        .as_deref()
        .ok_or_else(|| problem(Issue::Review, "missing library"))?;
    let name = job
        .plan
        .source
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let directory = job.source_kind == Some(SourceKind::Directory);
    if job.source_kind.is_none()
        || job.plan.source != input_path(root, job.id, mode, directory, name)?
    {
        return Err(problem(Issue::UnsafePath, "invalid private input"));
    }
    check_job_library(job, protected, cancel)?;
    let library = open_library(job)?;
    let stage = Stage::open(&library, job.id, true)?;
    let folder = OsStr::new(if archive { "received" } else { PAYLOAD });
    let seal = OsStr::new("received.complete");
    let (input, manifest) = if stage.room.has_name(seal)? {
        let dir = stage.room.child(folder)?;
        let mut digest = Vec::new();
        stage.room.read(seal)?.take(33).read_to_end(&mut digest)?;
        let manifest = scan_dir(&dir, options.limits, cancel)?;
        if digest != manifest.content_digest() {
            return Err(problem(Issue::SourceChanged, "local input changed"));
        }
        (dir, manifest)
    } else {
        stage.clear_payload()?;
        let dir = stage
            .room
            .mkdir(folder, if archive { 0o700 } else { 0o755 })?;
        let mut sink = Sink {
            dir: &dir,
            options,
            cancel,
            keys: HashSet::new(),
            flush: Default::default(),
            bytes: 0,
        };
        fetch(&mut sink)?;
        sink.flush.finish()?;
        cancel.check()?;
        dir.sync()?;
        let manifest = scan_dir(&dir, options.limits, cancel)?;
        let digest = manifest.content_digest();
        let tmp = OsStr::new("received.tmp");
        let mut f = stage.room.create_file(tmp, 0o600)?;
        f.write_all(&digest)?;
        f.sync_all()?;
        stage.room.rename_noreplace(tmp, &stage.room, seal)?;
        stage.room.sync()?;
        stage.parent.sync()?;
        (dir, manifest)
    };
    let source = if directory {
        stage.payload()?.1
    } else {
        Binding::of(&input.read(OsStr::new(name))?)?
    };
    if open_source(&job.plan, job.source_kind)?.3 != source {
        return Err(problem(
            Issue::SourceChanged,
            "invalid private input binding",
        ));
    }
    let (payload, volumes, tree) = if archive {
        let output = OsStr::new(PAYLOAD);
        if stage.room.has_name(output)? {
            remove_child(&stage.room, output, 70)?
        }
        let payload = stage.room.mkdir(output, 0o755)?;
        let volumes = extract(
            &input,
            OsStr::new(name),
            &stage.room,
            &payload,
            options,
            cancel,
            true,
        )?;
        let tree = scan_dir(&payload, options.limits, cancel)?;
        (payload, Some(volumes), tree)
    } else {
        (input, None, manifest)
    };
    payload.sync()?;
    stage.room.sync()?;
    Ok(Prepared {
        job_id: job.id,
        generation: job.generation,
        entries: tree.candidates(),
        bytes: tree.bytes,
        origin: RootIdentity::from_dir(&payload)?,
        strategy: Strategy::Payload,
        source,
        library: Some(library.identity()?),
        artifact: stage.payload()?.1,
        tree,
        archive: volumes,
        limits: options.limits,
        approved_move: false,
        downloaded: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        create_prepared_idempotent, install_schema, prepare_job_creation_with_source_kind,
        ImportPlan,
    };
    #[test]
    fn only_complete_unchanged_input_survives_retry() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = JobId::new_v4();
        let source = input_path(root, id, ImportMode::Copy, true, "game")?;
        let plan = ImportPlan {
            source: source.clone(),
            library_root: Some(root.into()),
            destination: None,
            mode: ImportMode::Copy,
        };
        let pending =
            prepare_job_creation_with_source_kind(plan, None, Some(SourceKind::Directory))?;
        let job = create_prepared_idempotent(&db, id, pending)?;
        let opts = WorkOptions::default();
        let cancel = Cancellation::default();
        let run = |sink: &mut Sink<'_>| sink.file(Path::new("game.exe"), |write| write(b"fixture"));
        assert!(prepare(&job, &opts, &cancel, &[], |sink| sink
            .directory(Path::new("../escape")))
        .is_err());
        assert!(prepare(&job, &opts, &cancel, &[], |sink| {
            run(sink)?;
            sink.file(Path::new("GAME.EXE"), |write| write(b"collision"))
        })
        .is_err());
        assert!(!source.parent().unwrap().join("received.complete").exists());
        let (send, recv) = std::sync::mpsc::channel();
        let watch = WorkOptions {
            on_entry: Some(std::sync::Arc::new(move |preview| {
                send.send(preview).unwrap()
            })),
            ..WorkOptions::default()
        };
        let altered = prepare(&job, &watch, &cancel, &[], |sink| {
            sink.file(Path::new("game.exe"), |write| {
                write(b"fixture")?;
                assert!(recv.try_recv().is_err());
                Ok(())
            })?;
            let preview = recv.try_recv()?;
            let mut bytes = Vec::new();
            preview.open()?.read_to_end(&mut bytes)?;
            assert_eq!(bytes, b"fixture");
            std::fs::write(source.join("game.exe"), b"replaced")?;
            assert!(preview.open().is_err());
            Err(anyhow::anyhow!("discard altered test stage"))
        })
        .unwrap_err();
        assert_eq!(altered.to_string(), "discard altered test stage");
        prepare(&job, &opts, &cancel, &[], run)?;
        prepare(&job, &opts, &cancel, &[], |_| {
            panic!("complete input must not reconnect")
        })?;
        std::fs::write(source.join("game.exe"), b"changed")?;
        let err = prepare(&job, &opts, &cancel, &[], |_| panic!("tampered input"))
            .err()
            .unwrap();
        assert_eq!(crate::issue(&err), Issue::SourceChanged);
        Ok(())
    }
}
