//! Cold-start entry points shared by the managed desktop and Steam hooks.
use super::{recovery, reject, templates};
use crate::{network, settings_path, PolicyRoute, Route, Scope, Settings};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    os::unix::process::CommandExt,
    process::Command,
};

pub fn proxy_entry(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let action = args.next();
    match action.as_deref().and_then(OsStr::to_str) {
        Some("steam") => {
            let (settings, primary) = launch_inputs(Scope::Steam)?;
            let route = managed_route(&settings, &primary, Scope::Steam)?;
            let mut command = Command::new(templates::LAUNCHER);
            steam_command(&mut command, &route, args)?;
            Err(command.exec())
        }
        Some(command @ ("login" | "steam-env")) if args.next().is_none() => {
            let scope = if command == "login" {
                Scope::System
            } else {
                Scope::Steam
            };
            let (settings, primary) = launch_inputs(scope)?;
            let body = managed_environment(&settings, &primary, scope)?;
            io::stdout().lock().write_all(body.as_bytes())
        }
        Some("verify-v2-recovery") if args.next().is_none() => recovery::verify(&settings_path()?),
        Some("restore-v2") if args.next().is_none() => recovery::restore(&settings_path()?),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "代理入口参数无效",
        )),
    }
}

fn launch_inputs(scope: Scope) -> io::Result<(Settings, network::Primary)> {
    let mut settings = Settings::load()?;
    let primary = if settings.managed(scope) && settings.needs_network(scope) {
        let primary = network::for_login()
            .map(|s| s.primary)
            .unwrap_or(network::Primary::Unknown);
        settings = Settings::load()?;
        primary
    } else {
        network::Primary::Unknown
    };
    Ok((settings, primary))
}

fn managed_route(
    settings: &Settings,
    primary: &network::Primary,
    scope: Scope,
) -> io::Result<Route> {
    if !settings.managed(scope) {
        return Err(reject("当前配置未接管此代理入口，请核对受管文件"));
    }
    match settings.resolve_launch(scope, primary)? {
        PolicyRoute::Apply(route) => Ok(route),
        PolicyRoute::Inherit => Err(reject("当前配置未接管此代理入口，请核对受管文件")),
    }
}

fn managed_environment(
    settings: &Settings,
    primary: &network::Primary,
    scope: Scope,
) -> io::Result<String> {
    match managed_route(settings, primary, scope) {
        Ok(route) if scope == Scope::System => templates::login_environment(&route),
        Ok(route) => templates::environment(&route, true),
        Err(error)
            if settings.managed(scope)
                && settings.needs_network(scope)
                && !settings.bypass().iter().any(|item| item == "*") =>
        {
            // An environment-only hook must let the desktop start. Never
            // publish a stale address or an empty (direct) proxy on a
            // failed dynamic binding. Port zero cannot be a saved endpoint.
            eprintln!("wDeck: {error}");
            templates::login_variables("http://127.0.0.1:0", &settings.bypass().join(","))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn steam_command(
    command: &mut Command,
    route: &Route,
    args: impl Iterator<Item = OsString>,
) -> io::Result<()> {
    let mut args = args.peekable();
    let desktop = args.peek().is_some_and(|first| first == "--desktop");
    if desktop {
        command.arg(args.next().unwrap());
    }
    if desktop {
        if let Some(server) = route.bootstrap_proxy() {
            command.args(["-bootstrapperproxy", server]);
        }
    }
    for arg in args {
        let text = arg.as_encoded_bytes();
        if text == b"-bootstrapperproxy" || text.starts_with(b"-bootstrapperproxy=") {
            return Err(reject("外部 Steam 参数与受管代理冲突"));
        }
        command.arg(arg);
    }
    if !desktop {
        if let Some(server) = route.bootstrap_proxy() {
            command.args(["-bootstrapperproxy", server]);
        }
    }
    route.apply(command);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Host, NetworkKey, Target, PROXY_KEYS};

    #[test]
    fn missing_dynamic_address_neither_revives_an_old_proxy_nor_prevents_login() -> io::Result<()> {
        let network: network::Network = serde_json::from_value(serde_json::json!({
            "kind":"saved", "uuid":"de6a83f4-5b91-46c9-9ba0-94fd524bba9d",
            "name":"fixture", "type":"wired", "bus":"test", "owner":":1.4",
            "active":"/active", "path":"/test", "binding":"test",
            "local": {"interface":"lan","index":7, "addresses":["192.0.2.1"],
                      "neighbors":[],"gateway":null}
        }))?;
        let mut settings = Settings::default();
        let id = settings.put_target(None, "gateway", Target::new(Host::Gateway, 3128)?)?;
        settings.select_network(&NetworkKey::from(&network), Some(&id))?;
        settings.put_bypass(None, "internal.test")?;
        let primary = network::Primary::Known(network);
        assert!(managed_environment(&settings, &primary, Scope::System).is_err());
        settings.enable_integration();
        for scope in [Scope::System, Scope::Steam] {
            assert!(!managed_environment(&settings, &primary, scope)?.contains("127.0.0.1:0"));
            settings.set_enabled(scope, true)?;
            assert!(managed_route(&settings, &primary, scope).is_err());
            assert!(
                managed_environment(&settings, &network::Primary::Unknown, scope)?
                    .contains("127.0.0.1:0")
            );
            let env = managed_environment(&settings, &primary, scope)?;
            let mut cmd = Command::new("/usr/bin/bash");
            cmd.env_clear()
                .args(["-euc", &format!("{env}\n/usr/bin/env")]);
            for key in PROXY_KEYS {
                cmd.env(key, "http://old.test:8080");
            }
            let out = cmd.output()?;
            assert!(out.status.success());
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(!text.contains("old.test"));
            for key in PROXY_KEYS {
                assert!(text
                    .lines()
                    .any(|line| line == format!("{key}=http://127.0.0.1:0")));
            }
            assert!(text.contains("no_proxy=localhost,127.0.0.1,::1,internal.test"));
            let offline = managed_environment(&settings, &network::Primary::Offline, scope)?;
            assert!(!offline.contains("127.0.0.1:0"));
        }
        Ok(())
    }
}
