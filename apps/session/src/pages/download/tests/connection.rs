//! Exercise the native socket, page grants, and durable queue against a local origin.
use super::*;
use crate::downloads::firefox::bridge;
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
    fn hello(core: &mut Core, profile: Uuid, version: u32) -> Result<UnixStream> {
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
            &if version == 3 {
                json!({"type":"hello","version":version,"profile":profile})
            } else {
                json!({"type":"hello","version":version,"profile":profile,"epoch":Uuid::new_v4(),"downloads":true,"capture":true})
            },
        )?;
        forward(core)?;
        Ok(socket)
    }

    fn connect(core: &mut Core, profile: Uuid) -> Result<(Self, Value)> {
        let mut socket = BufReader::new(Self::hello(core, profile, 3)?);
        let welcome = receive(&mut socket)?;
        assert_eq!(welcome["type"], "welcome");
        assert_eq!(welcome["version"], 3);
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
fn frame_actor_firefox_refreshes_more_and_extension_on_connection_changes() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({"enabled":true}))?;
        let hidden = |core: &Core| {
            crate::db::preference::<bool>(&core.db, "firefox-downloads.hideInstallHint")
        };
        assert_ne!(hidden(core)?, Some(true));
        drop(Browser::hello(core, Uuid::new_v4(), 2)?);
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
        let (browser, _) = Browser::connect(core, Uuid::new_v4())?;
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
            .authorize(DOWNLOADS, revision, "check", "")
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
            let (browser, _) = Browser::connect(core, Uuid::new_v4())?;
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
        let (browser, _) = Browser::connect(core, Uuid::new_v4())?;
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

fn reserve(id: Uuid, lease: &Value, url: &str) -> Value {
    json!({"type":"reserve","request":id,"url":url,"original":"https://example.org/link",
    "origin":"https://example.org","name":FILE,"lease":lease,"expires":crate::db::now()+3500})
}
fn confirmation(kind: &str, id: Uuid, lease: &Value) -> Value {
    json!({"type":kind,"request":id,"lease":lease,"expires":crate::db::now()+3500})
}
fn reserve_ok(core: &mut Core, browser: &mut Browser, message: Value) -> Result<()> {
    browser.send(core, message)?;
    until(|| {
        core.poll_firefox()?;
        Ok((core.probe_capture_status().0 == 1).then_some(()))
    })?;
    let reply = browser.receive()?;
    assert_eq!(reply["type"], "reserved");
    assert_eq!(reply["ok"], true);
    Ok(())
}
fn receiver(core: &mut Core, profile: Uuid) -> Result<(Browser, Value)> {
    let (mut browser, mut config) = Browser::connect(core, profile)?;
    core.poll_firefox()?;
    if config["ready"] != true {
        config = browser.receive()?;
    }
    assert_eq!(config["ready"], true);
    assert_eq!(config.as_object().unwrap().len(), 4);
    Ok((browser, config["lease"].clone()))
}
#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_exit_or_abort_revokes_a_volatile_reservation() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({}))?;
        let profile = Uuid::new_v4();
        let (mut browser, lease) = receiver(core, profile)?;
        let url = "https://example.org/archive";
        for op in ["abort", "disconnect", "exit"] {
            let id = Uuid::new_v4();
            reserve_ok(core, &mut browser, reserve(id, &lease, url))?;
            assert!(handoff(core, id).is_err());
            assert!(core.browser_downloads.intents().is_empty());
            core.check_browser_handoffs()?;
            match op {
                "abort" => browser.send(core, confirmation("abort", id, &lease))?,
                "disconnect" => {
                    drop(browser);
                    forward(core)?;
                    browser = receiver(core, profile)?.0;
                }
                _ => {
                    core.freeze_downloads().map_err(anyhow::Error::msg)?;
                    core.pause_for_exit();
                    let withdrawn = browser.receive()?;
                    assert_eq!(withdrawn["ready"], false);
                    assert_ne!(withdrawn["lease"], lease);
                }
            }
            assert_eq!(core.probe_capture_status().0, 0);
            browser.send(core, confirmation("commit", id, &lease))?;
            assert_eq!(browser.receive()?["status"], "unknown");
            no_browser_task(core)?;
            assert!(handoff(core, id).is_err());
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_interrupted_commit_does_not_invent_a_receipt() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({}))?;
        let profile = Uuid::new_v4();
        let (mut browser, lease) = receiver(core, profile)?;
        let id = Uuid::new_v4();
        let url = "https://example.org/archive";
        reserve_ok(core, &mut browser, reserve(id, &lease, url))?;
        core.db.execute_batch("CREATE TEMP TRIGGER deny_details BEFORE INSERT ON firefox_handoff_details BEGIN SELECT RAISE(IGNORE); END")?;
        browser.send(core, confirmation("commit", id, &lease))?;
        drop(browser);
        forward(core)?;
        assert!(handoff(core, id).is_err());
        assert!(core.browser_downloads.intents().is_empty());
        core.db.execute_batch("DROP TRIGGER deny_details;
            CREATE TEMP TRIGGER deny_queue BEFORE INSERT ON downloads BEGIN SELECT RAISE(ABORT,'full'); END")?;
        let (mut browser, lease) = receiver(core, profile)?;
        browser.send(core, json!({"type":"query","request":id}))?;
        assert_eq!(browser.receive()?["status"], "unknown");
        let retry = Uuid::new_v4();
        reserve_ok(core, &mut browser, reserve(retry, &lease, url))?;
        browser.send(core, confirmation("commit", retry, &lease))?;
        assert_eq!(browser.receive()?["status"], "pending");
        assert_eq!(
            handoff(core, retry)?,
            ("pending".into(), Some(url.to_owned()))
        );
        assert_eq!(core.browser_downloads.intents()[0].name, FILE);
        core.check_browser_handoffs()?;
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_only_confirmed_intents_survive_reopening() -> Result<()> {
    connection_actor(|core| {
        let old = json!({"enabled":true, "show":true, "mode":2,"ask_location":true});
        setup(core, &old)?;
        let profile = Uuid::new_v4();
        let (mut browser, lease) = receiver(core, profile)?;
        let id = Uuid::new_v4();
        let url = "https://downloads.example.org/archive?dl=1";
        reserve_ok(core, &mut browser, reserve(id, &lease, url))?;
        assert!(handoff(core, id).is_err());
        browser.send(core, confirmation("commit", id, &lease))?;
        assert_eq!(browser.receive()?["status"], "pending");
        assert_eq!(
            handoff(core, id)?,
            ("pending".into(), Some(url.to_string()))
        );
        no_browser_task(core)?;
        let fresh = downloads::firefox::State::open(false, &core.paths, &core.db)?;
        let [intent] = fresh.intents() else {
            anyhow::bail!("expected one intent")
        };
        assert_eq!(intent.name, FILE);
        assert_eq!(intent.origin, "https://example.org");
        assert_eq!(intent.id, id);
        assert_eq!(
            crate::db::preference::<Value>(&core.db, "firefox-downloads")?,
            Some(old)
        );
        drop(browser);
        forward(core)?;
        let (mut other, other_lease) = receiver(core, Uuid::new_v4())?;
        other.send(core, json!({"type":"query","request":id}))?;
        assert_eq!(other.receive()?["status"], "unknown");
        other.send(core, reserve(id, &other_lease, url))?;
        assert_eq!(other.receive()?["ok"], false);
        drop(other);
        forward(core)?;
        let (mut browser, _) = receiver(core, profile)?;
        browser.send(core, json!({"type":"query","request":id}))?;
        assert_eq!(browser.receive()?["status"], "pending");
        core.check_browser_handoffs()?;
        core.db.execute(
            "UPDATE firefox_handoffs SET result='rejected',url=NULL WHERE id=?1",
            [id.to_string()],
        )?;
        assert!(core.check_browser_handoffs().is_err());
        assert_eq!(
            core.db
                .query_row("SELECT count(*) FROM firefox_handoff_details", [], |r| {
                    r.get::<_, i64>(0)
                })?,
            0
        );
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_rejects_invalid_or_expired_candidates() -> Result<()> {
    connection_actor(|core| {
        setup(core, &json!({}))?;
        let (mut browser, lease) = receiver(core, Uuid::new_v4())?;
        for (field, bad) in [
            ("origin", json!("https://example.org/a")),
            ("url", json!("https://example.org/?token=foo")),
            ("original", json!("https://example.org/?sign=abc")),
            ("name", json!("../file")),
            ("expires", json!(crate::db::now() - 1)),
        ] {
            let id = Uuid::new_v4();
            let mut msg = reserve(id, &lease, "https://example.org/file.zip");
            msg[field] = bad;
            browser.send(core, msg)?;
            assert_eq!(browser.receive()?["ok"], false);
            assert!(handoff(core, id).is_err());
        }
        assert!(core.browser_downloads.intents().is_empty());
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home and the HTTP transfer worker"]
fn frame_actor_firefox_socket_reserve_commit_and_query_publish_once() -> Result<()> {
    connection_actor(|core| {
        let server = TcpListener::bind("127.0.0.1:0")?;
        server.set_nonblocking(true)?;
        let url = format!("http://{}/download", server.local_addr()?);
        setup(core, &json!({}))?;
        let profile = Uuid::new_v4();
        let (mut browser, lease) = receiver(core, profile)?;
        let id = Uuid::new_v4();
        reserve_ok(core, &mut browser, reserve(id, &lease, &url))?;
        let other = Uuid::new_v4();
        browser.send(core, reserve(other, &lease, &url))?;
        let denied = browser.receive()?;
        assert_eq!(denied["request"], json!(other));
        assert_eq!(denied["ok"], false);
        assert!(core.browser_downloads.intents().is_empty());
        no_browser_task(core)?;
        assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        browser.send(core, confirmation("commit", id, &json!(Uuid::new_v4())))?;
        assert_eq!(browser.receive()?["status"], "unknown");
        assert!(handoff(core, id).is_err());
        browser.send(core, confirmation("commit", id, &lease))?;
        assert_eq!(core.downloads.tasks.len(), 1);
        let task = core.downloads.tasks[0].id();
        let record = &core.downloads.tasks[0].record;
        assert!(!record.replay && record.direct);
        assert_eq!(record.initiator.as_deref(), Some("https://example.org"));
        assert_eq!(record.site, "127.0.0.1");
        drop(browser);
        forward(core)?;
        let (mut browser, new_lease) = receiver(core, profile)?;
        browser.send(core, json!({"type":"query","request":id}))?;
        assert_eq!(browser.receive()?["status"], "queued");
        browser.send(core, confirmation("commit", id, &new_lease))?;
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
        assert!(headers.starts_with("GET /download HTTP/1.1\r\n"));
        assert!(!headers.to_ascii_lowercase().contains("range:"));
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
