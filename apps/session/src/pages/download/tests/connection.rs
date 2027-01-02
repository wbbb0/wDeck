//! Exercise the native socket, page grants, and durable queue against a local origin.
use super::*;
use crate::downloads::firefox::{bridge, model::TaskState};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    process::Command,
    thread,
};

#[path = "connection/probe.rs"]
mod probe;

const WAIT: Duration = Duration::from_secs(8);
const FILE: &str = "captured.zip";
const BODY: &[u8] = b"PK\x03\x04\x00\xffFirefox capture fixture\r\n";

fn connection_actor(check: impl FnOnce(&mut Core) -> Result<()>) -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let home = tempfile::tempdir()?;
    if !crate::test_process::enter(|program| {
        let mut command = Command::new(program);
        command
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path());
        command
    })? {
        return Ok(());
    }
    download_actor(check)
}

fn until<T>(mut ready: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(result) = ready()? {
            return Ok(result);
        }
        ensure!(
            Instant::now() < deadline,
            "fixture did not reach its expected state"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn setup(core: &mut Core, preferences: &Value) -> Result<()> {
    ensure!(crate::db::save_preference(
        &core.db,
        "firefox-downloads",
        preferences
    )?);
    core.browser_downloads = downloads::firefox::State::open(true, &core.paths, &core.db)?;
    core.monitor.sequence = 0;
    core.poll_firefox()?;
    assert!(core.browser_downloads.status().busy);
    assert_eq!(
        bridge::registration(&core.paths.home)?,
        bridge::Registration::Missing
    );
    core.switching.gate_activation();
    core.monitor.sequence = 1;
    core.poll_firefox()?;
    assert!(core.browser_downloads.status().busy);
    assert_eq!(
        bridge::registration(&core.paths.home)?,
        bridge::Registration::Missing
    );
    core.switching = Default::default();
    until(|| {
        core.poll_firefox()?;
        Ok((!core.browser_downloads.status().busy).then_some(()))
    })?;
    assert_eq!(
        bridge::registration(&core.paths.home)?,
        bridge::Registration::Ready
    );
    core.open(Role::Home, Route::Downloads)?;
    present_actor(core, DOWNLOADS)?;
    Ok(())
}

fn forward(core: &mut Core) -> Result<()> {
    let event = core
        .browser_downloads
        .inbox
        .connections
        .recv_timeout(WAIT)?;
    core.firefox_event(Ok(event))
}

fn send(socket: &mut UnixStream, message: &Value) -> Result<()> {
    serde_json::to_writer(&mut *socket, message)?;
    socket.write_all(b"\n")?;
    Ok(())
}

fn receive(socket: &mut BufReader<UnixStream>) -> Result<Value> {
    let mut line = String::new();
    ensure!(socket.read_line(&mut line)? > 0, "Firefox socket closed");
    Ok(serde_json::from_str(&line)?)
}

struct Browser {
    socket: BufReader<UnixStream>,
    generation: Value,
}

impl Browser {
    fn hello(core: &mut Core, profile: Uuid, epoch: Uuid, version: u32) -> Result<UnixStream> {
        let mut socket = UnixStream::connect(
            core.paths
                .runtime
                .parent()
                .unwrap()
                .join("wdeck-downloads.sock"),
        )?;
        socket.set_read_timeout(Some(WAIT))?;
        socket.set_write_timeout(Some(WAIT))?;
        send(
            &mut socket,
            &json!({
                "type":"hello", "version":version, "profile":profile, "epoch":epoch,
                "downloads":true, "capture":true
            }),
        )?;
        forward(core)?;
        Ok(socket)
    }

    fn connect(core: &mut Core, profile: Uuid, epoch: Uuid) -> Result<(Self, Value)> {
        let mut socket = BufReader::new(Self::hello(core, profile, epoch, 2)?);
        let welcome = receive(&mut socket)?;
        assert_eq!(welcome["type"], "welcome");
        assert_eq!(welcome["version"], 2);
        let generation = welcome["generation"].clone();
        let _: Uuid = serde_json::from_value(generation.clone())?;
        let config = receive(&mut socket)?;
        assert_eq!(config["type"], "config");
        assert_eq!(config["generation"], generation);
        Ok((Self { socket, generation }, config))
    }

    fn send(&mut self, core: &mut Core, mut message: Value) -> Result<()> {
        message["generation"] = self.generation.clone();
        send(self.socket.get_mut(), &message)?;
        forward(core)
    }

    fn receive(&mut self) -> Result<Value> {
        receive(&mut self.socket)
    }
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_link_never_replaces_a_pending_rule() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({"enabled":true}))?;
        let _browser = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
        core.poll_firefox()?;
        press(core, Screen::List, "downloads.more", "")?;
        press(core, Screen::More, "browser", "")?;
        press(core, Screen::Browser, "rules", "")?;
        let url = "https://example.org/release.zip";
        press(core, Screen::Rules, "rule-url", url)?;
        let review = shown(core, Screen::ReviewRule).revision;
        let rejected = Uuid::new_v4();
        let now = browser_time();
        assert!(!core.receive_browser_link(rejected, now, BROWSER_URL));
        core.open_browser_offer(rejected)?;
        assert!(core.waiting.is_none());
        assert_eq!(shown(core, Screen::ReviewRule).revision, review);
        assert_eq!(core.pages.browser_rule_draft.as_deref(), Some(url));
        core.back(DOWNLOADS)?;
        shown(core, Screen::Rules);
        assert!(!core.receive_browser_link(rejected, now, BROWSER_URL));

        // Even a late draft under the same step must block a previously
        // offered or already approved URL.
        for approved in [false, true] {
            let id = Uuid::new_v4();
            assert!(core.receive_browser_link(id, browser_time(), BROWSER_URL));
            if approved {
                claim(core, id, false)?;
            }
            core.pages.browser_rule_draft = Some(url.into());
            if approved {
                present_actor(core, DOWNLOADS)?;
            } else {
                claim(core, id, false)?;
                assert!(core.waiting.is_none());
            }
            shown(core, Screen::Rules);
            assert_eq!(core.pages.browser_rule_draft.take().as_deref(), Some(url));
        }
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_install_prompt_requires_both_browser_and_source() -> Result<()> {
    connection_actor(|core| {
        let app = downloads::firefox::APP;
        core.apps.retain(|item| item.id != app);
        setup(core, &json!({}))?;
        let visible = |core: &Core| {
            shown(core, Screen::List)
                .field("downloads.more")
                .unwrap()
                .footer
                .unwrap()
                .show_hint
        };
        assert!(!visible(core));
        core.apps.push(wdeck_browse::DesktopApp {
            id: app.into(),
            title: "Firefox".into(),
            icon: String::new(),
            comment: String::new(),
            path: Default::default(),
        });
        core.render_page(DOWNLOADS)?;
        let published = core.browser_downloads.status().published;
        assert_eq!(visible(core), published);
        press(core, Screen::List, "downloads.more", "")?;
        let more = shown(core, Screen::More);
        assert_eq!(more.field("hide-install-hint").is_some(), published);
        if published {
            let revision = more.revision;
            press(core, Screen::More, "hide-install-hint", "")?;
            assert!(!visible(core));
            assert!(core
                .pages
                .authorize(DOWNLOADS, revision, "hide-install-hint", "")
                .is_none());
            assert_eq!(
                crate::db::preference::<bool>(&core.db, "firefox-downloads.hideInstallHint")?,
                Some(true)
            );
            press(core, Screen::List, "downloads.more", "")?;
            assert!(shown(core, Screen::More)
                .field("hide-install-hint")
                .is_none());
        }
        press(core, Screen::More, "browser", "")?;
        assert_eq!(
            shown(core, Screen::Browser).field("install").is_some(),
            published
        );
        core.back(DOWNLOADS)?;
        assert!(!visible(core));
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_can_revoke_capture_while_offline() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({"enabled":true, "mode":2}))?;
        press(core, Screen::List, "downloads.more", "")?;
        press(core, Screen::More, "browser", "")?;
        press(core, Screen::Browser, "stop-capture", "")?;
        assert_eq!(core.browser_downloads.status().mode, 0);
        let (_browser, config) = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
        assert_eq!(config["mode"], "off");
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_refreshes_more_and_extension_on_connection_changes() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({"enabled":true}))?;
        let hidden = |core: &Core| {
            crate::db::preference::<bool>(&core.db, "firefox-downloads.hideInstallHint")
        };
        assert_ne!(hidden(core)?, Some(true));
        drop(Browser::hello(core, Uuid::new_v4(), Uuid::new_v4(), 1)?);
        forward(core)?; // The rejected peer also reports its disconnect.
        assert_eq!(
            core.browser_downloads.status().state,
            downloads::firefox::model::State::Outdated
        );
        assert_ne!(hidden(core)?, Some(true));
        press(core, Screen::List, "downloads.more", "")?;
        let before = shown(core, Screen::More);
        assert_eq!(before.field("browser").unwrap().value, "未连接");
        let revision = before.revision;
        let (browser, _) = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
        until(|| {
            core.poll_firefox()?;
            Ok(
                (shown(core, Screen::More).field("browser").unwrap().value == "已连接")
                    .then_some(()),
            )
        })?;
        assert!(core
            .pages
            .authorize(DOWNLOADS, revision, "browser", "")
            .is_none());
        assert!(core
            .update_page(&crate::updater::Screen::Components)
            .field("component.firefox")
            .is_none());
        assert_eq!(hidden(core)?, Some(true));
        press(core, Screen::More, "browser", "")?;
        press(core, Screen::Browser, "rules", "")?;
        core.back(DOWNLOADS)?;
        let connected = shown(core, Screen::Browser);
        assert_eq!(connected.field("status").unwrap().value, "已连接");
        let revision = connected.revision;
        drop(browser);
        forward(core)?;
        until(|| {
            core.poll_firefox()?;
            Ok(
                (shown(core, Screen::Browser).field("status").unwrap().value == "未连接")
                    .then_some(()),
            )
        })?;
        assert!(core
            .pages
            .authorize(DOWNLOADS, revision, "rules", "")
            .is_none());
        assert_eq!(hidden(core)?, Some(true));
        assert!(shown(core, Screen::Browser).field("install").is_none());
        core.back(DOWNLOADS)?;
        shown(core, Screen::List);
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_disconnect_refreshes_the_uncommitted_downloads_page() -> Result<()> {
    use crate::focus::Phase;

    connection_actor(|core| {
        setup(core, &json!({"enabled":true}))?;
        let downloads = core.focus.current.clone().unwrap();
        press(core, Screen::List, "downloads.more", "")?;
        for (phase, screen, key) in [
            (Phase::Frame, Screen::More, "browser"),
            (Phase::Output, Screen::Browser, "status"),
            (Phase::Verify, Screen::Browser, "status"),
        ] {
            if screen == Screen::Browser
                && core.pages.view(DOWNLOADS) == Some(View::Download(Screen::More))
            {
                press(core, Screen::More, "browser", "")?;
            }
            core.go("home")?;
            present_actor(core, Role::Home)?;
            let (browser, _) = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
            let epoch = core.focus.request(downloads.clone());
            core.focus.phase = Phase::Present;
            core.present_management(DOWNLOADS, &downloads.base.task)?;
            let page = shown(core, screen);
            assert_eq!(page.field(key).unwrap().value, "已连接");
            let revision = page.revision;
            core.focus.phase = phase;
            drop(browser);
            forward(core)?;
            until(|| {
                core.poll_firefox()?;
                Ok((shown(core, screen).revision != revision).then_some(()))
            })?;
            assert_eq!(shown(core, screen).field(key).unwrap().value, "未连接");
            assert!(!core.accepts_page_reply(DOWNLOADS, epoch));
            core.focus.phase = Phase::Verify;
            core.focus.commit(core.focus.compositor).unwrap();
            assert!(core.focus.valid(epoch, DOWNLOADS));
            assert_eq!(shown(core, screen).field(key).unwrap().value, "未连接");
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_refresh_skips_cancelled_and_unbound_download_targets() -> Result<()> {
    use crate::focus::Phase;

    connection_actor(|core| {
        setup(core, &json!({"enabled":true}))?;
        press(core, Screen::List, "downloads.more", "")?;
        let downloads = core.focus.current.clone().unwrap();
        let revision = shown(core, Screen::More).revision;
        core.go("home")?;
        present_actor(core, Role::Home)?;
        let home = core.focus.current.clone().unwrap();
        let (browser, _) = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
        core.refresh_browser_downloads()?;
        assert_eq!(shown(core, Screen::More).revision, revision);

        let mut stale = downloads.clone();
        stale.base.task = format!("app:{}", Uuid::new_v4());
        core.focus.request(stale);
        core.focus.phase = Phase::Frame;
        core.refresh_browser_downloads()?;
        assert_eq!(shown(core, Screen::More).revision, revision);

        core.focus.request(downloads.clone());
        core.focus.phase = Phase::Present;
        core.present_management(DOWNLOADS, &downloads.base.task)?;
        let page = shown(core, Screen::More);
        assert_eq!(page.field("browser").unwrap().value, "已连接");
        let revision = page.revision;
        core.focus.phase = Phase::Verify;
        drop(browser);
        forward(core)?;
        core.focus.request(home);
        core.refresh_browser_downloads()?;
        assert_eq!(shown(core, Screen::More).revision, revision);
        assert!(!core.accepts_page_reply(DOWNLOADS, core.focus.epoch));
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_socket_snapshot_rejects_an_old_generation() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({"enabled":true,"show":true}))?;
        let profile = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (mut browser, config) = Browser::connect(core, profile, epoch)?;
        assert_eq!(config["show"], true);
        let grant = &config["grant"];
        let mut item = json!({
            "type":"item","seq":2,"grant":grant,"id":7,"started":42,
            "name":"browser-file.zip","received":3,"total":12,"state":"active",
            "resumable":true,"exists":false,"private":false
        });
        browser.send(
            core,
            json!({"type":"begin","seq":1,"grant":grant,"overflow":false}),
        )?;
        browser.send(core, item.clone())?;
        browser.send(
            core,
            json!({"type":"end","seq":3,"grant":grant,"overflow":false}),
        )?;
        let id = core.browser_downloads.tasks()[0].id;
        let key = format!("firefox.{id}");
        until(|| {
            core.poll_firefox()?;
            Ok(shown(core, Screen::List).field(&key).map(|row| {
                assert_eq!(row.label, "browser-file.zip");
                assert!(row.detail.contains("Firefox"));
            }))
        })?;
        no_browser_task(core)?;

        let previous = browser.generation.clone();
        drop(browser);
        forward(core)?;
        let (mut next, config) = Browser::connect(core, profile, epoch)?;
        assert_ne!(next.generation, previous);
        assert_eq!(&config["grant"], grant);
        next.send(
            core,
            json!({"type":"begin","seq":1,"grant":grant,"overflow":false}),
        )?;
        // Simulate a payload retained by the helper from the previous connection.
        item["generation"] = previous;
        item["name"] = json!("old-generation.zip");
        send(next.socket.get_mut(), &item)?;
        forward(core)?;
        assert_eq!(next.socket.read_line(&mut String::new())?, 0);
        let row = &core.browser_downloads.tasks()[0];
        assert_eq!(row.id, id);
        assert_eq!(row.name, "browser-file.zip");
        assert_eq!(row.state, TaskState::Running);
        assert!(row.offline);
        forward(core)?; // The transport reports closure after the rejected frame.
        let (mut again, _) = Browser::connect(core, profile, epoch)?;
        again.send(
            core,
            json!({"type":"begin","seq":1,"grant":grant,"overflow":true}),
        )?;
        again.send(
            core,
            json!({"type":"end","seq":2,"grant":grant,"overflow":true,"reconciled":true}),
        )?;
        assert!(core.browser_downloads.tasks().is_empty());
        assert!(core.browser_downloads.overflow());
        no_browser_task(core)
    })
}

fn pump_download(core: &mut Core) -> Result<()> {
    if let Ok(report) = core.downloads.io.try_recv() {
        core.download_io(report)?;
    }
    if let Ok(event) = core.downloads.events.try_recv() {
        core.download_event(event)?;
    }
    Ok(())
}

fn accept_get(core: &mut Core, server: &TcpListener) -> Result<TcpStream> {
    until(|| {
        pump_download(core)?;
        let first = &core.downloads.tasks[0];
        ensure!(first.record.problem.is_none(), "{}", first.status());
        match server.accept() {
            Ok((socket, _)) => Ok(Some(socket)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    })
}

fn handoff(core: &Core, id: Uuid) -> Result<(String, Option<String>)> {
    Ok(core.db.query_row(
        "SELECT result,url FROM firefox_handoffs WHERE id=?1",
        [id.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_exit_invalidates_the_lease_but_keeps_the_intent() -> Result<()> {
    connection_actor(|core| {
        let server = TcpListener::bind("127.0.0.1:0")?;
        server.set_nonblocking(true)?;
        let origin = format!("http://{}", server.local_addr()?);
        let url = format!("{origin}/{FILE}");
        setup(
            core,
            &json!({"enabled":true, "mode":2, "rules":[
                {"id":Uuid::new_v4(),"url":url,"origin":origin,"enabled":true}
            ]}),
        )?;
        let (mut browser, mut config) = Browser::connect(core, Uuid::new_v4(), Uuid::new_v4())?;
        core.poll_firefox()?;
        if config["ready"] != true {
            config = browser.receive()?;
        }
        let id = Uuid::new_v4();
        browser.send(
            core,
            json!({"type":"reserve","request":id,"url":url,"origin":origin,
            "lease":config["lease"],"expires":crate::db::now()+3500}),
        )?;
        until(|| {
            core.poll_firefox()?;
            Ok((core.browser_downloads.intents().len() == 1).then_some(()))
        })?;
        assert_eq!(browser.receive()?["ok"], true);
        let review = core.download_review();
        let mut page = Page::default();
        review.append(&mut page, true);
        assert!(page
            .field("exit.firefox")
            .unwrap()
            .detail
            .contains("重新连接"));
        assert!(page.field("exit.pending").is_some());
        core.freeze_downloads().map_err(anyhow::Error::msg)?;
        core.pause_for_exit();
        let withdrawn = browser.receive()?;
        assert_eq!(withdrawn["ready"], false);
        assert_ne!(config["lease"], withdrawn["lease"]);
        browser.send(
            core,
            json!({"type":"commit","request":id,"lease":config["lease"],
            "expires":crate::db::now()+3500}),
        )?;
        assert_eq!(browser.receive()?["status"], "pending");
        assert_eq!(handoff(core, id)?, ("pending".into(), Some(url.clone())));
        assert!(core.downloads.tasks.is_empty() && core.downloads.drained());
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        core.db.execute(
            "UPDATE firefox_handoffs SET result='queued' WHERE id=?1",
            [id.to_string()],
        )?;
        assert!(core.check_browser_handoffs().is_err());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home and the HTTP transfer worker"]
fn frame_actor_firefox_socket_reserve_commit_and_query_publish_once() -> Result<()> {
    connection_actor(|core| {
        let server = TcpListener::bind("127.0.0.1:0")?;
        server.set_nonblocking(true)?;
        let origin = format!("http://{}", server.local_addr()?);
        let url = format!("{origin}/{FILE}");
        setup(
            core,
            &json!({
                "enabled":true,"mode":2,
                "rules":[{"id":Uuid::new_v4(),"url":url,"origin":origin,"enabled":true}]
            }),
        )?;
        let profile = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (mut browser, mut config) = Browser::connect(core, profile, epoch)?;
        core.poll_firefox()?;
        if config["ready"] != true {
            config = browser.receive()?;
        }
        assert_eq!(config["type"], "config");
        assert_eq!(config["mode"], "auto");
        assert_eq!(config["ready"], true);
        assert_eq!(config["rules"], json!([url]));
        let lease: Uuid = serde_json::from_value(config["lease"].clone())?;
        assert!(!lease.is_nil());
        let id = Uuid::new_v4();
        let reserve = |request: Uuid| {
            json!({
                "type":"reserve","request":request,"url":url,"origin":origin,
                "lease":lease,"expires":crate::db::now()+3500
            })
        };
        browser.send(core, reserve(id))?;
        until(|| {
            core.poll_firefox()?;
            Ok(core
                .browser_downloads
                .intents()
                .iter()
                .any(|intent| intent.id == id)
                .then_some(()))
        })?;
        assert_eq!(browser.receive()?["ok"], true);
        let other = Uuid::new_v4();
        browser.send(core, reserve(other))?;
        let denied = browser.receive()?;
        assert_eq!(denied["request"], json!(other));
        assert_eq!(denied["ok"], false);
        core.refresh_browser_downloads()?;
        assert!(shown(core, Screen::List)
            .field(&format!("intent.{id}"))
            .is_some());
        no_browser_task(core)?;
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

        let commit = |lease: &Value| {
            json!({
                "type":"commit","request":id,"lease":lease,"expires":crate::db::now()+3500
            })
        };
        browser.send(core, commit(&json!(Uuid::new_v4())))?;
        assert_eq!(browser.receive()?["status"], "pending");
        assert_eq!(handoff(core, id)?, ("pending".into(), Some(url.clone())));
        no_browser_task(core)?;
        browser.send(core, commit(&config["lease"]))?;
        // Lose the commit reply after Core has handled the request.
        assert_eq!(core.downloads.tasks.len(), 1);
        let task = core.downloads.tasks[0].id();
        drop(browser);
        forward(core)?;
        let (mut browser, config) = Browser::connect(core, profile, epoch)?;
        browser.send(core, json!({"type":"query","request":id}))?;
        assert_eq!(browser.receive()?["status"], "queued");
        browser.send(core, commit(&config["lease"]))?;
        assert_eq!(browser.receive()?["status"], "queued");
        assert_eq!(core.downloads.tasks.len(), 1);
        assert!(core.browser_downloads.intents().is_empty());

        let mut socket = accept_get(core, &server)?;
        socket.set_read_timeout(Some(WAIT))?;
        socket.set_write_timeout(Some(WAIT))?;
        let mut headers = String::new();
        let mut reader = BufReader::new(&mut socket);
        while !headers.ends_with("\r\n\r\n") {
            ensure!(
                reader.read_line(&mut headers)? > 0,
                "incomplete HTTP request"
            );
        }
        assert!(headers.starts_with(&format!("GET /{FILE} HTTP/1.1\r\n")));
        assert!(headers
            .to_ascii_lowercase()
            .contains("range: bytes=0-0\r\n"));
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            BODY.len()
        )?;
        socket.write_all(BODY)?;
        drop(socket);
        until(|| {
            pump_download(core)?;
            let task = core.downloads.get(task).context("download missing")?;
            ensure!(task.record.problem.is_none(), "{}", task.status());
            Ok(task.done().then_some(()))
        })?;
        assert_eq!(fs::read(core.paths.home.join(FILE))?, BODY);
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        let count: i64 = core
            .db
            .query_row("SELECT count(*) FROM downloads", [], |r| r.get(0))?;
        assert_eq!(count, 1);
        assert_eq!(handoff(core, id)?, ("queued".into(), None));
        Ok(())
    })
}
