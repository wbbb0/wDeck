//! Session-owned scope and admission. The actor never opens network or game files.
use super::*;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;
use wdeck_share::{Failure, Server, Service};
use wdeck_storage::media::Entry;
mod authority;
mod games;
pub(crate) mod hotspot;
pub(crate) mod saves;
mod worker;

type Call = Box<dyn FnOnce(&mut Core) + Send>;

pub(crate) struct State {
    pub(crate) saves: saves::State,
    pub(crate) hotspot: hotspot::State,
    current: Option<Open>,
    workers: usize,
    leases: HashMap<Uuid, Vec<PathBuf>>,
    trash: Option<Trash>,
    pub(super) events: Receiver<Call>,
    send: Sender<Call>,
    inbox: Option<PathBuf>,
}
impl Default for State {
    fn default() -> Self {
        let (send, events) = bounded(64);
        Self {
            saves: Default::default(),
            hotspot: Default::default(),
            current: None,
            workers: 0,
            leases: HashMap::new(),
            trash: None,
            send,
            events,
            inbox: None,
        }
    }
}

pub(super) struct Trash {
    token: Uuid,
    generation: Arc<AtomicBool>,
    reply: Sender<wdeck_share::Result<String>>,
}
impl Trash {
    pub(super) fn finish(self, complete: bool, count: usize) {
        let _ = self.reply.try_send(if complete {
            Ok(format!("已回收 {count} 项"))
        } else {
            Err(Failure::Conflict("回收未全部完成，请在掌机核对操作记录"))
        });
    }
}

struct Gate {
    live: Arc<AtomicBool>,
    restore: AtomicBool,
    send: Sender<Call>,
    server: Mutex<Option<(Weak<Server>, Weak<wdeck_share::Scope>)>>,
}
impl Gate {
    fn open(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    fn stop(&self, restore: bool) {
        if restore {
            self.restore.store(true, Ordering::Release)
        }
        self.live.store(false, Ordering::Release);
        if let Some(server) = self
            .server
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|(server, _)| server.upgrade())
        {
            server.close()
        }
    }
}

struct Open {
    role: Role,
    epoch: u64,
    browser: Option<u64>,
    id: u64,
    gate: Arc<Gate>,
    commands: Sender<worker::Action>,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.gate.stop(false)
    }
}
impl State {
    pub(super) fn sharing_window(&self, role: Role, epoch: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|s| s.role == role && s.epoch == epoch)
    }
    pub(super) fn new(paths: &Paths) -> Self {
        Self {
            inbox: wdeck_share::inbox::registered(&paths.data)
                .filter(|p| p.starts_with(&paths.home)),
            ..Self::default()
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.saves.busy()
            || self.workers != 0
            || self.hotspot.busy()
            || self.trash.is_some()
            || !self.leases.is_empty()
    }
    pub(super) fn working(&self) -> bool {
        self.saves.busy()
            || self.current.as_ref().is_some_and(|s| {
                s.gate
                    .server
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(_, scope)| scope.upgrade())
                    .is_some_and(|scope| scope.active())
            })
            || self.hotspot.busy()
            || !self.leases.is_empty()
    }
    pub(super) fn claims(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.leases.values().flatten().cloned()
    }
    pub(super) fn overlaps(&self, root: &Path) -> bool {
        self.inbox
            .as_ref()
            .is_some_and(|p| wdeck_storage::lexical_overlap(root, p))
    }
    pub(super) fn allows_source(&self, source: &Path) -> bool {
        !self
            .inbox
            .as_ref()
            .is_some_and(|root| root.starts_with(source))
            && !self
                .claims()
                .any(|p| wdeck_storage::lexical_overlap(&p, source))
    }
    pub(super) fn media_allowed(&self, token: Uuid) -> bool {
        self.trash
            .as_ref()
            .filter(|t| t.token == token)
            .is_none_or(|t| t.generation.load(Ordering::Acquire))
    }
    pub(super) fn take_trash(&mut self, token: Uuid) -> Option<Trash> {
        self.trash.take_if(|t| t.token == token)
    }
}

impl Core {
    pub(crate) fn share_choices_changed(&mut self) {
        if let Some(o) = self
            .share
            .current
            .as_ref()
            .filter(|o| o.browser.is_some() && self.share_owner_valid(o))
        {
            let choices = self
                .share_choices()
                .into_iter()
                .map(|(key, name, on)| (key.to_string(), name, on))
                .collect();
            self.ui
                .emit(o.role, Event::ShareChoices { id: o.id, choices });
        }
    }

    fn share_session_active(&self) -> bool {
        self.monitor.seat.accepts_input()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && self.control.leaving.is_none()
            && self.control.power_exit.is_none()
            && !self.switching.exclusive()
            && !self.updater.frontend.writing()
    }
    fn share_owner_valid(&self, s: &Open) -> bool {
        self.ui.epoch(s.role) == Some(s.epoch)
            && self.focus.base().is_some_and(|t| t.role == Some(s.role))
            && self.share_session_active()
            && match s.browser {
                Some(browser) => {
                    self.ordinary_share_tab(s.epoch, browser)
                        && self.monitor.files_preview.authorized(s.epoch, s.id)
                }
                None => {
                    self.gallery.can_share()
                        && self.pages.view_ref(pages::GALLERY) == Some(&pages::View::Gallery)
                }
            }
    }
    fn ordinary_share_tab(&self, epoch: u64, browser: u64) -> bool {
        self.file_requests.ordinary_browser(epoch, browser)
            && self.patch_picker_ticket(Role::Files).is_none()
    }
    // A covering layer revokes file operations, but only a different tab
    // or owner ends an admitted share. Never renew the file grant here.
    pub(super) fn share_browser_changed(&mut self, epoch: u64, browser: Option<u64>) {
        if self
            .share
            .current
            .as_ref()
            .is_some_and(|s| s.role == Role::Files && (s.epoch, s.browser) != (epoch, browser))
        {
            self.end_share(false);
        }
    }
    pub(super) fn check_share(&mut self) {
        if self
            .share
            .current
            .as_ref()
            .is_some_and(|s| !self.share_owner_valid(s))
        {
            self.end_share(false);
        }
    }
    pub(super) fn end_share(&mut self, restore: bool) {
        if let Some(s) = self.share.current.take() {
            s.gate.stop(restore);
            if self.ui.epoch(s.role) == Some(s.epoch) {
                self.ui.emit(
                    s.role,
                    Event::Share(ShareView {
                        id: s.id,
                        closed: true,
                        ..Default::default()
                    }),
                );
            }
        }
    }
    pub(super) fn close_share(&mut self, role: Role, epoch: u64, id: u64) {
        if self
            .share
            .current
            .as_ref()
            .is_some_and(|s| (s.role, s.epoch, s.id) == (role, epoch, id))
        {
            self.end_share(true)
        }
    }
    pub(super) fn share_command(
        &mut self,
        role: Role,
        epoch: u64,
        cmd: ShareCommand,
    ) -> Result<()> {
        use ShareCommand::*;
        let (id, browser, selection) = match cmd {
            Close { id } => {
                self.close_share(role, epoch, id);
                return Ok(());
            }
            Files { id, browser } if role == Role::Files => (id, Some(browser), None),
            Gallery {
                id,
                revision,
                snapshot,
                selection,
            } if role == pages::GALLERY => {
                let Some(items) = self.share_selection(revision, snapshot, selection) else {
                    let note = if self.gallery.can_share() {
                        "选择已变化，请重新选择"
                    } else {
                        "无法持续核对媒体目录，请重新打开图库"
                    };
                    self.reject_share(role, id, note);
                    return Ok(());
                };
                (id, None, Some(items))
            }
            Inbox { browser }
                if role == Role::Files
                    && self.files_tasks.network_browser(epoch, browser)
                    && self.ordinary_share_tab(epoch, browser) =>
            {
                if let Some(path) = self.share.inbox.clone() {
                    self.end_share(true);
                    self.ui.emit(role, Event::OpenPath(path));
                } else {
                    self.inform("请先开启远程文件管理以准备导入区")
                }
                return Ok(());
            }
            Toggle { id, key } => {
                if let Ok(key) = Uuid::parse_str(&key) {
                    self.toggle_share_choice(role, epoch, id, key)?;
                }
                return Ok(());
            }
            Network { id, key } => {
                return self.share_action(role, epoch, id, worker::Action::Network(key))
            }
            Cancel { id, group } => {
                return self.share_action(role, epoch, id, worker::Action::Cancel(group))
            }
            _ => return Ok(()),
        };
        if id == 0 || self.share.current.is_some() || self.share.workers >= 2 || !self.admit_task()
        {
            self.reject_share(role, id, "请等上次传输结束后再试");
            return Ok(());
        }
        let gate = Arc::new(Gate {
            send: self.share.send.clone(),
            live: Arc::new(AtomicBool::new(true)),
            restore: AtomicBool::new(false),
            server: Mutex::new(None),
        });
        let (commands, rx) = bounded(12);
        let owner = Open {
            role,
            epoch,
            browser,
            id,
            gate: gate.clone(),
            commands,
        };
        if browser.is_some_and(|tab| !self.files_tasks.network_browser(epoch, tab))
            || !self.share_owner_valid(&owner)
        {
            self.reject_share(role, id, "当前页面无法共享");
            return Ok(());
        }
        let session = worker::Session {
            id,
            paths: self.paths.clone(),
            library: self.media_library(),
            selection,
            gate: gate.clone(),
            rx,
        };
        if thread::Builder::new()
            .name("file-sharing".into())
            .spawn(move || {
                let _finish = worker::Finished(gate);
                session.run();
            })
            .is_err()
        {
            self.reject_share(role, id, "无法启动共享");
            return Ok(());
        }
        self.share.workers += 1;
        self.share.current = Some(owner);
        if browser.is_some() {
            self.ui.emit(
                role,
                Event::Share(ShareView {
                    id,
                    note: "正在查找可用网络…".into(),
                    ..Default::default()
                }),
            );
        }
        Ok(())
    }
    fn share_action(
        &mut self,
        role: Role,
        epoch: u64,
        id: u64,
        action: worker::Action,
    ) -> Result<()> {
        if let Some(owner) =
            self.share.current.as_ref().filter(|s| {
                (s.role, s.epoch, s.id) == (role, epoch, id) && self.share_owner_valid(s)
            })
        {
            if owner.commands.try_send(action).is_err() {
                self.inform("传输忙，请稍后再试")
            }
        }
        Ok(())
    }
    fn reject_share(&mut self, role: Role, id: u64, msg: &str) {
        self.ui.emit(
            role,
            Event::Share(ShareView {
                id,
                closed: true,
                note: msg.to_owned(),
                ..Default::default()
            }),
        );
        self.inform(msg)
    }
}

#[cfg(test)]
impl State {
    // Attach a real cancellable media stream without relying on LAN discovery.
    pub(crate) fn test_gallery_transfer(
        &self,
        entry: Entry,
    ) -> Result<(Arc<Server>, wdeck_share::Download)> {
        let gate = self
            .current
            .as_ref()
            .filter(|s| s.role == pages::GALLERY)
            .unwrap()
            .gate
            .clone();
        let auth = Arc::new(authority::Authority {
            gate: gate.clone(),
            generation: Arc::new(AtomicBool::new(true)),
        });
        let media =
            Arc::new(wdeck_share::media::Media::selection(vec![entry], auth.clone()).unwrap());
        let list = media
            .request(wdeck_share::Request::List {
                id: "root".into(),
                cursor: None,
            })
            .unwrap();
        let file = media
            .download(
                wdeck_share::Resource::File,
                list["items"][0]["id"].as_str().unwrap(),
            )
            .unwrap();
        let scope = Arc::new(wdeck_share::Scope::selection(media, auth));
        let server = Arc::new(wdeck_share::serve(
            std::net::Ipv4Addr::LOCALHOST,
            scope.clone(),
        )?);
        *gate.server.lock().unwrap() = Some((Arc::downgrade(&server), Arc::downgrade(&scope)));
        Ok((server, file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires isolated Xvfb and built Files"]
    fn share_actor_cover_revokes_file_actions_but_not_an_admitted_share() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        let role = Role::Files;
        core.ui
            .start(&core.paths.bin, role, &core.theme, &core.status)?;
        let epoch = core.ui.epoch(role).unwrap();
        core.focus.current = Some(focus::Scene {
            base: focus::Target::ui(role, role.app_id(), role.task().into()),
            layer: None,
        });
        core.focus.phase = focus::Phase::Idle;
        core.focus.confirmed = true;
        core.file_action(epoch, FileActionCommand::Browser(Some(7)))?;
        core.preview_privacy(role, epoch, core.focus.epoch, Privacy::Begin(3));
        let gate = Arc::new(Gate {
            send: core.share.send.clone(),
            live: Arc::new(AtomicBool::new(true)),
            restore: AtomicBool::new(false),
            server: Mutex::new(None),
        });
        let (commands, _rx) = bounded(1);
        core.share.current = Some(Open {
            role,
            epoch,
            browser: Some(7),
            id: 3,
            gate: gate.clone(),
            commands,
        });
        core.files_tasks.retire_focus();
        core.check_share();
        assert!(gate.open());
        assert!(!core.files_tasks.network_browser(epoch, 7));
        core.file_action(epoch, FileActionCommand::Browser(Some(7)))?;
        assert!(gate.open());
        core.file_action(epoch, FileActionCommand::Browser(Some(8)))?;
        assert!(!gate.open());
        assert!(core.share.current.is_none());
        Ok(())
    }

    #[test]
    fn retirement_permission_stops_at_the_first_unapproved_item() {
        let mut state = State::default();
        let token = Uuid::new_v4();
        let other = Uuid::new_v4();
        let generation = Arc::new(AtomicBool::new(true));
        let (reply, rx) = bounded(1);
        state.trash = Some(Trash {
            token,
            generation: generation.clone(),
            reply,
        });
        assert!(state.media_allowed(token));
        generation.store(false, Ordering::Release);
        assert!(!state.media_allowed(token));
        assert!(state.media_allowed(other));
        assert!(state.take_trash(other).is_none());
        state.take_trash(token).unwrap().finish(false, 129);
        assert!(matches!(rx.try_recv(), Ok(Err(Failure::Conflict(_)))));
        assert!(!state.busy());
    }
}
