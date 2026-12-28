mod native;
pub(crate) use native::Library;
mod preview;
mod recovery;

#[derive(Clone, Copy, Debug)]
enum Damage {
    Missing,
    Corrupt,
}

impl std::fmt::Display for Damage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RAR recovery eligible")
    }
}

impl Damage {
    fn error(self) -> anyhow::Error {
        match self {
            Self::Missing => problem(Issue::MissingVolume, "RAR volume sequence is incomplete"),
            Self::Corrupt => problem(Issue::InvalidArchive, "RAR volume failed verification"),
        }
        .context(self)
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum RecoveryStep {
    Record,
    Volumes,
}

#[doc(hidden)]
pub fn recovery_space(bytes: u64, limits: Limits) -> Result<()> {
    if bytes > limits.bytes {
        return Err(problem(
            Issue::Limit,
            "recovery size exceeds archive budget",
        ));
    }
    check_space(
        &Dir::open(Path::new("/output"))?,
        bytes,
        limits.keep_free_bytes,
    )
}

#[doc(hidden)]
pub const RECOVERY_MAX_VOLUMES: usize = MAX_VOLUMES;

/// Called only by the separate recovery executable inside the sandbox.
#[doc(hidden)]
pub fn recovery_worker_entry(
    run: impl FnOnce(RecoveryStep, &str, Limits, Option<&str>) -> Result<bool>,
) -> i32 {
    native::recovery(run)
}

use crate::fs::{remove_child, Dir, Stamp};
use crate::tree::{check_space, Tree, TreeWalk};
use crate::{
    problem, Cancellation, Issue, Limits, Result, SessionPassword, WorkOptions, WorkPhase,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const INPUT: &str = "rar-input";
const WORKER_NAME: &str = "wdeck-rar-worker";
const MAX_VOLUMES: usize = 4096;
const TIME_LIMIT: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug)]
pub struct RarBackend {
    pub bubblewrap: PathBuf,
    pub worker: PathBuf,
    pub library: PathBuf,
}

impl RarBackend {
    /// Look alongside the application and in standard Linux library paths.
    /// Explicitly configured trusted paths take precedence at the call site.
    pub fn discover() -> Option<Self> {
        Self::discover_decoder(false)
    }

    pub(crate) fn discover_decoder(system: bool) -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        let install = executable.parent()?;
        let worker = install.join(WORKER_NAME);
        if !worker.is_file() {
            return None;
        }
        let bubblewrap = PathBuf::from("/usr/bin/bwrap");
        if !bubblewrap.is_file() {
            return None;
        }
        let soname = if system {
            "libarchive.so.13"
        } else {
            "libunrar.so"
        };
        let library = (!system)
            .then(|| install.join(soname))
            .into_iter()
            .chain(
                [
                    "/usr/lib",
                    "/usr/lib64",
                    "/lib64",
                    "/usr/lib/x86_64-linux-gnu",
                    "/usr/lib/aarch64-linux-gnu",
                ]
                .into_iter()
                .map(|root| Path::new(root).join(soname)),
            )
            .find(|path| path.is_file())?;
        Some(Self {
            bubblewrap,
            worker,
            library,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ArchiveSource {
    tree: Tree,
    volumes: Vec<Volume>,
    #[serde(default)]
    pub(crate) recovered: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Volume {
    original: PathBuf,
    staged: String,
    stamp: Stamp,
    #[serde(default)]
    accessed: bool,
}

impl ArchiveSource {
    pub(crate) fn consumed(&self) -> impl Iterator<Item = (&Path, Stamp)> {
        self.volumes
            .iter()
            .filter(|v| !self.recovered && v.accessed)
            .map(|v| (v.original.as_path(), v.stamp))
    }

    pub(crate) fn content_digest(&self, name: &Path) -> Option<[u8; 32]> {
        self.tree
            .items
            .iter()
            .find(|item| item.path == name)?
            .digest
    }

    pub(crate) fn verify(&self, source: &Dir, limits: Limits, cancel: &Cancellation) -> Result<()> {
        let options = WorkOptions {
            progress: cancel.progress.clone(),
            limits,
            ..WorkOptions::default()
        };
        let mut walk = TreeWalk::new(&options, cancel, WorkPhase::VerifySource);
        for volume in &self.volumes {
            cancel.check()?;
            let file = source.read_path(&volume.original).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    problem(
                        Issue::SourceUnavailable,
                        "a previously read RAR volume is unavailable",
                    )
                } else {
                    error.into()
                }
            })?;
            if Stamp::of(&file.metadata()?) != volume.stamp {
                return Err(problem(Issue::SourceChanged, "RAR volume changed"));
            }
            walk.visit_file(file, &volume.original, None)?;
        }
        if !self.tree.matches_content(&walk.finish()?) {
            return Err(problem(Issue::SourceChanged, "RAR volume contents changed"));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn synthetic_archive(parent: &Dir, leaves: &[PathBuf]) -> Result<ArchiveSource> {
    // The decoder's accessed-volume manifest is the boundary under test. The
    // archive extraction path itself is covered by the native decoder test.
    let options = WorkOptions::default();
    let cancel = Cancellation::default();
    let mut walk = TreeWalk::new(&options, &cancel, WorkPhase::Verify);
    let mut volumes = Vec::new();
    for name in leaves {
        let file = parent.read_path(name)?;
        volumes.push(Volume {
            original: name.clone(),
            staged: name.to_string_lossy().into_owned(),
            stamp: Stamp::of(&file.metadata()?),
            accessed: true,
        });
        walk.visit_file(file, name, None)?;
    }
    Ok(ArchiveSource {
        tree: walk.finish()?,
        recovered: false,
        volumes,
    })
}

enum Numbering {
    Modern { stem: String, width: usize },
    Legacy { stem: String },
}

fn modern(name: &str) -> Option<(&str, &str)> {
    let (stem, digits) = name.strip_suffix(".rar")?.rsplit_once(".part")?;
    if stem.is_empty()
        || digits.is_empty()
        || digits.len() > 6
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((stem, digits))
}

fn legacy(name: &str) -> Option<(&str, usize)> {
    let (stem, suffix) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    let suffix = suffix.as_bytes();
    if suffix == b"rar" {
        return Some((stem, 0));
    }
    if suffix.len() == 3
        && (b'r'..=b'z').contains(&suffix[0])
        && suffix[1..].iter().all(u8::is_ascii_digit)
    {
        let index = (suffix[0] - b'r') as usize * 100
            + (suffix[1] - b'0') as usize * 10
            + (suffix[2] - b'0') as usize
            + 1;
        return Some((stem, index));
    }
    None
}

/// Reservation key for files belonging to a single local RAR volume family.
pub fn source_volume_group(path: &Path) -> Option<(PathBuf, String)> {
    let parent = path.parent()?.to_path_buf();
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let key = modern(&name)
        .map(|(name, _)| format!("modern:{name}"))
        .or_else(|| legacy(&name).map(|(name, _)| format!("legacy:{name}")))?;
    Some((parent, key))
}

/// Recovery files are optional attachments, not selectable data archives.
pub fn recovery_volume_for(selected: &str, name: &str) -> bool {
    let selected = selected.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let Some(stem) = name.strip_suffix(".rev") else {
        return false;
    };
    matches!((modern(&selected),modern(&format!("{stem}.rar"))),(Some((a,_)),Some((b,_))) if a==b)
}

#[derive(Debug)]
pub struct ArchiveVolumes {
    pub data: Vec<(OsString, String)>,
    pub recovery: Vec<(OsString, String)>,
    pub missing: bool,
}

#[cfg(test)]
fn catalog(parent: &Dir, selected: &OsStr, limits: Limits) -> Result<Vec<(OsString, String)>> {
    volume_names(parent.entries(limits.entries)?, selected)
}

pub(crate) fn normalized_selected(name: &str) -> Result<String> {
    grouping(vec![name.into()], name.as_ref())?
        .data
        .pop()
        .map(|(_, staged)| staged)
        .ok_or_else(|| problem(Issue::MissingVolume, "unsupported archive volume name"))
}

pub(crate) fn normalized_first(name: &str) -> Result<String> {
    let name = name.to_ascii_lowercase();
    if let Some((_, digits)) = modern(&name) {
        Ok(format!(
            "archive.part{:0width$}.rar",
            1,
            width = digits.len()
        ))
    } else if legacy(&name).is_some() {
        Ok("archive.rar".into())
    } else {
        Err(problem(Issue::InvalidArchive, "unsupported archive name"))
    }
}

pub fn volume_names(names: Vec<OsString>, selected: &OsStr) -> Result<Vec<(OsString, String)>> {
    Ok(archive_volumes(names, selected)?.data)
}

pub fn archive_volumes(names: Vec<OsString>, selected: &OsStr) -> Result<ArchiveVolumes> {
    let group = grouping(names, selected)?;
    if group.missing && group.recovery.is_empty() {
        return Err(Damage::Missing.error());
    }
    Ok(group)
}

fn grouping(names: Vec<OsString>, selected: &OsStr) -> Result<ArchiveVolumes> {
    let selected = selected
        .to_str()
        .ok_or_else(|| problem(Issue::UnsafePath, "volume name is not UTF-8"))?;
    let selected = selected.to_ascii_lowercase();
    let numbering = if let Some((stem, digits)) = modern(&selected) {
        Numbering::Modern {
            stem: stem.into(),
            width: digits.len(),
        }
    } else if let Some((stem, _)) = legacy(&selected) {
        Numbering::Legacy { stem: stem.into() }
    } else {
        return Err(problem(
            Issue::InvalidArchive,
            "unsupported RAR volume naming",
        ));
    };
    let mut volumes = BTreeMap::new();
    let mut recovery = BTreeMap::new();
    for name in names {
        let Some(text) = name.to_str() else { continue };
        let text = text.to_ascii_lowercase();
        if let Numbering::Modern { stem, width } = &numbering {
            if let Some(prefix) = text.strip_suffix(".rev") {
                let rev = format!("{prefix}.rar");
                if let Some((candidate, digits)) = modern(&rev) {
                    if candidate == stem {
                        let number = digits.parse::<usize>()?;
                        if !(1..=MAX_VOLUMES).contains(&number) {
                            return Err(problem(Issue::Limit, "invalid RAR recovery volume slot"));
                        }
                        let staged = format!("archive.part{number:0width$}.rev");
                        if recovery.insert(number, (name, staged)).is_some() {
                            return Err(problem(
                                Issue::Conflict,
                                "ambiguous RAR recovery volume slot",
                            ));
                        }
                    }
                }
                continue;
            }
        }
        let (index, staged) = match &numbering {
            Numbering::Modern { stem, width } => {
                let Some((candidate_stem, digits)) = modern(&text) else {
                    continue;
                };
                if candidate_stem != stem {
                    continue;
                }
                let index: usize = digits.parse()?;
                if index == 0 || digits.len() != *width && digits.len() != index.to_string().len() {
                    return Err(problem(Issue::Conflict, "conflicting RAR volume numbering"));
                }
                (index - 1, format!("archive.part{index:0width$}.rar"))
            }
            Numbering::Legacy { stem } => {
                let Some((candidate_stem, index)) = legacy(&text) else {
                    continue;
                };
                if candidate_stem != stem {
                    continue;
                }
                let staged = if index == 0 {
                    "archive.rar".into()
                } else {
                    let part = index - 1;
                    format!(
                        "archive.{}{:02}",
                        (b'r' + (part / 100) as u8) as char,
                        part % 100
                    )
                };
                (index, staged)
            }
        };
        if index >= MAX_VOLUMES {
            return Err(problem(Issue::Limit, "too many RAR volumes"));
        }
        if volumes.insert(index, (name, staged)).is_some() {
            return Err(problem(
                Issue::Conflict,
                "multiple files match the same RAR volume",
            ));
        }
    }
    if !volumes.values().any(|(name, _)| {
        name.to_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&selected))
    }) {
        return Err(Damage::Missing.error());
    }
    if volumes.len() + recovery.len() > MAX_VOLUMES {
        return Err(problem(Issue::Limit, "too many RAR volumes"));
    }
    Ok(ArchiveVolumes {
        missing: volumes.keys().copied().ne(0..volumes.len()),
        data: volumes.into_values().collect(),
        recovery: recovery.into_values().collect(),
    })
}

pub(crate) fn valid_signature(file: &mut std::fs::File) -> Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut signature = [0; 8];
    let valid = match file.read_exact(&mut signature) {
        Ok(()) => {
            signature.starts_with(b"Rar!\x1a\x07\x00") || signature == *b"Rar!\x1a\x07\x01\x00"
        }
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error.into()),
    };
    file.seek(SeekFrom::Start(0))?;
    Ok(valid)
}

pub(crate) enum Origin<'a> {
    Local,
    Sealed(&'a Tree, &'a mut dyn FnMut(&Dir, u64, bool) -> Result<()>),
}

pub(crate) fn extract(
    source: &Dir,
    selected: &OsStr,
    room: &Dir,
    payload: &Dir,
    options: &WorkOptions,
    cancel: &Cancellation,
    origin: Origin<'_>,
) -> Result<ArchiveSource> {
    let backend = options.rar.as_ref().ok_or_else(|| {
        problem(
            Issue::BackendUnavailable,
            "native UnRAR sandbox is unavailable",
        )
    })?;
    let received = matches!(origin, Origin::Sealed(..));
    let names = source.entries(options.limits.entries)?;
    let group = if received {
        grouping(names, selected)?
    } else {
        archive_volumes(names, selected)?
    };
    let first = normalized_first(
        selected
            .to_str()
            .ok_or_else(|| problem(Issue::UnsafePath, "unsupported archive name"))?,
    )?;
    let input = if received {
        source.clone_handle()?
    } else {
        room.mkdir(OsStr::new(INPUT), 0o700)?
    };
    let mut walk = TreeWalk::new(options, cancel, WorkPhase::ReadVolumes);
    let mut volumes = Vec::new();
    let mut intact = true;
    for (name, staged) in &group.data {
        cancel.check()?;
        let mut file = source.read(name)?;
        if !file.metadata()?.is_file() {
            return Err(problem(
                Issue::UnsafePath,
                "RAR volume is not a regular file",
            ));
        }
        intact &= valid_signature(&mut file)?;
        let stamp = Stamp::of(&file.metadata()?);
        if received && name != OsStr::new(staged) {
            return Err(problem(Issue::InvalidArchive, "unexpected input volume"));
        }
        walk.visit_file(
            file,
            Path::new(name),
            (!received).then_some((&input, OsStr::new(staged))),
        )?;
        volumes.push(Volume {
            original: PathBuf::from(name),
            staged: staged.clone(),
            stamp,
            accessed: false,
        });
    }
    let mut tree = walk.finish()?;
    if let Origin::Sealed(manifest, _) = &origin {
        if !tree.matches_content(manifest) {
            return Err(problem(
                Issue::SourceChanged,
                "sealed input changed during RAR verification",
            ));
        }
    }
    input.sync()?;
    room.sync()?;
    check_space(room, 1, options.limits.keep_free_bytes)?;
    options.progress(WorkPhase::Extract, 0, 0);
    let attempt = if group.missing {
        Err(Damage::Missing.error())
    } else if !intact {
        Err(Damage::Corrupt.error())
    } else {
        let watch = ReadVolumes::watch(&input).ok();
        run_worker(backend, &input, payload, &first, options, cancel, None)
            .map(|_| watch.and_then(|watch| watch.finish().ok()))
    };
    let recovered = match attempt {
        Ok(read) => {
            // A different valid archive can follow the actual last volume.
            if let Some(read) = read {
                for volume in &mut volumes {
                    volume.accessed = read.contains(&volume.staged)
                }
            }
            false
        }
        Err(error) if error.is::<Damage>() => {
            let job = recovery::Repair {
                backend,
                input: &input,
                first: &first,
                room,
                payload,
                options,
                cancel,
            };
            let mut origin = origin;
            job.try_once(&group, error, |dir, total, rev| match &mut origin {
                Origin::Sealed(_, get) => get(dir, total, rev),
                Origin::Local if !rev || group.recovery.is_empty() => Ok(()),
                Origin::Local => {
                    let mut walk = TreeWalk::new(options, cancel, WorkPhase::Recover);
                    for (name, staged) in &group.recovery {
                        cancel.check()?;
                        let file = source.read(name)?;
                        let metadata = file.metadata()?;
                        if !metadata.is_file() {
                            return Err(problem(
                                Issue::UnsafePath,
                                "invalid RAR recovery attachment",
                            ));
                        }
                        if tree
                            .bytes
                            .checked_add(metadata.len())
                            .is_none_or(|n| n > options.limits.bytes)
                        {
                            return Err(problem(
                                Issue::Limit,
                                "RAR recovery data exceeds input limit",
                            ));
                        }
                        tree.bytes += metadata.len();
                        walk.visit_file(file, Path::new(name), Some((dir, OsStr::new(staged))))?;
                        volumes.push(Volume {
                            original: name.into(),
                            staged: staged.clone(),
                            stamp: Stamp::of(&metadata),
                            accessed: false,
                        });
                    }
                    tree.items.extend(walk.finish()?.items);
                    tree.items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
                    Ok(())
                }
            })?;
            true
        }
        Err(error) => return Err(error),
    };
    if !received {
        remove_child(room, OsStr::new(INPUT), 70)?;
    }
    room.sync()?;
    Ok(ArchiveSource {
        tree,
        volumes,
        recovered,
    })
}

struct RunningWorker(Child);

pub(crate) struct ReadVolumes(std::fs::File);

impl ReadVolumes {
    pub(crate) fn watch(input: &Dir) -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let path = std::ffi::CString::new(input.descriptor_location().as_os_str().as_bytes())?;
        if unsafe {
            libc::inotify_add_watch(
                file.as_raw_fd(),
                path.as_ptr(),
                libc::IN_ACCESS | libc::IN_ONLYDIR,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(file))
    }

    pub(crate) fn finish(mut self) -> Result<HashSet<String>> {
        let mut read = HashSet::new();
        let mut buffer = [0u8; 8192];
        let invalid = || problem(Issue::Review, "incomplete RAR access log");
        let size = std::mem::size_of::<libc::inotify_event>();
        loop {
            let count = match self.0.read(&mut buffer) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(read),
                Ok(0) => return Err(invalid()),
                result => result?,
            };
            let mut events = &buffer[..count];
            while !events.is_empty() {
                let header = events.get(..size).ok_or_else(invalid)?;
                // The kernel returns a fixed C struct followed by padded name bytes.
                let event = unsafe {
                    header
                        .as_ptr()
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                if event.mask != libc::IN_ACCESS {
                    return Err(invalid());
                }
                let end = size + event.len as usize;
                let bytes = events.get(size..end).ok_or_else(invalid)?;
                let name = std::ffi::CStr::from_bytes_until_nul(bytes)?.to_str()?;
                read.insert(name.to_owned());
                events = &events[end..];
            }
        }
    }
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_worker(
    backend: &RarBackend,
    input_dir: &Dir,
    output_dir: &Dir,
    first: &str,
    options: &WorkOptions,
    cancel: &Cancellation,
    step: Option<RecoveryStep>,
) -> Result<bool> {
    run_decoder(
        backend,
        input_dir,
        output_dir,
        first,
        options,
        cancel,
        Decoder::Import(step),
    )
}

pub(crate) enum Decoder<'a> {
    Import(Option<RecoveryStep>),
    Patch(Option<&'a SessionPassword>),
}

pub(crate) fn run_decoder(
    backend: &RarBackend,
    input_dir: &Dir,
    output_dir: &Dir,
    first: &str,
    options: &WorkOptions,
    cancel: &Cancellation,
    mode: Decoder<'_>,
) -> Result<bool> {
    let (step, password, patch) = match mode {
        Decoder::Import(step) => (step, options.password.as_deref(), false),
        Decoder::Patch(password) => (None, password, true),
    };
    cancel.check()?;
    let repair_worker = backend.worker.with_file_name("wdeck-rar-recovery");
    let target = if step.is_some() {
        &repair_worker
    } else {
        &backend.worker
    };
    let resolved = [&backend.bubblewrap, target, &backend.library].map(|path| {
        if !path.is_absolute() {
            return Err(problem(
                Issue::BackendUnavailable,
                "RAR backend paths must be absolute",
            ));
        }
        std::fs::canonicalize(path).map_err(|_| {
            problem(
                Issue::BackendUnavailable,
                "RAR backend dependency is unavailable",
            )
        })
    });
    let [bubblewrap, worker, library] = resolved;
    let mut command = Command::new(bubblewrap?);
    let input_fd = input_dir.raw_fd();
    let output_fd = output_dir.raw_fd();
    // The two directory handles stay open until the worker exits. Change
    // their inheritance flags only in the forked child before exec.
    unsafe {
        command.pre_exec(move || {
            for fd in [input_fd, output_fd] {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command.env_clear().args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "LANG",
        "C.UTF-8",
    ]);
    if patch {
        command.args(["--setenv", "WDECK_PATCH", "1"]);
    }
    if let Some(step) = step {
        command.args([
            "--setenv",
            "WDECK_RECOVERY",
            match step {
                RecoveryStep::Record => "record",
                RecoveryStep::Volumes => "volumes",
            },
        ]);
    }
    for runtime in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
        if Path::new(runtime).is_dir() {
            command.args(["--ro-bind", runtime, runtime]);
        }
    }
    command
        .arg("--ro-bind")
        .arg(worker?)
        .arg("/worker")
        .arg("--ro-bind")
        .arg(library?)
        .arg(if patch && !first.ends_with(".rar") {
            "/native-archive.so"
        } else {
            "/native-unrar.so"
        })
        .arg("--ro-bind-fd")
        .arg(input_fd.to_string())
        .arg("/input")
        .arg("--bind-fd")
        .arg(output_fd.to_string())
        .arg("/output")
        .args([
            "--remount-ro",
            "/",
            "--chdir",
            "/output",
            "--",
            "/worker",
            first,
        ])
        .arg(options.limits.bytes.to_string())
        .arg(options.limits.entries.to_string())
        .arg(options.limits.depth.to_string())
        .arg(options.limits.keep_free_bytes.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Only an extractor writes game files. Repair workers only write volumes.
    let mut previews = if step.is_none() && options.on_entry.is_some() {
        preview::Receiver::attach(&mut command).ok()
    } else {
        None
    };
    let mut worker = RunningWorker(command.spawn().map_err(|_| {
        problem(
            Issue::BackendUnavailable,
            "cannot start the native RAR sandbox",
        )
    })?);
    let mut input = worker.0.stdin.take().ok_or_else(|| {
        problem(
            Issue::BackendUnavailable,
            "worker password input is unavailable",
        )
    })?;
    let password = password.map_or(&[][..], |value| value.0.as_slice());
    // A fresh private pipe is the sole credential channel; it is independent
    // of the worker invocation, custom environment and persistent task state.
    if input
        .write_all(&(password.len() as u16).to_le_bytes())
        .is_ok()
    {
        let _ = input.write_all(password);
    }
    drop(input);
    let start = Instant::now();
    let status = loop {
        cancel.check()?;
        let status = worker.0.try_wait()?;
        if let Some(previews) = &mut previews {
            if status.is_some_and(|s| !s.success()) {
                previews.invalidate(options);
            } else {
                previews.drain(output_dir, options, cancel);
            }
        }
        if let Some(status) = status {
            break status;
        }
        if start.elapsed() >= TIME_LIMIT {
            return Err(problem(Issue::Limit, "RAR worker exceeded its time budget"));
        }
        std::thread::sleep(Duration::from_millis(35));
    };
    if step.is_some() && status.code() == Some(52) {
        return Ok(false);
    }
    native::worker_status(status.code()).map(|()| true)
}

/// Private worker entry point. Use through the sandbox launcher only.
#[doc(hidden)]
pub fn worker_entry() -> i32 {
    native::main()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_later_volume_uses_first_and_checks_gaps() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open(root.path()).unwrap();
        for name in [
            "Sample.part01.rar",
            "sample.part02.RAR",
            "sample.rev",
            "different.part03.rar",
        ] {
            std::fs::write(root.path().join(name), []).unwrap();
        }
        let result = catalog(&dir, OsStr::new("sample.part02.RAR"), Limits::default()).unwrap();
        assert_eq!(result[0].1, "archive.part01.rar");
        assert_eq!(result[1].1, "archive.part02.rar");
        std::fs::remove_file(root.path().join("Sample.part01.rar")).unwrap();
        let error = catalog(&dir, OsStr::new("sample.part02.RAR"), Limits::default()).unwrap_err();
        assert_eq!(crate::issue(&error), Issue::MissingVolume);
    }
}
