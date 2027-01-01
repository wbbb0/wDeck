use super::{
    bridge,
    capture::Capture,
    model::{self, Action, Settings, Status},
    native::List,
    now_ns,
    wire::{Connection, Pending},
    State, SECOND,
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
const APP: &str = "org.mozilla.firefox.desktop";
#[derive(Clone, Copy)]
enum RegistrationAction {
    Enable,
    Repair,
    Refresh,
    Check,
    Disable,
}
type Outcome = Result<bridge::Registration>;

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
    registration: Option<bridge::Registration>,
    registering: Option<(RegistrationAction, Receiver<Outcome>)>,
    error: Option<&'static str>,
}
impl Service {
    pub fn enabled(&self) -> bool {
        self.settings.enabled == Some(true)
            && self.error.is_none()
            && matches!(self.registration, Some(bridge::Registration::Ready))
    }
    fn register(&mut self, home: PathBuf, action: RegistrationAction) -> Result<()> {
        ensure!(self.registering.is_none());
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("browser-setup".into())
            .spawn(move || {
                use RegistrationAction::*;
                let _ = tx.send((|| {
                    match action {
                        Check => (),
                        Enable | Repair => bridge::install(&home)?,
                        Refresh => bridge::refresh(&home)?,
                        Disable => bridge::disable(&home)?,
                    }
                    bridge::registration(&home)
                })());
            })?;
        self.registering = Some((action, rx));
        Ok(())
    }
    pub(super) fn save(&mut self, db: &rusqlite::Connection, next: Settings) -> Result<()> {
        ensure!(db::save_preference(db, PREF, &next)?, "无法保存浏览器设置");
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
        s.service.settings = db::preference(db, PREF)?.unwrap_or_default();
        s.service.capture = Capture::load(db)?;
        s.service.refresh_after_activation = managed && s.service.settings.enabled == Some(true);
        Ok(s)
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
    pub(crate) fn status(&self) -> Status<'_> {
        use model::State::*;
        let s = &self.service;
        let p = &s.settings;
        let connected = !s.peers.is_empty();
        let (state, reason) = if let Some(msg) = s.error {
            (Repair, msg)
        } else if p.enabled != Some(true) {
            (Disabled, "")
        } else if s.refresh_after_activation || s.registering.is_some() {
            (Waiting, "正在检查助手")
        } else if matches!(s.registration, Some(bridge::Registration::Outdated)) {
            (Repair, "助手版本已变化，请修复")
        } else if !s.enabled() {
            (Repair, "找不到已注册的助手")
        } else if connected {
            (
                Connected,
                if s.list.overflow || s.peers.values().any(|c| c.snapshot.overflow) {
                    "部分任务未显示，请在 Firefox 中查看"
                } else if p.show && !s.peers.values().any(|c| c.downloads) {
                    "请在 Firefox 中允许访问下载"
                } else {
                    ""
                },
            )
        } else if s.mismatch {
            (Outdated, "请更新 Firefox 扩展")
        } else if s.firefox_open {
            (Waiting, "已注册助手，等待扩展连接")
        } else {
            (Waiting, "助手已注册，请打开 Firefox")
        };
        Status {
            state,
            reason,
            published: release().is_some(),
            busy: s.refresh_after_activation || s.registering.is_some(),
            show: p.show,
            can_show: s.enabled() && s.peers.values().any(|c| c.downloads),
            mode: p.mode,
            can_capture: s.enabled() && s.peers.values().any(|c| c.capture),
            ask_location: p.ask_location,
        }
    }
}

// Only a reviewed, pinned distribution descriptor in the signed running build
// can supply a link. Firefox makes the final signature and install decision.
fn release() -> Option<url::Url> {
    #[derive(serde::Deserialize)]
    struct Release {
        url: String,
        sha256: String,
        version: String,
    }
    let r: Release = serde_json::from_str(include_str!("release.json")).ok()?;
    let u = url::Url::parse(&r.url).ok()?;
    (r.sha256.len() == 64
        && r.sha256.bytes().all(|x| x.is_ascii_hexdigit())
        && r.version
            == serde_json::from_str::<serde_json::Value>(include_str!("extension/manifest.json"))
                .ok()?["version"]
                .as_str()?
        && u.scheme() == "https"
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
        !browser.service.peers.is_empty()
            || !browser.tasks().is_empty()
            || self.tasks.present("app:org.mozilla.firefox.desktop")
    }
    fn registration_result(&mut self, op: RegistrationAction, result: Outcome) -> Result<()> {
        let s = &mut self.browser_downloads.service;
        s.dirty = true;
        s.mismatch = false;
        let Ok(status) = result else {
            s.error = Some("无法核实助手或存在同名文件，请检查用户目录");
            s.stop();
            return Ok(());
        };
        s.registration = Some(status);
        s.error = None;
        if matches!(op, RegistrationAction::Enable | RegistrationAction::Repair) {
            let next = Settings {
                enabled: Some(true),
                ..s.settings.clone()
            };
            if s.save(&self.db, next).is_err() {
                s.error = Some("无法保存助手设置");
            }
        }
        if !s.enabled() {
            s.stop();
        }
        Ok(())
    }
    pub(crate) fn browser_action(&mut self, role: Role, a: Action) -> Result<()> {
        if self.ending_session()
            || !matches!(role, pages::DOWNLOADS | pages::SETTINGS)
            || !self.accepts_page_reply(role, self.focus.epoch)
        {
            return Ok(());
        }
        let result = self.apply_browser_action(role, a);
        if result.is_err() {
            self.inform("此操作暂不可用，请重新检查浏览器连接和任务状态");
        }
        Ok(())
    }
    fn apply_browser_action(&mut self, role: Role, a: Action) -> Result<()> {
        use Action::*;
        let status = self.browser_downloads.status();
        ensure!(!status.busy);
        let s = &mut self.browser_downloads.service;
        match a {
            Enable | Repair | Check | Disable => {
                let op = match a {
                    Disable => {
                        s.save(
                            &self.db,
                            Settings {
                                enabled: Some(false),
                                ..Default::default()
                            },
                        )?;
                        s.stop();
                        self.close_browser_offers();
                        RegistrationAction::Disable
                    }
                    Enable => RegistrationAction::Enable,
                    Repair => RegistrationAction::Repair,
                    _ => RegistrationAction::Check,
                };
                self.browser_downloads
                    .service
                    .register(self.paths.home.clone(), op)?;
            }
            Open | Install => {
                ensure!(self.has_application(APP));
                if a == Install {
                    let url = release().ok_or_else(|| anyhow::anyhow!("扩展尚未发布"))?;
                    self.open_firefox_install(url)?;
                } else if self.tasks.desktop_runs.contains_key(&format!("app:{APP}")) {
                    self.go(&format!("app:{APP}"))?;
                } else {
                    self.application(APP)?;
                }
            }
            Show(_) | Mode(_) | AskLocation(_) | AddRule(_) | ToggleRule(..) | RemoveRule(_) => {
                ensure!(s.enabled());
                if a == Show(true) {
                    ensure!(s.peers.values().any(|c| c.downloads));
                }
                if matches!(
                    a,
                    Mode(1 | 2) | AskLocation(true) | AddRule(_) | ToggleRule(_, true)
                ) {
                    ensure!(s.peers.values().any(|c| c.capture));
                }
                let mut next = s.settings.clone();
                next.apply(a)?;
                s.save(&self.db, next)?;
            }
            Recover(id) | Discard(id) => {
                ensure!(role == pages::DOWNLOADS);
                self.resolve_intent(id, matches!(a, Recover(_)))?;
            }
            _ => {
                ensure!(role == pages::DOWNLOADS);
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
        {
            s.refresh_after_activation = false;
            if s.settings.enabled == Some(true)
                && s.registering.is_none()
                && s.register(self.paths.home.clone(), RegistrationAction::Refresh)
                    .is_err()
            {
                s.error = Some("无法检查助手");
            }
        }
        if let Some((op, rx)) = &s.registering {
            let result = match rx.try_recv() {
                Ok(x) => Some(x),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
                Err(_) => Some(Err(anyhow::anyhow!("setup stopped"))),
            };
            if let Some(result) = result {
                let op = *op;
                s.registering = None;
                self.registration_result(op, result)?;
            }
        }
        let s = &mut self.browser_downloads.service;
        if s.peers.is_empty()
            && !s.dirty
            && s.registering.is_none()
            && s.settings.enabled != Some(true)
            && s.summary.is_none()
        {
            return Ok(());
        }
        let open = self
            .tasks
            .desktop_runs
            .keys()
            .any(|k| k == "app:org.mozilla.firefox.desktop");
        if s.firefox_open != open {
            s.firefox_open = open;
            s.dirty = true;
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
