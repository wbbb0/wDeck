//! Startup file choices can be discovered early. Inspection uses the worker's
//! completed outputs or sealed manifest.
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
        self.editor.platform_review = false;
        self.probe = Probe::Idle;
        self.pe = None;
        self.editor.images.retain(|id, _| !id.starts_with("exe|"));
        self.editor.failed.retain(|id| !id.starts_with("exe|"));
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

    pub(crate) fn entry_status(&self) -> &'static str {
        match self.probe {
            Probe::Reading(_) => "正在读取启动文件",
            Probe::Failed(why) => why,
            Probe::Ready if self.nup.is_some() => "已核对 NUP 本体",
            Probe::Ready => "已读取 EXE 资料",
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
    pub(super) fn inspect_next(&mut self) {
        if self.inspection.is_some() {
            return;
        }
        for (key, task) in &mut self.tasks {
            if task.probe != Probe::Idle
                || !task.in_editor()
                || task.editor.frozen
                || task.pe.is_some()
            {
                continue;
            }
            let package = task.new_import() && task.runner.platform().is_some();
            let Some(source) = EntrySource::for_entry(task, package) else {
                continue;
            };
            let Some(backend) = self.local_backend.clone() else {
                if package {
                    task.probe = Probe::Failed("缺少隔离读取组件，无法核验 NUP");
                }
                continue;
            };
            let action = if package {
                Action::Nup(source, task.cache_path().ok())
            } else {
                Action::Pe(source)
            };
            self.token = self.token.saturating_add(1);
            let token = self.token;
            task.bump();
            if worker::dispatch_metadata(
                self.send.clone(),
                key.clone(),
                token,
                action,
                Some(backend),
            )
            .is_ok()
            {
                self.inspection = Some(token);
                task.probe = Probe::Reading(token);
                break;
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
        task.probe = Probe::Ready;
        match result {
            Ok(Metadata::Pe(pe)) if task.runner == Runner::Proton => task.pe = Some(pe),
            Ok(Metadata::Nup(evidence)) if task.runner.platform().is_some() => {
                task.accept_package(evidence)
            }
            other => {
                let error = other
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<MetadataError>());
                task.probe = Probe::Failed(match error {
                    Some(MetadataError::MissingNupBase) => "只有更新或附加内容，请选择游戏本体",
                    Some(MetadataError::InvalidNup) => "NUP 容器无效或格式不受支持",
                    _ if task.runner.platform().is_some() => {
                        "无法核验游戏本体，请重试或更换启动文件"
                    }
                    _ => "无法读取 EXE 资料",
                });
            }
        }
        task.bump();
    }
}
