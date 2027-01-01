//! A self-contained keyboard/touch tour of Home. Never create a Core, open
//! Paths, start a hardware worker or dispatch commands to the real library.
use anyhow::{ensure, Context, Result};
use std::{
    env,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command as Process, Stdio},
    thread,
    time::{Duration, Instant},
};
use wdeck_protocol::{
    receive, send, Command, Event, Frame, FrameTarget, Game, Request, Role, Route, Status,
    EVENT_LIMIT, REQUEST_LIMIT,
};

const HINT: &str = "窗口预览 · 方向键浏览，返回主页后按 Esc 退出";

fn examples() -> Vec<Game> {
    [
        "山间小径",
        "落日航线",
        "月光电台",
        "星图",
        "风的来信",
        "小小车站",
        "静水",
        "春日",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, name)| Game {
        id: format!("sample-{i}"),
        name: name.into(),
        developer: "示例游戏 · 不会启动".into(),
        favorite: i % 3 == 0,
        last_played: 100 - i as i64,
        available: true,
        ..Default::default()
    })
    .collect()
}

fn serve(channel: &UnixStream) -> Result<()> {
    let reply = |event: Event| send(channel, &event, EVENT_LIMIT);
    channel.set_read_timeout(Some(Duration::from_secs(12)))?;
    channel.set_write_timeout(Some(Duration::from_secs(3)))?;
    reply(Event::Hello {
        role: Role::Home,
        theme: Default::default(),
        status: Status {
            clock: "窗口预览".into(),
            ..Default::default()
        },
    })?;
    let online: Request = receive(channel, REQUEST_LIMIT)?;
    let Command::Online { window } = online.command else {
        anyhow::bail!("主页启动失败")
    };
    ensure!(
        window != 0 && online.generation == 0 && online.seq == 1,
        "主页启动失败"
    );
    let target = FrameTarget {
        generation: 1,
        window,
        task: Role::Home.task().into(),
        sidebar: false,
    };
    reply(Event::PrepareFrame(target.clone()))?;
    let prepared: Request = receive(channel, REQUEST_LIMIT)?;
    ensure!(
        prepared.seq == 2 && matches!(prepared.command, Command::FramePrepared(t) if t == target),
        "主页准备失败"
    );
    reply(Event::Library {
        games: examples(),
        icons: Default::default(),
        apps: vec![],
        blurred_apps: vec![],
    })?;
    reply(Event::Activation {
        generation: 1,
        active: true,
        visible: true,
        sidebar: false,
        task: Role::Home.task().into(),
    })?;
    let frame = Frame { target, content: 0 };
    reply(Event::PresentFrame(frame.clone()))?;
    let ready: Request = receive(channel, REQUEST_LIMIT)?;
    ensure!(
        ready.generation == 1
            && ready.seq == 3
            && matches!(ready.command, Command::FrameReady(f) if f == frame),
        "主页首帧失败"
    );
    reply(Event::CommitFrame(frame))?;
    reply(Event::Message(HINT.into()))?;
    channel.set_read_timeout(None)?;
    let mut seq = 3;
    while let Ok(request) = receive::<_, Request>(channel, REQUEST_LIMIT) {
        seq += 1;
        ensure!(
            request.seq == seq && request.generation == 1,
            "预览连接已失效"
        );
        match request.command {
            Command::Open(Route::Power) | Command::Back | Command::Exit => {
                reply(Event::Exit)?;
                break;
            }
            Command::Open(_)
            | Command::Game { .. }
            | Command::LaunchApplication { .. }
            | Command::ShowInFrequent { .. }
            | Command::Refresh
            | Command::PreviewBlur { .. } => {
                reply(Event::Message(
                    "预览中不会执行此操作 · 按 Esc 返回或退出".into(),
                ))?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let program = env::current_exe()?;
    let dir = program.parent().context("缺少程序目录")?;
    let (channel, peer) = UnixStream::pair()?;
    let mut child = Process::new(dir.join(Role::Home.program()))
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .env("WDECK_PIPE", "stdin")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("GAMESCOPE_WAYLAND_DISPLAY")
        .env_remove("WDECK_MANAGED")
        .env_remove("WDECK_LOGO_DIR")
        .spawn()?;
    let result = serve(&channel);
    drop(channel);
    let until = Instant::now() + Duration::from_secs(3);
    while child.try_wait()?.is_none() && Instant::now() < until {
        thread::sleep(Duration::from_millis(20));
    }
    if child.try_wait()?.is_none() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "预览意外结束");
    Ok(())
}
