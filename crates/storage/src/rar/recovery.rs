//! One repair pass per attempt. All writes are confined to fresh private copies.
use super::*;
use std::io;
use std::os::unix::fs::MetadataExt;

const REPAIR: &str = "rar-repair";

pub(super) struct Repair<'a> {
    pub backend: &'a RarBackend,
    pub first: &'a str,
    pub input: &'a Dir,
    pub room: &'a Dir,
    pub payload: &'a Dir,
    pub options: &'a WorkOptions,
    pub cancel: &'a Cancellation,
}

impl Repair<'_> {
    pub fn try_once(
        &self,
        group: &ArchiveVolumes,
        original: anyhow::Error,
        supplement: impl FnMut(&Dir, u64, bool) -> Result<()>,
    ) -> Result<()> {
        self.cancel.check()?;
        self.clear_output()?;
        self.options.progress(WorkPhase::CheckRecovery, 0, 0);
        let name = OsStr::new(REPAIR);
        if self.room.has_name(name)? {
            remove_child(self.room, name, 70)?;
        }
        let scratch = self.room.mkdir(name, 0o700)?;
        self.room.sync()?;
        let result = self.repair(&scratch, group, original, supplement);
        if self.room.child(name)?.identity()? != scratch.identity()? {
            return Err(problem(Issue::Review, "private recovery directory changed"));
        }
        remove_child(self.room, name, 70)?;
        self.room.sync()?;
        result
    }

    fn clear_output(&self) -> Result<()> {
        if self
            .room
            .child(OsStr::new(crate::work::PAYLOAD))?
            .identity()?
            != self.payload.identity()?
        {
            return Err(problem(Issue::Review, "archive output directory changed"));
        }
        for name in self.payload.entries(self.options.limits.entries)? {
            self.cancel.check()?;
            remove_child(self.payload, &name, 70)?;
        }
        self.payload.sync()?;
        Ok(())
    }

    fn repair(
        &self,
        scratch: &Dir,
        group: &ArchiveVolumes,
        original: anyhow::Error,
        mut supplement: impl FnMut(&Dir, u64, bool) -> Result<()>,
    ) -> Result<()> {
        let opts = self.options;
        let total = self.copy_inputs(scratch, group)?;
        let repair = |step| {
            run_worker(
                self.backend,
                self.input,
                scratch,
                self.first,
                opts,
                self.cancel,
                Some(step),
            )
        };
        let unpack = || {
            self.cancel.check()?;
            check_space(self.room, 1, opts.limits.keep_free_bytes)?;
            opts.progress(WorkPhase::Reextract, 0, 0);
            run_worker(
                self.backend,
                scratch,
                self.payload,
                self.first,
                opts,
                self.cancel,
                None,
            )
            .map(|_| ())
        };
        let mut missing = matches!(original.downcast_ref::<Damage>(), Some(Damage::Missing));
        if repair(RecoveryStep::Record)? && !group.missing {
            match unpack() {
                Ok(()) => return Ok(()),
                Err(e) if e.is::<Damage>() => {
                    missing |= matches!(e.downcast_ref::<Damage>(), Some(Damage::Missing));
                    self.clear_output()?
                }
                Err(error) => return Err(error),
            }
        }
        self.cancel.check()?;
        opts.progress(WorkPhase::Recover, 0, 0);
        // Prefer newly supplied originals. They can make optional (and
        // possibly unreadable) parity unnecessary on a sealed retry.
        if missing {
            supplement(scratch, total, false)?;
            scratch.sync()?;
            let current = grouping(
                scratch.entries(opts.limits.entries)?,
                OsStr::new(&group.data[0].1),
            )?;
            if current.data.len() > group.data.len() && !current.missing {
                match unpack() {
                    Ok(()) => return Ok(()),
                    Err(e) if e.is::<Damage>() => self.clear_output()?,
                    Err(error) => return Err(error),
                }
            }
        }
        supplement(scratch, total, true)?;
        scratch.sync()?;
        let contents = grouping(
            scratch.entries(opts.limits.entries)?,
            OsStr::new(&group.data[0].1),
        )?;
        if contents.recovery.is_empty() {
            return Err(original);
        }
        if !repair(RecoveryStep::Volumes)? {
            return Err(problem(
                Issue::MissingVolume,
                "insufficient or unrelated RAR recovery data",
            ));
        }
        // Never allow a trailing damaged foreign file to force a successful
        // decode of an unrelated contiguous prefix.
        let restored = grouping(
            scratch.entries(opts.limits.entries)?,
            OsStr::new(self.first),
        )?;
        if restored.missing {
            return Err(Damage::Missing.error());
        }
        unpack()
    }

    fn copy_inputs(&self, scratch: &Dir, group: &ArchiveVolumes) -> Result<u64> {
        let limits = self.options.limits;
        let mut sizes = Vec::with_capacity(group.data.len());
        let mut total = 0u64;
        for (_, name) in &group.data {
            self.cancel.check()?;
            let metadata = self.input.read(OsStr::new(name))?.metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                return Err(problem(Issue::UnsafePath, "invalid recovery input"));
            }
            total = total
                .checked_add(metadata.len())
                .filter(|sum| *sum <= limits.bytes)
                .ok_or_else(|| problem(Issue::Limit, "RAR copies exceed size limit"))?;
            sizes.push((Stamp::of(&metadata), metadata.len()));
        }
        check_space(scratch, total, limits.keep_free_bytes)?;
        let mut buffer = Vec::new();
        let mut copied = 0;
        for (i, ((_, name), (stamp, size))) in group.data.iter().zip(sizes).enumerate() {
            self.cancel.check()?;
            let mut input = self.input.read(OsStr::new(name))?;
            let mut out = scratch.create_file(OsStr::new(name), 0o600)?;
            if unsafe { libc::ioctl(out.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) } != 0 {
                let err = io::Error::last_os_error();
                if !matches!(
                    err.raw_os_error(),
                    Some(
                        libc::ENOSYS
                            | libc::EXDEV
                            | libc::EINVAL
                            | libc::EOPNOTSUPP
                            | libc::ENOTTY
                            | libc::EPERM
                    )
                ) {
                    return Err(err.into());
                }
                buffer.resize(512 * 1024, 0);
                let mut left = size;
                while left > 0 {
                    self.cancel.check()?;
                    let bytes = buffer.len().min(left as usize);
                    input.read_exact(&mut buffer[..bytes])?;
                    check_space(scratch, bytes as u64, limits.keep_free_bytes)?;
                    out.write_all(&buffer[..bytes])?;
                    left -= bytes as u64;
                }
            }
            if out.metadata()?.len() != size || Stamp::of(&input.metadata()?) != stamp {
                return Err(problem(
                    Issue::SourceChanged,
                    "volume changed during private copy",
                ));
            }
            out.sync_all()?;
            copied += size;
            self.options
                .progress(WorkPhase::CheckRecovery, copied, i + 1);
        }
        scratch.sync()?;
        Ok(total)
    }
}
