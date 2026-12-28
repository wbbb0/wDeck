//! Session ownership of the local Steam lists, their pages and permissions.
mod changes;
mod input;
mod page;
mod presence;
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use uuid::Uuid;
use wdeck_launcher::{ProcessIdentity, SteamPresenceKind};
use wdeck_protocol::{ManagementKind, Pick, PickedPath, Role, Route};
use wdeck_storage::Cancellation;

use crate::{db, pages::View, run, Core};
use changes::{Changes, ImportReview, WriteBody};
use input::{clean_label, Game, Origin, Preview, Source};
use presence::Presence;
pub(crate) use presence::{Install, Receipt};
use store::{Content, Handle, Permit, Store, Summary, Update};

pub(super) const ROLE: Role = Role::App(ManagementKind::SteamList);
const PAGE_SIZE: usize = 40;

#[derive(Clone, Copy, Debug, Default)]
enum Filter {
    #[default]
    All,
    Absent,
    Installed,
    Other,
}
impl Filter {
    fn allows(self, status: SteamPresenceKind) -> bool {
        match self {
            Self::All => true,
            Self::Absent => status == SteamPresenceKind::Absent,
            Self::Installed => status == SteamPresenceKind::Installed,
            Self::Other => matches!(
                status,
                SteamPresenceKind::Working | SteamPresenceKind::Unknown
            ),
        }
    }
}

#[derive(Default)]
struct Browse {
    query: String,
    page: usize,
    filter: Filter,
    selected: Option<u32>,
}

#[derive(Clone, Copy)]
enum Edit {
    New,
    ImportNew,
    Name,
    Add,
    Game(u32),
}
#[derive(Default)]
struct Index(Vec<Row>);

struct Row {
    id: u32,
    name: String,
    name_key: String,
    app_key: String,
}

impl Index {
    fn new(content: &Content, presence: Option<&Presence>) -> Self {
        let mut entries: Vec<_> = content
            .games
            .values()
            .map(|game| {
                let name = game
                    .title
                    .clone()
                    .or_else(|| presence?.scan.products.get(&game.appid)?.name.clone())
                    .unwrap_or_else(|| format!("AppID {}", game.appid));
                Row {
                    id: game.appid,
                    name_key: name.to_lowercase(),
                    name,
                    app_key: game.appid.to_string(),
                }
            })
            .collect();
        entries.sort_unstable_by(|a, b| (&a.name_key, a.id).cmp(&(&b.name_key, b.id)));
        Self(entries)
    }
}

struct Draft {
    edit: Edit,
    text: String,
    title: String,
    source: Source,
    reviewed: bool,
}

enum Screen {
    Lists,
    Games,
    Detail(u32),
    Draft(Draft),
    Pick(Pick, Option<String>),
    PendingImport(Option<String>),
    Review(Arc<ImportReview>, Option<String>, usize, bool),
    RemoveGame(u32),
    RemoveList,
    Undo(Arc<Content>, Changes, usize),
    Install(Receipt),
}

enum Job {
    List,
    Load(Handle),
    Import(PathBuf, Vec<PathBuf>, Cancellation, Option<Arc<Content>>),
    Undo(Handle, Option<Arc<Content>>),
    Write {
        handle: Option<Handle>,
        name: String,
        content: WriteBody,
        update: Update,
        permit: Permit,
    },
    Scan {
        content: Arc<Content>,
        products: bool,
        prior: Option<Arc<Presence>>,
    },
}
enum Output {
    Lists(Summary),
    Loaded(Handle, Option<(Arc<Content>, Index)>),
    Imported(Arc<ImportReview>),
    Undo(Arc<Content>, Changes),
    Written(Option<Uuid>, Option<Handle>, Arc<Content>, Index),
    Scan(Arc<Presence>, Index),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BusyKind {
    Lists,
    Load,
    Import,
    Undo,
    Write,
    Scan,
}

pub(super) struct Report {
    serial: u64,
    kind: BusyKind,
    result: Result<Output, &'static str>,
}

fn perform(
    store: &Store,
    home: &std::path::Path,
    work: Job,
) -> (BusyKind, Result<Output, &'static str>) {
    match work {
        Job::List => (
            BusyKind::Lists,
            store
                .list()
                .map(Output::Lists)
                .map_err(|_| "无法打开本地 Steam 清单"),
        ),
        Job::Load(handle) => {
            let data = store.load(&handle, false).ok().map(|data| {
                let index = Index::new(&data, None);
                (Arc::new(data), index)
            });
            (BusyKind::Load, Ok(Output::Loaded(handle, data)))
        }
        Job::Import(path, protected, cancel, previous) => {
            let result = crate::catalog::live_steam_protection(protected)
                .map_err(|_| crate::catalog::STEAM_PROTECTION_INCOMPLETE)
                .and_then(|protected| {
                    import(&path, &protected, &cancel, home)
                        .map_err(|_| "无法导入，请检查文件位置、格式和容量")
                })
                .map(|preview| {
                    Output::Imported(Arc::new(ImportReview::new(preview, previous.as_deref())))
                });
            (BusyKind::Import, result)
        }
        Job::Undo(handle, current) => (
            BusyKind::Undo,
            store
                .load(&handle, true)
                .map(|data| {
                    let changes = Changes::new(current.as_deref(), &data.games);
                    Output::Undo(Arc::new(data), changes)
                })
                .map_err(|_| "导入恢复点不可用"),
        ),
        Job::Write {
            handle,
            name,
            content,
            update,
            permit,
        } => {
            let result = (|| {
                let content = content.build()?;
                let previous = handle.as_ref().map(|handle| handle.id);
                let handle = match handle {
                    Some(handle) => store.update(&handle, &name, &content, update, &permit)?,
                    None => store.create(&name, &content, &permit).map(Some)?,
                };
                let index = Index::new(&content, None);
                Ok::<_, anyhow::Error>(Output::Written(previous, handle, content, index))
            })();
            (
                BusyKind::Write,
                result.map_err(|_| "未能更新清单，请重新核对"),
            )
        }
        Job::Scan {
            content,
            products,
            prior,
        } => (
            BusyKind::Scan,
            (|| {
                let root = wdeck_launcher::steam_root(home).context("Steam library not found")?;
                let data = store.root()?;
                let ids = content.games.keys().copied().collect();
                let scan = presence::check(&root, &ids, &data, products, prior.as_deref())?;
                let index = Index::new(&content, Some(&scan));
                Ok::<_, anyhow::Error>(Output::Scan(scan, index))
            })()
            .map_err(|_| "无法核实本机 Steam 安装，请检查客户端与游戏库"),
        ),
    }
}

fn import(
    path: &std::path::Path,
    protected: &[PathBuf],
    cancel: &Cancellation,
    home: &std::path::Path,
) -> Result<Preview> {
    let mut preview = input::read(path, protected, cancel)?;
    if let Some(root) = wdeck_launcher::steam_root(home) {
        let ids = preview.games.keys().copied().collect();
        for (id, product) in wdeck_launcher::SteamPresence::read_products(&root, &ids) {
            if !product.game {
                preview.games.remove(&id);
                preview.excluded.insert(id);
            }
        }
    }
    Ok(preview)
}

struct PendingInstall {
    receipt: Receipt,
    permit: Permit,
    viewer: Option<u64>,
}

pub(super) struct State {
    send: Sender<(u64, Job)>,
    pub(super) reports: Receiver<Report>,
    serial: u64,
    busy: Option<(u64, BusyKind)>,
    abandoned: bool,
    reading: Option<Cancellation>,
    screen: Screen,
    lists: Vec<Handle>,
    selected: Option<Handle>,
    content: Option<Arc<Content>>,
    sorted: Index,
    browse: BTreeMap<Uuid, Browse>,
    presence: Option<Arc<Presence>>,
    write_permit: Option<Permit>,
    show_write_result: bool,
    client: Option<ProcessIdentity>,
    pending: Option<PendingInstall>,
    // The full client may still be cold when the user leaves the entry.
    library_viewer: Option<(Instant, u64)>,
    needs_scan: bool,
    message: &'static str,
}

impl State {
    pub(super) fn new(data: &std::path::Path, home: PathBuf) -> Self {
        let (send, receive) = bounded::<(u64, Job)>(1);
        let (reply, reports) = bounded(1);
        let store = Store::new(data);
        std::thread::spawn(move || {
            while let Ok((serial, job)) = receive.recv() {
                let (kind, result) = perform(&store, &home, job);
                if reply
                    .send(Report {
                        serial,
                        kind,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            send,
            reports,
            serial: 0,
            busy: None,
            abandoned: false,
            reading: None,
            screen: Screen::Lists,
            lists: Vec::new(),
            selected: None,
            content: None,
            sorted: Index::default(),
            browse: BTreeMap::new(),
            presence: None,
            write_permit: None,
            show_write_result: false,
            client: None,
            pending: None,
            library_viewer: None,
            needs_scan: false,
            message: "",
        }
    }

    fn queue(&mut self, kind: BusyKind, job: Job) -> bool {
        if self.busy.is_some() {
            self.message = "正在处理上一项请求，请稍后再试";
            return false;
        }
        self.serial = self.serial.wrapping_add(1);
        if self.send.try_send((self.serial, job)).is_err() {
            self.message = "清单操作暂不可用";
            return false;
        }
        self.busy = Some((self.serial, kind));
        self.abandoned = false;
        self.message = "";
        true
    }

    fn reset_selection(&mut self) {
        self.stop();
        self.needs_scan = false;
        self.screen = Screen::Lists;
        self.selected = None;
        self.content = None;
        self.sorted = Index::default();
        self.presence = None;
        self.message = "";
        // A claimed write must settle before a new instance reads the store.
        // Its reply cannot restore the previous instance's selection.
        self.abandoned = self.busy.is_some();
    }

    pub(super) fn open(&mut self) {
        self.reset_selection();
        if self.busy.is_none() {
            self.queue(BusyKind::Lists, Job::List);
        }
    }

    pub(super) fn close(&mut self) {
        self.reset_selection();
        self.browse.clear();
        self.lists.clear();
    }

    fn current_browse(&self) -> Option<&Browse> {
        self.selected.as_ref().and_then(|h| self.browse.get(&h.id))
    }

    fn browse_mut(&mut self) -> Option<&mut Browse> {
        self.selected
            .as_ref()
            .map(|handle| self.browse.entry(handle.id).or_default())
    }

    fn status(&self, id: u32) -> SteamPresenceKind {
        self.presence
            .as_ref()
            .map_or(SteamPresenceKind::Unknown, |p| p.state(id))
    }

    fn scan(&mut self, products: bool) {
        self.cancel_install();
        let prior = self.presence.take();
        self.needs_scan = false;
        if let Some(content) = self.content.clone().filter(|data| !data.games.is_empty()) {
            self.needs_scan = !self.queue(
                BusyKind::Scan,
                Job::Scan {
                    content,
                    products,
                    prior,
                },
            );
        }
    }

    fn catalogue_changed(&mut self) {
        self.cancel_install();
        self.presence = None;
        self.needs_scan = true;
        if self.busy.is_some_and(|(_, kind)| kind == BusyKind::Scan) {
            self.abandoned = true;
        }
        if let Screen::Install(receipt) = self.screen {
            self.screen = Screen::Detail(receipt.app);
        }
    }

    pub(super) fn resume_presence(&mut self) -> bool {
        if self.needs_scan
            && self.busy.is_none()
            && !self.install_pending()
            && matches!(self.screen, Screen::Games | Screen::Detail(_))
        {
            self.scan(true);
            return true;
        }
        false
    }

    fn draft(&mut self, edit: Edit, text: String, title: String, source: Source) {
        self.screen = Screen::Draft(Draft {
            edit,
            text,
            title,
            source,
            reviewed: false,
        });
    }

    fn cancel_install(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.viewer = None;
            pending.permit.revoke();
        }
    }

    fn revoke_writes(&mut self) {
        self.cancel_install();
        if let Some(permit) = self.write_permit.take() {
            permit.revoke();
        }
    }

    fn stop(&mut self) {
        self.library_viewer = None;
        self.revoke_writes();
        self.show_write_result = false;
        if let Some(cancel) = self.reading.take() {
            cancel.cancel();
        }
        if self.busy.is_some_and(|(_, kind)| kind != BusyKind::Write) {
            self.abandoned = true;
        }
    }

    pub(super) fn covered(&mut self) {
        // File reads, local edits and review pages belong to this instance.
        // Only a new foreground confirmation can authorize an install.
        self.library_viewer = None;
        self.revoke_writes();
        if let Screen::Install(receipt) = self.screen {
            self.screen = Screen::Detail(receipt.app);
            self.message = "";
        }
    }

    pub(super) fn writing(&self) -> bool {
        self.busy.is_some_and(|(_, kind)| kind == BusyKind::Write)
    }

    pub(super) fn blocks_switch(&self) -> bool {
        self.busy.is_some()
            || matches!(
                self.screen,
                Screen::Draft(_)
                    | Screen::Pick(..)
                    | Screen::PendingImport(_)
                    | Screen::Review(..)
                    | Screen::Undo(..)
            )
    }

    pub(super) fn blocks_power(&self) -> bool {
        self.writing() || self.install_pending()
    }

    pub(super) fn install_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn client(&mut self, current: Option<ProcessIdentity>) -> bool {
        if self.client == current {
            return false;
        }
        if self.client.is_some() {
            self.library_viewer = None;
        }
        self.client = current;
        self.catalogue_changed();
        true
    }

    fn install_source(&self, receipt: Receipt) -> Option<&Handle> {
        self.selected.as_ref().filter(|handle| {
            (handle.id, handle.revision) == receipt.list
                && self
                    .content
                    .as_ref()
                    .is_some_and(|content| content.games.contains_key(&receipt.app))
                && self.client == Some(receipt.client)
                && matches!(self.screen, Screen::Install(shown) if shown == receipt)
        })
    }

    fn finish_install(&mut self, receipt: Receipt, epoch: u64) -> Option<bool> {
        if !self.pending.as_ref().is_some_and(|p| p.receipt == receipt) {
            return None;
        }
        let pending = self.pending.take()?;
        Some(pending.viewer == Some(epoch) && self.install_source(receipt).is_some())
    }

    fn write(&mut self, handle: Option<Handle>, name: String, content: WriteBody, update: Update) {
        let permit = Permit::default();
        if self.queue(
            BusyKind::Write,
            Job::Write {
                handle,
                name,
                content,
                update,
                permit: permit.clone(),
            },
        ) {
            self.write_permit = Some(permit);
            self.show_write_result = true;
        }
    }

    fn write_current(&mut self, body: WriteBody, update: Update) -> Result<()> {
        let handle = self.selected.clone().context("list")?;
        self.write(Some(handle.clone()), handle.name, body, update);
        Ok(())
    }

    fn report(&mut self, report: Report, attached: bool, focused: bool) -> bool {
        if self.busy != Some((report.serial, report.kind)) {
            return false;
        }
        self.busy = None;
        self.reading = None;
        if report.kind == BusyKind::Write {
            self.write_permit = None;
        }
        if self.abandoned || !attached {
            self.abandoned = false;
            if attached && matches!(self.screen, Screen::Lists) {
                self.queue(BusyKind::Lists, Job::List);
            } else if focused {
                self.resume_presence();
            }
            return attached;
        }
        let show_write =
            report.kind == BusyKind::Write && std::mem::take(&mut self.show_write_result);
        match report.result {
            Ok(Output::Lists(summary)) => {
                self.lists = summary.items;
                self.browse
                    .retain(|id, _| self.lists.iter().any(|handle| handle.id == *id));
                if summary.damaged {
                    self.message = "有本地清单或清理记录需要核对";
                }
            }
            Ok(Output::Loaded(handle, content)) => {
                self.selected = Some(handle);
                self.presence = None;
                self.screen = Screen::Games;
                if let Some((data, index)) = content {
                    self.content = Some(data);
                    self.sorted = index;
                    self.scan(true);
                } else {
                    self.content = None;
                    self.sorted.0.clear();
                    self.message = "清单版本无法读取，可核对导入前恢复点";
                }
            }
            Ok(Output::Imported(preview)) => {
                if let Screen::PendingImport(name) = &self.screen {
                    self.screen = Screen::Review(preview, name.clone(), 0, false);
                }
            }
            Ok(Output::Undo(content, changes)) => self.screen = Screen::Undo(content, changes, 0),
            Ok(Output::Written(previous, handle, content, index)) => {
                self.lists.retain(|old| previous != Some(old.id));
                if let Some(handle) = &handle {
                    self.lists.push(handle.clone());
                    self.lists
                        .sort_by_cached_key(|h| (h.name.to_lowercase(), h.id));
                }
                let still_selected =
                    previous.is_some() && self.selected.as_ref().map(|item| item.id) == previous;
                if still_selected || show_write {
                    self.selected = handle;
                    self.content = self.selected.is_some().then_some(content);
                    self.presence = None;
                    self.sorted = index;
                }
                if show_write {
                    self.show_contents();
                    self.scan(true);
                    self.message = "清单已更新";
                } else if still_selected {
                    if self.selected.is_none() {
                        self.show_contents();
                    }
                    self.needs_scan = true;
                    if focused {
                        self.resume_presence();
                    }
                }
            }
            Ok(Output::Scan(scan, index)) => {
                self.cancel_install();
                self.presence = Some(scan);
                self.sorted = index;
            }
            Err(message) => {
                if report.kind != BusyKind::Write || show_write {
                    self.message = message;
                }
                if matches!(self.screen, Screen::PendingImport(_)) {
                    self.cancel_import();
                }
            }
        }
        true
    }

    fn cancel_import(&mut self) {
        match &self.screen {
            Screen::Pick(_, Some(name))
            | Screen::PendingImport(Some(name))
            | Screen::Review(_, Some(name), ..) => {
                self.draft(
                    Edit::ImportNew,
                    name.clone(),
                    String::new(),
                    Source::Unknown,
                );
            }
            _ => self.show_contents(),
        }
    }

    fn show_contents(&mut self) {
        self.screen = if self.selected.is_some() {
            Screen::Games
        } else {
            self.content = None;
            self.presence = None;
            Screen::Lists
        };
    }
}

impl Core {
    pub(super) fn steam_list_report(&mut self, report: Report) -> Result<()> {
        let attached = self.pages.contains_view(ROLE, &View::SteamList);
        let focused = self.focus.active().and_then(|target| target.role) == Some(ROLE)
            && self.pages.view(ROLE) == Some(View::SteamList);
        if self.steam_list.report(report, attached, focused) {
            self.refresh_steam_list_page()?;
        }
        Ok(())
    }

    pub(super) fn steam_list_picker_matches(&self, purpose: Pick) -> bool {
        matches!(self.steam_list.screen, Screen::Pick(wanted, _) if wanted == purpose)
    }

    pub(super) fn steam_list_picked(
        &mut self,
        purpose: Pick,
        value: Option<PickedPath>,
    ) -> Result<()> {
        if !self.steam_list_picker_matches(purpose) {
            return Ok(());
        }
        let Screen::Pick(_, name) = &self.steam_list.screen else {
            return Ok(());
        };
        let name = name.clone();
        if let Some(value) = value.filter(|value| !value.directory) {
            if !self.steam_mutations_allowed() {
                self.steam_list.cancel_import();
                self.refresh_steam_list_page()?;
                self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
                return Ok(());
            }
            let protected = self.workflow.protected_without_file_actions();
            self.steam_list.screen = Screen::PendingImport(name);
            let cancel = Cancellation::default();
            if self.steam_list.queue(
                BusyKind::Import,
                Job::Import(
                    value.path,
                    protected,
                    cancel.clone(),
                    self.steam_list.content.clone(),
                ),
            ) {
                self.steam_list.reading = Some(cancel);
            } else {
                self.steam_list.cancel_import();
            }
        } else {
            self.steam_list.cancel_import();
        }
        self.refresh_steam_list_page()
    }

    fn steam_list_choose(&mut self, name: Option<String>) -> Result<()> {
        let pick = Pick::LocalFile(Uuid::new_v4().as_u128() as u64);
        self.steam_list.screen = Screen::Pick(pick, name);
        self.render_page(ROLE)?;
        self.request_file_pick(
            ROLE,
            crate::file_requests::Step::Steam(pick),
            PathBuf::new(),
        )
    }

    pub(super) fn steam_list_back(&mut self) -> Result<()> {
        if matches!(self.steam_list.screen, Screen::Lists) {
            return self.back_from_app(ROLE);
        }
        self.withdraw_file_view(ROLE, &View::SteamList);
        self.steam_list.stop();
        match self.steam_list.screen {
            Screen::Games => {
                self.steam_list.open();
            }
            Screen::Draft(ref mut draft) if draft.reviewed => {
                draft.reviewed = false;
            }
            Screen::Install(receipt) => {
                self.steam_list.screen = Screen::Detail(receipt.app);
            }
            Screen::Pick(..) | Screen::PendingImport(_) | Screen::Review(..) => {
                self.steam_list.cancel_import();
            }
            _ => self.steam_list.show_contents(),
        }
        self.render_page(ROLE)
    }

    fn confirm_install_from_list(&mut self, receipt: Receipt) -> Result<()> {
        let epoch = self.focus.epoch;
        if self.steam_install_pending()
            || self.patch_jobs.busy()
            || self.activity.closing("steam")
            || self.updater.frontend.writing()
            || self.updater.active()
            || self.updater.restart.is_some()
            || !self.tasks.steam_ready
            || !self.tasks.steam_census_current
        {
            self.steam_list.message = "Steam 正忙或实例已变化，请返回重试";
            return Ok(());
        }
        let list = &mut self.steam_list;
        let Some(handle) = list.install_source(receipt).cloned() else {
            list.message = "清单或 Steam 实例已变化，请返回重新检查";
            return Ok(());
        };
        let Some(seat) = self.monitor.seat.power_seat() else {
            list.message = "当前会话已切换，请返回重新确认";
            return Ok(());
        };
        let Some(presence) = list.presence.clone().filter(|proof| {
            proof.state(receipt.app) == SteamPresenceKind::Absent && proof.game_entry(receipt.app)
        }) else {
            list.message = "本机安装状态已变化，请返回重新检查";
            return Ok(());
        };
        let permit = Permit::default();
        let request = Install {
            receipt,
            presence,
            store: Store::new(&self.paths.data),
            handle,
            seat,
            permit: permit.clone(),
            deadline: Instant::now() + Duration::from_secs(5),
        };
        if self
            .run
            .requests
            .try_send(run::Start::SteamListInstall(Box::new(request)))
            .is_ok()
        {
            list.pending = Some(PendingInstall {
                receipt,
                permit,
                viewer: Some(epoch),
            });
            list.message = "正在核实 Steam 和本机安装";
        } else {
            list.message = "Steam 操作队列已满，请重试";
        }
        Ok(())
    }

    pub(super) fn steam_list_submitted(
        &mut self,
        receipt: Receipt,
        error: Option<&'static str>,
    ) -> Result<()> {
        let Some(subscribed) = self.steam_list.finish_install(receipt, self.focus.epoch) else {
            return Ok(());
        };
        let foreground = self.pages.view(ROLE) == Some(View::SteamList)
            && self.focus.active().and_then(|t| t.role) == Some(ROLE);
        if error.is_none() {
            self.steam_list.catalogue_changed();
        }
        if subscribed && foreground {
            self.steam_list.message = error.unwrap_or("已交给 Steam，请在客户端确认");
            self.steam_list.screen = Screen::Detail(receipt.app);
            self.render_page(ROLE)?;
            if error.is_none() && self.steam_list_handoff(receipt.client, self.focus.epoch) {
                self.go("steam")?;
            }
        } else if foreground {
            self.steam_list.resume_presence();
            self.render_page(ROLE)?;
        }
        Ok(())
    }

    fn steam_list_handoff(&self, client: ProcessIdentity, epoch: u64) -> bool {
        self.tasks.steam_ready
            && self.tasks.steam_census_current
            && self.steam_list.client == Some(client)
            && self
                .tasks
                .groups
                .get("steam")
                .is_some_and(|group| group.contains(&client))
            && self.switcher_target("steam").is_some()
            && self.pages.view(ROLE) == Some(View::SteamList)
            && self.accepts_page_reply(ROLE, epoch)
    }

    pub(super) fn expect_steam_library(&mut self) {
        self.steam_list.library_viewer = self
            .pending_launch
            .get("steam")
            .map(|start| (*start, self.focus.epoch));
    }

    pub(super) fn waiting_steam_library(&self) -> bool {
        self.steam_list
            .library_viewer
            .is_some_and(|(start, epoch)| {
                self.pending_launch.get("steam") == Some(&start)
                    && self
                        .steam_list
                        .client
                        .is_some_and(|client| self.steam_list_handoff(client, epoch))
            })
    }

    pub(super) fn steam_list_client(&mut self, client: Option<ProcessIdentity>) -> Result<()> {
        if self.steam_list.client(client) {
            self.refresh_steam_list_presence()?;
        }
        Ok(())
    }

    pub(super) fn steam_list_catalogue_changed(&mut self) -> Result<()> {
        self.steam_list.catalogue_changed();
        self.refresh_steam_list_presence()
    }

    fn refresh_steam_list_presence(&mut self) -> Result<()> {
        if self.pages.view(ROLE) == Some(View::SteamList)
            && self.focus.active().and_then(|t| t.role) == Some(ROLE)
        {
            self.steam_list.resume_presence();
            self.render_page(ROLE)?;
        }
        Ok(())
    }

    pub(super) fn steam_list_field(&mut self, key: &str, value: &str) -> Result<()> {
        self.steam_list.library_viewer = None;
        if key == "list-back" {
            return self.steam_list_back();
        }
        if self.updater.frontend.writing() {
            self.inform("请等待 wDeck 更新完成");
            return Ok(());
        }
        if key == "list-client" {
            return self.open_full_steam_library();
        }
        if let ("list-game-details", Screen::Detail(app)) = (key, &self.steam_list.screen) {
            // Resolve again against the live record. An earlier projection may
            // predate a hide, removal or a new installation scan.
            let Some(record) = self.steam_list.library_game(*app, &self.games) else {
                return self.render_page(ROLE);
            };
            if record.hidden {
                return self.open(ROLE, Route::Hidden);
            }
            return self.open_management(
                ManagementKind::Game,
                Some(record.install.id),
                Some(View::Details(record.id())),
            );
        }
        if key == "list-pick"
            && self.steam_list.busy.is_none()
            && matches!(self.steam_list.screen, Screen::Games)
        {
            return self.steam_list_choose(None);
        }
        if !self.admit_task() {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        if let ("list-install-yes", Screen::Install(receipt)) = (key, &self.steam_list.screen) {
            self.confirm_install_from_list(*receipt)?;
        } else {
            let action = self.steam_list.act(key, value);
            match action {
                Ok(Some(name)) => return self.steam_list_choose(Some(name)),
                Ok(None) => {}
                Err(_) => self.steam_list.message = "请核对清单内容或返回再试",
            }
        }
        self.render_page(ROLE)
    }
}

impl State {
    fn act(&mut self, key: &str, value: &str) -> Result<Option<String>> {
        if self.busy.is_some() {
            return Ok(None);
        }
        self.message = "";
        match key {
            "list-new" if matches!(self.screen, Screen::Lists) => {
                self.draft(Edit::New, String::new(), String::new(), Source::Unknown)
            }
            "list-new-import" if matches!(self.screen, Screen::Lists) => self.draft(
                Edit::ImportNew,
                String::new(),
                String::new(),
                Source::Unknown,
            ),
            "list-name" if matches!(self.screen, Screen::Games) => self.draft(
                Edit::Name,
                self.selected.as_ref().context("list")?.name.clone(),
                String::new(),
                Source::Unknown,
            ),
            "list-add" if matches!(self.screen, Screen::Games) => {
                self.draft(Edit::Add, String::new(), String::new(), Source::Unknown)
            }
            "list-edit" if let Screen::Detail(id) = self.screen => {
                let game = self
                    .content
                    .as_ref()
                    .and_then(|data| data.games.get(&id))
                    .context("game")?;
                self.draft(
                    Edit::Game(id),
                    id.to_string(),
                    game.title.clone().unwrap_or_default(),
                    game.source,
                );
            }
            "list-text" | "list-title" | "list-source"
                if let Screen::Draft(draft) = &mut self.screen =>
            {
                if key == "list-text" {
                    draft.text = value.into();
                } else if key == "list-title" {
                    draft.title = value.into();
                } else {
                    draft.source = match value {
                        "0" => Source::Owned,
                        "1" => Source::Family,
                        _ => Source::Unknown,
                    };
                }
            }
            "list-draft-review" if let Screen::Draft(draft) = &mut self.screen => {
                draft.reviewed = true;
            }
            "list-draft-save"
                if let Screen::Draft(draft) = &self.screen
                    && draft.reviewed =>
            {
                match draft.edit {
                    Edit::ImportNew => {
                        return Ok(Some(
                            clean_label(&draft.text, 60).context("name")?.to_owned(),
                        ))
                    }
                    Edit::New => {
                        let name = clean_label(&draft.text, 60).context("name")?.to_owned();
                        self.write(
                            None,
                            name,
                            WriteBody::Content(Arc::new(Content::empty())),
                            Update::Edit,
                        );
                    }
                    Edit::Name => {
                        let name = clean_label(&draft.text, 60).context("name")?.to_owned();
                        let handle = self.selected.clone().context("list")?;
                        let data = self.content.clone().context("content")?;
                        self.write(Some(handle), name, WriteBody::Content(data), Update::Edit);
                    }
                    Edit::Add | Edit::Game(_) => {
                        let id = input::identifier(&draft.text).context("app")?;
                        let from_edit = matches!(draft.edit, Edit::Game(_));
                        let data = self.content.clone().context("content")?;
                        ensure!(from_edit || !data.games.contains_key(&id));
                        if let Edit::Game(expected) = draft.edit {
                            ensure!(id == expected);
                        }
                        let title = if draft.title.trim().is_empty() {
                            None
                        } else {
                            Some(clean_label(&draft.title, 120).context("title")?.to_owned())
                        };
                        let origin = data.games.get(&id).map_or(Origin::Manual, |g| g.origin);
                        let game = Game {
                            appid: id,
                            title,
                            source: draft.source,
                            origin,
                        };
                        self.write_current(WriteBody::Put(data, game), Update::Edit)?;
                    }
                }
            }
            "list-query" if matches!(self.screen, Screen::Games) => {
                let browse = self.browse_mut().context("browse")?;
                browse.query = value.to_lowercase();
                browse.page = 0;
            }
            "list-filter" if matches!(self.screen, Screen::Games) => {
                let browse = self.browse_mut().context("browse")?;
                browse.filter = match value {
                    "1" => Filter::Absent,
                    "2" => Filter::Installed,
                    "3" => Filter::Other,
                    _ => Filter::All,
                };
                browse.page = 0;
            }
            "list-prev" | "list-next" => {
                let step = |page: &mut usize| {
                    *page = if key == "list-prev" {
                        page.saturating_sub(1)
                    } else {
                        page.saturating_add(1)
                    }
                };
                match &mut self.screen {
                    Screen::Games => step(&mut self.browse_mut().context("browse")?.page),
                    Screen::Review(_, _, page, _) | Screen::Undo(_, _, page) => step(page),
                    _ => {}
                }
            }
            "list-scan" if matches!(self.screen, Screen::Games | Screen::Detail(_)) => {
                self.scan(false)
            }
            "list-install" if let Screen::Detail(app) = self.screen => {
                ensure!(self.status(app) == SteamPresenceKind::Absent);
                if let Some(client) = self.client {
                    let handle = self.selected.as_ref().context("list")?;
                    self.screen = Screen::Install(Receipt {
                        serial: Uuid::new_v4(),
                        list: (handle.id, handle.revision),
                        app,
                        client,
                    });
                } else {
                    self.message = "请先在 Steam 打开完整库，启动后回来确认";
                }
            }
            "list-remove" if let Screen::Detail(id) = self.screen => {
                self.screen = Screen::RemoveGame(id)
            }
            "list-delete" if matches!(self.screen, Screen::Games) => {
                self.screen = Screen::RemoveList
            }
            "list-delete-yes" if matches!(self.screen, Screen::RemoveList) => {
                self.write_current(
                    WriteBody::Content(Arc::new(Content::empty())),
                    Update::Delete,
                )?;
            }
            "list-remove-yes" if let Screen::RemoveGame(app) = self.screen => {
                let data = self.content.clone().context("content")?;
                self.write_current(WriteBody::Remove(data, app), Update::Edit)?;
            }
            "list-restore" if matches!(self.screen, Screen::Games) => {
                let handle = self
                    .selected
                    .as_ref()
                    .filter(|handle| handle.restorable)
                    .context("list")?
                    .clone();
                self.queue(BusyKind::Undo, Job::Undo(handle, self.content.clone()));
            }
            "list-restore-yes" if let Screen::Undo(data, _, _) = &self.screen => {
                self.write_current(WriteBody::Content(data.clone()), Update::Undo)?;
            }
            "list-replace"
                if let Screen::Review(review, name, page, replace) = &mut self.screen
                    && name.is_none()
                    && review.preview.can_replace() =>
            {
                *replace = true;
                *page = 0;
            }
            "list-merge" | "list-replace-yes"
                if let Screen::Review(review, new_name, _, replace) = &self.screen =>
            {
                let replacing = key == "list-replace-yes";
                ensure!(
                    !review.preview.games.is_empty()
                        && (!replacing || *replace && review.preview.can_replace())
                );
                if !replacing && review.changes.added.is_empty() {
                    self.message = "没有可添加的新游戏";
                    return Ok(None);
                }
                if let Some(name) = new_name.clone() {
                    self.write(
                        None,
                        name,
                        WriteBody::Import(review.clone(), None, false),
                        Update::Import,
                    );
                } else {
                    self.write_current(
                        WriteBody::Import(review.clone(), self.content.clone(), replacing),
                        Update::Import,
                    )?;
                }
            }
            _ if matches!(self.screen, Screen::Lists) && key.starts_with("list-open/") => {
                let id = Uuid::parse_str(key.trim_start_matches("list-open/"))?;
                let handle = self
                    .lists
                    .iter()
                    .find(|item| item.id == id)
                    .context("list")?
                    .clone();
                self.queue(BusyKind::Load, Job::Load(handle));
            }
            _ if matches!(self.screen, Screen::Games) && key.starts_with("list-app/") => {
                let app = key.trim_start_matches("list-app/").parse::<u32>()?;
                ensure!(self
                    .content
                    .as_ref()
                    .is_some_and(|data| data.games.contains_key(&app)));
                if let Some(browse) = self.browse_mut() {
                    browse.selected = Some(app);
                }
                self.screen = Screen::Detail(app);
            }
            _ => {}
        }
        Ok(None)
    }
}
