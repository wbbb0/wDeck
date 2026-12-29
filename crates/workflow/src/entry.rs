//! Prefer completed outputs or a sealed manifest. For a selected EXE only,
//! a revocable read of the original may run while preparation is queued.
//! Local inspection shares the isolated metadata worker, without taking the
//! user's search slot. One background inspection is sufficient for all drafts.
use super::*;
use wdeck_metadata::{CachedImage, MetadataError, NupEvidence};
use wdeck_storage::EntryKind;

pub(crate) const PAGE: usize = 32;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum Probe {
    #[default]
    Idle,
    Reading(u64),
    Ready,
    Failed(&'static str),
}

impl Task {
    pub(crate) fn single_package(&self) -> bool {
        self.source_directory == Some(false)
            && self.source.as_deref().and_then(EntryKind::from_name) == Some(EntryKind::Nup)
    }

    pub(crate) fn entry_options(&self) -> impl Iterator<Item = (&Path, Option<EntryKind>)> {
        let fallback = self
            .prepared
            .as_ref()
            .and_then(|j| j.prepared.as_ref())
            .filter(|p| p.entries.is_empty());
        self.entry_choices()
            .map(|entry| (entry.path.as_path(), Some(entry.kind)))
            .chain(
                fallback
                    .into_iter()
                    .flat_map(|p| p.files().map(|file| (file, None))),
            )
    }

    pub(crate) fn matches_entry(&self, prepared: &storage::Prepared) -> bool {
        let Some(path) = self.entry.as_deref() else {
            return false;
        };
        if let Some(entry) = prepared.entries.iter().find(|e| e.path == path) {
            return runner_for(entry.kind) == self.runner;
        }
        prepared.entries.is_empty()
            && EntryKind::from_name(path).is_none()
            && matches!(self.runner, Runner::Native | Runner::Proton | Runner::Java)
            && prepared.contains_file(path)
    }

    pub(crate) fn check_entry(&self, prepared: &storage::Prepared) -> Result<()> {
        ensure!(
            self.matches_entry(prepared),
            "启动文件或运行器已变化，请重新选择"
        );
        self.check_platform()
    }

    pub(crate) fn check_platform(&self) -> Result<()> {
        if self.runner.platform().is_some() {
            ensure!(
                self.platform_confirmed
                    && self.native_id.is_some()
                    && self
                        .nup
                        .as_ref()
                        .is_some_and(|e| Some(e.native_id) == self.native_id)
                    && self.probe == Probe::Ready,
                "请核对游戏本体和平台"
            );
        }
        Ok(())
    }

    pub(crate) fn reset_probe(&mut self) {
        self.clear_icon_frames();
        self.icons.leave(self.entry.as_deref(), self.pe.take());
        self.editor.platform_review = false;
        self.probe = Probe::Idle;
        if let Some(old) = self.nup.take() {
            if self
                .details
                .provenance
                .get("name")
                .is_some_and(|s| s == "NUP")
            {
                self.details.provenance.remove("name");
                let title = self
                    .source
                    .as_ref()
                    .map(|s| source_title(s, self.source_directory == Some(true)))
                    .unwrap_or_default();
                if self.query == self.name {
                    self.query = title.into();
                }
                self.name = title.into();
                self.editor.auto_title = true;
            }
            if self
                .details
                .provenance
                .get("aliases")
                .is_some_and(|s| s == "NUP")
            {
                self.details.provenance.remove("aliases");
                self.details.aliases.retain(|a| !old.aliases.contains(a));
            }
            if self
                .details
                .provenance
                .get("icon")
                .is_some_and(|s| s == "NUP")
            {
                self.details.provenance.remove("icon");
                self.art.icon.clear();
            }
        }
        self.native_id = None;
        self.platform_confirmed = false;
    }

    pub(crate) fn select_entry(&mut self, path: PathBuf, kind: Option<EntryKind>) {
        self.icons.review = false;
        let runner = kind.map(runner_for).unwrap_or(self.runner);
        if self.entry.as_ref() != Some(&path) || self.runner != runner {
            self.reset_probe();
            self.entry = Some(path);
            self.runner = runner;
            if runner.platform().is_some() {
                self.editor.provider = None;
            }
            self.pending_meta = None;
            self.message.clear();
            self.sync_folder();
        }
    }

    // A managed installation keeps its physical leaf on title edits. A number
    // accepted for a conflict belongs only to the title from which it was made.
    pub(crate) fn sync_folder(&mut self) {
        if !self.new_import() || self.mode == ImportMode::Reference {
            return;
        }
        let leaf = storage::game_folder(&self.name).unwrap_or_default();
        if self.editor.numbered_from.as_ref() != Some(&leaf) && self.destination_name != leaf {
            self.destination_name = leaf;
            self.editor.numbered_from = None;
            self.editor.suggested_folder = None;
            if self.issue == Some(Issue::Conflict) {
                self.clear_issue();
            }
        }
    }

    pub(crate) fn remember_image(&mut self, image: &CachedImage) -> String {
        let path = image.thumbnail.to_string_lossy().into_owned();
        self.editor
            .originals
            .insert(path.clone(), image.original.to_string_lossy().into_owned());
        self.editor
            .dimensions
            .insert(path.clone(), (image.width, image.height));
        path
    }

    fn accept_package(&mut self, evidence: NupEvidence) {
        self.native_id = Some(evidence.native_id);
        // The UI can hold unsubmitted text. Keep every visible text field
        // stable on an unsolicited reply; its candidate can still be picked.
        let on_text_tab = self.editor.tab == 1;
        if let Some(title) = evidence.title.as_ref().filter(|_| {
            !on_text_tab && self.editor.auto_title && !self.details.provenance.contains_key("name")
        }) {
            if self.editor.tab != 0
                && self.query == self.name
                && self.pending_meta.is_none()
                && self.editor.searches.is_empty()
            {
                self.query.clone_from(title);
            }
            self.name.clone_from(title);
            self.details.provenance.insert("name".into(), "NUP".into());
            self.sync_folder();
        }
        if !on_text_tab
            && !evidence.aliases.is_empty()
            && self.details.aliases.is_empty()
            && !self.details.provenance.contains_key("aliases")
        {
            self.details.aliases.clone_from(&evidence.aliases);
            self.details
                .provenance
                .insert("aliases".into(), "NUP".into());
        }
        if let Some(icon) = &evidence.icon {
            let path = self.remember_image(icon);
            if self.art.icon.is_empty() && !self.details.provenance.contains_key("icon") {
                self.art.icon = path;
                self.details.provenance.insert("icon".into(), "NUP".into());
            }
        }
        self.nup = Some(evidence);
    }

    pub(crate) fn check_icon_size(&mut self) {
        if self.remote.is_some()
            && self.mode == ImportMode::Copy
            && self.editing_during_prepare()
            && self.copied_entry().is_none()
            && self.probe == Probe::Idle
        {
            self.icons.check_size(self.entry.as_ref().unwrap());
        }
    }

    pub(crate) fn entry_status(&self) -> &'static str {
        if self.entry_needs_review() {
            return "启动文件已变化，请重新选择";
        }
        match self.probe {
            Probe::Reading(_) => "正在读取启动文件",
            Probe::Failed(why) => why,
            Probe::Ready if self.nup.is_some() => "已核对 NUP 本体",
            Probe::Ready
                if self
                    .pe
                    .as_ref()
                    .is_some_and(|pe| pe.evidence.icon_groups.is_empty()) =>
            {
                "未找到程序图标"
            }
            Probe::Ready => "已读取 EXE 资料",
            _ if self.icons.waiting.is_some() => self.icons.waiting.unwrap(),
            _ if self.editing_during_prepare() && self.copied_entry().is_none() => {
                match self.mode {
                    ImportMode::Reference => "等待启动文件索引并核验",
                    ImportMode::ExtractRar => "等待启动文件解包完成",
                    _ => "等待启动文件复制完成",
                }
            }
            _ if self.runner.platform().is_some() => "等待核验游戏本体",
            _ => "",
        }
    }
}

impl Workflow {
    fn next_input(&self, key: &str, task: &Task) -> Option<(String, EntrySource, bool)> {
        if !task.in_editor() || task.editor.frozen || matches!(task.probe, Probe::Reading(_)) {
            return None;
        }
        let package = task.new_import() && task.runner.platform().is_some();
        if !package && self.local_backend.is_none() {
            return None;
        }
        let complete = EntrySource::for_entry(task, package);
        let rebind = complete.is_some() && task.icons.early.is_some();
        if task.probe != Probe::Idle && !rebind {
            return None;
        }
        let source = if let Some(source) = complete {
            source
        } else {
            if package || task.icons.waiting.is_some() {
                return None;
            }
            EntrySource::Early(self.early_icon(key)?)
        };
        Some((key.to_owned(), source, package))
    }

    pub(super) fn inspect_next(&mut self) {
        for active in self.active.iter().chain(self.network.active.iter()) {
            let selected = self
                .tasks
                .get(&active.key)
                .and_then(|task| task.entry.as_deref());
            active.preferred.select(selected);
        }
        if self.inspection.is_some() {
            return;
        }
        let first = self.foreground_import.as_deref();
        let Some((key, source, package)) = first
            .and_then(|key| self.next_input(key, self.tasks.get(key)?))
            .or_else(|| {
                self.tasks
                    .iter()
                    .find_map(|(key, task)| self.next_input(key, task))
            })
        else {
            return;
        };
        let task = self.tasks.get_mut(&key).unwrap();
        let Some(backend) = self.local_backend.clone() else {
            if package {
                task.probe = Probe::Failed("缺少隔离读取组件，无法核验 NUP");
            }
            return;
        };
        let action = if package {
            Action::Nup(source, task.cache_path().ok())
        } else {
            if let EntrySource::Early(early) = &source {
                task.icons.early = Some(early.clone());
            } else {
                task.icons.rebind = task.icons.early.is_some();
                task.icons.followup =
                    task.icons.waiting.take().is_some() || task.icons.terminal.is_some();
                if task.icons.terminal.is_none() {
                    task.icons.limit = None;
                }
            }
            let cancel = Cancellation::default();
            task.icons.cancel = Some(cancel.clone());
            let previous = task
                .pe
                .clone()
                .or_else(|| task.icons.previous(task.entry.as_deref()));
            Action::Pe(source, previous, task.icons.terminal.clone(), cancel)
        };
        self.token = self.token.saturating_add(1);
        let token = self.token;
        task.bump();
        if worker::dispatch_metadata(self.send.clone(), key, token, action, Some(backend)).is_ok() {
            self.inspection = Some(token);
            task.probe = Probe::Reading(token);
        } else {
            if task.icons.rebind {
                task.icons.review |= task.pe.is_some();
                task.reset_probe();
            }
            task.probe = Probe::Failed("无法启动本地资料读取");
        }
    }

    pub(super) fn inspected(&mut self, key: &str, token: u64, result: Result<Metadata>) {
        let Some(task) = self
            .tasks
            .get_mut(key)
            .filter(|t| t.probe == Probe::Reading(token))
        else {
            return;
        };
        if task.editor.frozen
            || !task.in_editor()
            || task
                .icons
                .early
                .as_ref()
                .is_some_and(|input| !input.current())
        {
            task.probe = Probe::Idle;
            task.icons.retire();
            return;
        }
        task.icons.cancel = None;
        if task.icons.rebind {
            task.icons.early = None;
            task.icons.rebind = false;
            // Only a live selection can demand review. A memo from a previous
            // entry is merely an optimization. Matching bytes reuse that Arc.
            if task.pe.as_ref().is_some_and(|old| {
                !matches!(&result, Ok(Metadata::Pe(new)) if Arc::ptr_eq(&old.evidence, &new.evidence))
            }) {
                task.icons.review = true;
                task.clear_icon_frames();
            }
        }
        task.icons.terminal = None;
        task.icons.limit = None;
        let result = match result {
            Ok(Metadata::Rejected(rejection)) => {
                let error = rejection.error.clone();
                task.icons.terminal = Some(rejection);
                Err(error.into())
            }
            other => other,
        };
        task.probe = Probe::Ready;
        match result {
            Ok(Metadata::Pe(pe)) if task.can_inspect_pe() => {
                let new_choice = task.icons.remember(&pe.evidence);
                if task.icons.followup
                    && new_choice
                    && !task.in_gallery()
                    && self.foreground_import.as_deref() == Some(key)
                {
                    task.icons.notice = token;
                }
                task.icons.followup = false;
                task.pe = Some(pe);
            }
            Ok(Metadata::Nup(evidence)) if task.runner.platform().is_some() => {
                task.accept_package(evidence)
            }
            other => {
                let error = other
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<MetadataError>());
                task.pe = None;
                // Whole-file limits are returned before launching a decoder.
                // Unbound rejections must be rechecked on the formal input.
                if let Some(error @ (MetadataError::InvalidPe | MetadataError::PeLimit(_))) = error
                {
                    task.icons.terminal.get_or_insert_with(|| {
                        Arc::new(icons::Rejection {
                            error: error.clone(),
                            binding: Default::default(),
                        })
                    });
                }
                if let Some(MetadataError::PeLimit(limit)) = error {
                    task.icons.limit = Some(icons::Limit::Pe(*limit));
                    task.probe = Probe::Failed("EXE 超出解析上限");
                } else if task.icons.early.is_some()
                    && !matches!(error, Some(MetadataError::InvalidPe))
                {
                    let reason = match other
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<icons::Wait>())
                    {
                        Some(icons::Wait::Limit(size, limit)) => {
                            task.icons.limit = Some(icons::Limit::Network(*size, *limit));
                            "超出网络预读上限，等待下载完成"
                        }
                        Some(icons::Wait::Timeout) => "预读超时，等待下载完成",
                        Some(icons::Wait::Unknown) => "文件大小未知，等待下载完成",
                        _ => "暂时无法读取，等待正式文件",
                    };
                    task.icons.waiting = Some(reason);
                    task.probe = Probe::Idle;
                } else {
                    task.probe = Probe::Failed(match error {
                        Some(MetadataError::InvalidPe) => "无法读取该程序的 Windows 资源",
                        Some(MetadataError::MissingNupBase) => "只有更新或附加内容，请选择游戏本体",
                        Some(MetadataError::InvalidNup) => "NUP 容器无效或格式不受支持",
                        _ if task.runner.platform().is_some() => {
                            "无法核验游戏本体，请重试或更换启动文件"
                        }
                        _ => "无法读取 EXE 资料",
                    });
                }
            }
        }
        task.bump();
    }
}
