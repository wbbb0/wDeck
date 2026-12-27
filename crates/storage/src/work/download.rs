//! Local half of a download. Only this module opens the job's private room.
//! The reader supplies components and byte slices, never local destination paths.
use super::*;
use crate::relocation::{check_payload_activity, Changes};
use crate::tree::{scan_inventory, Item};
use crate::{DownloadProgress, Reread};
use checkpoints::{Checkpoints, Index, Saved};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
};

mod checkpoints;
mod supplements;
use supplements::{Proof, Supplements};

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
            let selected = crate::rar::normalized_selected(name)?;
            Ok(room.join("received").join(selected))
        }
        _ => Err(problem(
            Issue::Unsupported,
            "network inputs require copy or extraction",
        )),
    }
}
/// Old jobs pointed at the normalized first volume. Never reinterpret a
/// previous binding as another path, even if a new first volume appears.
pub fn matches_input(job: &Job, root: &Path, directory: bool, name: &str) -> Result<bool> {
    let mode = job.plan.mode;
    let path = input_path(root, job.id, mode, directory, name)?;
    Ok(job.plan.source == path
        || (mode == ImportMode::ExtractRar
            && job.plan.source == path.with_file_name(crate::rar::normalized_first(name)?)))
}

struct Resume {
    checkpoints: Checkpoints,
    pending: Vec<(usize, Saved, u64, u64)>,
    report: DownloadProgress,
}

#[derive(Clone, Copy)]
pub struct RemoteFile {
    pub index: usize,
    pub size: Option<u64>,
    pub version: Option<[u8; 32]>,
    pub reuse: Reuse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reuse {
    Disabled,
    Verified,
    Sampled,
}

type Probes = Vec<(u64, Vec<u8>)>;

const CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;
const SYNC_FILES: usize = 16;
const PROBE_BYTES: usize = 64 * 1024;
/// Smaller prefixes cannot have four non-overlapping sample windows.
pub fn can_sample(bytes: u64) -> bool {
    bytes > 4 * PROBE_BYTES as u64
}

struct Content {
    hash: Sha256,
    header: [u8; 4],
    bytes: u64,
}

impl Content {
    fn empty() -> Self {
        Self {
            hash: Sha256::new(),
            header: [0; 4],
            bytes: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.bytes < self.header.len() as u64 {
            let at = self.bytes as usize;
            let size = (self.header.len() - at).min(chunk.len());
            self.header[at..at + size].copy_from_slice(&chunk[..size]);
        }
        self.hash.update(chunk);
        self.bytes += chunk.len() as u64;
    }

    fn digest(&self) -> [u8; 32] {
        self.hash.clone().finalize().into()
    }
}

pub struct Sink<'a> {
    dir: Dir,
    stage: &'a Stage,
    folder: &'a OsStr,
    archive: bool,
    options: &'a WorkOptions,
    cancel: &'a Cancellation,
    keys: HashSet<String>,
    flush: crate::flush::FlushQueue,
    written: Tree,
    changes: Option<Changes>,
    resume: Option<Resume>,
    attachments: Supplements,
}

impl Sink<'_> {
    /// Called once for a complete, deterministic plan before any remote body.
    pub fn begin_resume(&mut self, key: [u8; 32], files: usize, total: Option<u64>) -> Result<()> {
        if files > self.options.limits.entries
            || total.is_some_and(|bytes| bytes > self.options.limits.bytes)
            || !self.keys.is_empty()
            || self.resume.is_some()
        {
            return Err(problem(Issue::Limit, "invalid download plan size"));
        }
        let room = &self.stage.room;
        let index = Checkpoints::open(room, &key, files)?;
        let report = DownloadProgress {
            total,
            restarted: match &index {
                Index::Changed => Some(Reread::Source),
                Index::Damaged => Some(Reread::Local),
                Index::Missing if self.dir.read_dir()?.next().transpose()?.is_some() => {
                    Some(Reread::NoCheckpoint)
                }
                _ => None,
            },
            ..DownloadProgress::default()
        };
        // Drop the last attempt's estimate before discarding its files. Even
        // creating the replacement index can fail (for example, out of space).
        self.options.download_progress(report, self.keys.len());
        let checkpoints = match index {
            Index::Found(index) => {
                // Reused files were written before this attempt's watch was set.
                self.changes = None;
                index
            }
            _ => {
                self.stage.clear_payload()?;
                self.dir = room.mkdir(self.folder, if self.archive { 0o700 } else { 0o755 })?;
                self.changes = download_watch(&self.dir);
                crate::tree::check_space(room, 4096, self.options.limits.keep_free_bytes)?;
                Checkpoints::create(room, &key, files)?
            }
        };
        self.resume = Some(Resume {
            checkpoints,
            pending: Vec::new(),
            report,
        });
        Ok(())
    }

    pub fn invalidate_resume(&mut self) -> Result<()> {
        if self.recovering() {
            return Ok(());
        }
        Checkpoints::remove(&self.stage.room)?;
        // The new listing can fail before begin_resume, while the owner
        // still has an estimate from an earlier attempt.
        let old = self.resume.take().map(|r| r.report).unwrap_or_default();
        self.options.download_progress(
            DownloadProgress {
                downloaded: old.downloaded,
                total: old.total,
                restarted: Some(Reread::Source),
                ..DownloadProgress::default()
            },
            self.keys.len(),
        );
        Ok(())
    }

    fn progress(&self) {
        if let Some(resume) = &self.resume {
            self.options
                .download_progress(resume.report, self.keys.len());
        } else if self.recovering() {
            self.options
                .progress(WorkPhase::Recover, self.written.bytes, self.keys.len());
        } else {
            self.options
                .progress(WorkPhase::Copy, self.written.bytes, self.keys.len());
        }
    }

    fn claim(&mut self, path: &Path) -> Result<(Dir, OsString)> {
        self.cancel.check()?;
        let limits = self.options.limits;
        self.attachments.check_extra(path)?;
        if self.keys.len() + self.attachments.originals() >= limits.entries {
            return Err(problem(Issue::Limit, "too many items"));
        }
        if !self.keys.insert(path_key(path, limits.depth)?) {
            return Err(problem(Issue::Conflict, "conflicting download names"));
        }
        Ok(self.dir.path_parent(path, false)?)
    }

    pub fn directory(&mut self, path: &Path) -> Result<()> {
        if self.archive {
            return Err(problem(
                Issue::UnsafePath,
                "invalid archive volume directory",
            ));
        }
        let (dir, name) = self.claim(path)?;
        let child = if self.resume.is_some() {
            dir.ensure_child(&name, 0o755)?
        } else {
            dir.mkdir(&name, 0o755)?
        };
        if self
            .changes
            .as_mut()
            .is_some_and(|changes| changes.watch_download(&child).is_err())
        {
            self.changes = None;
        }
        let metadata = child.metadata()?;
        child.sync()?;
        dir.sync()?;
        self.written.items.push(Item::directory(path, &metadata));
        Ok(())
    }

    pub fn file(
        &mut self,
        path: &Path,
        stream: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let mut stream = Some(stream);
        self.receive(path, None, |_, _, out| {
            stream.take().unwrap()(out)?;
            Ok(true)
        })
        .map(|_| ())
    }

    pub fn remote_file(
        &mut self,
        path: &Path,
        info: RemoteFile,
        stream: impl FnMut(u64, &[(u64, Vec<u8>)], &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<bool>,
    ) -> Result<bool> {
        if self.resume.is_none() {
            return Err(problem(Issue::SourceChanged, "missing download plan"));
        }
        self.receive(path, Some(info), stream)
    }

    fn receive(
        &mut self,
        path: &Path,
        remote: Option<RemoteFile>,
        mut stream: impl FnMut(
            u64,
            &[(u64, Vec<u8>)],
            &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<bool>,
    ) -> Result<bool> {
        let (dir, name) = self.claim(path)?;
        let start = self.written.bytes;
        if let Some(size) = remote.and_then(|file| file.size) {
            self.limit_bytes(start, size)?;
        }
        let source = remote.filter(|_| self.resume.is_some());
        let (mut sequence, saved) = match source {
            Some(file) => self.resume.as_ref().unwrap().checkpoints.read(file.index)?,
            None => (0, None),
        };
        let existing = if source.is_some() {
            checkpoints::reopen(&dir, &name)?
        } else {
            None
        };
        let mut body = Content::empty();
        let mut boundary = Vec::new();
        let mut restored = false;
        if let Some(info) = source {
            if let (Some(output), Some(record), Some(version)) = (&existing, saved, info.version) {
                let can_check = info.reuse == Reuse::Verified
                    || (info.reuse == Reuse::Sampled && can_sample(record.bytes));
                if can_check
                    && record.version == version
                    && info.size.is_some_and(|size| {
                        record.bytes <= size && (!record.complete || record.bytes == size)
                    })
                {
                    if let Some((verified, probes)) =
                        self.verify_prefix(output, record, info.reuse)?
                    {
                        let complete = record.complete
                            && (probes.is_empty()
                                || stream(record.bytes, &probes, &mut |_| {
                                    Err(problem(
                                        Issue::SourceChanged,
                                        "completed file probe returned a body",
                                    ))
                                })?);
                        if !record.complete || complete {
                            body = verified;
                            boundary = probes;
                            restored = true;
                        }
                        if complete {
                            let metadata = output.metadata()?;
                            self.written.bytes = self.limit_bytes(start, body.bytes)?;
                            self.written.items.push(Item::downloaded_file(
                                path,
                                &metadata,
                                body.digest(),
                                body.header,
                            ));
                            self.options.copied_entry(path, &dir, output);
                            let report = &mut self.resume.as_mut().unwrap().report;
                            report.retained += body.bytes;
                            report.durable += body.bytes;
                            self.progress();
                            return Ok(true);
                        }
                    }
                }
            }
            if !restored && (saved.is_some() || existing.is_some()) {
                let reason = match (saved, info.version) {
                    (_, None) => Reread::Unverified,
                    // An unsampleable file may have a pre-upgrade handle
                    // stamp instead of today's listing stamp. It always
                    // needs a full read, even when the source is unchanged.
                    _ if info.reuse == Reuse::Disabled
                        && info.size.is_some_and(|s| !can_sample(s)) =>
                    {
                        Reread::Unverified
                    }
                    (Some(saved), Some(version)) if saved.version != version => Reread::Source,
                    _ if info.reuse != Reuse::Verified => Reread::Unverified,
                    _ => Reread::Local,
                };
                self.resume.as_mut().unwrap().report.restarted = Some(reason);
                if saved.is_some() {
                    sequence = self.save_record(info.index, sequence, None)?;
                }
            }
        }
        let (mut output, mut named) = match existing {
            Some(file) => {
                self.changes = None;
                // A stale final binding stays private and is reused only as an
                // inode to write a new full file, after invalidating its record.
                file.set_len(body.bytes)?;
                (file, true)
            }
            None => self.new_output(&dir, &name)?,
        };
        output.seek(SeekFrom::Start(body.bytes))?;
        let mut next = body.bytes.saturating_add(CHECKPOINT_BYTES);
        let mut reserved_remaining = 0;
        let mut durable_here = body.bytes;
        let mut accepted = false;
        for attempt in 0..2 {
            let offset = body.bytes;
            let complete = stream(offset, &boundary, &mut |chunk| {
                self.cancel.check()?;
                if offset != 0 && !accepted {
                    self.keep_bytes(offset);
                    accepted = true;
                }
                let bytes = self.limit_bytes(start, body.bytes + chunk.len() as u64)?;
                if remote
                    .and_then(|file| file.size)
                    .is_some_and(|size| bytes - start > size)
                {
                    return Err(problem(
                        Issue::SourceChanged,
                        "download exceeded expected size",
                    ));
                }
                self.reserve(&dir, chunk.len() as u64, &mut reserved_remaining)?;
                output.write_all(chunk)?;
                body.push(chunk);
                self.written.bytes = bytes;
                if let Some(resume) = &mut self.resume {
                    resume.report.downloaded += chunk.len() as u64;
                }
                if let Some(info) = remote
                    .filter(|file| file.size.is_some_and(|size| size > body.bytes))
                    .filter(|_| body.bytes >= next)
                {
                    if let Some(version) = info.version {
                        if !named {
                            dir.link_unnamed_file(&output, &name)?;
                            named = true;
                        }
                        self.changes = None;
                        output.sync_all()?;
                        dir.sync()?;
                        sequence = self.save_record(
                            info.index,
                            sequence,
                            Some(Saved {
                                bytes: body.bytes,
                                version,
                                digest: body.digest(),
                                complete: false,
                            }),
                        )?;
                        self.durable_bytes(body.bytes - durable_here);
                        durable_here = body.bytes;
                    }
                    next = body.bytes.saturating_add(CHECKPOINT_BYTES);
                }
                self.progress();
                Ok(())
            })?;
            if complete {
                if offset != 0 && !accepted {
                    self.keep_bytes(offset);
                    accepted = true;
                }
                break;
            }
            if attempt != 0 || offset == 0 || body.bytes != offset || accepted {
                return Err(problem(Issue::SourceChanged, "invalid download restart"));
            }
            let info = remote.unwrap();
            sequence = self.save_record(info.index, sequence, None)?;
            self.resume.as_mut().unwrap().report.restarted = Some(Reread::Unverified);
            output.set_len(0)?;
            output.seek(SeekFrom::Start(0))?;
            body = Content::empty();
            boundary.clear();
            durable_here = 0;
            next = CHECKPOINT_BYTES;
            self.progress();
        }
        if remote
            .and_then(|file| file.size)
            .is_some_and(|size| body.bytes != size)
        {
            return Err(problem(
                Issue::SourceChanged,
                "download did not reach expected size",
            ));
        }
        let before = output.metadata()?;
        if !named {
            dir.link_unnamed_file(&output, &name)?;
        }
        let metadata = output.metadata()?;
        checkpoints::validate_file(&metadata)?;
        if metadata.len() != body.bytes
            || !Stamp::of(&metadata).same_after_rename(Stamp::of(&before))
        {
            return Err(problem(Issue::SourceChanged, "download output changed"));
        }
        let digest = body.digest();
        self.written.bytes = self.limit_bytes(start, body.bytes)?;
        self.written
            .items
            .push(Item::downloaded_file(path, &metadata, digest, body.header));
        if !self.recovering() {
            self.options.copied_entry(path, &dir, &output);
        }
        self.flush.submit(output, Some(dir), body.bytes)?;
        if let Some((info, version)) = remote.and_then(|info| {
            info.size
                .zip(info.version)
                .map(|(_, version)| (info, version))
        }) {
            let resume = self.resume.as_mut().unwrap();
            resume.pending.push((
                info.index,
                Saved {
                    bytes: body.bytes,
                    version,
                    digest,
                    complete: true,
                },
                sequence,
                durable_here,
            ));
            if resume.pending.len() >= SYNC_FILES || body.bytes >= CHECKPOINT_BYTES {
                self.finish_batch()?;
            }
        }
        Ok(accepted)
    }

    fn save_record(&self, index: usize, sequence: u64, entry: Option<Saved>) -> Result<u64> {
        if entry.is_some() {
            crate::tree::check_space(&self.stage.room, 4096, self.options.limits.keep_free_bytes)?;
        }
        let checkpoints = &self.resume.as_ref().unwrap().checkpoints;
        let written = checkpoints.record(index, sequence, entry)?;
        checkpoints.sync()?;
        Ok(written)
    }

    fn keep_bytes(&mut self, bytes: u64) {
        let report = &mut self.resume.as_mut().unwrap().report;
        report.retained += bytes;
        report.durable += bytes;
    }

    fn durable_bytes(&mut self, bytes: u64) {
        self.resume.as_mut().unwrap().report.durable += bytes;
    }

    fn finish_batch(&mut self) -> Result<()> {
        self.flush.finish()?;
        if let Some(resume) = &mut self.resume {
            if !resume.pending.is_empty() {
                crate::tree::check_space(
                    &self.stage.room,
                    4096 * resume.pending.len() as u64,
                    self.options.limits.keep_free_bytes,
                )?;
                let mut durable = 0;
                for &(index, saved, sequence, already) in &resume.pending {
                    resume.checkpoints.record(index, sequence, Some(saved))?;
                    durable += saved.bytes - already;
                }
                resume.checkpoints.sync()?;
                resume.pending.clear();
                resume.report.durable += durable;
            }
        }
        self.progress();
        Ok(())
    }

    fn limit_bytes(&self, start: u64, size: u64) -> Result<u64> {
        start
            .checked_add(size)
            .filter(|value| {
                *value
                    <= self
                        .options
                        .limits
                        .bytes
                        .saturating_sub(self.attachments.base_bytes())
            })
            .ok_or_else(|| problem(Issue::Limit, "download too large"))
    }

    fn reserve(&self, dir: &Dir, chunk: u64, remaining: &mut u64) -> Result<()> {
        if *remaining < chunk {
            let window = chunk.max(4 * 1024 * 1024);
            let floor = self.options.limits.keep_free_bytes;
            *remaining = if crate::tree::check_space(dir, window, floor).is_ok() {
                window
            } else {
                crate::tree::check_space(dir, chunk, floor)?;
                chunk
            };
        }
        *remaining -= chunk;
        Ok(())
    }

    fn new_output(&mut self, dir: &Dir, name: &OsStr) -> Result<(File, bool)> {
        if self.changes.is_some() {
            match self.stage.room.create_unnamed_file(0o600) {
                Ok(file) => return Ok((file, false)),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EOPNOTSUPP | libc::EINVAL | libc::EISDIR | libc::ENOSYS)
                    ) =>
                {
                    self.changes = None
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok((dir.create_file(name, 0o600)?, true))
    }

    fn verify_prefix(
        &self,
        mut file: &File,
        record: Saved,
        reuse: Reuse,
    ) -> Result<Option<(Content, Probes)>> {
        let before = file.metadata()?;
        if before.len() < record.bytes || (record.complete && before.len() != record.bytes) {
            return Ok(None);
        }
        let mut body = Content::empty();
        let mut buf = vec![0; 256 * 1024];
        let probes = self.probes(file, record, reuse)?;
        while body.bytes < record.bytes {
            self.cancel.check()?;
            let size = (record.bytes - body.bytes).min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..size])?;
            body.push(&buf[..size]);
        }
        if Stamp::of(&file.metadata()?) != Stamp::of(&before) || body.digest() != record.digest {
            return Ok(None);
        }
        Ok(Some((body, probes)))
    }

    fn probes(&self, file: &File, record: Saved, reuse: Reuse) -> Result<Probes> {
        if record.complete && reuse == Reuse::Verified {
            return Ok(Vec::new());
        }
        let size = (PROBE_BYTES as u64).min(record.bytes);
        let tail = record.bytes - size;
        let offsets = if reuse == Reuse::Sampled {
            vec![0, tail / 3, tail * 2 / 3, tail]
        } else {
            vec![tail]
        };
        let mut result = Vec::new();
        for offset in offsets {
            self.cancel.check()?;
            let mut bytes = vec![0; size as usize];
            file.read_exact_at(&mut bytes, offset)?;
            result.push((offset, bytes));
        }
        Ok(result)
    }
}

fn download_watch(dir: &Dir) -> Option<Changes> {
    if !dir.supports_live_stamps() {
        return None;
    }
    let mut changes = Changes::new().ok()?;
    changes.watch_download(dir).ok()?;
    Some(changes)
}
pub fn prepare(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    fetch: impl FnOnce(&mut Sink) -> Result<()>,
) -> Result<Prepared> {
    prepare_download(
        job,
        options,
        cancel,
        protected,
        FetchMode::Once,
        single(fetch),
    )
}

pub fn prepare_resumable(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    fetch: impl FnOnce(&mut Sink) -> Result<()>,
) -> Result<Prepared> {
    prepare_download(
        job,
        options,
        cancel,
        protected,
        FetchMode::Resumable,
        single(fetch),
    )
}

/// Only a failed local decode may request supplements. The primary
/// transport is released before any of the optional recovery passes.
pub fn prepare_recoverable(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    fetch: impl FnMut(&mut Sink) -> Result<()>,
) -> Result<Prepared> {
    prepare_download(
        job,
        options,
        cancel,
        protected,
        FetchMode::Recoverable,
        fetch,
    )
}

#[derive(Clone, Copy, PartialEq)]
enum FetchMode {
    Once,
    Resumable,
    Recoverable,
}

fn single(fetch: impl FnOnce(&mut Sink) -> Result<()>) -> impl FnMut(&mut Sink) -> Result<()> {
    let mut once = Some(fetch);
    move |sink| {
        once.take()
            .ok_or_else(|| problem(Issue::Review, "unexpected repeat download"))?(sink)
    }
}

fn prepare_download(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    kind: FetchMode,
    mut fetch: impl FnMut(&mut Sink) -> Result<()>,
) -> Result<Prepared> {
    let resumable = kind != FetchMode::Once;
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
        let resume = resumable && Checkpoints::exists(&stage.room)?;
        if !resume && !resumable {
            stage.clear_payload()?;
        }
        let dir = stage
            .room
            .ensure_child(folder, if archive { 0o700 } else { 0o755 })?;
        let changes = (!resume).then(|| download_watch(&dir)).flatten();
        let mut sink = Sink {
            dir,
            stage: &stage,
            folder,
            archive,
            options,
            cancel,
            keys: HashSet::new(),
            flush: Default::default(),
            written: Tree::empty(),
            changes,
            resume: None,
            attachments: Supplements::default(),
        };
        let fetched = fetch(&mut sink);
        // Even on a failed read, join the data flushes and commit completed
        // records before reporting any bytes as durable.
        let flushed = sink.finish_batch();
        flushed.and(fetched)?;
        let dir = sink.dir;
        cancel.check()?;
        dir.sync()?;
        if sink.keys.len() != sink.written.items.len() {
            return Err(problem(
                Issue::SourceChanged,
                "download output is incomplete",
            ));
        }
        let changes = sink.changes.filter(|changes| {
            changes.finish_download(&dir, &sink.written, cancel).is_ok()
                && check_payload_activity(&sink.written, cancel).is_ok()
        });
        let observed = if changes.is_some() {
            scan_inventory(&dir, options, cancel)?
        } else {
            scan_dir(&dir, options.limits, cancel)?
        };
        let mut manifest = sink.written;
        manifest.verify_download(&observed)?;
        let digest = manifest.content_digest();
        if archive {
            sink.attachments.seal(&stage.room, &manifest, digest)?;
        }
        let tmp = OsStr::new("received.tmp");
        if stage.room.has_name(tmp)? {
            stage.room.unlink(tmp, false)?;
        }
        let mut f = stage.room.create_file(tmp, 0o600)?;
        f.write_all(&digest)?;
        f.sync_all()?;
        if stage.room.child(folder)?.identity()? != dir.identity()?
            || changes.is_some_and(|changes| changes.check().is_err())
        {
            return Err(problem(
                Issue::SourceChanged,
                "download output changed before sealing",
            ));
        }
        cancel.check()?;
        stage.room.rename_noreplace(tmp, &stage.room, seal)?;
        stage.room.sync()?;
        stage.parent.sync()?;
        Checkpoints::remove(&stage.room)?;
        (dir, manifest)
    };
    if resumable {
        options.download_progress(
            DownloadProgress {
                completed: true,
                ..DownloadProgress::default()
            },
            0,
        );
    }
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
        let mut verified = None;
        let mut original_bytes = 0u64;
        let mut more = |dir: &Dir, bytes: u64, parity: bool| -> Result<()> {
            if kind != FetchMode::Recoverable {
                return Ok(());
            };
            let proof = match verified.take() {
                Some(proof) => proof,
                None => Proof::open(&stage.room, &manifest)?.ok_or_else(|| {
                    problem(
                        Issue::SourceChanged,
                        "reselect legacy archive to authorize recovery data",
                    )
                })?,
            };
            let mut sink = Sink {
                dir: dir.clone_handle()?,
                stage: &stage,
                folder: OsStr::new("rar-repair"),
                archive: true,
                options,
                cancel,
                keys: HashSet::new(),
                flush: Default::default(),
                written: Tree::empty(),
                changes: None,
                resume: None,
                attachments: Supplements::recovery(
                    proof,
                    bytes.saturating_add(original_bytes),
                    parity,
                ),
            };
            let fetched = fetch(&mut sink);
            sink.finish_batch().and(fetched)?;
            original_bytes = original_bytes
                .checked_add(sink.written.bytes)
                .ok_or_else(|| problem(Issue::Limit, "archive supplement too large"))?;
            verified = Some(sink.attachments.extend_proof(&sink.written)?);
            cancel.check()?;
            dir.sync()?;
            Ok(())
        };
        let volumes = extract(
            &input,
            OsStr::new(name),
            &stage.room,
            &payload,
            options,
            cancel,
            crate::rar::Origin::Sealed(&manifest, &mut more),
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
    fn durable_files_and_prefix_survive_interruption_and_only_verified_bytes_are_used() -> Result<()>
    {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let id = JobId::new_v4();
        let source = input_path(root, id, ImportMode::Copy, true, "game")?;
        let pending = prepare_job_creation_with_source_kind(
            ImportPlan {
                source: source.clone(),
                library_root: Some(root.into()),
                destination: None,
                mode: ImportMode::Copy,
            },
            None,
            Some(SourceKind::Directory),
        )?;
        let job = create_prepared_idempotent(&db, id, pending)?;
        let options = WorkOptions::default();
        let cancel = Cancellation::default();
        let small = b"small complete input";
        let block = vec![b'b'; 1024 * 1024];
        let keys = [("part1", 0), ("part2", 1), ("part3", 2)];
        let total = CHECKPOINT_BYTES + (2 * block.len() + keys.len() * small.len()) as u64;
        assert!(prepare_resumable(&job, &options, &cancel, &[], |sink| {
            sink.begin_resume([1; 32], 4, Some(total))?;
            for (name, index) in keys {
                sink.remote_file(
                    Path::new(name),
                    RemoteFile {
                        index,
                        size: Some(small.len() as u64),
                        version: Some([index as u8; 32]),
                        reuse: Reuse::Verified,
                    },
                    |offset, _, out| {
                        assert_eq!(offset, 0);
                        out(small)?;
                        Ok(true)
                    },
                )?;
            }
            sink.remote_file(
                Path::new("part4"),
                RemoteFile {
                    index: 3,
                    size: Some(CHECKPOINT_BYTES + 2 * block.len() as u64),
                    version: Some([3; 32]),
                    reuse: Reuse::Verified,
                },
                |offset, _, out| {
                    assert_eq!(offset, 0);
                    for _ in 0..(CHECKPOINT_BYTES / block.len() as u64 + 1) {
                        out(&block)?;
                    }
                    anyhow::bail!("synthetic network interruption")
                },
            )?;
            unreachable!()
        })
        .is_err());
        assert!(!source.parent().unwrap().join("received.complete").exists());
        // Write after the first committed checkpoint and corrupt only one
        // completed file. The other completed files retain their records.
        std::fs::write(source.join("part2"), vec![b'#'; small.len()])?;
        let mut transferred = 0;
        let result = prepare_resumable(&job, &options, &cancel, &[], |sink| {
            sink.begin_resume([1; 32], 4, Some(total))?;
            for (name, index) in keys {
                let reused = sink.remote_file(
                    Path::new(name),
                    RemoteFile {
                        index,
                        size: Some(small.len() as u64),
                        version: Some([index as u8; 32]),
                        reuse: Reuse::Verified,
                    },
                    |offset, _, out| {
                        assert_eq!((index, offset), (1, 0));
                        transferred += small.len();
                        out(small)?;
                        Ok(true)
                    },
                )?;
                assert_eq!(reused, index != 1);
            }
            let reused = sink.remote_file(
                Path::new("part4"),
                RemoteFile {
                    index: 3,
                    size: Some(CHECKPOINT_BYTES + 2 * block.len() as u64),
                    version: Some([3; 32]),
                    reuse: Reuse::Verified,
                },
                |offset, probe, out| {
                    assert_eq!(offset, CHECKPOINT_BYTES);
                    assert_eq!(probe.len(), 1);
                    assert_eq!(probe[0].0, CHECKPOINT_BYTES - PROBE_BYTES as u64);
                    assert!(probe[0].1.iter().all(|&byte| byte == b'b'));
                    transferred += 2 * block.len();
                    out(&block)?;
                    out(&block)?;
                    Ok(true)
                },
            )?;
            assert!(reused);
            Ok(())
        })?;
        assert_eq!(transferred, small.len() + 2 * block.len());
        assert_eq!(result.bytes, total);
        assert_eq!(std::fs::read(source.join("part2"))?, small);
        assert_eq!(
            std::fs::metadata(source.join("part4"))?.len(),
            CHECKPOINT_BYTES + 2 * block.len() as u64
        );
        prepare_resumable(&job, &options, &cancel, &[], |_| {
            panic!("opened network for sealed input")
        })?;
        Ok(())
    }

    #[test]
    fn small_files_from_older_handle_checkpoints_reread_without_reporting_source_changes(
    ) -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let temp = tempfile::tempdir()?;
        let id = JobId::new_v4();
        let source = input_path(temp.path(), id, ImportMode::Copy, true, "game")?;
        let plan = ImportPlan {
            source,
            library_root: Some(temp.path().into()),
            destination: None,
            mode: ImportMode::Copy,
        };
        let job = create_prepared_idempotent(
            &db,
            id,
            prepare_job_creation_with_source_kind(plan, None, Some(SourceKind::Directory))?,
        )?;
        for version in [1u8, 2] {
            let result = prepare_resumable(
                &job,
                &WorkOptions::default(),
                &Cancellation::default(),
                &[],
                |sink| {
                    sink.begin_resume([8; 32], 2, Some(8))?;
                    let reused = sink.remote_file(
                        Path::new("game.exe"),
                        RemoteFile {
                            index: 0,
                            size: Some(4),
                            version: Some([version; 32]),
                            reuse: Reuse::Disabled,
                        },
                        |offset, _, out| {
                            assert_eq!(offset, 0);
                            out(b"game")?;
                            Ok(true)
                        },
                    )?;
                    assert!(!reused);
                    sink.finish_batch()?;
                    let report = sink.resume.as_ref().unwrap().report;
                    assert_eq!(report.durable, 4);
                    if version == 2 {
                        assert_eq!(report.restarted, Some(Reread::Unverified));
                    }
                    anyhow::bail!("fixture stopped")
                },
            );
            assert_eq!(result.err().unwrap().to_string(), "fixture stopped");
        }
        Ok(())
    }

    #[test]
    fn weak_checks_need_opt_in_and_cannot_override_known_version_changes() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let temp = tempfile::tempdir()?;
        let id = JobId::new_v4();
        let source = input_path(temp.path(), id, ImportMode::Copy, true, "game")?;
        let job = create_prepared_idempotent(
            &db,
            id,
            prepare_job_creation_with_source_kind(
                ImportPlan {
                    source,
                    library_root: Some(temp.path().into()),
                    destination: None,
                    mode: ImportMode::Copy,
                },
                None,
                Some(SourceKind::Directory),
            )?,
        )?;
        let options = WorkOptions::default();
        let cancel = Cancellation::default();
        let original = vec![b'x'; 512 * 1024];
        let mut changed = original.clone();
        changed[0] = b'z';
        let remote = RemoteFile {
            index: 0,
            size: Some(original.len() as u64),
            version: Some([7; 32]),
            reuse: Reuse::Disabled,
        };
        for (data, version, reuse, expected_probe, expect_reuse) in [
            (original.as_slice(), [7; 32], Reuse::Disabled, false, false),
            (changed.as_slice(), [7; 32], Reuse::Disabled, false, false),
            (changed.as_slice(), [7; 32], Reuse::Sampled, true, true),
            (original.as_slice(), [7; 32], Reuse::Sampled, true, false),
            (original.as_slice(), [8; 32], Reuse::Sampled, false, false),
        ] {
            let mut called_probe = false;
            let mut sent_data = false;
            let result = prepare_resumable(&job, &options, &cancel, &[], |sink| {
                sink.begin_resume([8; 32], 2, Some(2 * remote.size.unwrap()))?;
                let reused = sink.remote_file(
                    Path::new("game.exe"),
                    RemoteFile {
                        version: Some(version),
                        reuse,
                        ..remote
                    },
                    |offset, probes, out| {
                        if offset == 0 {
                            sent_data = true;
                            out(data)?;
                            return Ok(true);
                        }
                        called_probe = true;
                        assert_eq!(offset, data.len() as u64);
                        assert_eq!(probes.len(), 4);
                        Ok(probes.iter().all(|(at, bytes)| {
                            &data[*at as usize..*at as usize + bytes.len()] == bytes
                        }))
                    },
                )?;
                assert_eq!(reused, expect_reuse);
                anyhow::bail!("interrupted before final file")
            });
            assert!(result.is_err());
            assert_eq!(called_probe, expected_probe);
            assert_eq!(sent_data, !expect_reuse);
        }
        Ok(())
    }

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
            std::fs::write(source.join("game.exe"), b"altered")?;
            assert!(preview.open().is_err());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(crate::issue(&altered), Issue::SourceChanged);
        assert!(!source.parent().unwrap().join("received.complete").exists());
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

    #[test]
    fn fresh_download_reuses_stream_digests_and_retry_reads_the_sealed_input() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        if !Dir::open(root)?.supports_live_stamps() {
            return Ok(());
        }
        let id = JobId::new_v4();
        let source = input_path(root, id, ImportMode::Copy, true, "game")?;
        let pending = prepare_job_creation_with_source_kind(
            ImportPlan {
                source,
                library_root: Some(root.into()),
                destination: None,
                mode: ImportMode::Copy,
            },
            None,
            Some(SourceKind::Directory),
        )?;
        let job = create_prepared_idempotent(&db, id, pending)?;
        let verified = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let progress = verified.clone();
        let options = WorkOptions {
            progress: Some(std::sync::Arc::new(move |value| {
                if value.phase == WorkPhase::Verify {
                    progress.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })),
            ..WorkOptions::default()
        };
        let cancel = Cancellation::default().with_progress(options.progress.clone());
        let fetch = |sink: &mut Sink<'_>| {
            sink.directory(Path::new("data"))?;
            sink.file(Path::new("data/zero"), |_| Ok(()))?;
            sink.file(Path::new("data/script"), |write| {
                write(b"#")?;
                write(b"!/bin/sh")
            })?;
            sink.file(Path::new("game.exe"), |write| {
                let chunk = vec![b'x'; 1024 * 1024];
                for _ in 0..9 {
                    write(&chunk)?;
                }
                Ok(())
            })
        };
        let add_late = job.plan.source.join("data/late");
        let tamper = WorkOptions {
            progress: Some(std::sync::Arc::new(move |value| {
                if value.phase == WorkPhase::Verify {
                    std::fs::create_dir_all(&add_late).unwrap();
                }
            })),
            ..WorkOptions::default()
        };
        let err = prepare(&job, &tamper, &cancel, &[], fetch).unwrap_err();
        assert_eq!(crate::issue(&err), Issue::SourceChanged);
        assert!(!job
            .plan
            .source
            .parent()
            .unwrap()
            .join("received.complete")
            .exists());
        let first = prepare(&job, &options, &cancel, &[], fetch)?;
        assert_eq!(verified.swap(0, std::sync::atomic::Ordering::Relaxed), 1);
        let retry = prepare(&job, &options, &cancel, &[], |_| {
            panic!("redownloaded sealed input")
        })?;
        assert_eq!(first, retry);
        assert!(verified.load(std::sync::atomic::Ordering::Relaxed) > 1);
        Ok(())
    }
}
