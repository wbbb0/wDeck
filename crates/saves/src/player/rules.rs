//! Conservative detection. A translated executable is not a save format.
//! A resource archive, a timestamp and the word "save" alone are not enough.
use super::*;
use std::collections::BTreeSet;

const BUCKETS: &[&str] = &[
    "drive_c/users/steamuser/Documents",
    "drive_c/users/steamuser/Saved Games",
    "drive_c/users/steamuser/AppData/Local",
    "drive_c/users/steamuser/AppData/LocalLow",
    "drive_c/users/steamuser/AppData/Roaming",
];
const PROGRAM: &str = "drive_c/ProgramData";

fn extra(name: &str) -> bool {
    let n = name.to_lowercase();
    let slug = n.replace([' ', '_', '-', '.', '　'], "");
    n.starts_with('.')
        || [
            "全cg",
            "全开",
            "全開",
            "全回想",
            "全存档",
            "全存檔",
            "全クリ",
            "补丁",
            "補丁",
            "备份",
            "備份",
            "副本",
            "另存",
            "存档包",
            "攻略",
            "特典",
            "おまけ",
            "付録",
            "パッチ",
            "bonus",
            "patch",
            "backup",
            "allcg",
            "fullcg",
            "100%",
            "100％",
            "complete save",
            "extras",
        ]
        .iter()
        .any(|s| slug.contains(s) || n.contains(s))
        || n.ends_with(".bak")
        || matches!(
            n.as_str(),
            "bak"
                | "old"
                | "copy"
                | "copies"
                | "cg"
                | "mod"
                | "mods"
                | "cache"
                | "node_modules"
                | "plugins"
                | "tools"
                | "steamapps"
        )
}

fn bucket(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let stem = [
        "savedata",
        "savegames",
        "savegame",
        "saves",
        "save",
        "userdata",
    ]
    .into_iter()
    .find_map(|prefix| n.strip_prefix(prefix));
    let Some(suffix) = stem else {
        return false;
    };
    suffix.is_empty()
        || suffix
            .trim_start_matches(['_', '-'])
            .split(['_', '-'])
            .all(|v| {
                matches!(
                    v,
                    "chs"
                        | "cht"
                        | "jp"
                        | "ja"
                        | "zh"
                        | "cn"
                        | "zhcn"
                        | "en"
                        | "tw"
                        | "win"
                        | "gbk"
                        | "sc"
                        | "tc"
                        | "ai"
                        | "gemini"
                        | "chinese"
                        | "jpn"
                ) || (!v.is_empty() && v.len() <= 3 && v.bytes().all(|b| b.is_ascii_digit()))
            })
}

fn named_slot(stem: &str) -> bool {
    [
        "savedata",
        "savegame",
        "save",
        "saveg",
        "slot",
        "autosave",
        "quicksave",
        "global",
        "system",
        "progress",
    ]
    .iter()
    .any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            s.len() <= 16
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        })
    })
}

// Discovery deliberately recognizes more material than a web export. Require
// a known slot name as well as a known format, even inside a save directory.
pub(super) fn web_progress(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let Some((stem, ext)) = n.rsplit_once('.') else {
        return false;
    };
    loose(name)
        && !matches!(stem, "global" | "system")
        && (named_slot(stem)
            || matches!(ext, "rpgsave" | "rmmzsave")
                && stem.strip_prefix("file").is_some_and(|n| {
                    !n.is_empty() && n.len() <= 8 && n.bytes().all(|b| b.is_ascii_digit())
                }))
}

fn save_file(name: &str, inside: bool) -> bool {
    let n = name.to_ascii_lowercase();
    let Some((stem, ext)) = n.rsplit_once('.') else {
        return false;
    };
    if !inside && matches!(stem, "system" | "global") && !matches!(ext, "rpgsave" | "rmmzsave") {
        return false;
    }
    let named = named_slot(stem);
    match ext {
        "rpgsave" | "rmmzsave" | "lsd" => true,
        "rvdata2" | "rvdata" | "rxdata" => named,
        "sav" | "save" | "ksd" | "asd" | "ksv" => {
            inside
                || named
                || stem == "game"
                || stem
                    .strip_suffix("_sf")
                    .is_some_and(|s| s.starts_with("tyrano"))
        }
        "sys" => stem == "game_data",
        "dat" | "bin" | "json" | "sdat" | "sl2" => {
            named || (inside && (stem == "data" || stem.bytes().all(|b| b.is_ascii_digit())))
        }
        _ => false,
    }
}

fn asset(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.rsplit('.').next(),
        Some(
            "dll"
                | "so"
                | "exe"
                | "jar"
                | "sh"
                | "com"
                | "appimage"
                | "bat"
                | "cmd"
                | "vbs"
                | "ps1"
                | "scr"
                | "lnk"
                | "msi"
                | "py"
                | "js"
                | "apk"
                | "iso"
                | "pak"
                | "xp3"
                | "assets"
                | "rpa"
                | "pck"
                | "zip"
                | "7z"
                | "rar"
                | "cab"
                | "reg"
        )
    )
}

// A hand-picked folder may be empty. It cannot be a path to a second game,
// executable, or resource bundle.
pub(super) fn check_manual(root: &Dir, path: &Path, entry: Option<&Path>) -> Result<()> {
    let selection = portable(path.to_owned());
    selection.validate()?;
    if entry.is_some_and(|e| e.starts_with(path))
        || path.iter().any(|p| extra(&p.to_string_lossy()))
    {
        return Err(unsafe_path());
    }
    let dir = Dir::from_file(root.read_path(path)?)?;
    if dir
        .entries(16_384)?
        .iter()
        .any(|n| asset(&n.to_string_lossy()))
    {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn portable(path: PathBuf) -> SaveSelection {
    SaveSelection {
        base: SaveBase::Game,
        relative: path,
    }
}

pub(super) fn loose(name: &str) -> bool {
    !extra(name) && save_file(name, false)
}

fn limit() -> anyhow::Error {
    fail(SaveIssue::Limit, "player discovery was incomplete")
}

fn entries(dir: &Dir, budget: &mut usize, per_dir: usize) -> Result<Vec<std::ffi::OsString>> {
    let names = dir.entries(per_dir.min(*budget)).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidData {
            limit()
        } else {
            e.into()
        }
    })?;
    *budget -= names.len();
    Ok(names)
}

fn folder(root: &Dir, name: &OsStr) -> Result<Option<Dir>> {
    match root.child(name) {
        Ok(child) => Ok(Some(child)),
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn profile(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["profile", "user", "slot", "player"].iter().any(|p| {
        name.strip_prefix(p).is_some_and(|s| {
            let digits = s.trim_start_matches(['_', '-']);
            digits.len() <= 8 && digits.bytes().all(|b| b.is_ascii_digit())
        })
    }) || (name.len() <= 8 && name.bytes().all(|b| b.is_ascii_digit()))
}

fn recognized(
    dir: &Dir,
    name: &str,
    close: bool,
    depth: usize,
    budget: &mut usize,
    cancel: &Cancellation,
) -> Result<bool> {
    let mut evidence = false;
    let mut any = false;
    for child in entries(dir, budget, 16_384)? {
        check_cancel(cancel)?;
        let Some(leaf) = child.to_str() else {
            return Err(unsafe_path());
        };
        if asset(leaf) {
            return Ok(false);
        }
        if extra(leaf) {
            continue;
        }
        any = true;
        if save_file(leaf, true) {
            evidence |= dir.read(&child)?.metadata()?.is_file();
        } else if profile(leaf) || leaf.eq_ignore_ascii_case("profiles") {
            if let Some(sub) = folder(dir, &child)? {
                if depth >= 4 {
                    return Err(limit());
                }
                evidence |= recognized(&sub, leaf, false, depth + 1, budget, cancel)?;
            }
        }
    }
    let simple = ["save", "saves", "savedata", "savegames", "savegame"]
        .iter()
        .any(|s| name.eq_ignore_ascii_case(s));
    Ok(evidence || (close && simple && !any))
}

// Empty directories here can be leftovers of a sibling bind. Require
// actual save evidence before promoting a private directory.
pub(super) fn projected_directory(
    dir: &Dir,
    name: &str,
    budget: &mut usize,
    cancel: &Cancellation,
) -> Result<bool> {
    Ok(!extra(name) && bucket(name) && recognized(dir, name, false, 0, budget, cancel)?)
}

struct Scan<'a> {
    cancel: &'a Cancellation,
    entry: Option<&'a Path>,
    remaining: usize,
    dirs: usize,
    selected: BTreeSet<SaveSelection>,
}

impl Scan<'_> {
    fn detect(&mut self, root: &Dir, here: &Path, depth: usize) -> Result<()> {
        check_cancel(self.cancel)?;
        if self.dirs == 0 || depth > 5 {
            return Err(limit());
        }
        self.dirs -= 1;
        let close = here.as_os_str().is_empty() || Some(here) == self.entry;
        for name in entries(root, &mut self.remaining, 32_768)? {
            check_cancel(self.cancel)?;
            let Some(text) = name.to_str() else {
                continue;
            };
            if extra(text) {
                continue;
            }
            let rel = here.join(&name);
            if self.entry.is_some_and(|e| e.starts_with(&rel)) {
                continue;
            }
            if bucket(text) {
                if let Some(child) = folder(root, &name)? {
                    if recognized(&child, text, close, 0, &mut self.remaining, self.cancel)? {
                        self.selected.insert(portable(rel));
                    } else {
                        self.detect(&child, &rel, depth + 1)?;
                    }
                }
            } else if loose(text) {
                if root.read(&name)?.metadata()?.is_file() {
                    self.selected.insert(portable(rel));
                }
            } else if [
                "www", "data", "game", "userdata", "system", "user", "content", "renpy",
                "profiles", "bin", "local",
            ]
            .iter()
            .any(|n| text.eq_ignore_ascii_case(n))
                || profile(text)
                || text.to_ascii_lowercase().ends_with("_data")
            {
                if let Some(child) = folder(root, &name)? {
                    self.detect(&child, &rel, depth + 1)?;
                }
            }
            if self.selected.len() > MAX_ROOTS {
                return Err(limit());
            }
        }
        Ok(())
    }
}

pub(super) fn discover(
    roots: &SaveRoots,
    cancel: &Cancellation,
) -> Result<BTreeSet<SaveSelection>> {
    let game = Dir::open(&roots.game)?;
    let entry = roots
        .entry_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty());
    let mut scan = Scan {
        cancel,
        entry,
        remaining: 65_536,
        dirs: 96,
        selected: BTreeSet::new(),
    };
    scan.detect(&game, Path::new(""), 0)?;
    if let Some(path) = entry {
        portable(path.to_path_buf()).validate()?;
        if !path.iter().any(|n| extra(&n.to_string_lossy())) {
            let folder = Dir::from_file(game.read_path(path)?)?;
            scan.detect(&folder, path, 0)?;
        }
    }
    let mut selected = scan.selected;
    if let Some(prefix) = &roots.prefix {
        for path in BUCKETS {
            selected.insert(SaveSelection {
                base: SaveBase::Prefix,
                relative: path.into(),
            });
        }
        if let Some(dir) = optional(Dir::open(prefix))? {
            if let Some(program) = optional(dir.read_path(Path::new(PROGRAM)))? {
                let program = Dir::from_file(program)?;
                let mut budget = 8192;
                for vendor in entries(&program, &mut budget, 4096)? {
                    check_cancel(cancel)?;
                    let Some(name) = vendor.to_str() else {
                        continue;
                    };
                    if extra(name)
                        || [
                            "windows",
                            "wine",
                            "microsoft",
                            "packages",
                            "temp",
                            "tmp",
                            "logs",
                            "cache",
                            "common files",
                        ]
                        .iter()
                        .any(|x| name.eq_ignore_ascii_case(x))
                    {
                        continue;
                    }
                    // Only a known save leaf with recognizable slots. Never the
                    // vendor's entire directory or ProgramData itself.
                    let Some(dir) = folder(&program, &vendor)? else {
                        continue;
                    };
                    let leaves = entries(&dir, &mut budget, 8192)?;
                    for leaf in leaves {
                        let Some(n) = leaf.to_str() else {
                            continue;
                        };
                        if !bucket(n) {
                            continue;
                        }
                        if let Some(child) = folder(&dir, &leaf)? {
                            if recognized(&child, n, false, 0, &mut budget, cancel)? {
                                selected.insert(SaveSelection {
                                    base: SaveBase::Prefix,
                                    relative: Path::new(PROGRAM).join(&vendor).join(&leaf),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(selected)
}

pub(super) fn can_receive(sel: &SaveSelection, directory: bool) -> bool {
    let Some(name) = sel.relative.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    sel.base == SaveBase::Game
        && !sel.relative.iter().any(|p| extra(&p.to_string_lossy()))
        && if directory {
            bucket(name) && !name.to_ascii_lowercase().starts_with("userdata")
        } else {
            save_file(name, false)
        }
}

pub(super) fn valid_prefix(path: &Path) -> bool {
    BUCKETS.iter().any(|p| Path::new(p) == path)
        || path.strip_prefix(PROGRAM).is_ok_and(|tail| {
            tail.components().count() == 2
                && tail.file_name().and_then(OsStr::to_str).is_some_and(bucket)
        })
}

pub(super) fn sync_allowed(path: &Path, directory: bool) -> bool {
    let mut components = path.iter().peekable();
    while let Some(c) = components.next() {
        let Some(name) = c.to_str() else { return false };
        let n = name.to_ascii_lowercase();
        if n.starts_with('.') || n.starts_with('~') || n.ends_with('~') || extra(&n) || asset(&n) {
            return false;
        }
        // Keep profile and package save directories distinct from the
        // identity file and the browser's Local State file.
        if matches!(n.as_str(), "user" | "localstate") && (directory || components.peek().is_some())
        {
            continue;
        }
        if n.ends_with(".webview2") {
            return false;
        }
        let (stem, ext) = n.rsplit_once('.').unwrap_or((&n, ""));
        let key = stem.replace([' ', '_', '-'], "");
        if matches!(
            ext,
            "log"
                | "tmp"
                | "temp"
                | "dmp"
                | "bak"
                | "old"
                | "part"
                | "partial"
                | "lock"
                | "cache"
                | "pid"
                | "pem"
                | "key"
                | "pfx"
                | "p12"
                | "crt"
                | "token"
                | "url"
                | "vdf"
                | "work"
        ) || matches!(
            key.as_str(),
            "wine"
                | "microsoft"
                | "windows"
                | "crash"
                | "crashes"
                | "crashdumps"
                | "shadercache"
                | "gpucrash"
                | "crashreporter"
                | "crashreports"
                | "crashpad"
                | "downloadcache"
                | "cache"
                | "caches"
                | "gpucache"
                | "codecache"
                | "d3dscache"
                | "dxcache"
                | "glcache"
                | "temp"
                | "tmp"
                | "logs"
                | "log"
                | "telemetry"
                | "logs.old"
                | "cookies"
                | "session"
                | "sessions"
                | "login data"
                | "logindata"
                | "auth"
                | "accounts"
                | "account"
                | "uid"
                | "user"
                | "profileid"
                | "authentication"
                | "authorization"
                | "authdata"
                | "device"
                | "machine"
                | "hardware"
                | "video"
                | "display"
                | "screen"
                | "graphics"
                | "resolution"
                | "quality"
                | "graphicssettings"
                | "videosettings"
                | "displaysettings"
                | "gameusersettings"
                | "driver"
                | "renderer"
                | "graphic"
                | "graphicsettings"
                | "hardwareconfig"
                | "deviceconfig"
                | "qualitysettings"
                | "videooptions"
                | "engine"
                | "proton"
                | "fexemu"
                | "registry"
                | "runtime"
                | "redist"
                | "webcache"
                | "webview2"
                | "ebwebview"
                | "webdata"
                | "webdatajournal"
                | "webdatawal"
                | "webdatashm"
                | "localstate"
                | "localstatejournal"
                | "indexeddb"
                | "sessionstorage"
                | "serviceworker"
                | "localstorage"
                | "gpupreference"
                | "settingsgraphics"
                | "sentry"
                | "dumps"
                | "shader"
                | "shaders"
                | "unitycrashhandler"
                | "browser"
                | "cef"
                | "electron"
        ) || [
            "credential",
            "password",
            "accesstoken",
            "refreshtoken",
            "authtoken",
            "sessiontoken",
            "cookie",
            "secret",
            "machineid",
            "deviceid",
            "accountid",
            "userid",
            "identity",
            "steamid",
            "login",
            "userinfo",
            "sessionid",
            "uuid",
            "ssoauth",
            "serialnumber",
            "entitlement",
            "licensekey",
            "accountname",
            "privatekey",
            "apikey",
            "keychain",
            "passport",
            "jwt",
            "bearer",
            "oauth",
            "token",
        ]
        .iter()
        .any(|w| key.contains(w))
        {
            return false;
        }
    }
    true
}
