//! Cold-start entry points shared by the managed desktop and Steam hooks.
use super::{recovery, reject, templates};
use crate::{PolicyRoute, Route, Scope, Settings, network, settings_path};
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
            let route = managed_route(Scope::Steam)?;
            let mut command = Command::new(templates::LAUNCHER);
            steam_command(&mut command, &route, args)?;
            Err(command.exec())
        }
        Some("login") if args.next().is_none() => {
            let route = managed_route(Scope::System)?;
            io::stdout()
                .lock()
                .write_all(templates::login_environment(&route)?.as_bytes())
        }
        Some("steam-env") if args.next().is_none() => {
            let route = managed_route(Scope::Steam)?;
            io::stdout()
                .lock()
                .write_all(templates::environment(&route, true)?.as_bytes())
        }
        Some("verify-v2-recovery") if args.next().is_none() => recovery::verify(&settings_path()?),
        Some("restore-v2") if args.next().is_none() => recovery::restore(&settings_path()?),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "代理入口参数无效",
        )),
    }
}

fn managed_route(scope: Scope) -> io::Result<Route> {
    let mut settings = Settings::load()?;
    let primary = if settings.managed(scope) && settings.needs_network(scope) {
        let primary = network::read(None)?.primary;
        settings = Settings::load()?;
        primary
    } else {
        network::Primary::Unknown
    };
    if !settings.managed(scope) {
        return Err(reject("当前配置未接管此代理入口，请核对受管文件"));
    }
    match settings.resolve_launch(scope, &primary)? {
        PolicyRoute::Apply(route) => Ok(route),
        PolicyRoute::Inherit => Err(reject("当前配置未接管此代理入口，请核对受管文件")),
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
