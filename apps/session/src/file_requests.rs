//! Session-owned file requests. Replies address a bound browser, never a foreground page.

use super::*;
use crate::pages::{download::Screen as DownloadScreen, View, DOWNLOADS, SETTINGS};
use std::{os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;
use wdeck_storage::{file_actions::ListedDirectory, fs::Dir};

const HANDOFF_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const CHECK_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Step {
    Root,
    Repair { draft: Uuid, purpose: Pick },
    Transfer { install: Uuid, purpose: Pick },
    Steam(Pick),
    Network(u64),
    DownloadFolder(DownloadScreen),
    BrowserFile { screen: DownloadScreen, patch: bool },
    DownloadFile { screen: DownloadScreen, patch: bool },
}

impl Step {
    fn purpose(&self) -> FilePurpose {
        match *self {
            Self::Root => FilePurpose::Pick(Pick::Root),
            Self::Repair { purpose, .. }
            | Self::Transfer { purpose, .. }
            | Self::Steam(purpose) => FilePurpose::Pick(purpose),
            Self::Network(request) => FilePurpose::Network(request),
            Self::DownloadFolder(_) => FilePurpose::Pick(Pick::Directory),
            Self::BrowserFile { .. } => FilePurpose::Pick(Pick::LocalFile(0)),
            Self::DownloadFile { patch, .. } => FilePurpose::Reveal { patch },
        }
    }

    fn view(&self) -> Option<View> {
        Some(match self {
            Self::Root => View::Storage,
            Self::Repair { draft, .. } => View::Repair(*draft),
            Self::Transfer { install, .. } => View::LibraryTransfer(*install),
            Self::Steam(_) => View::SteamList,
            Self::Network(_) => return None,
            Self::DownloadFolder(screen)
            | Self::BrowserFile { screen, .. }
            | Self::DownloadFile { screen, .. } => View::Download(*screen),
        })
    }

    fn accepts(&self, directory: bool) -> bool {
        match self.purpose() {
            FilePurpose::Pick(
                Pick::Root | Pick::Directory | Pick::RepairDirectory(_) | Pick::LocalDirectory(_),
            ) => directory,
            FilePurpose::Pick(Pick::LocalFile(_) | Pick::RepairEntry(_)) => !directory,
            _ => false,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    role: Role,
    epoch: Option<u64>,
    task: String,
}

#[derive(Clone, Copy)]
enum Phase {
    Opening(Instant),
    Active,
    Checking {
        generation: u64,
        until: Instant,
        uninterrupted: bool,
    },
    Retiring,
}

struct Entry {
    id: u64,
    owner: Owner,
    step: Step,
    initial: PathBuf,
    provider: Option<u64>,
    browser: Option<u64>,
    phase: Phase,
    display: bool,
    serial: Option<u64>,
    page: Option<PickPage>,
}

#[derive(Default)]
pub(super) struct Requests {
    next: u64,
    entries: Vec<Entry>,
    current: Option<(u64, u64)>,
    ordinary: Option<Ordinary>,
    visit: Option<Visit>,
    browser_check: Option<(u64, Check)>,
}

struct Visit {
    request: u64,
    owner: Owner,
    view: Option<View>,
    provider: Option<u64>,
}

enum Ordinary {
    Open(Option<PathBuf>),
    Reveal(PathBuf),
}

struct Receipt {
    owner: Owner,
    step: Step,
    initial: PathBuf,
    provider: Option<u64>,
}

impl Requests {
    pub(super) fn ordinary_browser(&self, provider: u64, browser: u64) -> bool {
        (!self
            .entries
            .iter()
            .any(|entry| entry.provider == Some(provider))
            || self.current == Some((provider, browser)))
            && !self
                .entries
                .iter()
                .any(|entry| entry.provider == Some(provider) && entry.browser == Some(browser))
    }
    // A submitted selection may commit a new root on completion. A tab
    // that is merely displaying choices has no such write in flight.
    pub(super) fn checking_selection(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.phase, Phase::Checking { .. }))
    }

    pub(super) fn open_selections(&self) -> impl Iterator<Item = (u64, FilePurpose)> + '_ {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.phase, Phase::Opening(_) | Phase::Active))
            .map(|entry| (entry.id, entry.step.purpose()))
    }

    pub(super) fn has_delegation(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| !matches!(entry.phase, Phase::Retiring))
    }

    #[cfg(test)]
    pub(super) fn pending_for(&self, role: Role) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.owner.role == role && !matches!(entry.phase, Phase::Retiring))
    }

    fn reserve(&mut self, owner: Owner, step: Step, initial: PathBuf) -> Option<u64> {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|item| item.owner == owner && item.step == step)
        {
            if entry.initial != initial || matches!(entry.phase, Phase::Retiring) {
                return None;
            }
            entry.display = true;
            return Some(entry.id);
        }
        if self.entries.len() >= FILE_REQUESTS {
            return None;
        }
        self.next = self.next.checked_add(1)?;
        self.entries.push(Entry {
            id: self.next,
            owner,
            step,
            initial,
            provider: None,
            browser: None,
            phase: Phase::Opening(Instant::now() + HANDOFF_TIMEOUT),
            display: true,
            serial: None,
            page: None,
        });
        Some(self.next)
    }

    pub(super) fn offer(&mut self, epoch: u64) -> Vec<Event> {
        let mut offered = Vec::new();
        for entry in &mut self.entries {
            if !entry.display
                || matches!(entry.phase, Phase::Retiring)
                || entry.provider.is_some_and(|provider| provider != epoch)
            {
                continue;
            }
            entry.provider = Some(epoch);
            entry.display = false;
            offered.push(Event::FileRequest {
                request: entry.id,
                purpose: entry.step.purpose(),
                path: entry.initial.clone(),
            });
        }
        offered
    }

    fn bind(&mut self, id: u64, provider: u64, browser: u64) -> bool {
        if browser == 0
            || self.entries.iter().any(|item| {
                item.id != id && item.provider == Some(provider) && item.browser == Some(browser)
            })
        {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.id == id
                && entry.provider == Some(provider)
                && entry.browser.is_none_or(|prior| prior == browser)
                && !matches!(entry.phase, Phase::Retiring)
        }) else {
            return false;
        };
        if entry.browser.is_none() {
            entry.browser = Some(browser);
            entry.phase = Phase::Active;
        }
        self.activate(provider, Some(browser));
        true
    }

    fn activate(&mut self, provider: u64, browser: Option<u64>) {
        self.current = browser.map(|browser| (provider, browser));
        for entry in &mut self.entries {
            if entry.provider == Some(provider) && entry.browser != browser {
                if let Phase::Checking { uninterrupted, .. } = &mut entry.phase {
                    *uninterrupted = false;
                }
            }
        }
    }

    fn accepts(&self, id: u64, provider: u64, browser: u64) -> bool {
        self.current == Some((provider, browser))
            && self.entries.iter().any(|entry| {
                entry.id == id
                    && entry.provider == Some(provider)
                    && entry.browser == Some(browser)
                    && matches!(entry.phase, Phase::Active | Phase::Checking { .. })
            })
    }

    fn settle(&mut self, id: u64) -> Option<Receipt> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id == id && !matches!(entry.phase, Phase::Retiring))?;
        let entry = &mut self.entries[index];
        entry.phase = Phase::Retiring;
        entry.page = None;
        let receipt = Receipt {
            owner: entry.owner.clone(),
            step: entry.step.clone(),
            initial: std::mem::take(&mut entry.initial),
            provider: entry.provider,
        };
        if receipt.provider.is_none() {
            self.entries.remove(index);
        }
        Some(receipt)
    }

    fn ack(&mut self, id: u64, provider: u64) -> bool {
        let Some(index) = self.entries.iter().position(|entry| {
            entry.id == id
                && entry.provider == Some(provider)
                && matches!(entry.phase, Phase::Retiring)
        }) else {
            return false;
        };
        let retired = self.entries.remove(index);
        if retired.provider.zip(retired.browser) == self.current {
            self.current = None;
        }
        true
    }

    pub(super) fn browsing(&mut self, epoch: u64, request: &BrowseRequest) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.provider == Some(epoch)
                && entry.browser == Some(request.browser)
                && matches!(entry.step.purpose(), FilePurpose::Pick(_))
        }) else {
            return false;
        };
        if let Phase::Checking { uninterrupted, .. } = &mut entry.phase {
            *uninterrupted = false;
        }
        if !matches!(entry.phase, Phase::Active) || request.file.is_some() {
            return false;
        }
        entry.serial = Some(request.serial);
        entry.page = None;
        true
    }

    pub(super) fn listed(&mut self, epoch: u64, page: &Listing, proof: PickPage) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.provider == Some(epoch)
                && entry.browser == Some(page.browser)
                && entry.serial == Some(page.serial)
                && matches!(entry.phase, Phase::Active)
        }) {
            entry.page = Some(proof);
        }
    }

    #[cfg(test)]
    pub(super) fn last_pick(&self) -> Option<Pick> {
        self.entries.iter().rev().find_map(|entry| {
            if matches!(entry.phase, Phase::Retiring) {
                return None;
            }
            match entry.step.purpose() {
                FilePurpose::Pick(pick) => Some(pick),
                FilePurpose::Network(_) | FilePurpose::Reveal { .. } => None,
            }
        })
    }
}

/// Only the visible slice of each selectable directory is retained. Location
/// shortcuts must first be opened so they refer to a real mounted directory.
pub(crate) struct PickPage {
    parent: PathBuf,
    pub(super) remote: bool,
    binding: ListedDirectory,
    rows: Vec<(PathBuf, u64, bool)>,
}

impl PickPage {
    pub(crate) fn from_snapshot(page: &Listing, snapshot: &wdeck_browse::Snapshot) -> Option<Self> {
        Self::import_page(page, snapshot).filter(|proof| !proof.remote)
    }

    /// Import may read an existing system mount. This never authorizes
    /// file actions or an ordinary delegated picker on that mount.
    pub(super) fn import_page(page: &Listing, snapshot: &wdeck_browse::Snapshot) -> Option<Self> {
        let parent = page.parent.clone()?;
        let remote = wdeck_browse::uses_remote_lane(&parent);
        let (binding, inodes) = snapshot.page_rows(page)?;
        let rows = page
            .entries
            .iter()
            .zip(inodes)
            .map(|(item, &inode)| (item.path.clone(), inode, item.directory))
            .collect();
        Some(Self {
            parent,
            remote,
            binding,
            rows,
        })
    }

    pub(super) fn choice(&self, choice: FileChoice) -> Option<Check> {
        let child = match choice {
            FileChoice::Current => None,
            FileChoice::Row(index) => Some(self.rows.get(index)?.clone()),
        };
        Some(Check {
            parent: self.parent.clone(),
            remote: self.remote,
            binding: self.binding,
            child,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Check {
    parent: PathBuf,
    pub(super) remote: bool,
    binding: ListedDirectory,
    child: Option<(PathBuf, u64, bool)>,
}

impl Check {
    /// Only the directory itself can be relisted. A row still needs its
    /// original parent stamp and inode before it can be entered.
    pub(super) fn listed_directory(&self) -> Option<ListedDirectory> {
        self.child.is_none().then_some(self.binding)
    }

    pub(super) fn path(&self) -> PathBuf {
        match &self.child {
            Some((relative, ..)) => self.parent.join(relative),
            None => self.parent.clone(),
        }
    }

    pub(super) fn directory(&self) -> bool {
        self.child
            .as_ref()
            .is_none_or(|(_, _, directory)| *directory)
    }

    pub(crate) fn verify(self) -> Option<PickedPath> {
        if wdeck_browse::uses_remote_lane(&self.parent) != self.remote {
            return None;
        }
        let parent = Dir::open(&self.parent).ok()?;
        if ListedDirectory::from_dir(&parent).ok()? != self.binding {
            return None;
        }
        let directory = self.directory();
        let path = if let Some((relative, inode, _)) = self.child {
            let name = relative.file_name()?;
            if Path::new(name) != relative {
                return None;
            }
            let metadata = if directory {
                parent.child(name).ok()?.metadata().ok()?
            } else {
                parent.read(name).ok()?.metadata().ok()?
            };
            if metadata.ino() != inode
                || metadata.is_dir() != directory
                || (!directory && !metadata.is_file())
            {
                return None;
            }
            self.parent.join(relative)
        } else {
            self.parent.clone()
        };
        let current = Dir::open(&self.parent).ok()?;
        if ListedDirectory::from_dir(&current).ok()? != self.binding {
            return None;
        }
        Some(PickedPath {
            path,
            directory,
            entry_hint: None,
        })
    }
}

impl Core {
    pub(super) fn open_files(&mut self, path: Option<PathBuf>) -> Result<()> {
        self.open_ordinary_files(Ordinary::Open(path))
    }

    pub(super) fn locate_download_file(&mut self, path: PathBuf) -> Result<()> {
        self.open_ordinary_files(Ordinary::Reveal(path))
    }

    fn open_ordinary_files(&mut self, action: Ordinary) -> Result<()> {
        self.end_file_visit();
        let source = self
            .focus
            .base()
            .filter(|_| self.focus.confirmed && !matches!(action, Ordinary::Open(None)))
            .and_then(|base| base.role)
            .filter(|role| *role != Role::Files && !role.is_layer());
        if let Some(role) = source {
            let request = self
                .file_requests
                .next
                .checked_add(1)
                .context("file visit exhausted")?;
            self.file_requests.next = request;
            self.file_requests.visit = Some(Visit {
                request,
                owner: self.source(role),
                view: self.pages.view(role),
                provider: None,
            });
        }
        self.file_requests.ordinary = Some(action);
        if let Err(error) = self.open_task("files") {
            self.file_requests.ordinary = None;
            self.end_file_visit();
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn end_file_visit(&mut self) {
        if let Some(visit) = self.file_requests.visit.take() {
            if visit.provider.is_some() && visit.provider == self.ui.epoch(Role::Files) {
                self.ui.emit(Role::Files, Event::EndFileVisit);
            }
        }
    }

    // Nested destinations can temporarily cover Files. Consume the visit
    // only after the original caller actually becomes the base again.
    pub(super) fn file_base_changed(&mut self, task: &str) {
        if self
            .file_requests
            .visit
            .as_ref()
            .is_some_and(|v| v.provider.is_some() && v.owner.task == task)
        {
            self.end_file_visit();
        }
    }

    pub(super) fn return_file_visit(
        &mut self,
        epoch: u64,
        generation: u64,
        request: u64,
    ) -> Result<()> {
        if !self.accepts_page_reply(Role::Files, generation)
            || self.patch_picker_ticket(Role::Files).is_some()
        {
            return Ok(());
        }
        let Some(visit) = self
            .file_requests
            .visit
            .as_ref()
            .filter(|v| v.request == request && v.provider == Some(epoch))
        else {
            return Ok(());
        };
        let owner = &visit.owner;
        let role = owner.role;
        let valid = self.ui.epoch(role) == owner.epoch
            && self.return_target_live(&owner.task)
            && match (role, &visit.view) {
                (SETTINGS, Some(v)) => self.pages.settings_current(role, v),
                (_, Some(v)) if role.is_management() => self.pages.tool_top(role, &owner.task, v),
                _ => self.pages.view_ref(role) == visit.view.as_ref(),
            };
        if !valid {
            // The caller vanished. Do not close an ordinary tab (or the
            // whole client) on the authority of the old navigation request.
            self.end_file_visit();
            return self.show_home();
        }
        let task = owner.task.clone();
        self.resume_management_source(&task)
    }

    fn source(&self, role: Role) -> Owner {
        let task = self
            .focus
            .base()
            .filter(|base| base.role == Some(role))
            .map(|base| base.task.clone())
            .or_else(|| self.pages.management_task(role).map(str::to_owned))
            .unwrap_or_else(|| role.task().to_owned());
        Owner {
            role,
            epoch: self.ui.epoch(role),
            task,
        }
    }

    fn step_live(&self, owner: &Owner, step: &Step) -> bool {
        if self.ui.epoch(owner.role) != owner.epoch {
            return false;
        }
        if owner.role.is_management()
            && (self.management.role(&owner.task) != Some(owner.role)
                || step.view().is_none_or(|v| {
                    if owner.role == SETTINGS {
                        !self.pages.settings_current(SETTINGS, &v)
                    } else {
                        !self.pages.tool_contains(owner.role, &owner.task, &v)
                    }
                }))
        {
            return false;
        }
        match *step {
            Step::Root => {
                owner.role == pages::STORAGE && self.pages.contains_view(owner.role, &View::Storage)
            }
            Step::Repair { draft, purpose } => {
                self.repair_picker_owner(purpose)
                    .is_some_and(|(id, install)| {
                        id == draft && self.management.install(&owner.task) == Some(install)
                    })
            }
            Step::Transfer { install, purpose } => {
                owner.role == pages::STORAGE
                    && self
                        .pages
                        .contains_view(owner.role, &View::LibraryTransfer(install))
                    && self.transfers.picker_matches(install, purpose)
            }
            Step::Steam(purpose) => {
                owner.role == crate::steam_list::ROLE
                    && self.pages.contains_view(owner.role, &View::SteamList)
                    && self.steam_list_picker_matches(purpose)
            }
            Step::Network(_) => true,
            Step::DownloadFolder(DownloadScreen::Settings) if owner.role == SETTINGS => true,
            Step::DownloadFolder(screen @ (DownloadScreen::Add | DownloadScreen::Settings))
            | Step::DownloadFile { screen, .. } => {
                owner.role == DOWNLOADS
                    && self
                        .pages
                        .tool_top(DOWNLOADS, &owner.task, &View::Download(screen))
            }
            Step::BrowserFile {
                screen: screen @ DownloadScreen::Firefox(id, g, r, _),
                ..
            } => {
                owner.role == DOWNLOADS
                    && self
                        .pages
                        .tool_top(DOWNLOADS, &owner.task, &View::Download(screen))
                    && self.browser_downloads.completed_file(id, g, r).is_some()
            }
            Step::BrowserFile { .. } | Step::DownloadFolder(_) => false,
        }
    }

    /// Domain steps own their own version/ticket. Reopening exactly that
    /// step reuses the original request, even after an unrelated page refresh.
    pub(super) fn request_file_pick(
        &mut self,
        role: Role,
        step: Step,
        path: PathBuf,
    ) -> Result<()> {
        self.file_request_tick()?;
        let owner = self.source(role);
        if !self.step_live(&owner, &step) {
            return Ok(());
        }
        let existing = self.file_requests.entries.iter().any(|entry| {
            entry.owner == owner && entry.step == step && !matches!(entry.phase, Phase::Retiring)
        });
        let Some(request) = self.file_requests.reserve(owner, step.clone(), path) else {
            if existing {
                self.inform("原选择仍在进行，位置已变化，请先完成原选择");
                return Ok(());
            }
            self.return_selection(role, &step, None)?;
            self.inform("已有两项文件选择，请先完成其中一项");
            return Ok(());
        };
        self.end_file_visit();
        self.file_requests.ordinary = None;
        if self.go("files").is_err() {
            self.complete_file_request(request, None, false)?;
            self.inform("无法打开文件管理，请稍后重试");
        }
        Ok(())
    }

    pub(super) fn request_network_tab(
        &mut self,
        owner_role: Role,
        owner_task: String,
        request: u64,
    ) -> Result<bool> {
        self.file_request_tick()?;
        let owner = self.source(owner_role);
        if owner.task != owner_task {
            return Ok(false);
        }
        let Some(id) = self
            .file_requests
            .reserve(owner, Step::Network(request), PathBuf::new())
        else {
            return Ok(false);
        };
        self.end_file_visit();
        self.file_requests.ordinary = None;
        if self.go("files").is_err() {
            self.retire_file_request(id);
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn network_tab_active(&self, request: u64, epoch: u64, browser: u64) -> bool {
        self.file_requests.entries.iter().any(|entry| {
            entry.step == Step::Network(request)
                && self.file_requests.accepts(entry.id, epoch, browser)
        })
    }

    pub(super) fn retire_network_tab(&mut self, request: u64) {
        if let Some(id) = self
            .file_requests
            .entries
            .iter()
            .find(|entry| entry.step == Step::Network(request))
            .map(|entry| entry.id)
        {
            self.retire_file_request(id);
        }
    }

    pub(super) fn retire_patch_grid(&mut self) {
        if self.patch_picker_ticket(Role::Files).is_some() {
            self.forget_file_patch();
            self.ui.emit(Role::Files, Event::Patch(None));
        }
    }

    pub(super) fn show_file_requests(&mut self) {
        let Some(epoch) = self.ui.epoch(Role::Files) else {
            return;
        };
        let offered = self.file_requests.offer(epoch);
        if self.patch_picker_ticket(Role::Files).is_some() {
            // Restoring the suspended tab keeps its picker. A new destination
            // must retire the picker before the client can bind another tab.
            if offered.is_empty()
                && matches!(
                    self.file_requests.ordinary,
                    None | Some(Ordinary::Open(None))
                )
            {
                self.file_requests.ordinary = None;
                return;
            }
            self.retire_patch_grid();
        }
        for event in offered {
            self.ui.emit(Role::Files, event);
        }
        if let Some(action) = self.file_requests.ordinary.take() {
            let reveal = matches!(action, Ordinary::Reveal(_));
            let event = match action {
                Ordinary::Open(None) => Event::OpenFiles,
                Ordinary::Open(Some(path)) | Ordinary::Reveal(path) => {
                    if let Some(visit) = self.file_requests.visit.as_mut() {
                        visit.provider = Some(epoch);
                        Event::VisitFiles {
                            request: visit.request,
                            path,
                            reveal,
                        }
                    } else if reveal {
                        Event::RevealFile(path)
                    } else {
                        Event::OpenPath(path)
                    }
                }
            };
            self.ui.emit(Role::Files, event);
        } else if self.file_requests.entries.is_empty() {
            self.ui.emit(Role::Files, Event::OpenFiles);
        }
    }

    fn retire_file_request(&mut self, id: u64) -> Option<Receipt> {
        let receipt = self.file_requests.settle(id)?;
        if let Some(provider) = receipt.provider {
            if self.ui.epoch(Role::Files) == Some(provider) {
                self.ui.emit(Role::Files, Event::RetireFileRequest(id));
            } else {
                self.file_requests.ack(id, provider);
            }
        }
        Some(receipt)
    }

    pub(super) fn withdraw_file_view(&mut self, role: Role, view: &View) {
        let ids: Vec<_> = self
            .file_requests
            .entries
            .iter()
            .filter(|entry| {
                entry.owner.role == role
                    && (!role.is_management()
                        || role == SETTINGS
                        || self.pages.management_task(role) == Some(entry.owner.task.as_str()))
                    && entry.step.view().as_ref() == Some(view)
            })
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            self.retire_file_request(id);
        }
    }

    pub(super) fn withdraw_file_task(&mut self, task: &str) {
        let ids: Vec<_> = self
            .file_requests
            .entries
            .iter()
            .filter(|entry| entry.owner.task == task)
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            self.retire_file_request(id);
        }
    }

    pub(super) fn withdraw_file_client(&mut self, role: Role) {
        let ids: Vec<_> = self
            .file_requests
            .entries
            .iter()
            .filter(|entry| entry.owner.role == role)
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            self.retire_file_request(id);
        }
    }

    pub(super) fn close_file_provider(&mut self) -> Result<()> {
        // A new Files client reuses the same task name.
        self.management.forget_source(Role::Files.task());
        self.imports.forget_source(Role::Files.task());
        self.file_requests.ordinary = None;
        self.file_requests.current = None;
        self.file_requests.visit = None;
        let pending = std::mem::take(&mut self.file_requests.entries);
        for entry in pending {
            if !matches!(entry.phase, Phase::Retiring)
                && self.step_live(&entry.owner, &entry.step)
                && self
                    .return_selection(entry.owner.role, &entry.step, None)
                    .is_err()
            {
                self.inform("文件管理已关闭，请重新选择");
            }
        }
        Ok(())
    }

    pub(super) fn file_request_tick(&mut self) -> Result<()> {
        if self.file_requests.entries.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let mut expired = Vec::new();
        for entry in &self.file_requests.entries {
            if matches!(entry.phase, Phase::Retiring) {
                continue;
            }
            if !self.step_live(&entry.owner, &entry.step) {
                expired.push((entry.id, false));
            } else if matches!(entry.phase, Phase::Opening(until) | Phase::Checking { until, .. } if now >= until)
            {
                expired.push((entry.id, true));
            }
        }
        for (id, timed_out) in expired {
            if timed_out {
                self.complete_file_request(id, None, false)?;
                self.inform("文件选择未能就绪，请重新选择");
            } else {
                self.retire_file_request(id);
            }
        }
        Ok(())
    }

    // Delivery to Files and provider cleanup are connection-scoped. Only the
    // Finish and Return commands pass through the focused page/input permission check.
    pub(super) fn file_tab_lifecycle(&mut self, epoch: u64, command: FileTabCommand) -> Result<()> {
        match command {
            FileTabCommand::Opened { request, browser } => {
                let Some(entry) = self
                    .file_requests
                    .entries
                    .iter()
                    .find(|entry| entry.id == request && entry.provider == Some(epoch))
                else {
                    self.ui.emit(Role::Files, Event::RetireFileRequest(request));
                    return Ok(());
                };
                if matches!(entry.phase, Phase::Retiring) {
                    self.ui.emit(Role::Files, Event::RetireFileRequest(request));
                    return Ok(());
                }
                if !self.step_live(&entry.owner, &entry.step) {
                    self.retire_file_request(request);
                    return Ok(());
                }
                let notify = match entry.step {
                    Step::Network(id) if entry.browser.is_none() => Some(id),
                    _ => None,
                };
                if self.file_requests.bind(request, epoch, browser) {
                    if let Some(id) = notify {
                        self.network_tab_ready(id, browser);
                    }
                }
            }
            FileTabCommand::Current { browser } => {
                self.file_requests.activate(epoch, browser);
            }
            FileTabCommand::Busy { request } => {
                if self.file_requests.entries.iter().any(|entry| {
                    entry.id == request
                        && entry.provider == Some(epoch)
                        && matches!(entry.phase, Phase::Opening(_))
                }) {
                    self.complete_file_request(request, None, false)?;
                    self.inform("文件管理暂时无法接收选择，请稍后重试");
                }
            }
            FileTabCommand::Closed { request, empty } => {
                if self.file_requests.ack(request, epoch)
                    && empty
                    && self.patch_picker_ticket(Role::Files).is_none()
                    && self.file_requests.entries.is_empty()
                    && self.file_requests.ordinary.is_none()
                {
                    let active = self
                        .focus
                        .base()
                        .is_some_and(|base| base.role == Some(Role::Files));
                    let leaving = self
                        .focus
                        .target
                        .as_ref()
                        .is_some_and(|scene| scene.base.role != Some(Role::Files))
                        || self
                            .waiting
                            .as_ref()
                            .is_some_and(|(role, ..)| *role != Role::Files);
                    let entering = self
                        .focus
                        .target
                        .as_ref()
                        .is_some_and(|scene| scene.base.role == Some(Role::Files))
                        || self
                            .waiting
                            .as_ref()
                            .is_some_and(|(role, ..)| *role == Role::Files);
                    self.retire_files()?;
                    if !leaving && self.control.leaving.is_none() {
                        if active {
                            self.base_closed("files")?;
                        } else if entering {
                            self.go("home")?;
                        } else {
                            self.retire_client(Role::Files);
                        }
                        self.cards();
                    }
                }
            }
            FileTabCommand::Finish { .. } | FileTabCommand::Return { .. } => {}
        }
        Ok(())
    }

    pub(super) fn finish_file_request(
        &mut self,
        epoch: u64,
        generation: u64,
        request: u64,
        browser: u64,
        serial: u64,
        selection: Option<FileChoice>,
    ) -> Result<()> {
        if !self.file_requests.accepts(request, epoch, browser) {
            return Ok(());
        }
        let Some(choice) = selection else {
            return self.complete_file_request(request, None, true);
        };
        let Some(entry) = self.file_requests.entries.iter_mut().find(|entry| {
            entry.id == request
                && matches!(entry.phase, Phase::Active)
                && entry.serial == Some(serial)
        }) else {
            return Ok(());
        };
        let choice = entry.page.as_ref().and_then(|page| page.choice(choice));
        if let Some(check) = choice.filter(|check| entry.step.accepts(check.directory())) {
            if matches!(entry.step, Step::BrowserFile { .. }) && !check.remote {
                self.file_requests.browser_check = Some((request, check.clone()));
            }
            entry.phase = Phase::Checking {
                generation,
                until: Instant::now() + CHECK_TIMEOUT,
                uninterrupted: true,
            };
            if self
                .workers
                .queue(Work::VerifyFile(request, Box::new(check)))
            {
                return Ok(());
            }
        }
        self.inform("选择的位置已失效或无法核对，请重新选择");
        self.complete_file_request(request, None, true)
    }

    pub(super) fn verified_file(&mut self, id: u64, selection: Option<PickedPath>) -> Result<()> {
        let Some(entry) = self
            .file_requests
            .entries
            .iter()
            .find(|entry| entry.id == id)
        else {
            return Ok(());
        };
        let Phase::Checking {
            generation,
            until,
            uninterrupted,
        } = entry.phase
        else {
            return Ok(());
        };
        let active = uninterrupted
            && self.focus.page_receiver(generation, Role::Files) == Some(Role::Files)
            && self.monitor.seat.accepts_input()
            && !self.control.idle.input_blocked()
            && self.control.leaving.is_none()
            && self.ui.epoch(Role::Files) == entry.provider
            && entry.provider.zip(entry.browser) == self.file_requests.current;
        let requires_focus = matches!(
            entry.step,
            Step::Root | Step::DownloadFolder(_) | Step::BrowserFile { .. }
        );
        let result = selection.filter(|_| (active || !requires_focus) && Instant::now() < until);
        if active && result.is_none() {
            self.inform("目录、挂载或文件已变化，请重新选择");
        }
        self.complete_file_request(id, result, active)
    }

    fn complete_file_request(
        &mut self,
        id: u64,
        selection: Option<PickedPath>,
        return_to_owner: bool,
    ) -> Result<()> {
        let Some(receipt) = self.retire_file_request(id) else {
            return Ok(());
        };
        if !self.step_live(&receipt.owner, &receipt.step) {
            return Ok(());
        }
        let owner = receipt.owner;
        let target = receipt.step.view();
        let mut selection = selection;
        if receipt.step == Step::Root
            && selection.is_some()
            && (!self.admit_task() || self.workflow.root() != receipt.initial)
        {
            selection = None;
            self.inform("游戏库位置或任务状态已变化，请重新选择");
        }
        let id_of_request = id;
        if let Step::BrowserFile {
            screen: DownloadScreen::Firefox(id, g, r, _),
            patch,
        } = receipt.step
        {
            if let Some(item) = selection.as_ref().filter(|v| !v.directory) {
                let current = self
                    .browser_downloads
                    .completed_file(id, g, r)
                    .filter(|t| item.path.file_name() == Some(t.name.as_ref()));
                if let Some((_, check)) = self
                    .file_requests
                    .browser_check
                    .take_if(|(n, _)| *n == id_of_request && current.is_some())
                {
                    self.resume_management_source(&owner.task)?;
                    self.browser_downloads
                        .defer_selection(check, (id, g, r), patch, owner.task);
                    return Ok(());
                }
                self.inform("文件或 Firefox 下载已变化，请重新选择");
            }
        }
        if self
            .return_selection(owner.role, &receipt.step, selection)
            .is_err()
        {
            self.inform("文件选择未能应用，请重新核对");
        }
        // A parked owner's task may no longer be the role's displayed task.
        // Never interpret the current projection of another installation as
        // the recipient of this operation.
        let top = target.as_ref().is_some_and(|view| {
            if owner.role.is_management() && owner.role != SETTINGS {
                self.management.role(&owner.task) == Some(owner.role)
                    && self.pages.tool_top(owner.role, &owner.task, view)
            } else {
                self.pages.view(owner.role).as_ref() == Some(view)
            }
        });
        if return_to_owner && top && self.ui.epoch(owner.role) == owner.epoch {
            self.resume_management_source(&owner.task)?;
        }
        Ok(())
    }

    fn return_selection(
        &mut self,
        role: Role,
        step: &Step,
        selection: Option<PickedPath>,
    ) -> Result<()> {
        match *step {
            Step::Root => {
                if let Some(selected) = selection.filter(|item| item.directory) {
                    self.choose_root(selected.path)?;
                }
            }
            Step::Repair { draft, purpose } => self.repair_selection(draft, purpose, selection)?,
            Step::Transfer { install, purpose } => {
                self.transfer_selected(install, purpose, selection)?;
            }
            Step::Steam(purpose) => self.steam_list_picked(purpose, selection)?,
            Step::Network(request) => self.network_tab_unavailable(request)?,
            Step::DownloadFolder(_) => {
                if let Some(selected) = selection.filter(|item| item.directory) {
                    self.selected_download_directory(role, selected.path)?;
                }
            }
            Step::DownloadFile { .. } | Step::BrowserFile { .. } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(book: &mut Requests, owner: u64, purpose: Pick) -> u64 {
        book.reserve(
            Owner {
                role: Role::Home,
                epoch: Some(owner),
                task: "home".into(),
            },
            Step::Transfer {
                install: uuid::Uuid::from_u128(owner as u128),
                purpose,
            },
            PathBuf::new(),
        )
        .unwrap()
    }

    #[test]
    fn download_folder_and_file_requests_grant_different_operations() {
        let directory = Step::DownloadFolder(DownloadScreen::Settings);
        let file = Step::DownloadFile {
            screen: DownloadScreen::List,
            patch: true,
        };
        assert!(directory.accepts(true));
        assert!(!directory.accepts(false));
        assert!(!file.accepts(false) && !file.accepts(true));
        let mut book = Requests::default();
        let owner = |role| Owner {
            role,
            epoch: Some(9),
            task: role.task().to_owned(),
        };
        let folder_id = book
            .reserve(owner(SETTINGS), directory, PathBuf::new())
            .unwrap();
        let file_id = book
            .reserve(owner(DOWNLOADS), file, "/collection/new.7z".into())
            .unwrap();
        assert!(matches!(
            book.offer(3).as_slice(),
            [
                Event::FileRequest {
                    purpose: FilePurpose::Pick(Pick::Directory),
                    ..
                },
                Event::FileRequest {
                    purpose: FilePurpose::Reveal { patch: true },
                    ..
                },
            ]
        ));
        assert!(book.bind(folder_id, 3, 1));
        assert!(book.bind(file_id, 3, 2));
        assert!(!book.accepts(folder_id, 3, 1));
        assert!(!book.browsing(
            3,
            &BrowseRequest {
                browser: 2,
                serial: 99,
                ..Default::default()
            }
        ));
        assert_eq!(book.settle(file_id).unwrap().owner.role, DOWNLOADS);
        assert_eq!(book.settle(folder_id).unwrap().owner.role, SETTINGS);
    }

    #[test]
    fn ordinary_files_without_delegates_need_no_delegation_event() {
        let mut book = Requests::default();
        assert!(book.ordinary_browser(42, 1));
        book.activate(41, Some(2));
        assert!(book.ordinary_browser(42, 1));
    }

    #[test]
    #[ignore = "requires isolated Xvfb and built Files"]
    fn storage_actor_ordinary_folder_returns_only_to_its_live_origin() -> Result<()> {
        ordinary_folder_return(true)?;
        ordinary_folder_return(false)
    }

    fn ordinary_folder_return(live: bool) -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated only");
        if !crate::test_process::isolated()? {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        core.open(Role::Home, Route::Storage)?;
        let task = pages::present_actor(&mut core, pages::STORAGE)?;
        let files = Role::Files;
        core.ui
            .start(&core.paths.bin, files, &core.theme, &core.status)?;
        core.open_files(Some(temp.path().into()))?;
        let epoch = core.ui.epoch(files).context("missing Files")?;
        core.waiting.take();
        core.focus.current = Some(focus::Scene {
            base: focus::Target::ui(files, files.app_id(), files.task().into()),
            layer: None,
        });
        core.focus.phase = focus::Phase::Idle;
        core.focus.confirmed = true;
        core.show_file_requests();
        let visit = core.file_requests.visit.as_ref().unwrap();
        assert_eq!(visit.provider, Some(epoch));
        assert_eq!(visit.owner.task, task);
        assert_eq!(visit.view, Some(View::Storage));
        assert!(!core.file_requests.has_delegation());
        let request = visit.request;
        core.file_base_changed("settings");
        core.file_base_changed(files.task());
        assert_eq!(core.file_requests.visit.as_ref().unwrap().request, request);
        let generation = core.focus.epoch;
        core.return_file_visit(epoch + 1, generation, request)?;
        core.return_file_visit(epoch, generation + 1, request)?;
        core.return_file_visit(epoch, generation, request + 1)?;
        assert!(core.waiting.is_none());
        if !live {
            let owner = &mut core.file_requests.visit.as_mut().unwrap().owner;
            owner.epoch = Some(owner.epoch.unwrap_or_default() + 1);
            core.return_file_visit(epoch, generation, request)?;
            assert!(core.file_requests.visit.is_none());
            assert_eq!(core.ui.epoch(files), Some(epoch));
            assert_eq!(
                pages::present_actor(&mut core, Role::Home)?,
                Role::Home.task()
            );
            return Ok(());
        }
        core.return_file_visit(epoch, generation, request)?;
        assert_eq!(pages::present_actor(&mut core, pages::STORAGE)?, task);
        core.file_base_changed(&task);
        assert!(core.file_requests.visit.is_none());
        assert_eq!(core.pages.view(pages::STORAGE), Some(View::Storage));
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated Xvfb and built Files"]
    fn patch_actor_a_new_file_request_retires_the_grid_and_releases_its_tab() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        let files = Role::Files;
        core.ui
            .start(&core.paths.bin, files, &core.theme, &core.status)?;
        let epoch = core.ui.epoch(files).unwrap();
        core.focus.current = Some(focus::Scene {
            base: focus::Target::ui(files, files.app_id(), files.task().into()),
            layer: None,
        });
        core.focus.phase = focus::Phase::Idle;
        core.focus.confirmed = true;
        let path = temp.path().join("sources");
        fs::create_dir_all(path.join("patch"))?;
        let req = BrowseRequest {
            path: path.clone(),
            browser: 7,
            serial: 12,
            ..Default::default()
        };
        core.file_action(epoch, FileActionCommand::Browser(Some(7)))?;
        assert!(core.files_tasks.browsing(epoch, &req));
        core.local_sources.files(epoch, &req);
        let snapshot = wdeck_browse::scan(&req, &path, &path, None, || true).unwrap();
        let listing = snapshot.page(&req);
        let proof = PickPage::from_snapshot(&listing, &snapshot).unwrap();
        core.local_sources.listed(files, epoch, &listing, proof);
        core.patch_command(
            files,
            epoch,
            PatchCommand::FromFiles {
                browser: 7,
                serial: 12,
                row: 0,
            },
        )?;
        let ticket = core.patch_picker_ticket(files).context("missing grid")?;
        core.assert_power_draft("游戏补丁");
        core.show_file_requests();
        assert_eq!(core.patch_picker_ticket(files), Some(ticket));
        let delegated = request(&mut core.file_requests, 1, Pick::Source);
        core.show_file_requests();
        assert!(core.patch_picker_ticket(files).is_none());
        assert!(core.file_requests.bind(delegated, epoch, 9));
        core.assert_power_draft("文件管理");
        assert!(!core.file_requests.checking_selection());
        core.file_requests.entries[0].phase = Phase::Checking {
            generation: 1,
            until: Instant::now() + CHECK_TIMEOUT,
            uninterrupted: true,
        };
        assert!(core.file_requests.checking_selection());
        assert!(core.retire_file_request(delegated).is_some());
        core.file_tab_lifecycle(
            epoch,
            FileTabCommand::Closed {
                request: delegated,
                empty: false,
            },
        )?;
        assert!(core.file_requests.entries.is_empty());
        core.patch_command(
            files,
            epoch,
            PatchCommand::Act {
                ticket,
                action: PatchAction::Select(0),
            },
        )?;
        assert!(core.patch_picker_ticket(files).is_none());
        Ok(())
    }

    #[test]
    fn local_selection_rechecks_the_listed_directory_and_row() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("listed");
        fs::create_dir(&parent).unwrap();
        let file = parent.join("sample");
        fs::write(&file, b"original").unwrap();
        let listing = || {
            let request = BrowseRequest {
                path: parent.clone(),
                browser: 10,
                serial: 2,
                ..Default::default()
            };
            let snapshot =
                wdeck_browse::scan(&request, root.path(), root.path(), None, || true).unwrap();
            PickPage::from_snapshot(&snapshot.page(&request), &snapshot).unwrap()
        };
        let page = listing();
        assert!(page.choice(FileChoice::Row(1)).is_none());
        let selected = page.choice(FileChoice::Row(0)).unwrap();
        assert!(!Step::Root.accepts(selected.directory()));
        assert_eq!(selected.verify().unwrap().path, file);
        assert_eq!(
            page.choice(FileChoice::Current)
                .unwrap()
                .verify()
                .unwrap()
                .path,
            parent
        );
        fs::rename(&file, root.path().join("old")).unwrap();
        fs::write(&file, b"replacement").unwrap();
        assert!(page.choice(FileChoice::Row(0)).unwrap().verify().is_none());
        let page = listing();
        fs::rename(&parent, root.path().join("disconnected")).unwrap();
        fs::create_dir(&parent).unwrap();
        assert!(page.choice(FileChoice::Current).unwrap().verify().is_none());
    }

    #[test]
    fn reversed_replies_are_bound_to_the_provider_browser_and_original_step() {
        let mut book = Requests::default();
        let a = request(&mut book, 1, Pick::LocalDirectory(8));
        let b = request(&mut book, 2, Pick::LocalDirectory(9));
        assert_ne!(a, b);
        assert_eq!(request(&mut book, 1, Pick::LocalDirectory(8)), a);
        assert!(book
            .reserve(
                Owner {
                    role: Role::Home,
                    epoch: Some(3),
                    task: "home".into()
                },
                Step::Root,
                PathBuf::new()
            )
            .is_none());
        let offered = book.offer(42);
        assert_eq!(offered.len(), 2);
        assert!(!book.bind(a, 41, 1));
        assert!(book.bind(a, 42, 1));
        assert!(book.bind(a, 42, 1));
        assert!(!book.bind(b, 42, 1));
        assert!(book.bind(b, 42, 2));
        assert!(!book.accepts(a, 42, 2));
        assert!(!book.accepts(a, 41, 1));
        assert!(book.accepts(b, 42, 2));
        book.entries[1].phase = Phase::Checking {
            generation: 7,
            until: Instant::now() + CHECK_TIMEOUT,
            uninterrupted: true,
        };
        book.activate(42, Some(1));
        book.activate(42, Some(2));
        assert!(matches!(
            book.entries[1].phase,
            Phase::Checking {
                uninterrupted: false,
                ..
            }
        ));
        let second = book.settle(b).unwrap();
        assert_eq!(second.owner.epoch, Some(2));
        assert!(!book.accepts(b, 42, 2));
        assert!(book.settle(b).is_none());
        assert!(book.settle(a).is_some());
        assert!(book.settle(a).is_none());
        assert!(!book.ack(b, 41));
        assert!(book.ack(b, 42));
        assert!(book.ack(a, 42));
        assert!(!book.ack(a, 42));
        assert!(!book.accepts(a, 42, 1));
        assert!(book.entries.is_empty());
    }
}
