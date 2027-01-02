//! A selection names immutable AppDirs, not user supplied paths. Only a
//! successful final state-file rename changes which release new games use.
use super::{
    job::{self, Job, CHANGED, STORAGE},
    release::{self, Release},
    slots, tools, Proposal, Result,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    os::unix::fs::{FileExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;
use wdeck_launcher::banana;
use wdeck_proxy::Route;

const INVALID: &str = "Banana 运行器文件损坏或不是受支持的 Linux ARM64 制品";
const EXTRACT: &str = "无法隔离解包，请检查 Bubblewrap、可用空间和 squashfs-tools";
const PROBE: &str = "无法读取宿主列表，请检查 Bubblewrap、glibc 和图形运行库";
const MAX_APP: u64 = 512 << 20;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Build {
    pub release: Release,
    pub compat: String,
    pub hosts: BTreeSet<u64>,
    slot: Uuid,
    stamp: String,
}
impl Build {
    pub fn root(&self, data: &Path) -> PathBuf {
        data.join("runtimes/banana").join(self.slot.to_string())
    }
    pub fn supports(&self, title: u64) -> bool {
        // AppRun uses 0400* to select the Switch 2 host family. A filename
        // or ID prefix never proves support: require the exact probed host.
        title >> 48 == 0x0400 && self.hosts.contains(&title)
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Selection {
    pub active: Option<Build>,
    pub previous: Option<Build>,
}

impl Selection {
    fn sweep(&self, dir: &Path) {
        let keep: Vec<_> = self
            .active
            .iter()
            .chain(&self.previous)
            .map(|b| b.slot)
            .collect();
        slots::sweep(dir, &keep, "app/AppRun");
    }

    pub fn current(&self) -> Option<&Release> {
        self.active.as_ref().map(|b| &b.release)
    }

    fn load(root: &Path) -> Result<Self> {
        let state = root.join("active.json");
        if fs::symlink_metadata(&state).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return Ok(Self::default());
        }
        let s: Self = job::json(&state)?;
        if s.active.is_none()
            || s.active.iter().chain(&s.previous).any(|b| {
                !b.release.valid()
                    || b.slot.is_nil()
                    || b.hosts.is_empty()
                    || b.hosts.len() > 2048
                    || b.compat.len() > 80
                    || b.stamp.len() != 64
            })
            || s.previous
                .as_ref()
                .is_some_and(|p| s.active.as_ref().is_some_and(|a| a.slot == p.slot))
        {
            return Err(INVALID);
        }
        Ok(s)
    }
}

fn root(data: &Path) -> Result<PathBuf> {
    job::private(&job::private(data, "runtimes")?, "banana")
}

pub(super) fn local(data: &Path, job: &Job) -> Result<(Selection, bool)> {
    let dir = root(data)?;
    let _writer = slots::lock(&dir)?;
    let selection = Selection::load(&dir)?;
    selection.sweep(&dir);
    inspect_selection(data, job, selection)
}

// Status reads must not create directories or clean up slots and game packs.
fn read_selection(data: &Path) -> Result<(Selection, fs::File)> {
    let dir = data.join("runtimes/banana");
    if dir.canonicalize().as_ref().ok() != Some(&dir) {
        return Err(STORAGE);
    }
    let reader = slots::lock(&dir)?;
    Ok((Selection::load(&dir)?, reader))
}

pub(super) fn ensure_current(data: &Path, expected: Option<&Release>) -> Result<()> {
    let (selection, _reader) = read_selection(data)?;
    (selection.current() == expected)
        .then_some(())
        .ok_or(CHANGED)
}

pub(super) fn inspect(data: &Path, job: &Job) -> Result<(Selection, bool)> {
    let (selection, _reader) = read_selection(data)?;
    inspect_selection(data, job, selection)
}

fn inspect_selection(data: &Path, job: &Job, selection: Selection) -> Result<(Selection, bool)> {
    // A valid pointer to a damaged AppDir is still enough authority for an
    // explicit, offline rollback. Never run the damaged program to inspect it.
    let damaged = selection
        .active
        .as_ref()
        .is_some_and(|b| verify(data, b, job).is_err());
    job.check()?;
    Ok((selection, damaged))
}

/// The AppImage type-2 filesystem starts after the ELF section header table.
fn offset(image: &Path) -> Result<u64> {
    let image = job::file(image)?;
    let mut elf = [0; 64];
    image.read_exact_at(&mut elf, 0).map_err(|_| INVALID)?;
    if !arm64(&elf) || &elf[8..11] != b"AI\x02" || elf[58..60] != [64, 0] {
        return Err(INVALID);
    }
    let section = u64::from_le_bytes(elf[40..48].try_into().unwrap());
    let count = u16::from_le_bytes([elf[60], elf[61]]);
    let start = section.checked_add(64 * u64::from(count)).ok_or(INVALID)?;
    let mut magic = [0; 4];
    image
        .read_exact_at(&mut magic, start)
        .map_err(|_| INVALID)?;
    if &magic != b"hsqs" || count == 0 {
        return Err(INVALID);
    }
    Ok(start)
}

fn arm64(elf: &[u8]) -> bool {
    elf.starts_with(b"\x7fELF\x02\x01\x01") && elf.get(18..20) == Some(&[183, 0])
}

fn extract(job: &Job, image: &Path, stage: &Path) -> Result<()> {
    let start = offset(image)?;
    fs::set_permissions(image, fs::Permissions::from_mode(0o700)).map_err(|_| STORAGE)?;
    let mut cmd = banana::offline();
    banana::guard_stage(&mut cmd, stage);
    // An immutable distribution may have no unsquashfs. Run the verified
    // AppImage extraction runtime only inside the same private, offline view.
    // Neither extractor can see the library, the selected version, or saves.
    cmd.arg("--ro-bind")
        .arg(image)
        .arg("/image")
        .arg("--bind")
        .arg(job::private(stage, "app")?)
        .arg("/output")
        .args([
            "--size",
            &MAX_APP.to_string(),
            "--tmpfs",
            "/unpack",
            "--chdir",
            "/unpack",
            "--",
            "/bin/sh",
            "-ec",
            r#"if command -v unsquashfs >/dev/null; then
                  unsquashfs -quiet -no-progress -processors 2 -no-xattrs -o "$1" /image
               else
                  unset APPDIR
                  /image --appimage-extract >/dev/null
               fi
               test -d squashfs-root && test ! -L squashfs-root
               cp -a -- squashfs-root/. /output/"#,
            "extract",
            &start.to_string(),
        ]);
    job.output(&mut cmd, 180, 64 * 1024, EXTRACT)?;
    Ok(())
}

fn stamp(app: &Path, job: &Job) -> Result<String> {
    if app.canonicalize().as_deref().ok() != Some(app) {
        return Err(INVALID);
    }
    let mut hash = Sha256::new();
    let mut dirs = vec![app.to_owned()];
    let mut count = 0;
    let mut bytes = 0;
    let mut buffer = [0u8; 64 * 1024];
    while let Some(path) = dirs.pop() {
        let mut names = Vec::new();
        for entry in fs::read_dir(&path).map_err(|_| INVALID)? {
            count += 1;
            if count > 4096 {
                return Err(INVALID);
            }
            names.push(entry.map_err(|_| INVALID)?.path());
        }
        names.sort();
        for f in names {
            job.check()?;
            let rel = f.strip_prefix(app).map_err(|_| INVALID)?;
            if rel.components().count() > 24 {
                return Err(INVALID);
            }
            hash.update(rel.as_os_str().as_encoded_bytes());
            hash.update([0]);
            let meta = fs::symlink_metadata(&f).map_err(|_| INVALID)?;
            if meta.is_dir() {
                hash.update(b"d");
                dirs.push(f);
            } else if meta.is_symlink() {
                let target = f.canonicalize().map_err(|_| INVALID)?;
                if !target.starts_with(app) || !target.is_file() {
                    return Err(INVALID);
                }
                hash.update(b"l");
                hash.update(
                    fs::read_link(&f)
                        .map_err(|_| INVALID)?
                        .as_os_str()
                        .as_encoded_bytes(),
                );
                hash.update([0]);
            } else if meta.is_file() {
                bytes = u64::checked_add(bytes, meta.len()).ok_or(INVALID)?;
                if bytes > MAX_APP {
                    return Err(INVALID);
                }
                hash.update(b"f");
                hash.update(meta.len().to_le_bytes());
                hash.update((meta.permissions().mode() & 0o111).to_le_bytes());
                let mut source = job::file(&f)?.take(meta.len());
                loop {
                    job.check()?;
                    let n = source.read(&mut buffer).map_err(|_| INVALID)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&buffer[..n]);
                }
                if source.limit() != 0 {
                    return Err(INVALID);
                }
            } else {
                return Err(INVALID);
            }
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn probe(job: &Job, root: &Path, release: Release, slot: Uuid) -> Result<Build> {
    let app = root.join("app");
    let stamp = stamp(&app, job)?;
    let mut elf = [0; 20];
    job::file(&app.join("usr/bin/nxhost"))?
        .read_exact(&mut elf)
        .map_err(|_| INVALID)?;
    if !arm64(&elf) {
        return Err(INVALID);
    }
    let mut cmd = banana::offline();
    cmd.arg("--ro-bind").arg(&app).arg("/app")
        .args(["--", "/bin/sh", "-ec", r#"
            test -x /app/AppRun
            if [ "$(uname -m)" = aarch64 ]; then
              /lib/ld-linux-aarch64.so.1 --library-path /app/usr/lib/sdl3 --list /app/usr/bin/nxhost >/dev/null
              ldconfig -p | grep -q 'libvulkan.so.1'
            fi
            exec /app/AppRun --list"#]);
    let list = job.output(&mut cmd, 30, 2048 * 17, PROBE)?;
    let mut hosts = BTreeSet::new();
    for line in std::str::from_utf8(&list).map_err(|_| PROBE)?.lines() {
        if line.len() != 16 || !line.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(PROBE);
        }
        let id = u64::from_str_radix(line, 16).map_err(|_| PROBE)?;
        if id >> 48 == 0x0400 {
            let host = app.join(format!("usr/bin/nxhost_{id:016X}"));
            if !host
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                || !hosts.insert(id)
            {
                return Err(PROBE);
            }
        }
    }
    if hosts.is_empty() {
        return Err(PROBE);
    }
    let manifest = job::read(&app.join("usr/share/banananative/source"), 4096)?;
    let text = std::str::from_utf8(&manifest).map_err(|_| INVALID)?;
    let get = |key| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .filter(|x| x.len() == 12 && x.bytes().all(|c| c.is_ascii_hexdigit()))
    };
    let compat = match (get("abi "), get("chain ")) {
        (Some(abi), Some(chain)) => format!("1-{abi}-{chain}"),
        _ => release.digest.clone(),
    };
    Ok(Build {
        release,
        compat,
        hosts,
        slot,
        stamp,
    })
}

fn verify(data: &Path, build: &Build, job: &Job) -> Result<()> {
    let dir = build.root(data);
    if stamp(&dir.join("app"), job)? != build.stamp || !dir.join("tools").is_dir() {
        return Err(INVALID);
    }
    Ok(())
}

/// bwrap holds a POSIX read lock during play and preparation. After a session
/// restart this also detects an older, still-running host without scanning PIDs.
pub(super) fn idle(data: &Path, build: &Build) -> Result<()> {
    slots::idle(&build.root(data).join("app/AppRun"))
}

pub(super) fn switch(
    data: &Path,
    job: &Job,
    proposal: &Proposal,
    route: Option<&Route>,
) -> Result<Selection> {
    let dir = root(data)?;
    let _writer = slots::lock(&dir)?;
    let old = Selection::load(&dir)?;
    old.sweep(&dir);
    if old.current() != proposal.current.as_ref() {
        return Err(CHANGED);
    }
    if proposal.repair
        && !old
            .active
            .as_ref()
            .is_some_and(|a| verify(data, a, job).is_err())
    {
        return Err(CHANGED);
    }
    job.check()?;
    let mut staged = None;
    let next = if proposal.rollback {
        let b = old
            .previous
            .as_ref()
            .filter(|b| b.release == proposal.target)
            .ok_or(CHANGED)?;
        verify(data, b, job)?;
        b.clone()
    } else {
        if !proposal.target.newer(old.current())? && !proposal.repair {
            return Err(CHANGED);
        }
        let mut bwrap = std::process::Command::new("/usr/bin/bwrap");
        bwrap.env_clear().arg("--help");
        let tools = "需要支持文件描述符只读映射的 Bubblewrap，请检查系统依赖";
        let help = job.output(&mut bwrap, 5, 64 * 1024, tools)?;
        let help = std::str::from_utf8(&help).map_err(|_| tools)?;
        if !help.contains("--ro-bind-fd") || !help.contains("--size") {
            return Err(tools);
        }
        job::space(&dir, proposal.target.bytes + MAX_APP + (128 << 20))?;
        job.progress("正在校验最新发布");
        let slot = Uuid::new_v4();
        let stage = slots::stage(&dir, slot)?;
        let mut image = tempfile::NamedTempFile::new_in(stage.path()).map_err(|_| STORAGE)?;
        release::download(job, route, &proposal.target, image.as_file_mut())?;
        let image = image.into_temp_path();
        job.stage("正在安装 · 已校验下载，开始解包");
        extract(job, &image, stage.path())?;
        image.close().map_err(|_| STORAGE)?;
        job::private(stage.path(), "tools")?;
        job.progress("正在安装 · 核验架构、宿主与依赖");
        let build = probe(job, stage.path(), proposal.target.clone(), slot)?;
        if let Some(active) = old.active.as_ref().filter(|_| !proposal.repair) {
            tools::inherit(job, &active.root(data).join("tools"), stage.path(), &build)?;
        }
        staged = Some(stage);
        build
    };
    job.permit()?;
    if Selection::load(&dir)? != old {
        return Err(CHANGED);
    }
    if let Some(active) = &old.active {
        if !proposal.repair
            || active
                .root(data)
                .join("app/AppRun")
                .try_exists()
                .map_err(|_| STORAGE)?
        {
            idle(data, active)?;
        }
    }
    let target = next.root(data);
    let fresh = staged.is_some();
    if let Some(stage) = staged {
        slots::publish(&dir, &stage, next.slot, None)?;
    }
    let previous = if proposal.repair {
        old.previous.filter(|b| b.slot != next.slot)
    } else {
        old.active
    };
    let selected = Selection {
        active: Some(next),
        previous,
    };
    if let Err(e) = job::atomic_json(&dir.join("active.json"), &selected) {
        if fresh {
            let _ = fs::remove_dir_all(target);
        }
        return Err(e);
    }
    selected.sweep(&dir);
    Ok(selected)
}

#[cfg(test)]
mod tests;
