use super::{
    bridge,
    capture::Capture,
    model::{self, Action, Settings, Status},
    native::List,
    now_ns,
    wire::{Connection, Pending},
    Inbox, State, APP, SECOND,
};
use crate::{
    db,
    pages::{self, View},
    Core, Role,
};
use anyhow::{ensure, Result};
use crossbeam_channel::Receiver;
use std::{collections::HashMap, path::PathBuf, time::Instant};
use uuid::Uuid;

const PREF: &str = "firefox-downloads";
// Keep this independent of the sharing preferences, including writes by older releases.
const HIDE_HINT: &str = "firefox-downloads.hideInstallHint";
const TASK: &str = "app:org.mozilla.firefox.desktop";
#[derive(Clone, Copy)]
enum RegistrationAction {
    Repair,
    Refresh,
    Check,
}
struct Outcome {
    registration: Result<bridge::Registration>,
    listener: Option<Inbox>,
}

#[derive(Default)]
pub(super) struct Service {
    pub settings: Settings,
    pub peers: HashMap<Uuid, Connection>,
    pub epochs: HashMap<Uuid, Uuid>,
    pub list: List,
    pub commands: HashMap<Uuid, Pending>,
    pub capture: Capture,
    pub generation: u64,
    pub mismatch: bool,
    pub dirty: bool,
    pub selected: Option<super::selection::Selection>,
    pub visible: bool,
    pub ready: bool,
    pub lease: Uuid,
    pub entry: Option<u64>,
    pub summary: Option<String>,

    pub repaint: u64,
    refresh_after_activation: bool,
    firefox_open: bool,
    hide_install_hint: bool,
    registration: Option<bridge::Registration>,
    registering: Option<Receiver<Outcome>>,
    error: Option<&'static str>,
}
impl Service {
    pub fn enabled(&self) -> bool {
        self.error.is_none() && matches!(self.registration, Some(bridge::Registration::Ready))
    }
    fn live(&self) -> impl Iterator<Item = &Connection> {
        self.peers.values().filter(|c| c.peer.is_open())
    }
    fn connected(&self) -> bool {
        self.enabled() && self.live().next().is_some()
    }
    pub(super) fn manual_offer_allowed(&self) -> bool {
        // On an old manual opt-out, require the current extension to reconnect
        // before accepting even an explicit menu offer. This grants no sharing.
        self.settings.enabled != Some(false) || self.connected()
    }
    pub(super) fn hide_hint(&mut self, db: &rusqlite::Connection) -> Result<()> {
        if !self.hide_install_hint {
            ensure!(db::save_preference(db, HIDE_HINT, &true)?);
            self.hide_install_hint = true;
            self.dirty = true;
        }
        Ok(())
    }
    fn load_settings(&mut self, db: &rusqlite::Connection) -> Result<()> {
        self.settings = db::preference(db, PREF)?.unwrap_or_default();
        // A pre-migration registration wasn't an opt-in to sharing. Never
        // revive dormant grants or rules when the host becomes available.
        let p = &mut self.settings;
        let shared =
            p.show || p.mode != 0 || p.ask_location || !p.rules.is_empty() || !p.hidden.is_empty();
        if p.enabled != Some(true) && shared {
            *p = Settings {
                enabled: p.enabled,
                ..Settings::default()
            };
        }
        self.hide_install_hint = db::preference(db, HIDE_HINT)?.unwrap_or(false);
        // Only options that required a live, capable peer, or a durable
        // browser handoff, prove the old installation actually connected.
        if !self.hide_install_hint
            && (shared && p.enabled == Some(true)
                || db.query_row("SELECT EXISTS(SELECT 1 FROM firefox_handoffs)", [], |r| {
                    r.get::<_, bool>(0)
                })?)
        {
            // Do not fail a session start if storage is temporarily read-only.
            let _ = self.hide_hint(db);
        }
        Ok(())
    }
    pub(super) fn save(&mut self, db: &rusqlite::Connection, next: Settings) -> Result<()> {
        ensure!(
            db::save_preference(db, PREF, &next)?,
            "无法保存 Firefox 扩展设置"
        );
        if self.settings.grant != next.grant {
            self.list = List::default();
            self.commands.clear();
            for c in self.peers.values_mut() {
                c.snapshot = Default::default();
            }
        }
        self.capture.invalidate();
        self.lease = Uuid::new_v4();
        self.settings = next;
        self.dirty = true;
        self.broadcast();
        Ok(())
    }
    pub(super) fn stop(&mut self) {
        for (_, c) in self.peers.drain() {
            c.peer.close();
        }
        self.commands.clear();
        self.list = List::default();
        self.epochs.clear();
        self.capture.invalidate();
        self.mismatch = false;
        self.dirty = true;
    }
}

impl State {
    pub(crate) fn open(
        managed: bool,
        paths: &db::Paths,
        db: &rusqlite::Connection,
    ) -> Result<Self> {
        let mut s = Self::new(managed, &paths.runtime);
        s.service.lease = Uuid::new_v4();
        s.service.load_settings(db)?;
        s.service.capture = Capture::load(db)?;
        s.service.refresh_after_activation = s.listener_dir.is_some();
        Ok(s)
    }
    fn register(&mut self, home: PathBuf, action: RegistrationAction) -> Result<()> {
        ensure!(self.service.registering.is_none());
        ensure!(self.listener_dir.is_some() || matches!(action, RegistrationAction::Check));
        let restart = self
            .listener_dir
            .as_ref()
            .filter(|_| !self.inbox.listening())
            .cloned();
        if restart.is_some() {
            // A terminated worker may still own the socket lock until its
            // disconnect event is processed. Retire that generation first.
            self.listener_lost();
        }
        let install = match action {
            RegistrationAction::Refresh => true,
            RegistrationAction::Repair => matches!(
                self.service.registration,
                Some(bridge::Registration::Missing | bridge::Registration::Outdated)
            ),
            RegistrationAction::Check => false,
        };
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("browser-setup".into())
            .spawn(move || {
                let registration = (|| {
                    if install {
                        bridge::install(&home)?;
                    }
                    bridge::registration(&home)
                })();
                let listener = restart.and_then(|dir| Inbox::listen(&dir).ok());
                let _ = tx.send(Outcome {
                    registration,
                    listener,
                });
            })?;
        self.service.registering = Some(rx);
        self.service.dirty = true;
        Ok(())
    }
    fn poll_registration(&mut self) {
        let s = &mut self.service;
        let Some(rx) = &s.registering else { return };
        let result = match rx.try_recv() {
            Ok(outcome) => {
                if let Some(inbox) = outcome.listener {
                    self.inbox = inbox;
                }
                outcome.registration
            }
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(_) => Err(anyhow::anyhow!("setup stopped")),
        };
        s.registering = None;
        s.dirty = true;
        let Ok(status) = result else {
            s.registration = None;
            s.error = Some("无法核实本机通信组件或存在同名文件，请检查用户目录");
            s.stop();
            return;
        };
        s.registration = Some(status);
        s.error = None;
        if !s.enabled() {
            s.stop();
        }
    }
    pub(crate) fn exit_busy(&self) -> bool {
        let service = &self.service;
        service.registering.is_some()
            || service.refresh_after_activation
            || service.selected.is_some()
            || !service.commands.is_empty()
    }
    pub(crate) fn overflow(&self) -> bool {
        self.service.list.overflow || self.service.peers.values().any(|c| c.snapshot.overflow)
    }
    pub(crate) fn tasks(&self) -> &[model::Task] {
        &self.service.list.rows
    }
    pub(crate) fn rules(&self) -> &[model::Rule] {
        &self.service.settings.rules
    }
    pub(crate) fn intents(&self) -> &[model::Intent] {
        &self.service.capture.intents
    }
    pub(crate) fn status(&self) -> Status<'static> {
        use model::State::*;
        let s = &self.service;
        let p = &s.settings;
        let busy = s.refresh_after_activation || s.registering.is_some();
        let offline = self.listener_dir.is_some() && !self.inbox.listening();
        let connected = !offline && s.connected();
        let can_show = connected && s.live().any(|c| c.downloads);
        let (state, reason) = if connected {
            (
                Connected,
                if self.overflow() {
                    "部分任务未显示，请在 Firefox 中查看"
                } else if p.show && !can_show {
                    "请在 Firefox 中允许访问下载"
                } else {
                    ""
                },
            )
        } else if busy {
            (Waiting, "正在检查本机通信")
        } else if offline {
            (
                Repair,
                "本机通信监听未启动，请检查运行目录权限和同名文件后重新检测",
            )
        } else if let Some(msg) = s.error {
            (Waiting, msg)
        } else if matches!(s.registration, Some(bridge::Registration::Outdated)) {
            (Repair, "本机通信组件版本已变化，请修复")
        } else if matches!(s.registration, Some(bridge::Registration::Missing)) {
            (Repair, "找不到本机通信组件")
        } else if s.mismatch {
            (Outdated, "请更新 Firefox 扩展")
        } else if s.firefox_open {
            (Waiting, "请在 Firefox 的扩展面板中选择「重新连接」")
        } else {
            (Waiting, "")
        };
        let published = release().is_some();
        Status {
            state,
            reason,
            published,
            install_hint: published && !connected && !s.hide_install_hint,
            firefox_open: s.firefox_open,
            busy,
            show: p.show,
            can_show,
            mode: p.mode,
            can_capture: connected && s.live().any(|c| c.capture),
            ask_location: p.ask_location,
        }
    }
}

// Only a reviewed, pinned distribution descriptor in the signed running build
// can supply a link. Firefox makes the final signature and install decision.
fn release() -> Option<url::Url> {
    static LINK: std::sync::OnceLock<Option<url::Url>> = std::sync::OnceLock::new();
    LINK.get_or_init(|| release_url(include_str!("release.json")))
        .clone()
}
fn release_url(raw: &str) -> Option<url::Url> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Release {
        url: String,
        sha256: String,
        version: String,
    }
    let r: Release = serde_json::from_str(raw).ok()?;
    let source = r.url.strip_prefix("https://")?;
    if r.url.len() > 2048
        || !r.url.bytes().all(|c| c.is_ascii_graphic() && c != b'\\')
        || source.split('/').next()?.contains('@')
        || source.starts_with('/')
    {
        return None;
    }
    let u = url::Url::parse(&r.url).ok()?;
    (r.sha256.len() == 64
        && r.sha256.bytes().all(|x| x.is_ascii_hexdigit())
        && r.version
            == serde_json::from_str::<serde_json::Value>(include_str!("extension/manifest.json"))
                .ok()?["version"]
                .as_str()?
        && u.port() != Some(0)
        && u.has_host()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && u.path().ends_with(".xpi"))
    .then_some(u)
}
impl Core {
    pub(crate) fn firefox_observed(&self) -> bool {
        let browser = &self.browser_downloads;
        !browser.service.peers.is_empty() || !browser.tasks().is_empty() || self.tasks.present(TASK)
    }
    pub(crate) fn browser_action(&mut self, role: Role, a: Action) -> Result<()> {
        if self.ending_session()
            || role != pages::DOWNLOADS
            || !self.accepts_page_reply(role, self.focus.epoch)
        {
            return Ok(());
        }
        let result = self.apply_browser_action(a);
        if result.is_err() {
            self.inform("此操作暂不可用，请重新检查 Firefox 扩展连接和任务状态");
        }
        Ok(())
    }
    fn apply_browser_action(&mut self, a: Action) -> Result<()> {
        use Action::*;
        let status = self.browser_downloads.status();
        if a == HideInstallHint {
            ensure!(status.install_hint && self.has_application(APP));
            return self.browser_downloads.service.hide_hint(&self.db);
        }
        ensure!(!status.busy);
        let s = &mut self.browser_downloads.service;
        match a {
            Repair | Check => {
                let op = if a == Repair {
                    ensure!(
                        self.managed
                            && !crate::enabled("WDECK_TRIAL")
                            && status.state == model::State::Repair
                    );
                    RegistrationAction::Repair
                } else {
                    RegistrationAction::Check
                };
                self.browser_downloads
                    .register(self.paths.home.clone(), op)?;
            }
            Open | Install => {
                ensure!(self.has_application(APP));
                if a == Install {
                    ensure!(status.state != model::State::Connected);
                    let url = release().ok_or_else(|| anyhow::anyhow!("Firefox 扩展尚未发布"))?;
                    self.open_firefox_install(url)?;
                } else if self.tasks.desktop_runs.contains_key(TASK) {
                    self.go(TASK)?;
                } else {
                    self.application(APP)?;
                }
            }
            Show(_) | Mode(_) | AskLocation(_) | AddRule(_) | ToggleRule(..) | RemoveRule(_) => {
                // Revoking prior permissions never requires a working host.
                let revoke = match a {
                    Show(false) => status.show,
                    Mode(0) => status.mode != 0,
                    ToggleRule(id, false) | RemoveRule(id) => {
                        s.settings.rules.iter().any(|r| r.id == id)
                    }
                    _ => false,
                };
                ensure!(s.enabled() || revoke);
                if a == Show(true) {
                    ensure!(status.can_show);
                }
                if matches!(
                    a,
                    Mode(1 | 2) | AskLocation(true) | AddRule(_) | ToggleRule(_, true)
                ) {
                    ensure!(status.can_capture);
                }
                let mut next = s.settings.clone();
                next.apply(a)?;
                // Only an explicit sharing action enables the legacy preference.
                next.enabled = Some(true);
                s.save(&self.db, next)?;
            }
            Recover(id) | Discard(id) => {
                self.resolve_intent(id, matches!(a, Recover(_)))?;
            }
            _ => {
                self.browser_control(a)?;
            }
        }
        Ok(())
    }
    pub(crate) fn poll_firefox(&mut self) -> Result<()> {
        if self.browser_downloads.service.selected.is_some() {
            self.apply_browser_file()?;
        }
        let s = &mut self.browser_downloads.service;
        if s.refresh_after_activation
            && self.monitor.sequence > 0
            && !self.switching.blocks_commands()
            && s.registering.is_none()
        {
            s.refresh_after_activation = false;
            if self
                .browser_downloads
                .register(self.paths.home.clone(), RegistrationAction::Refresh)
                .is_err()
            {
                self.browser_downloads.service.error = Some("无法维护本机通信");
            }
        }
        self.browser_downloads.poll_registration();
        let s = &mut self.browser_downloads.service;
        let open = self.tasks.desktop_runs.contains_key(TASK);
        if s.firefox_open != open {
            s.firefox_open = open;
            s.dirty = true;
        }
        if s.peers.is_empty() && !s.dirty && s.commands.is_empty() {
            return Ok(());
        }
        if !s.peers.is_empty() {
            let visible = self.focus.valid(self.focus.epoch, pages::DOWNLOADS)
                && matches!(
                    self.pages.view_ref(pages::DOWNLOADS),
                    Some(View::Download(
                        pages::download::Screen::List
                            | pages::download::Screen::Firefox(
                                _,
                                _,
                                _,
                                pages::download::TaskPage::Detail | pages::download::TaskPage::Menu
                            )
                    ))
                );
            let ready = self.capture_ready();
            let entry = self.pages.tool_entry(pages::DOWNLOADS);
            let s = &mut self.browser_downloads.service;
            if visible != s.visible || ready != s.ready || entry != s.entry {
                if ready != s.ready || entry != s.entry {
                    s.capture.invalidate();
                    s.entry = entry;
                    s.lease = Uuid::new_v4();
                }
                s.visible = visible;
                s.ready = ready;
                s.broadcast();
            }
            self.poll_captures()?;
        }
        let s = &mut self.browser_downloads.service;
        s.dirty |= s.list.expire_rates(s.visible, now_ns());
        if !s.dirty && s.commands.is_empty() {
            return Ok(());
        }
        let now = now_ns();
        s.expire_commands(now);
        if s.dirty && now >= s.repaint {
            s.dirty = false;
            s.repaint = now + SECOND / 5;
            self.refresh_browser_downloads()?;
            self.firefox_notice()?;
        }
        Ok(())
    }
    pub(super) fn capture_ready(&self) -> bool {
        self.downloads.accepting()
            && !self.download_leaving()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && !self.ending_session()
            && self.pages.management_task(pages::DOWNLOADS).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;

    fn preferences() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT NOT NULL)")?;
        crate::downloads::install_schema(&db)?;
        Ok(db)
    }

    use std::{path::Path, thread, time::Duration};
    fn check(state: &mut State, home: &Path, action: RegistrationAction) -> Result<()> {
        state.register(home.to_owned(), action)?;
        assert!(state.status().busy);
        assert!(state
            .register(home.to_owned(), RegistrationAction::Check)
            .is_err());
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.status().busy {
            state.poll_registration();
            ensure!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    #[test]
    fn listener_conflict_and_disconnect_are_recoverable_without_replacing_live_peers() -> Result<()>
    {
        use super::super::transport::Event;
        use std::{
            fs,
            io::{BufRead, BufReader, Write},
            os::unix::{
                fs::{MetadataExt, PermissionsExt},
                net::UnixStream,
            },
        };
        if !crate::test_process::enter(|program| {
            let mut cmd = std::process::Command::new(program);
            cmd.env_remove("WDECK_TRIAL").env("WD_ISOLATED", "1");
            cmd
        })? {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let root = home.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let socket = root.join("wdeck-downloads.sock");
        let unmanaged = State::new(false, &root.join("wdeck"));
        assert!(unmanaged.listener_dir.is_none());
        assert!(!unmanaged.inbox.listening());
        fs::write(&socket, "preserve")?;
        let mut state = State::new(true, &root.join("wdeck"));
        check(&mut state, root, RegistrationAction::Refresh)?;
        assert!(state.service.enabled());
        assert_eq!(state.status().state, model::State::Repair);
        assert!(state.status().reason.contains("监听"));
        check(&mut state, root, RegistrationAction::Repair)?;
        assert_eq!(fs::read_to_string(&socket)?, "preserve");
        assert!(!state.inbox.listening());
        fs::remove_file(&socket)?;
        check(&mut state, root, RegistrationAction::Check)?;
        assert!(state.inbox.listening());
        assert_eq!(state.status().state, model::State::Waiting);
        let inode = fs::metadata(&socket)?.ino();
        let mut client = UnixStream::connect(&socket)?;
        let wait = Duration::from_secs(3);
        client.set_read_timeout(Some(wait))?;
        let hello = json!({"type":"hello","version":2,"profile":Uuid::new_v4(),
                         "epoch":Uuid::new_v4(),"downloads":false,"capture":false});
        writeln!(client, "{hello}")?;
        let Event::Connected { peer, hello } = state.inbox.connections.recv_timeout(wait)? else {
            anyhow::bail!("expected hello");
        };
        let db = preferences()?;
        state.service.connect(&db, peer, hello)?;
        let mut lines = BufReader::new(client).lines();
        let welcome: serde_json::Value = serde_json::from_str(&lines.next().unwrap()?)?;
        assert_eq!(welcome["type"], "welcome");
        check(&mut state, root, RegistrationAction::Check)?;
        assert_eq!(fs::metadata(&socket)?.ino(), inode);
        assert_eq!(state.status().state, model::State::Connected);
        assert_eq!(state.service.generation, 1);
        state.inbox.interrupt();
        assert!(matches!(
            state.inbox.connections.recv_timeout(wait)?,
            Event::Disconnected { .. }
        ));
        assert_ne!(state.status().state, model::State::Connected);
        assert!(matches!(
            state.inbox.connections.recv_timeout(wait),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ));
        state.listener_lost();
        assert_eq!(state.status().state, model::State::Repair);
        check(&mut state, root, RegistrationAction::Repair)?;
        assert!(state.inbox.listening());
        assert_eq!(state.status().state, model::State::Waiting);
        assert_eq!(db::preference(&db, HIDE_HINT)?, Some(true));
        assert!(state.service.hide_install_hint);
        Ok(())
    }

    #[test]
    fn trials_cannot_reactivate_the_browser_listener() -> Result<()> {
        if !crate::test_process::enter(|program| {
            let mut cmd = std::process::Command::new(program);
            cmd.env("WDECK_TRIAL", "1");
            cmd
        })? {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let root = home.path();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
        let mut state = State::new(true, &root.join("wdeck"));
        assert!(state.listener_dir.is_none());
        check(&mut state, root, RegistrationAction::Check)?;
        assert_eq!(
            state.service.registration,
            Some(bridge::Registration::Missing)
        );
        for action in [RegistrationAction::Repair, RegistrationAction::Refresh] {
            assert!(state.register(root.to_owned(), action).is_err());
        }
        assert!(!state.inbox.listening());
        assert_eq!(root.read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn failed_hint_write_remains_retryable() -> Result<()> {
        let db = preferences()?;
        let mut service = Service::default();
        db.execute_batch("PRAGMA query_only=ON")?;
        assert!(service.hide_hint(&db).is_err());
        assert!(!service.hide_install_hint);
        db.execute_batch("PRAGMA query_only=OFF")?;
        service.hide_hint(&db)?;
        let mut restored = Service::default();
        restored.load_settings(&db)?;
        assert!(restored.hide_install_hint);
        Ok(())
    }

    #[test]
    fn registration_alone_does_not_imply_connection_or_sharing() -> Result<()> {
        let db = preferences()?;
        let mut state = State::default();
        let service = &mut state.service;
        db::set(&db, PREF, &json!({"enabled":true}))?;
        service.load_settings(&db)?;
        service.registration = Some(bridge::Registration::Ready);
        service.firefox_open = true;
        assert!(!service.hide_install_hint);
        assert!(service.enabled());
        assert!(!service.settings.show);
        assert_eq!(state.status().state, model::State::Waiting);
        assert_eq!(db::preference::<bool>(&db, HIDE_HINT)?, None);
        for enabled in [Some(false), None] {
            db::set(
                &db,
                PREF,
                &json!({"enabled":enabled,"show":true,"mode":2,
                "ask_location":true,"rules":[{"id":Uuid::new_v4(),"origin":"https://example.org",
                "url":"https://example.org/sample.zip","enabled":true}]}),
            )?;
            let mut s = Service::default();
            s.load_settings(&db)?;
            assert!(!s.hide_install_hint);
            assert_eq!(s.manual_offer_allowed(), enabled.is_none());
            assert!(!s.settings.show && !s.settings.ask_location && s.settings.rules.is_empty());
            assert_eq!(s.settings.mode, 0);
        }
        Ok(())
    }

    #[test]
    fn migrate_peer_evidence_or_dismissal_without_changing_old_grants() -> Result<()> {
        for old in [
            json!({"enabled":true,"show":true}),
            json!({"enabled":true,"mode":1}),
            json!({"enabled":false}),
            json!({}),
        ] {
            let db = preferences()?;
            db::set(&db, PREF, &old)?;
            if old["enabled"] == false {
                db.execute(
                    "INSERT INTO firefox_handoffs VALUES(?1,?2,NULL,'rejected')",
                    [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
                )?;
            }
            let mut s = Service::default();
            s.load_settings(&db)?;
            if old == json!({}) {
                assert!(!s.hide_install_hint);
                s.hide_hint(&db)?;
            }
            assert!(s.hide_install_hint);
            assert_eq!(db::preference(&db, PREF)?, Some(old));
            assert_eq!(db::preference(&db, HIDE_HINT)?, Some(true));
            // Rewriting legacy preferences on an older frontend must not rearm it.
            db::set(&db, PREF, &Settings::default())?;
            let mut next = Service::default();
            next.load_settings(&db)?;
            assert!(next.hide_install_hint);
        }
        Ok(())
    }

    #[test]
    fn opted_out_connection_only_allows_explicit_menu_while_live() -> Result<()> {
        use super::super::transport::{self, Event, Events};
        use std::{
            io::{BufRead, BufReader},
            os::unix::net::UnixStream,
            time::Duration,
        };

        let db = preferences()?;
        db::set(&db, PREF, &json!({"enabled":false}))?;
        let mut state = State::default();
        state.service.load_settings(&db)?;
        state.service.registration = Some(bridge::Registration::Ready);
        assert!(!state.service.manual_offer_allowed());
        let wait = Duration::from_secs(3);
        let (server, client) = UnixStream::pair()?;
        client.set_read_timeout(Some(wait))?;
        let (events, rx) = Events::channel();
        let hello = json!({"type":"hello","version":2,"profile":Uuid::new_v4(),
            "epoch":Uuid::new_v4(),"downloads":true,"capture":true});
        let worker =
            std::thread::spawn(move || transport::serve(server.into(), &events, hello, &[]));
        let Event::Connected { peer, hello } = rx.recv_timeout(wait)? else {
            anyhow::bail!("expected hello")
        };
        state.service.connect(&db, peer, hello)?;
        assert_eq!(state.status().state, model::State::Connected);
        assert!(state.service.manual_offer_allowed());
        assert_eq!(db::preference(&db, HIDE_HINT)?, Some(true));
        let mut lines = BufReader::new(client).lines();
        let config: serde_json::Value = serde_json::from_str(&lines.nth(1).unwrap()?)?;
        assert_eq!(config["show"], false);
        assert_eq!(config["mode"], "off");
        assert_eq!(config["rules"], json!([]));
        drop(lines);
        assert!(matches!(rx.recv_timeout(wait)?, Event::Disconnected { .. }));
        worker.join().unwrap()?;
        // The disconnect event can still be waiting in the session queue.
        assert_eq!(state.status().state, model::State::Waiting);
        assert!(!state.service.manual_offer_allowed());
        assert!(!state.status().can_capture && !state.status().can_show);
        Ok(())
    }

    #[test]
    fn only_offer_the_matching_published_extension() {
        let version =
            serde_json::from_str::<serde_json::Value>(include_str!("extension/manifest.json"))
                .unwrap();
        let descriptor = |url: &str| {
            json!({"url":url, "version":version["version"], "sha256":"a".repeat(64)}).to_string()
        };
        assert!(release_url("{}").is_none());
        for url in [
            "http://example.org/a.xpi",
            "https://example.org/a.xpi?q",
            "https://user@example.org/a.xpi",
            "https://example.org:0/a.xpi",
            "https://example.org/a.zip",
        ] {
            assert!(release_url(&descriptor(url)).is_none());
        }
        let url = "https://example.org/addon.xpi";
        assert_eq!(release_url(&descriptor(url)).unwrap().as_str(), url);
    }
}
