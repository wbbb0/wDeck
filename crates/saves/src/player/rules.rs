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

fn save_file(name: &str, inside: bool) -> bool {
    let n = name.to_ascii_lowercase();
    let Some((stem, ext)) = n.rsplit_once('.') else {
        return false;
    };
    if !inside && matches!(stem, "system" | "global") && !matches!(ext, "rpgsave" | "rmmzsave") {
        return false;
    }
    let named = [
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
    });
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

fn recognized(dir: &Dir, name: &str, close: bool) -> Result<bool> {
    let mut evidence = false;
    let mut any = false;
    for child in dir.entries(16_384)? {
        let Some(leaf) = child.to_str() else {
            return Ok(false);
        };
        if asset(leaf) {
            return Ok(false);
        }
        if extra(leaf) {
            continue;
        }
        any = true;
        if save_file(leaf, true) {
            evidence = true;
        }
    }
    let simple = ["save", "saves", "savedata", "savegames", "savegame"]
        .iter()
        .any(|s| name.eq_ignore_ascii_case(s));
    Ok(evidence || (close && simple && !any))
}

pub(super) fn portable(path: PathBuf) -> SaveSelection {
    SaveSelection {
        base: SaveBase::Game,
        relative: path,
    }
}

fn detect(
    root: &Dir,
    here: &Path,
    entry: Option<&Path>,
    budget: &mut usize,
    depth: usize,
    cancel: &Cancellation,
    out: &mut BTreeSet<SaveSelection>,
) -> Result<()> {
    check_cancel(cancel)?;
    let close = here.as_os_str().is_empty() || Some(here) == entry;
    let mut children = Vec::new();
    let Ok(names) = root.entries(8192) else {
        return Ok(());
    };
    for name in &names {
        let Some(text) = name.to_str() else {
            continue;
        };
        if extra(text) {
            continue;
        }
        let rel = here.join(name);
        if entry.is_some_and(|e| e.starts_with(&rel)) {
            continue;
        }
        if bucket(text) {
            if let Ok(child) = root.child(name) {
                if recognized(&child, text, close)? {
                    out.insert(portable(rel));
                    continue;
                }
                children.push(name);
            }
        } else if save_file(text, false) && close {
            if root
                .read(name)
                .is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_file()))
            {
                out.insert(portable(rel));
            }
        } else if depth < 3
            && (text.eq_ignore_ascii_case("www")
                || text.eq_ignore_ascii_case("data")
                || text.eq_ignore_ascii_case("game")
                || text.eq_ignore_ascii_case("userdata")
                || text.eq_ignore_ascii_case("system")
                || text.eq_ignore_ascii_case("user")
                || text.eq_ignore_ascii_case("content")
                || text.eq_ignore_ascii_case("renpy")
                || text.eq_ignore_ascii_case("profile")
                || text.eq_ignore_ascii_case("profiles")
                || text.eq_ignore_ascii_case("bin")
                || text.eq_ignore_ascii_case("local")
                || text.to_ascii_lowercase().ends_with("_data"))
        {
            children.push(name);
        }
        if out.len() > MAX_ROOTS {
            return Err(fail(SaveIssue::Limit, "too many save locations"));
        }
    }
    if depth < 3 {
        for name in children {
            if *budget == 0 {
                break;
            }
            if let Ok(sub) = root.child(name) {
                *budget -= 1;
                detect(
                    &sub,
                    &here.join(name),
                    entry,
                    budget,
                    depth + 1,
                    cancel,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn discover(
    roots: &SaveRoots,
    cancel: &Cancellation,
) -> Result<BTreeSet<SaveSelection>> {
    let mut selected = BTreeSet::new();
    let game = Dir::open(&roots.game)?;
    let mut budget = 48;
    let entry = roots
        .entry_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty());
    detect(
        &game,
        Path::new(""),
        entry,
        &mut budget,
        0,
        cancel,
        &mut selected,
    )?;
    if let Some(path) = entry {
        portable(path.to_path_buf()).validate()?;
        if !path.iter().any(|n| extra(&n.to_string_lossy())) {
            let folder = Dir::from_file(game.read_path(path)?)?;
            detect(&folder, path, entry, &mut budget, 0, cancel, &mut selected)?;
        }
    }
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
                for vendor in program.entries(4096)? {
                    check_cancel(cancel)?;
                    if budget == 0 {
                        break;
                    }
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
                    let Ok(dir) = program.child(&vendor) else {
                        continue;
                    };
                    let Ok(leaves) = dir.entries(budget) else {
                        break;
                    };
                    budget -= leaves.len();
                    for leaf in leaves {
                        let Some(n) = leaf.to_str() else {
                            continue;
                        };
                        if !bucket(n) {
                            continue;
                        }
                        if let Ok(child) = dir.child(&leaf) {
                            if recognized(&child, n, false)? {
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

pub(super) fn sync_allowed(path: &Path) -> bool {
    for c in path {
        let Some(name) = c.to_str() else { return false };
        let n = name.to_ascii_lowercase();
        if n.starts_with('.') || n.starts_with('~') || n.ends_with('~') || extra(&n) || asset(&n) {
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
