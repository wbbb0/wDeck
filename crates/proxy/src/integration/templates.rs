//! Generate literal, non-interpolated environment assignments. The only
//! shell code below is static. No profile names or externally sourced commands.
use super::{reject, CONFLICT, INVALID};
use crate::{Route, PROXY_KEYS};
use std::{io, path::Path};

pub(super) const LAUNCHER: &str = "/usr/libexec/armada/launch-steam";
pub(super) const DESKTOP: &str = "/usr/share/applications/steam.desktop";
pub(super) const SESSION: &str = "gamescope-session-plus/sessions.d/steam";
pub(super) const ENV: &str = "environment.d/zz-wdeck-proxy.conf";
pub(super) const PLASMA: &str = "plasma-workspace/env/zz-wdeck-proxy.sh";
pub(super) const ENTRY: &str = "applications/steam.desktop";
pub(super) const WRAPPER: &str = "wdeck/proxy/launch-steam";

fn literal(s: &str) -> io::Result<&str> {
    if s.bytes()
        .all(|c| c.is_ascii_alphanumeric() || b".-_:[],*/".contains(&c))
    {
        Ok(s)
    } else {
        Err(reject(INVALID))
    }
}

pub(super) fn absolute(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|s| {
            s.starts_with('/')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        })
        .ok_or_else(|| reject(INVALID))
}

// environment.d accepts assignments, not "unset". Empty assignments also
// prevent lower-priority files from becoming active again after opting out.
pub(super) fn environment(route: &Route, shell: bool) -> io::Result<String> {
    let mut result = String::new();
    let prefix = if shell { "export " } else { "" };
    for key in PROXY_KEYS {
        if let Some(endpoint) = route.endpoint() {
            result.push_str(&format!("{prefix}{key}='{}'\n", literal(endpoint.url())?));
        } else if shell {
            result.push_str(&format!("unset {key}\n"));
        } else {
            result.push_str(&format!("{key}=''\n"));
        }
    }
    for key in ["NO_PROXY", "no_proxy"] {
        result.push_str(&format!("{prefix}{key}='{}'\n", literal(route.no_proxy())?));
    }
    Ok(result)
}

pub(super) fn launcher(route: &Route) -> io::Result<String> {
    let mut s = environment(route, true)?;
    if let Some(authority) = route.bootstrap_proxy() {
        let server = literal(authority)?;
        // --desktop is interpreted by the Armada launcher itself. Do not move
        // it past any Steam flags, and do not interpolate desktop URI arguments.
        s.push_str(&format!(
            "if [ \"${{1-}}\" = --desktop ]; then\n  shift\n  exec {LAUNCHER} --desktop -bootstrapperproxy '{server}' \"$@\"\nfi\nexec {LAUNCHER} \"$@\" -bootstrapperproxy '{server}'\n"
        ));
    } else {
        s.push_str(&format!("exec {LAUNCHER} \"$@\"\n"));
    }
    Ok(s)
}

pub(super) fn gamescope(wrapper: &str, steam: &Route) -> io::Result<String> {
    // The vendor reads environment.d *after* the per-user Steam hook.
    // Redirect only the launcher token. The wrapper sets the final environment
    // after all login settings, keeping splash, switcheroo and client flags.
    let mut text = format!(
        "_wd_vendor='{LAUNCHER}'\n_wd_wrapper='{wrapper}'\nif [[ \" ${{CLIENTCMD-}} \" == *\" $_wd_vendor \"* ]]; then\n  CLIENTCMD=\"${{CLIENTCMD/\"$_wd_vendor\"/\"$_wd_wrapper\"}}\"\nelif [[ -z ${{CLIENTCMD-}} ]]; then\n"
    );
    // An existing command-line wrapper might source this file on its own.
    text.push_str(&environment(steam, true)?);
    text.push_str("fi\nunset _wd_vendor _wd_wrapper\n");
    Ok(text)
}

pub(super) fn proxy_key(key: &str) -> bool {
    PROXY_KEYS.contains(&key) || matches!(key, "NO_PROXY" | "no_proxy")
}

// Recognize literal writes in login snippets without running shell code.
// A single export can contain several assignments. Unset accepts bare or
// quoted variable names, optionally after flags such as "-v" or "--".
pub(super) fn edited_keys(line: &str) -> impl Iterator<Item = &str> {
    let mut names = false;
    line.split_ascii_whitespace()
        .take_while(|word| !word.starts_with('#'))
        .flat_map(|word| word.split([';', '|', '&', '(', ')']))
        .filter_map(move |word| {
            let word = word.trim_matches(['\'', '"']);
            if matches!(word, "unset" | "export" | "readonly") {
                names = true;
                return None;
            }
            if let Some((key, _)) = word.split_once('=') {
                return Some(key.trim_end_matches('+'));
            }
            names.then_some(word)
        })
}

fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
    line.split_once('=')
}

pub(super) fn legacy_exports(text: &str) -> bool {
    let mut found = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = assignment(line) else {
            return false;
        };
        if !proxy_key(key) || !line.starts_with("export ") {
            return false;
        }
        let value = value
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
            .unwrap_or(value);
        let alias = value.strip_prefix('$').map(|s| {
            s.strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or(s)
        });
        if !alias.is_some_and(proxy_key) && literal(value).is_err() {
            return false;
        }
        found = true;
    }
    found
}

pub(super) fn desktop(
    text: &str,
    wrapper: &str,
    home: &str,
    alias: Option<&str>,
) -> io::Result<String> {
    let local = format!("{home}/.local/bin/steam");
    let alternate = alias.map(|s| format!("{s}/.local/bin/steam"));
    let vendor = format!("{LAUNCHER} --desktop");
    let mut output = String::new();
    let mut entry = false;
    let mut count = 0;
    for line in text.lines() {
        let trim = line.trim_start();
        if trim.starts_with('[') {
            entry = trim.trim_end() == "[Desktop Entry]";
        }
        if let Some(cmd) = trim.strip_prefix("Exec=") {
            let tail = [vendor.as_str(), local.as_str(), "/usr/bin/steam", "steam"]
                .into_iter()
                .chain(alternate.as_deref())
                .find_map(|bin| {
                    cmd.strip_prefix(bin)
                        .filter(|s| s.is_empty() || s.starts_with(' '))
                })
                .ok_or_else(|| reject(CONFLICT))?;
            if tail.contains("-bootstrapperproxy") || tail.contains('\0') {
                return Err(reject(CONFLICT));
            }
            output.push_str(&format!("Exec={wrapper} --desktop{tail}"));
            count += usize::from(entry);
        } else {
            if trim.starts_with("DBusActivatable=true") || trim.starts_with("Exec ") {
                return Err(reject(CONFLICT));
            }
            output.push_str(line);
        }
        output.push('\n');
    }
    if count != 1 {
        return Err(reject(CONFLICT));
    }
    Ok(output)
}
