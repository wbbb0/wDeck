//! One replaceable pack per installation. An immutable receipt links the
//! source inode, full content, host ABI and shader chain. Saves live elsewhere.
use super::{
    install::{self, Build},
    job::{self, Job, CHANGED, STORAGE},
    slots, tools, Result,
};
use crate::db::{Paths, Record};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;
use wdeck_launcher::banana::{self, Identity};
use wdeck_proxy::Route;
use wdeck_workflow::Installation;

const INVALID: &str = "准备包缺失或与本体不符，请重新准备";
const INPUT: &str = "游戏文件或本体标识已变化，请在详情中重新核验";
const PREPARE: &str = "准备失败，请检查游戏兼容性、空间和 wDeck 代理后重试";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub install: Uuid,
    pub title: u64,
    pub position: u64,
    slot: Uuid,
    input: Identity,
    digest: String,
    compat: String,
}

impl Receipt {
    pub fn matches(&self, game: &Installation, build: &Build) -> bool {
        self.install == game.id
            && self.position == game.position_version
            && game.native_id == Some(self.title)
            && self.compat == build.compat
            && !self.slot.is_nil()
            && self.digest.len() == 64
    }
}

fn root(data: &Path) -> Result<PathBuf> {
    job::private(&job::private(data, "cache")?, "emulation")
}

fn directory(data: &Path, id: Uuid) -> Result<PathBuf> {
    job::private(&job::private(&root(data)?, &id.to_string())?, "banana")
}

pub(super) fn saves(data: &Path, id: Uuid) -> Result<PathBuf> {
    let games = job::private(data, "emulation")?;
    let slot = job::private(&games, &id.to_string())?;
    let dir = job::private(&slot, "banana")?;
    job::private(&dir, "config")?;
    Ok(dir)
}

/// Cold startup only. Read small private receipts, never scan ROM directories.
pub(super) fn load(data: &Path) -> HashMap<Uuid, Receipt> {
    let mut ready = HashMap::new();
    let Ok(entries) = root(data).and_then(|p| fs::read_dir(p).map_err(|_| STORAGE)) else {
        return ready;
    };
    for dir in entries.take(4096).flatten() {
        let Some(id) = dir
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<Uuid>().ok())
        else {
            continue;
        };
        let path = dir.path().join("banana");
        if path.canonicalize().as_ref().ok() != Some(&path) {
            continue;
        }
        let Ok(_writer) = slots::lock(&path) else {
            continue;
        };
        let current = path.join("ready.json");
        if let Ok(receipt) = job::json::<Receipt>(&current) {
            if receipt.install == id && receipt.compat.len() <= 80 && receipt.digest.len() == 64 {
                slots::sweep(&path, &[receipt.slot], "pack.tsv");
                ready.insert(id, receipt);
            }
        } else if fs::symlink_metadata(current)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            slots::sweep(&path, &[], "pack.tsv");
        }
    }
    ready
}

fn input(game: &Installation, build: &Build) -> Result<(File, u64)> {
    let title = game
        .native_id
        .filter(|id| build.supports(*id))
        .ok_or(INPUT)?;
    if !game.verify_origin() {
        return Err(INPUT);
    }
    let path = game.root.join(game.relative_entry().map_err(|_| INPUT)?);
    if path.canonicalize().as_ref().ok() != Some(&path)
        || !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("nup"))
    {
        return Err(INPUT);
    }
    let file = job::file(&path).map_err(|_| INPUT)?;
    if wdeck_metadata::nup_title_id(&file).ok() != Some(title) {
        return Err(INPUT);
    }
    Ok((file, title))
}

fn digest(file: &File, job: &Job) -> Result<String> {
    use std::os::unix::fs::FileExt;
    let len = file.metadata().map_err(|_| INPUT)?.len();
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 512 * 1024];
    let mut offset = 0;
    let mut shown = 0;
    while offset < len {
        job.check()?;
        let n = file.read_at(&mut buffer, offset).map_err(|_| INPUT)?;
        if n == 0 {
            return Err(INPUT);
        }
        hash.update(&buffer[..n]);
        offset += n as u64;
        let percent = offset.saturating_mul(100) / len;
        if shown != percent {
            shown = percent;
            job.progress(format!("核验游戏文件 · {percent}%"));
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|s| !matches!(s, "" | "." | ".."))
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn present(pack: &Path, part: &str) -> bool {
    let p = pack.join(part);
    relative(part)
        && p.canonicalize().as_ref().ok() == Some(&p)
        && p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn module_complete(pack: &Path, name: &str) -> bool {
    // A valid module can have an empty table, but the packer requires both.
    name.bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        && present(pack, &format!("{name}.patched.bin"))
        && ["fixups.tsv", "gates.tsv"].iter().all(|suffix| {
            let path = pack.join(format!("{name}.{suffix}"));
            fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        })
}

fn valid_pack(pack: &Path, title: u64) -> Result<()> {
    if pack.canonicalize().as_deref().ok() != Some(pack) || !present(pack, "game.tsv") {
        return Err(INVALID);
    }
    let manifest = job::read(&pack.join("pack.tsv"), 256 * 1024).map_err(|_| INVALID)?;
    let tsv = std::str::from_utf8(&manifest).map_err(|_| INVALID)?;
    let mut required = [false; 4];
    let alias = format!("Game [{title:016X}].nup:");
    let source = |p: &str| {
        p.strip_prefix(&alias)
            .is_some_and(|s| relative(s) && s.ends_with("/romfs"))
    };
    for line in tsv.lines() {
        let (key, value) = line.split_once('\t').ok_or(INVALID)?;
        let index = match key {
            "format" if value == "1" => 0,
            "title_id" if value == format!("{title:016X}") => 1,
            "modules" => {
                let modules: Vec<_> = value.split_ascii_whitespace().take(65).collect();
                if modules.is_empty()
                    || modules.len() > 64
                    || modules.iter().any(|m| !module_complete(pack, m))
                {
                    return Err(INVALID);
                }
                2
            }
            "romfs" if source(value) => 3,
            "format" | "title_id" | "romfs" => return Err(INVALID),
            "aoc" | "romfs_program" => {
                let (n, p) = value.split_once('\t').ok_or(INVALID)?;
                if n.parse::<u32>().is_err() || !source(p) {
                    return Err(INVALID);
                }
                continue;
            }
            "shaders" if !present(pack, value) => return Err(INVALID),
            "program_pack" | "scene_res" | "ui_shape" => {
                if !value.split('\t').all(relative) {
                    return Err(INVALID);
                }
                continue;
            }
            _ => continue,
        };
        if std::mem::replace(&mut required[index], true) {
            return Err(INVALID);
        }
    }
    if required.iter().all(|v| *v) {
        Ok(())
    } else {
        Err(INVALID)
    }
}

fn packer_message(text: &str, shown: &mut Option<(&'static str, u8)>) -> Option<String> {
    if let Some(s) = text.strip_prefix("stage: ") {
        *shown = None;
        let stage = if s.starts_with("Downloading") {
            "下载配套工具"
        } else if s.starts_with("Setting up") {
            "安装工具并准备游戏"
        } else if s.starts_with("checking the shader library") {
            "检查着色器库"
        } else if s.contains("shader") {
            "编译着色器"
        } else {
            "生成准备包"
        };
        return Some(stage.into());
    }

    // AppRun may append a stage name and details. Never display raw output.
    let mut fields = text.strip_prefix("progress ")?.split_ascii_whitespace();
    let mut count = || {
        let value = fields.next()?;
        if !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse::<u64>().ok()
    };
    let done = count()?;
    let total = count()?;
    if total == 0 || done > total {
        return None;
    }
    let phase = match fields.next() {
        Some("translate") => "翻译着色器",
        _ => "准备当前阶段",
    };
    let percent = (u128::from(done) * 100 / u128::from(total)) as u8;
    let current = (phase, percent);
    (shown.replace(current) != Some(current)).then(|| format!("{phase} · {percent}%"))
}

fn packer(
    job: &Job,
    cmd: &mut std::process::Command,
    current: impl Fn() -> Result<()>,
) -> Result<()> {
    let mut line = Vec::new();
    let mut shown = None;
    job.progress("正在准备游戏和工具");
    job.run_checked(cmd, 4 * 3600, 16 << 20, PREPARE, current, |chunk| {
        for &c in chunk {
            if c != b'\n' && c != b'\r' {
                if line.len() < 1024 {
                    line.push(c);
                }
                continue;
            }
            let text = std::str::from_utf8(&line).unwrap_or("");
            if let Some(message) = packer_message(text, &mut shown) {
                job.progress(message);
            }
            line.clear();
        }
        Ok(())
    })
}

pub(super) fn prepare(
    data: &Path,
    game: &Installation,
    build: &Build,
    job: &Job,
    route: Option<&Route>,
    epoch: &std::sync::atomic::AtomicU64,
) -> Result<Receipt> {
    install::idle(data, build)?;
    let (file, title) = input(game, build)?;
    let identity = Identity::capture(&file).map_err(|_| INPUT)?;
    let root = directory(data, game.id)?;
    let _writer = slots::lock(&root)?;
    let current = root.join("ready.json");
    let old = job::json::<Receipt>(&current)
        .ok()
        .filter(|r| r.install == game.id && !r.slot.is_nil());
    let digest = digest(&file, job)?;
    let runtime = build.root(data);
    let app = runtime.join("app");
    let tools = job::private(&runtime, "tools")?;
    let mut staged = None;
    let slot = if let Some(r) = old.as_ref().filter(|r| {
        r.title == title
            && r.digest == digest
            && r.compat == build.compat
            && valid_pack(&root.join(r.slot.to_string()), title).is_ok()
            && tools::check(job, &app, &tools, build)
    }) {
        r.slot
    } else {
        job::space(&root, 2 << 30)?;
        let slot = Uuid::new_v4();
        let stage = slots::stage(&root, slot)?;
        if !Path::new("/usr/bin/python3").is_file()
            || !Path::new("/usr/bin/curl").is_file()
            || !Path::new("/usr/bin/tar").is_file()
            || !Path::new("/usr/bin/xz").is_file()
        {
            return Err("准备游戏需要系统提供 Python 3、curl、tar 和 xz");
        }
        if !Path::new("/usr/bin/spirv-val").is_file()
            && !app.join("usr/share/banananative/tools/spirv-val").is_file()
        {
            return Err("缺少 spirv-val，请安装 spirv-tools 或更新运行器");
        }
        // The upstream packer may make multiple requests and cannot accept
        // replacement routes. Scope this guard to its temporary stage only.
        let generation = epoch.load(std::sync::atomic::Ordering::Acquire);
        let mut cmd = banana::prepare(
            &app,
            &tools,
            stage.path(),
            title,
            &file,
            &super::request_route(route)?,
        );
        packer(job, &mut cmd, || {
            (generation == epoch.load(std::sync::atomic::Ordering::Acquire))
                .then_some(())
                .ok_or("网络已变化，请重新准备游戏")
        })?;
        if !tools::check(job, &app, &tools, build) {
            job.check()?;
            return Err(tools::MISSING);
        }
        valid_pack(&stage.path().join(format!("{title:016X}")), title)?;
        staged = Some(stage);
        slot
    };
    let receipt = Receipt {
        install: game.id,
        position: game.position_version,
        slot,
        title,
        input: identity,
        digest,
        compat: build.compat.clone(),
    };
    job.permit()?;
    let (again, _) = input(game, build)?;
    if Identity::capture(&again).ok().as_ref() != Some(&receipt.input) {
        return Err(CHANGED);
    }
    let path = root.join(slot.to_string());
    let fresh = staged.is_some();
    if let Some(stage) = staged {
        slots::publish(&root, &stage, slot, Some(title))?;
    }
    if let Err(e) = job::atomic_json(&current, &receipt) {
        if fresh {
            let _ = fs::remove_dir_all(path);
        }
        return Err(e);
    }
    slots::sweep(&root, &[slot], "pack.tsv");
    Ok(receipt)
}

pub(super) fn launch(
    paths: &Paths,
    record: &Record,
    build: &Build,
    receipt: &Receipt,
) -> Result<banana::Game> {
    let g = &record.install;
    if !receipt.matches(g, build) {
        return Err(CHANGED);
    }
    let (file, title) = input(g, build)?;
    if Identity::capture(&file).ok().as_ref() != Some(&receipt.input) {
        return Err(INPUT);
    }
    let cache = directory(&paths.data, g.id)?;
    if job::json::<Receipt>(&cache.join("ready.json"))? != *receipt {
        return Err(INVALID);
    }
    let pack = cache.join(receipt.slot.to_string());
    valid_pack(&pack, title)?;
    let base = build.root(&paths.data);
    if !tools::check(
        &Job::silent(),
        &base.join("app"),
        &base.join("tools"),
        build,
    ) {
        return Err(tools::MISSING);
    }
    let data = saves(&paths.data, g.id)?;
    if record.roots(paths).emulator.as_ref() != Some(&data) {
        return Err(STORAGE);
    }
    Ok(banana::Game {
        app: base.join("app"),
        tools: base.join("tools"),
        pack,
        data,
        title,
        input: receipt.input.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packer_reports_safe_stages_and_deduplicates_each_phase() {
        let mut shown = None;
        let messages: Vec<_> = [
            "stage: Setting up /private/tools",
            "stage: checking the shader library /private/game",
            "progress 0 42847 translate",
            "progress 1 42847 translate",
            "progress 1856 42847 translate",
            "progress 1857 42847 translate /private/file",
            "progress 4 100 /private/file",
            "progress 4 100",
            "stage: creating pack",
            "progress 4 100",
            "progress 18446744073709551615 18446744073709551615",
        ]
        .into_iter()
        .filter_map(|line| packer_message(line, &mut shown))
        .collect();
        assert_eq!(
            messages,
            [
                "安装工具并准备游戏",
                "检查着色器库",
                "翻译着色器 · 0%",
                "翻译着色器 · 4%",
                "准备当前阶段 · 4%",
                "生成准备包",
                "准备当前阶段 · 4%",
                "准备当前阶段 · 100%",
            ]
        );
    }

    #[test]
    fn malformed_packer_counts_do_not_change_progress() {
        let mut shown = Some(("翻译着色器", 4));
        for line in [
            "progress ",
            "progress 1",
            "progress 0 0 translate",
            "progress 3 2",
            "progress -1 2",
            "progress +1 2",
            "progress 1 2x translate",
            "progress 1 18446744073709551616",
        ] {
            assert_eq!(packer_message(line, &mut shown), None);
            assert_eq!(shown, Some(("翻译着色器", 4)));
        }
    }

    #[test]
    fn incomplete_prepare_and_unreferenced_pack_are_reclaimed_only_after_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = directory(tmp.path(), Uuid::new_v4()).unwrap();
        let partial = slots::stage(&dir, Uuid::new_v4()).unwrap().keep();
        let id = Uuid::new_v4();
        let stage = slots::stage(&dir, id).unwrap();
        let pack = job::private(stage.path(), "0000000000000001").unwrap();
        fs::write(pack.join("pack.tsv"), "fixture").unwrap();
        slots::publish(&dir, &stage, id, Some(1)).unwrap();
        drop(stage);
        let orphan = dir.join(id.to_string());
        let foreign = dir.join(".prepare-random");
        fs::create_dir(&foreign).unwrap();
        let index = dir.join("ready.json");
        fs::write(&index, "broken").unwrap();
        assert!(load(tmp.path()).is_empty());
        assert!(orphan.is_dir() && partial.is_dir());
        fs::remove_file(index).unwrap();
        assert!(load(tmp.path()).is_empty());
        assert!(!orphan.exists() && !partial.exists());
        assert!(foreign.is_dir());
    }

    fn write(dir: &Path, id: u64, extra: &str) {
        fs::write(dir.join("pack.tsv"), format!("format\t1\ntitle_id\t{id:016X}\nmodules\tmain\nromfs\tGame [{id:016X}].nup:base/romfs\n{extra}")).unwrap();
    }
    #[test]
    fn pack_must_match_the_selected_inode_alias_and_never_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        write(p, 1, "");
        assert!(valid_pack(p, 1).is_err());
        fs::write(p.join("main.patched.bin"), b"x").unwrap();
        fs::write(p.join("game.tsv"), b"x").unwrap();
        fs::write(p.join("main.fixups.tsv"), b"").unwrap();
        assert!(valid_pack(p, 1).is_err());
        fs::write(p.join("main.gates.tsv"), b"").unwrap();
        assert!(valid_pack(p, 1).is_ok());
        assert!(valid_pack(p, 2).is_err());
        for bad in [
            "aoc\t../x\tGame [0000000000000001].nup:addon/1/romfs\n",
            "aoc\t1\tunrelated.nup:addon/1/romfs\n",
            "title_id\t0000000000000001\n",
            "shaders\t../escape\n",
            "shaders\t/missing\n",
        ] {
            write(p, 1, bad);
            assert!(valid_pack(p, 1).is_err(), "{bad}");
        }
        std::os::unix::fs::symlink("game.tsv", p.join("shaders")).unwrap();
        write(p, 1, "shaders\tshaders\n");
        assert!(valid_pack(p, 1).is_err());
    }

    #[test]
    fn each_install_has_private_saves_outside_of_rebuildable_data() {
        let tmp = tempfile::tempdir().unwrap();
        let first = Uuid::new_v4();
        let data = saves(tmp.path(), first).unwrap();
        assert_ne!(data, saves(tmp.path(), Uuid::new_v4()).unwrap());
        assert!(!data.starts_with(root(tmp.path()).unwrap()));
        assert_ne!(data, directory(tmp.path(), first).unwrap());
    }
}
