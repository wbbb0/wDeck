//! Local import selections name a row in a browser page supplied by Session.
//! The UI never supplies a filesystem path or the destination task.

use super::*;
use crate::file_requests::{Check, PickPage};
use wdeck_workflow::{Outcome, Workflow};

// Keep at most as many visible slices as the directory reader caches.
// Older live wizards retain their binding and can refresh their page.
const MAX_PAGES: usize = workers::directory::CACHE_ENTRIES;

#[derive(Clone)]
enum Destination {
    New,
    Picker { task: String, step: (Pick, u64) },
}

impl Destination {
    fn role(&self) -> Role {
        match self {
            Self::New => Role::Files,
            Self::Picker { .. } => Role::Import,
        }
    }

    fn task(&self) -> Option<&str> {
        match self {
            Self::New => None,
            Self::Picker { task, .. } => Some(task),
        }
    }

    fn purpose(&self) -> Pick {
        match self {
            Self::New => Pick::Source,
            Self::Picker { step, .. } => step.0,
        }
    }
}

struct Receipt {
    destination: Destination,
    epoch: u64,
    generation: u64,
    selection: LocalSelection,
    deadline: Instant,
}

impl Receipt {
    fn live(&self, workflow: &Workflow) -> bool {
        match &self.destination {
            Destination::New => true,
            Destination::Picker { task, step } => workflow.local_picker(task) == Some(*step),
        }
    }

    fn resolve(&self, verified: Option<PickedPath>) -> Option<PickedPath> {
        if Instant::now() >= self.deadline {
            return None;
        }
        let verified = verified?;
        if self.selection.purpose == Pick::Source {
            verified.import_scope(self.selection.scope)
        } else {
            (!verified.directory).then_some(verified)
        }
    }

    fn apply(
        &self,
        workflow: &mut Workflow,
        db: &rusqlite::Connection,
        path: PickedPath,
    ) -> Result<Vec<Outcome>> {
        ensure!(self.live(workflow), "导入步骤已变化");
        match &self.destination {
            Destination::New => workflow.add_from(db, path),
            Destination::Picker { task, step } => workflow.select(db, task, step.0, path),
        }
    }
}

enum Phase {
    Waiting,
    Reading,
    Ready(PickPage),
    Checking(u64, Receipt),
    Consumed,
}

struct View {
    destination: Destination,
    epoch: u64,
    browser: u64,
    serial: u64,
    phase: Phase,
}

impl View {
    fn matches(&self, role: Role, epoch: u64, browser: u64, serial: u64) -> bool {
        self.destination.role() == role
            && self.epoch == epoch
            && self.browser == browser
            && self.serial == serial
    }
}

#[derive(Default)]
pub(super) struct Sources {
    // One ordinary Files tab and one binding per live Workflow picker.
    views: VecDeque<View>,
    newest_import: Option<(u64, u64)>,
    newest_files: Option<(u64, u64)>,
    next: u64,
}

impl Sources {
    pub(super) fn patch_page(&self, epoch: u64, browser: u64, serial: u64) -> Option<&PickPage> {
        let view = self
            .views
            .iter()
            .find(|view| view.matches(Role::Files, epoch, browser, serial))?;
        match &view.phase {
            Phase::Ready(page) => Some(page),
            _ => None,
        }
    }

    pub(super) fn forget_import(&mut self, task: &str) {
        self.views
            .retain(|view| view.destination.task() != Some(task));
    }

    pub(super) fn retire(&mut self, role: Role) {
        self.views.retain(|view| view.destination.role() != role);
        if role == Role::Import {
            self.newest_import = None;
        } else if role == Role::Files {
            self.newest_files = None;
        }
    }

    pub(super) fn files(&mut self, epoch: u64, request: &BrowseRequest) {
        if request.browser == 0
            || request.serial == 0
            || self
                .newest_files
                .is_some_and(|(e, last)| e == epoch && request.serial <= last)
        {
            return;
        }
        self.newest_files = Some((epoch, request.serial));
        self.views
            .retain(|view| view.destination.role() != Role::Files);
        self.views.push_back(View {
            destination: Destination::New,
            epoch,
            browser: request.browser,
            serial: request.serial,
            phase: Phase::Reading,
        });
    }

    pub(super) fn expect(&mut self, key: &str, step: (Pick, u64)) {
        self.forget_import(key);
        self.views.push_back(View {
            destination: Destination::Picker {
                task: key.into(),
                step,
            },
            epoch: 0,
            browser: 0,
            serial: 0,
            phase: Phase::Waiting,
        });
    }

    pub(super) fn import(
        &mut self,
        key: &str,
        step: (Pick, u64),
        epoch: u64,
        request: &BrowseRequest,
    ) -> bool {
        if request.file.is_some() || request.browser == 0 || request.serial == 0 {
            return false;
        }
        let Some(view) = self.views.iter_mut().find(|view| {
            matches!(&view.destination, Destination::Picker { task, step: original } if task == key && *original == step)
        }) else {
            return false;
        };
        if matches!(view.phase, Phase::Waiting) {
            // Browser IDs are monotonic for the lifetime of the importer.
            if self
                .newest_import
                .is_some_and(|(e, last)| e == epoch && request.browser <= last)
            {
                return false;
            }
            self.newest_import = Some((epoch, request.browser));
            view.browser = request.browser;
            view.epoch = epoch;
        } else if view.epoch != epoch
            || view.browser != request.browser
            || view.serial >= request.serial
        {
            return false;
        }
        view.serial = request.serial;
        view.phase = Phase::Reading;
        true
    }

    pub(super) fn listed(&mut self, role: Role, epoch: u64, page: &Listing, proof: PickPage) {
        let Some(index) = self.views.iter().position(|view| {
            view.matches(role, epoch, page.browser, page.serial)
                && matches!(view.phase, Phase::Reading)
        }) else {
            return;
        };
        let mut view = self.views.remove(index).unwrap();
        if self
            .views
            .iter()
            .filter(|v| matches!(v.phase, Phase::Ready(_)))
            .count()
            >= MAX_PAGES
        {
            if let Some(oldest) = self
                .views
                .iter_mut()
                .find(|v| matches!(v.phase, Phase::Ready(_)))
            {
                oldest.phase = Phase::Consumed;
            }
        }
        view.phase = Phase::Ready(proof);
        self.views.push_back(view);
    }

    fn start(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        task: Option<&str>,
        selection: LocalSelection,
    ) -> Option<(u64, Check)> {
        let view = self.views.iter_mut().find(|view| {
            view.matches(role, epoch, selection.browser, selection.serial)
                && view.destination.task() == task
                && view.destination.purpose() == selection.purpose
        })?;
        if selection.scope > PickedPath::MAX_SCOPE
            || selection.scope != 0 && selection.purpose != Pick::Source
            || role == Role::Files && selection.choice == FileChoice::Current
        {
            return None;
        }
        let Phase::Ready(page) = &view.phase else {
            return None;
        };
        let check = page.choice(selection.choice)?;
        if check.directory() && (selection.scope != 0 || selection.purpose != Pick::Source) {
            return None;
        }
        self.next = self.next.checked_add(1)?;
        view.phase = Phase::Checking(
            self.next,
            Receipt {
                destination: view.destination.clone(),
                epoch,
                generation,
                selection,
                deadline: Instant::now() + file_requests::CHECK_TIMEOUT,
            },
        );
        Some((self.next, check))
    }

    fn finish(&mut self, id: u64) -> Option<Receipt> {
        let view = self
            .views
            .iter_mut()
            .find(|view| matches!(view.phase, Phase::Checking(key, _) if key == id))?;
        let Phase::Checking(_, receipt) = std::mem::replace(&mut view.phase, Phase::Consumed)
        else {
            unreachable!();
        };
        Some(receipt)
    }
}

impl Core {
    pub(super) fn browse_local_picker(&mut self, epoch: u64, request: &BrowseRequest) -> bool {
        let Some(task) = self
            .focus
            .base()
            .filter(|base| base.role == Some(Role::Import))
        else {
            return false;
        };
        let Some(step) = self.workflow.local_picker(&task.task) else {
            return false;
        };
        self.local_sources.import(&task.task, step, epoch, request)
    }

    pub(super) fn select_local(
        &mut self,
        role: Role,
        epoch: u64,
        generation: u64,
        selection: LocalSelection,
    ) {
        let task = self
            .focus
            .base()
            .filter(|base| base.role == Some(Role::Import))
            .map(|base| base.task.as_str());
        if role == Role::Files && !self.files_tasks.local_browser(epoch, selection) {
            return;
        }
        let Some((ticket, check)) = self
            .local_sources
            .start(role, epoch, generation, task, selection)
        else {
            self.inform("请重新读取目录再选择");
            return;
        };
        if !self.workers.verify_local(ticket, check) {
            self.local_sources.finish(ticket);
            self.inform("系统正忙，请重新读取目录再选择");
        }
    }

    pub(super) fn verified_local(&mut self, ticket: u64, result: Option<PickedPath>) -> Result<()> {
        let Some(receipt) = self.local_sources.finish(ticket) else {
            return Ok(());
        };
        let role = receipt.destination.role();
        if self.ui.epoch(role) != Some(receipt.epoch) {
            return Ok(());
        }
        let active = self.focus.page_receiver(receipt.generation, role) == Some(role)
            && self.monitor.seat.accepts_input()
            && !self.control.idle.input_blocked()
            && self.control.leaving.is_none();
        if !receipt.live(&self.workflow) {
            if active {
                self.inform("导入步骤已变化，请返回后重新选择");
            }
            return Ok(());
        }
        if role == Role::Files
            && (!active
                || !self
                    .files_tasks
                    .local_browser(receipt.epoch, receipt.selection))
        {
            return Ok(());
        }
        let Some(path) = receipt.resolve(result) else {
            if active {
                self.inform("来源、目录或挂载已变化，请重新读取目录再选择");
            }
            return Ok(());
        };
        if !self.accept_import_source(&path, active) {
            return Ok(());
        }
        match receipt.apply(&mut self.workflow, &self.db, path) {
            Ok(items) => self.import_result(items, active)?,
            Err(_) => {
                self.sync_import_views();
                if active {
                    self.inform("导入来源不可用，请重新读取目录再选择");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn accept_import_source(&mut self, path: &PickedPath, active: bool) -> bool {
        let reason = if !self.admit_task() {
            "系统正忙，请稍后重新选择"
        } else if !self.share.allows_source(&path.path) {
            "请在导入区内选择已传输完成的项目"
        } else {
            return true;
        };
        if active {
            self.inform(reason);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browse(browser: u64, serial: u64, path: &std::path::Path) -> BrowseRequest {
        BrowseRequest {
            browser,
            serial,
            path: path.to_owned(),
            ..Default::default()
        }
    }

    fn offer(sources: &mut Sources, role: Role, request: &BrowseRequest) {
        let snapshot =
            wdeck_browse::scan(request, &request.path, &request.path, None, || true).unwrap();
        let page = snapshot.page(request);
        let proof = PickPage::from_snapshot(&page, &snapshot).unwrap();
        sources.listed(role, 7, &page, proof);
    }

    fn select(request: &BrowseRequest) -> LocalSelection {
        LocalSelection {
            browser: request.browser,
            serial: request.serial,
            purpose: Pick::Source,
            choice: FileChoice::Row(0),
            scope: 0,
        }
    }

    #[test]
    fn ordinary_selection_requires_the_last_offered_row_and_consumes_it_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let game = tmp.path().join("Game");
        fs::create_dir(&game)?;
        fs::write(game.join("Run.EXE"), b"test")?;
        let mut sources = Sources::default();
        let request = browse(3, 8, &game);
        sources.files(7, &request);
        let choice = LocalSelection {
            scope: 1,
            ..select(&request)
        };
        assert!(sources.start(Role::Files, 7, 5, None, choice).is_none());
        offer(&mut sources, Role::Files, &request);
        for bad in [
            LocalSelection {
                browser: 4,
                ..choice
            },
            LocalSelection {
                serial: 6,
                ..choice
            },
            LocalSelection {
                choice: FileChoice::Row(2),
                ..choice
            },
            LocalSelection { scope: 5, ..choice },
            LocalSelection {
                purpose: Pick::Icon,
                ..choice
            },
        ] {
            assert!(sources.start(Role::Files, 7, 5, None, bad).is_none());
        }
        assert!(sources.start(Role::Files, 6, 5, None, choice).is_none());
        let (id, check) = sources.start(Role::Files, 7, 5, None, choice).unwrap();
        assert!(sources.start(Role::Files, 7, 5, None, choice).is_none());
        let receipt = sources.finish(id).unwrap();
        let selection = receipt.resolve(check.verify()).unwrap();
        assert_eq!(selection.path, game);
        assert_eq!(selection.entry_hint, Some("Run.EXE".into()));
        assert!(selection.directory);
        let db = rusqlite::Connection::open_in_memory()?;
        let mut workflow = Workflow::open(&db, tmp.path().join("games"), tmp.path().join("art"))?;
        let created = receipt.apply(&mut workflow, &db, selection)?;
        let [Outcome::Show(key)] = created.as_slice() else {
            anyhow::bail!("missing new import");
        };
        assert_eq!(workflow.local_draft_source(key), Some(game.as_path()));
        assert!(sources.finish(id).is_none());
        sources.files(7, &request);
        offer(&mut sources, Role::Files, &request);
        assert!(sources.start(Role::Files, 7, 5, None, choice).is_none());

        assert_eq!(workflow.card_keys().count(), 1);
        let refreshed = browse(3, 9, &game);
        sources.files(7, &refreshed);
        offer(&mut sources, Role::Files, &request);
        assert!(sources.start(Role::Files, 7, 5, None, choice).is_none());
        offer(&mut sources, Role::Files, &refreshed);
        let (id, check) = sources
            .start(Role::Files, 7, 5, None, select(&refreshed))
            .unwrap();
        fs::rename(game.join("Run.EXE"), game.join("old"))?;
        fs::write(game.join("Run.EXE"), b"replacement")?;
        assert!(sources
            .finish(id)
            .unwrap()
            .resolve(check.verify())
            .is_none());
        Ok(())
    }

    #[test]
    fn picker_results_follow_the_original_task_and_do_not_revive_closed_steps() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("downloads");
        fs::create_dir(&path)?;
        fs::write(path.join("game.zip"), b"test")?;
        let db = rusqlite::Connection::open_in_memory()?;
        let mut workflow = Workflow::open(&db, tmp.path().join("games"), tmp.path().join("art"))?;
        let mut sources = Sources::default();
        let mut tasks = Vec::new();
        for browser in [10, 20] {
            let added = workflow.add(&db)?;
            let [Outcome::Show(key)] = added.as_slice() else {
                anyhow::bail!("missing draft");
            };
            let revision = workflow.page(key).unwrap().revision;
            workflow.field(
                &db,
                key,
                revision,
                "pick-source",
                String::new(),
                |_, _, _| Ok(()),
            )?;
            let step = workflow.local_picker(key).unwrap();
            sources.expect(key, step);
            let request = browse(browser, browser + 1, &path);
            assert!(sources.import(key, step, 7, &request));
            tasks.push((key.clone(), request));
        }
        let [(a, first), (b, second)] = tasks.as_slice() else {
            unreachable!()
        };
        offer(&mut sources, Role::Import, second);
        offer(&mut sources, Role::Import, first);
        assert!(!sources.import(b, workflow.local_picker(b).unwrap(), 7, first));
        assert!(sources
            .start(Role::Import, 7, 4, Some(b), select(first))
            .is_none());
        let (purpose, version) = workflow.local_picker(a).unwrap();
        let refreshed = browse(first.browser, first.serial + 1, &path);
        assert!(!sources.import(a, (purpose, version + 1), 7, &refreshed));
        let (id, check) = sources
            .start(Role::Import, 7, 4, Some(a), select(first))
            .unwrap();
        let (other, _) = sources
            .start(Role::Import, 7, 6, Some(b), select(second))
            .unwrap();
        sources.forget_import(b);
        assert!(sources.finish(other).is_none());
        sources.expect(b, workflow.local_picker(b).unwrap());
        assert!(!sources.import(b, workflow.local_picker(b).unwrap(), 7, second));
        let receipt = sources.finish(id).unwrap();
        let selected = receipt.resolve(check.verify()).unwrap();
        receipt.apply(&mut workflow, &db, selected)?;
        assert_eq!(
            workflow.local_draft_source(a),
            Some(path.join("game.zip").as_path())
        );
        assert!(workflow.local_draft_source(b).is_none());
        assert_eq!(workflow.card_keys().count(), 2);
        assert!(workflow.picking(b));
        assert!(!workflow.picking(a));
        assert!(!receipt.live(&workflow));
        Ok(())
    }
}
