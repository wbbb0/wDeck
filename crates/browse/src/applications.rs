use crate::{home, local_path};
use anyhow::{anyhow, ensure, Result};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;
use wdeck_storage::fs::Dir;

const MAX_DESKTOP_FILES: usize = 12_000;
const MAX_DESKTOP_BYTES: u64 = 128 * 1024;
const MAX_APP_DEPTH: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopApp {
    pub id: String,
    pub title: String,
    pub comment: String,
    pub icon: String,
    pub path: PathBuf,
}

impl DesktopApp {
    pub fn launch(&self, run_id: Uuid) -> Result<()> {
        launch_app(self, run_id)
    }
    pub fn launch_before(&self, run_id: Uuid, deadline: std::time::Instant) -> Result<()> {
        self.launch_with(run_id, deadline, |_| Ok(()))
    }
    pub fn launch_with(
        &self,
        run_id: Uuid,
        deadline: std::time::Instant,
        prepare: impl FnOnce(&mut Command) -> Result<()>,
    ) -> Result<()> {
        launch_checked(self, run_id, Some(deadline), prepare)
    }
}

struct Settings {
    data: Vec<PathBuf>,
    desktops: Vec<String>,
    languages: Vec<String>,
    executable_path: Vec<PathBuf>,
}

impl Settings {
    fn environment() -> Self {
        let data = data_dirs();
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .into_iter()
            .flat_map(|value| {
                value
                    .split(':')
                    .filter(|desktop| !desktop.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
            .unwrap_or_default();
        let executable_path = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
            .filter(|path| local_path(path))
            .collect();
        Self {
            data,
            desktops,
            languages: locale_candidates(&locale),
            executable_path,
        }
    }
}

pub fn data_dirs() -> Vec<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| local_path(path))
        .or_else(|| home().map(|home| home.join(".local/share")));
    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut seen = HashSet::new();
    data_home
        .into_iter()
        .chain(std::env::split_paths(&data_dirs))
        .filter(|path| local_path(path))
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

fn locale_candidates(locale: &str) -> Vec<String> {
    let (locale, modifier) = locale
        .split_once('@')
        .map_or((locale, None), |(locale, modifier)| {
            (locale, Some(modifier))
        });
    let locale = locale.split('.').next().unwrap_or("");
    if locale.is_empty() || locale == "C" || locale == "POSIX" {
        return Vec::new();
    }
    let language = locale.split('_').next().unwrap_or(locale);
    let mut candidates = Vec::new();
    if let Some(modifier) = modifier {
        candidates.push(format!("{locale}@{modifier}"));
    }
    candidates.push(locale.into());
    if language != locale {
        if let Some(modifier) = modifier {
            candidates.push(format!("{language}@{modifier}"));
        }
        candidates.push(language.into());
    }
    candidates
}

fn read_entry(file: File) -> Option<BTreeMap<String, String>> {
    if !file.metadata().ok()?.is_file() || file.metadata().ok()?.len() > MAX_DESKTOP_BYTES {
        return None;
    }
    let mut contents = String::new();
    file.take(MAX_DESKTOP_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    if contents.len() as u64 > MAX_DESKTOP_BYTES {
        return None;
    }
    let mut in_entry = false;
    let mut values = BTreeMap::new();
    for line in contents.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && !line.starts_with('#') {
            if let Some((key, value)) = line.split_once('=') {
                values
                    .entry(key.trim().into())
                    .or_insert_with(|| value.trim().into());
            }
        }
    }
    (!values.is_empty()).then_some(values)
}

fn read_bool(values: &BTreeMap<String, String>, key: &str) -> bool {
    values.get(key).is_some_and(|value| value == "true")
}

fn clean_text(input: &str, limit: usize) -> String {
    let mut chars = input.chars();
    let mut text = String::new();
    while let Some(character) = chars.next() {
        let character = if character == '\\' {
            match chars.next() {
                Some('s' | 'n' | 'r' | 't') => ' ',
                Some('\\') => '\\',
                Some(next) => {
                    text.push('\\');
                    next
                }
                None => break,
            }
        } else {
            character
        };
        if !character.is_control() {
            text.push(character);
        }
    }
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn localize(
    values: &BTreeMap<String, String>,
    key: &str,
    languages: &[String],
    limit: usize,
) -> String {
    let value = languages
        .iter()
        .find_map(|language| values.get(&format!("{key}[{language}]")))
        .or_else(|| values.get(key))
        .map(String::as_str)
        .unwrap_or("");
    clean_text(value, limit)
}

fn find_executable(value: &str, settings: &Settings) -> bool {
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if value.is_empty() || value.contains("://") || value.chars().any(char::is_control) {
        return false;
    }
    let value = Path::new(value);
    if value.is_absolute() {
        return executable(value);
    }
    value.components().count() == 1
        && value.file_name().is_some()
        && settings
            .executable_path
            .iter()
            .any(|directory| executable(&directory.join(value)))
}

fn appears_on_desktop(values: &BTreeMap<String, String>, settings: &Settings) -> bool {
    let matches = |value: &str| {
        value
            .split(';')
            .any(|value| settings.desktops.iter().any(|name| name == value))
    };
    values.get("OnlyShowIn").is_none_or(|value| matches(value))
        && !values.get("NotShowIn").is_some_and(|value| matches(value))
}

fn is_desktop_app(id: &str, values: &BTreeMap<String, String>) -> bool {
    let exec = values
        .get("Exec")
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    let id = id.to_ascii_lowercase();
    if id == "steam.desktop"
        || id == "wdeck-session.desktop"
        || id.contains("com.valvesoftware.steam")
        || exec.contains("steam://")
        || exec.split_ascii_whitespace().any(|token| {
            let token = token.trim_matches(['"', '\'']);
            let leaf = token.rsplit('/').next().unwrap_or(token);
            matches!(
                leaf,
                "steam"
                    | "steam.sh"
                    | "launch-steam"
                    | "-applaunch"
                    | "com.valvesoftware.steam"
                    | "steamos-session-select"
                    | "os-session-select"
                    | "armada-session-select"
                    | "steamos-update"
                    | "steamos-updater"
                    | "steamos-update-os"
                    | "armada-update"
                    | "armada-updater"
                    | "steamos-install"
                    | "armada-install"
                    | "bootc"
                    | "install-steamos"
                    | "install-armada"
            )
        })
    {
        return false;
    }
    !exec.is_empty() || read_bool(values, "DBusActivatable")
}

fn icon_name(values: &BTreeMap<String, String>) -> Option<String> {
    let name = values.get("Icon")?.trim();
    if name.is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
        return None;
    }
    Some(name.replace("\\s", " "))
}

fn steam_client(id: &str, values: &BTreeMap<String, String>) -> bool {
    if !(id.eq_ignore_ascii_case("steam.desktop")
        || id.eq_ignore_ascii_case("com.valvesoftware.Steam.desktop"))
    {
        return false;
    }
    let Some(exec) = values.get("Exec") else {
        return false;
    };
    let lower = exec.to_ascii_lowercase();
    if lower.contains("steam://") || lower.contains("-applaunch") {
        return false;
    }
    let mut words = lower.split_ascii_whitespace();
    let command = words.next().unwrap_or("").trim_matches(['"', '\'']);
    let program = command.rsplit('/').next().unwrap_or("");
    if id.eq_ignore_ascii_case("steam.desktop") {
        return matches!(program, "steam" | "launch-steam" | "steam.sh");
    }
    program == "flatpak"
        && words.next() == Some("run")
        && words.find(|word| !word.starts_with('-')) == Some("com.valvesoftware.steam")
}

struct Scan<'a> {
    settings: &'a Settings,
    seen: HashSet<String>,
    steam_icon: Option<String>,
    apps: Vec<DesktopApp>,
    budget: usize,
}

impl Scan<'_> {
    fn directory(&mut self, dir: &Dir, base: &Path, relative: &Path, depth: usize) {
        if depth == 0 || self.budget == 0 {
            return;
        }
        let Ok(entries) = dir.entries(self.budget) else {
            return;
        };
        for name in entries {
            if self.budget == 0 {
                break;
            }
            self.budget -= 1;
            let Some(text) = name
                .to_str()
                .filter(|name| !name.chars().any(char::is_control))
            else {
                continue;
            };
            if text.starts_with('.') {
                continue;
            }
            let relative = relative.join(&name);
            if let Ok(child) = dir.child(&name) {
                self.directory(&child, base, &relative, depth - 1);
                continue;
            }
            if !text.ends_with(".desktop") {
                continue;
            }
            let Some(path) = relative.to_str() else {
                continue;
            };
            let id = path.replace('/', "-");
            if id.len() > 240 || !self.seen.insert(id.clone()) {
                continue;
            }
            let Ok(file) = dir.read(&name) else {
                continue;
            };
            let Some(values) = read_entry(file) else {
                continue;
            };
            if values.get("Type").is_none_or(|kind| kind != "Application")
                || read_bool(&values, "Hidden")
                || read_bool(&values, "NoDisplay")
                || !appears_on_desktop(&values, self.settings)
                || values
                    .get("TryExec")
                    .is_some_and(|path| !find_executable(path, self.settings))
            {
                continue;
            }
            if self.steam_icon.is_none() && steam_client(&id, &values) {
                self.steam_icon = icon_name(&values);
            }
            if !is_desktop_app(&id, &values) {
                continue;
            }
            let title = localize(&values, "Name", &self.settings.languages, 120);
            if title.is_empty() {
                continue;
            }
            let comment = localize(&values, "Comment", &self.settings.languages, 240);
            let icon = icon_name(&values).unwrap_or_default();
            self.apps.push(DesktopApp {
                id,
                title,
                comment,
                icon,
                path: base.join(relative),
            });
        }
    }
}

fn scan(settings: &Settings) -> (Vec<DesktopApp>, String) {
    let mut scan = Scan {
        settings,
        seen: HashSet::new(),
        steam_icon: None,
        apps: Vec::new(),
        budget: MAX_DESKTOP_FILES,
    };
    for data in &settings.data {
        let path = data.join("applications");
        if let Ok(directory) = Dir::open(&path) {
            scan.directory(&directory, &path, Path::new(""), MAX_APP_DEPTH);
        }
    }
    scan.apps
        .sort_by_cached_key(|entry| (entry.title.to_lowercase(), entry.id.clone()));
    (scan.apps, scan.steam_icon.unwrap_or_else(|| "steam".into()))
}

pub fn scan_apps() -> Vec<DesktopApp> {
    scan_desktop().0
}

/// The Steam entry supplies artwork only. It never becomes a launchable desktop record.
pub fn scan_desktop() -> (Vec<DesktopApp>, String) {
    scan(&Settings::environment())
}

pub fn launch_app(app: &DesktopApp, run_id: Uuid) -> Result<()> {
    launch_checked(app, run_id, None, |_| Ok(()))
}
fn launch_checked(
    app: &DesktopApp,
    run_id: Uuid,
    deadline: Option<std::time::Instant>,
    prepare: impl FnOnce(&mut Command) -> Result<()>,
) -> Result<()> {
    let current = scan_apps()
        .into_iter()
        .find(|current| current.id == app.id)
        .ok_or_else(|| anyhow!("application is no longer available"))?;
    ensure!(
        current.path == app.path,
        "application entry changed; refresh the application list"
    );
    let mut command = desktop_command(&current.path);
    for (name, _) in std::env::vars_os().filter(|(name, _)| is_wdeck_variable(name)) {
        command.env_remove(name);
    }
    prepare(&mut command)?;
    ensure!(
        deadline.is_none_or(|d| std::time::Instant::now() < d),
        "desktop launch deadline expired"
    );
    let status = command
        .env("WDECK_APP_RUN_ID", run_id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| anyhow!("cannot start the desktop application launcher"))?;
    ensure!(status.success(), "desktop application launcher failed");
    Ok(())
}

fn desktop_command(path: &Path) -> Command {
    let mut command = Command::new("/usr/bin/gio");
    command.arg("launch").arg(path);
    command
}

fn is_wdeck_variable(name: &OsStr) -> bool {
    name.as_bytes().starts_with(b"WDECK_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn precedence_localization_visibility_and_steam_exclusion() {
        let temporary = tempfile::tempdir().unwrap();
        let user = temporary.path().join("user");
        let system = temporary.path().join("system");
        fs::create_dir_all(user.join("applications")).unwrap();
        fs::create_dir_all(system.join("applications/nested")).unwrap();
        fs::create_dir_all(system.join("icons/hicolor/64x64/apps")).unwrap();
        let settings = Settings {
            data: vec![user.clone(), system.clone()],
            desktops: vec!["wDeck".into()],
            languages: locale_candidates("ja_JP.UTF-8"),
            executable_path: vec!["/usr/bin".into()],
        };
        let write = |root: &Path, name: &str, value: &str| {
            fs::write(
                root.join("applications").join(name),
                format!("[Desktop Entry]\n{value}\n"),
            )
            .unwrap();
        };
        let app = "Type=Application\nName=System Test\nExec=/usr/bin/true";
        write(&system, "masked.desktop", app);
        write(&user, "masked.desktop", "Hidden=true");
        write(&system, "override.desktop", app);
        write(&user, "override.desktop", "Type=Application\nName=User Test\nName[ja]=日本語\nComment=User\\sdescription\nExec=/usr/bin/true\nIcon=test");
        write(
            &system,
            "nested/app.desktop",
            "Type=Application\nName=Nested\nExec=/usr/bin/true\nOnlyShowIn=wDeck;",
        );
        write(
            &system,
            "other.desktop",
            "Type=Application\nName=Other Desktop\nExec=/usr/bin/true\nOnlyShowIn=GNOME;",
        );
        write(
            &system,
            "hidden.desktop",
            "Type=Application\nName=Hidden\nNoDisplay=true\nExec=/usr/bin/true",
        );
        write(
            &system,
            "game.desktop",
            "Type=Application\nName=Steam game\nExec=steam steam://rungameid/12345",
        );
        write(
            &system,
            "armada-steam-alias.desktop",
            "Type=Application\nName=Steam wrapper\nExec=/usr/libexec/armada/launch-steam --desktop",
        );
        write(
            &system,
            "steam-client.desktop",
            "Type=Application\nName=Steam plain\nExec=/usr/bin/steam %U",
        );
        write(&system, "com.valvesoftware.Steam.desktop", "Type=Application\nName=Steam flatpak\nExec=/usr/bin/flatpak run com.valvesoftware.Steam");
        write(
            &system,
            "launcher.desktop",
            "Type=Application\nName=Steam option\nExec=wrapper -applaunch 12",
        );
        write(
            &system,
            "session.desktop",
            "Type=Application\nName=Session change\nExec=/usr/bin/steamos-session-select desktop",
        );
        write(
            &system,
            "wdeck-session.desktop",
            "Type=Application\nName=wDeck\nExec=/fixture/enter --desktop",
        );
        write(
            &system,
            "update.desktop",
            "Type=Application\nName=System update\nExec=pkexec /usr/bin/bootc upgrade",
        );
        fs::write(system.join("icons/hicolor/64x64/apps/test.png"), []).unwrap();
        symlink(
            system.join("applications/override.desktop"),
            user.join("applications/export.desktop"),
        )
        .unwrap();
        write(
            &system,
            "steam.desktop",
            "Type=Application\nName=Steam\nExec=/usr/bin/steam %U\nIcon=system",
        );
        write(
            &user,
            "steam.desktop",
            "Type=Application\nName=Steam\nExec=/usr/bin/launch-steam --desktop\nIcon=proxy",
        );
        let (apps, icon) = scan(&settings);
        assert_eq!(icon, "proxy");
        write(
            &user,
            "steam.desktop",
            "Type=Application\nName=Steam\nExec=steam steam://rungameid/10\nIcon=game",
        );
        assert_eq!(scan(&settings).1, "steam");
        write(
            &user,
            "steam.desktop",
            "Type=Application\nName=Steam\nExec=steam -applaunch 15\nIcon=game",
        );
        write(&system,"com.valvesoftware.Steam.desktop","Type=Application\nName=Steam\nExec=/usr/bin/flatpak run com.valvesoftware.Steam\nIcon=client");
        assert_eq!(scan(&settings).1, "client");
        assert_eq!(apps.len(), 2);
        assert!(apps.iter().any(|app| app.id == "nested-app.desktop"));
        let app = apps
            .iter()
            .find(|app| app.id == "override.desktop")
            .unwrap();
        assert_eq!(app.title, "日本語");
        assert_eq!(app.comment, "User description");
        assert_eq!(app.icon, "test");
        assert!(app.path.starts_with(&user));
    }

    #[test]
    fn desktop_targets_are_appended_after_the_desktop_file() {
        let mut cmd = desktop_command(Path::new("/tmp/test.desktop"));
        assert!(cmd.get_args().eq(["launch", "/tmp/test.desktop"]));
        cmd.arg("https://example.invalid/addon.xpi");
        assert!(cmd.get_args().eq([
            "launch",
            "/tmp/test.desktop",
            "https://example.invalid/addon.xpi"
        ]));
    }

    #[test]
    fn launcher_clears_inherited_run_markers_without_matching_unrelated_environment() {
        assert!(is_wdeck_variable(OsStr::new("WDECK_GAME_RUN_ID")));
        assert!(is_wdeck_variable(OsStr::new("WDECK_APP_RUN_ID")));
        assert!(is_wdeck_variable(OsStr::new("WDECK_INTERNAL")));
        assert!(!is_wdeck_variable(OsStr::new("XAUTHORITY")));
        assert!(!is_wdeck_variable(OsStr::new("DISPLAY")));
    }
}
