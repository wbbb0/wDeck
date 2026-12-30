use serde::{Deserialize, Serialize, Serializer};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use wdeck_metadata::{
    local_search_terms_with_entry, ImageCandidate, ImageSource, PeEvidence, Release, SearchTerm,
    WorkCandidate,
};
use wdeck_protocol::{Artwork, Runner};
use wdeck_storage::{ImportMode, Issue, Job, Progress};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedRoot {
    pub root: PathBuf,
    pub origin: wdeck_storage::RootIdentity,
}

fn other_category() -> String {
    "OTHER".into()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Installation {
    /// Opaque platform ID. This never identifies a wDeck installation or a provider result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<u64>,
    #[serde(default = "other_category")]
    pub category: String,
    #[serde(default)]
    pub details: wdeck_protocol::GameDetails,
    /// Only granted by a verified, directory-owning publication.
    #[serde(default)]
    pub managed: Option<ManagedRoot>,
    /// Old approvals stay invalid even if a game is moved back to its old path.
    #[serde(default)]
    pub position_version: u64,
    pub id: Uuid,
    pub name: String,
    pub developer: String,
    pub root: PathBuf,
    /// Captured from the open installation directory when the files are published.
    /// Steam-managed roots are never used for local launches or save recovery.
    #[serde(default)]
    pub origin: Option<wdeck_storage::RootIdentity>,
    pub entry: PathBuf,
    pub runner: Runner,
    pub art: Artwork,
    pub vndb_work: Option<String>,
    pub vndb_release: Option<String>,
}

impl Installation {
    /// Old snapshots can still occur in a file job created before the upgrade.
    pub fn relative_entry(&self) -> anyhow::Result<&Path> {
        let path = if self.entry.is_absolute() {
            self.entry.strip_prefix(&self.root)?
        } else {
            &self.entry
        };
        anyhow::ensure!(
            path.to_str().is_some_and(|text| !text.is_empty()
                && text.len() <= 4095
                && !text.contains('\0')
                && text.split('/').all(|p| !matches!(p, "" | "." | "..")))
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "invalid installation entry"
        );
        Ok(path)
    }

    pub fn managed_location(&self) -> bool {
        self.runner != Runner::Steam
            && self.origin.is_some()
            && self.managed.as_ref().is_some_and(|library| {
                self.root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(|folder| wdeck_storage::game_destination(&self.category, folder).ok())
                    .is_some_and(|dest| {
                        library.root.is_absolute() && library.root.join(dest) == self.root
                    })
            })
    }

    pub fn verify_origin(&self) -> bool {
        self.origin.as_ref().is_some_and(|expected| {
            wdeck_storage::RootIdentity::capture(&self.root)
                .as_ref()
                .ok()
                == Some(expected)
        })
    }
}

pub fn task_key(id: Uuid) -> String {
    format!("import:{id}")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Step {
    Source,
    Creating,
    Preparing,
    Entry,
    Metadata,
    Artwork,
    Confirm,
    MoveConfirm,
    ReplaceConfirm,
    TrashConfirm,
    Trashing,
    Publishing,
    Done,
    Cancelling,
    Review,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum FailurePresentation {
    #[default]
    Pending,
    Open,
    Seen,
}

fn persist_step<S: Serializer>(step: &Step, serializer: S) -> Result<S::Ok, S::Error> {
    match step {
        Step::MoveConfirm | Step::ReplaceConfirm => Step::Confirm,
        Step::TrashConfirm | Step::Trashing => Step::Done,
        step => *step,
    }
    .serialize(serializer)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Slot {
    Cover,
    Hero,
    Logo,
    Icon,
}

pub(crate) const IMAGE_PAGE_SIZE: usize = 9;

#[derive(Clone)]
pub(crate) struct ArtworkRequest {
    pub slot: Slot,
    pub source: ImageSource,
    pub selection: Option<(String, Option<String>)>,
}

#[derive(Clone)]
pub(crate) struct PendingMetadata {
    pub network_epoch: Option<u64>,
    pub token: u64,
    pub provider: Option<wdeck_metadata::Provider>,
    pub artwork: Option<ArtworkRequest>,
    pub detail: Option<String>,
    pub loading: Option<(String, bool)>,
    pub origin: String,
    pub open_preview: bool,
}

#[derive(Clone)]
pub(crate) struct PeInspection {
    pub evidence: std::sync::Arc<PeEvidence>,
    pub stamp: wdeck_storage::fs::Stamp,
}

/// A reopened draft retains only the outstanding check, never the old
/// publication grant. Explicitly picking an entry retires either check.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) enum EntryCheck {
    Pick,
    Verify(wdeck_metadata::PeBinding),
}

/// Values from the last confirmation, separate from editable fields which
/// are scrubbed on every draft save.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RetainedMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_check: Option<EntryCheck>,
    name: String,
    maker: String,
    destination_name: String,
    category: String,
    details: wdeck_protocol::GameDetails,
    pub art: Artwork,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Task {
    pub id: Uuid,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<crate::submission::Submission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_metadata: Option<Box<RetainedMetadata>>,
    #[serde(skip)]
    pub recovering: bool,
    #[serde(skip)]
    pub transfer_plan: Option<[u8; 32]>,
    #[serde(serialize_with = "persist_step")]
    pub step: Step,
    pub source: Option<PathBuf>,
    #[serde(default)]
    pub remote: Option<wdeck_protocol::RemoteSource>,
    #[serde(default, serialize_with = "persist_network_error")]
    pub network_error: Option<wdeck_protocol::NetworkError>,
    #[serde(default)]
    pub remote_summary: Option<String>,
    #[serde(default)]
    pub download_status: Option<wdeck_storage::DownloadProgress>,
    #[serde(skip)]
    pub sample_prompt: bool,
    #[serde(default)]
    pub source_directory: Option<bool>,
    pub root: PathBuf,
    pub mode: ImportMode,
    #[serde(default)]
    pub mode_explicit: bool,
    #[serde(skip)]
    pub preview_plan: Option<wdeck_storage::ImportPreview>,
    #[serde(skip)]
    pub plan_check: Option<u64>,
    #[serde(default = "crate::editor::default_category")]
    pub category: String,
    #[serde(default)]
    pub details: wdeck_protocol::GameDetails,
    #[serde(skip)]
    pub editor: crate::editor::Editor,
    pub existing: Option<Installation>,
    /// A relocation uses its own storage job but retains the library identity.
    #[serde(default)]
    pub relocation: Option<Installation>,
    #[serde(skip)]
    pub replacement: Option<wdeck_storage::Replacement>,
    #[serde(default)]
    pub cleanup_message: Option<String>,
    pub entry: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<u64>,
    #[serde(skip)]
    pub platform_confirmed: bool,
    #[serde(skip)]
    pub probe: crate::entry::Probe,
    #[serde(skip)]
    pub icons: crate::icons::Draft,
    #[serde(skip)]
    pub nup: Option<wdeck_metadata::NupEvidence>,
    pub runner: Runner,
    pub name: String,
    pub maker: String,
    pub destination_name: String,
    pub art: Artwork,
    #[serde(skip)]
    pub query: String,
    #[serde(skip)]
    pub work: Option<WorkCandidate>,
    #[serde(skip)]
    pub release: Option<Release>,
    pub hidden: bool,
    #[serde(skip)]
    // A ready manifest can contain hundreds of thousands of files. Inspection,
    // icon reads and draft snapshots all borrow the same immutable manifest.
    pub prepared: Option<std::sync::Arc<Job>>,
    #[serde(skip)]
    pub progress: Option<Progress>,
    #[serde(skip)]
    pub rate: crate::progress::Rate,
    #[serde(skip)]
    pub confirm_cancel: bool,
    #[serde(skip)]
    pub copied: Vec<std::sync::Arc<wdeck_storage::EntryPreview>>,
    #[serde(skip)]
    pub early_entries: Vec<wdeck_storage::EntryCandidate>,
    #[serde(skip)]
    pub discovery_finished: bool,
    #[serde(skip)]
    pub issue: Option<Issue>,
    #[serde(skip)]
    pub failure_detail: Option<String>,
    #[serde(skip)]
    pub recheck_failed: bool,
    #[serde(skip)]
    pub failure_summary: Option<String>,
    #[serde(skip)]
    pub failure_presentation: FailurePresentation,
    #[serde(skip)]
    pub message: String,
    #[serde(skip)]
    pub recent_queries: Vec<String>,
    #[serde(skip)]
    pub releases: Vec<Release>,
    #[serde(skip)]
    pub releases_page: u16,
    #[serde(skip)]
    pub releases_more: bool,
    #[serde(skip)]
    pub pe: Option<PeInspection>,
    #[serde(skip)]
    pub pending_meta: Option<PendingMetadata>,
    #[serde(skip)]
    pub reveal: Option<(Slot, ImageCandidate)>,
    #[serde(skip)]
    pub preview: Option<(Slot, String)>,
    #[serde(skip)]
    pub remember_password: bool,
}

fn persist_network_error<S: serde::Serializer>(
    value: &Option<wdeck_protocol::NetworkError>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    value
        .map(wdeck_protocol::NetworkError::legacy_category)
        .serialize(serializer)
}

impl Task {
    pub fn new(root: PathBuf) -> Self {
        Self {
            id: Uuid::new_v4(),
            revision: 1,
            submission: None,
            retained_metadata: None,
            recovering: false,
            transfer_plan: None,
            step: Step::Source,
            source: None,
            remote: None,
            network_error: None,
            remote_summary: None,
            download_status: None,
            sample_prompt: false,
            source_directory: None,
            root,
            mode: ImportMode::Reference,
            mode_explicit: false,
            preview_plan: None,
            plan_check: None,
            category: crate::editor::default_category(),
            details: Default::default(),
            editor: crate::editor::Editor {
                provider: Some(wdeck_metadata::Provider::Vndb),
                ..Default::default()
            },
            existing: None,
            relocation: None,
            replacement: None,
            cleanup_message: None,
            entry: None,
            native_id: None,
            platform_confirmed: false,
            probe: Default::default(),
            nup: None,
            runner: Runner::Proton,
            name: String::new(),
            maker: String::new(),
            destination_name: String::new(),
            art: Artwork::default(),
            query: String::new(),
            work: None,
            release: None,
            hidden: false,
            prepared: None,
            progress: None,
            rate: Default::default(),
            confirm_cancel: false,
            copied: Vec::new(),
            early_entries: Vec::new(),
            discovery_finished: false,
            issue: None,
            failure_detail: None,
            recheck_failed: false,
            failure_summary: None,
            failure_presentation: Default::default(),
            message: String::new(),
            recent_queries: Vec::new(),
            releases: Vec::new(),
            releases_page: 0,
            releases_more: false,
            pe: None,
            icons: Default::default(),
            pending_meta: None,
            reveal: None,
            preview: None,
            remember_password: false,
        }
    }

    pub fn edit(installation: Installation, root: PathBuf) -> Self {
        let mut details = installation.details.clone();
        if let Some(id) = &installation.vndb_work {
            details
                .sources
                .entry("vndb".into())
                .or_insert_with(|| id.clone());
            if let Some(id) = &installation.vndb_release {
                details
                    .releases
                    .entry("vndb".into())
                    .or_insert_with(|| id.clone());
            }
        }
        let root = installation
            .managed
            .as_ref()
            .map_or(root, |m| m.root.clone());
        Self {
            source: Some(installation.root.clone()),
            step: Step::Metadata,
            name: installation.name.clone(),
            maker: installation.developer.clone(),
            category: installation.category.clone(),
            details,
            destination_name: installation
                .root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            editor: crate::editor::Editor {
                tab: 1,
                provider: Some(wdeck_metadata::Provider::Vndb),
                ..Default::default()
            },
            art: installation.art.clone(),
            native_id: installation.native_id,
            runner: installation.runner,
            query: installation.name.clone(),
            existing: Some(installation),
            ..Self::new(root)
        }
    }

    pub fn bump(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    pub fn new_import(&self) -> bool {
        self.existing.is_none() && self.relocation.is_none()
    }

    pub fn is_draft(&self) -> bool {
        self.step == Step::Source && self.new_import()
    }

    pub fn import_failed(&self) -> bool {
        self.new_import()
            && self.issue.is_some_and(|issue| issue != Issue::Cancelled)
            && matches!(
                self.step,
                Step::Creating | Step::Preparing | Step::Confirm | Step::Publishing | Step::Review
            )
    }

    pub fn clear_issue(&mut self) {
        self.issue = None;
        self.failure_detail = None;
        self.recheck_failed = false;
        self.failure_summary = None;
        self.failure_presentation = FailurePresentation::Pending;
    }

    pub fn title(&self) -> String {
        let source = self
            .source
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("游戏");
        if self.relocation.is_some() {
            format!("移动到库 · {}", self.name)
        } else if self.existing.is_some() {
            format!("管理游戏 · {}", self.name)
        } else if self.submitted() {
            format!("导入 {}", self.name)
        } else {
            format!("导入 {source}")
        }
    }

    pub fn artwork_selection(&self) -> Option<(String, Option<String>)> {
        self.work.as_ref().map(|work| {
            (
                work.id.clone(),
                self.release.as_ref().map(|release| release.id.clone()),
            )
        })
    }

    pub fn restore_numbered_folder(&mut self) {
        if let Ok(base) = wdeck_storage::game_folder(&self.name) {
            if base != self.destination_name {
                self.editor.numbered_from = Some(base);
            }
        }
    }

    pub fn inherit_metadata(&mut self, prior: Self, pick_entry: bool) {
        let mut retained = prior.retained_metadata.unwrap_or_else(|| {
            Box::new(RetainedMetadata {
                entry_check: prior
                    .submission
                    .and_then(|s| s.executable)
                    .map(EntryCheck::Verify),
                name: prior.name,
                maker: prior.maker,
                destination_name: prior.destination_name,
                category: prior.category,
                details: prior.details,
                art: prior.art,
            })
        });
        if pick_entry {
            retained.entry_check = Some(EntryCheck::Pick);
        }
        self.retained_metadata = Some(retained);
        self.restore_metadata();
    }

    pub fn retained_entry_check(&self) -> Option<&EntryCheck> {
        self.retained_metadata.as_ref()?.entry_check.as_ref()
    }

    pub fn restore_metadata(&mut self) {
        let Some(confirmed) = &self.retained_metadata else {
            return;
        };
        self.name.clone_from(&confirmed.name);
        self.maker.clone_from(&confirmed.maker);
        self.destination_name
            .clone_from(&confirmed.destination_name);
        self.category.clone_from(&confirmed.category);
        self.details.clone_from(&confirmed.details);
        self.art.clone_from(&confirmed.art);
        self.restore_numbered_folder();
    }

    pub fn clear_lookup(&mut self) {
        self.editor.searches.clear();
        self.pending_meta = None;
    }

    pub fn search_terms(&self) -> Vec<SearchTerm> {
        fn file_name(path: &Path) -> Option<&str> {
            path.file_name()?.to_str()
        }
        let source = self.source.as_deref();
        let is_dir = self.existing.is_some() || self.source_directory == Some(true);
        let directory = source.and_then(|path| if is_dir { Some(path) } else { path.parent() });
        let executable = self
            .entry
            .as_deref()
            .or_else(|| {
                self.existing
                    .as_ref()
                    .map(|existing| existing.entry.as_path())
            })
            .and_then(file_name);
        local_search_terms_with_entry(
            source.filter(|_| !is_dir).and_then(file_name),
            directory.and_then(file_name),
            executable,
            self.pe.as_ref().map(|pe| &*pe.evidence),
        )
    }

    pub fn reset_artwork_candidates(&mut self) {
        self.pending_meta = None;
        self.preview = None;
        self.reveal = None;
        self.editor.gallery_page.clear();
    }

    pub fn clear_release_results(&mut self) {
        self.releases.clear();
        self.releases_page = 0;
        self.releases_more = false;
    }

    pub fn art_mut(&mut self, slot: Slot) -> &mut String {
        match slot {
            Slot::Cover => &mut self.art.cover,
            Slot::Hero => &mut self.art.hero,
            Slot::Icon => &mut self.art.icon,
            Slot::Logo => &mut self.art.logo,
        }
    }

    pub fn discovering_entries(&self) -> bool {
        self.advisory_entry_scan() && self.collecting_entries()
    }

    fn advisory_entry_scan(&self) -> bool {
        self.source_directory == Some(true)
            && (self.mode == ImportMode::Copy
                || self.mode == ImportMode::Reference && self.remote.is_none())
    }

    // The durable file phase stays Creating or Preparing while the transient
    // editor is open. A failed operation returns to the existing retry page.
    pub fn collecting_entries(&self) -> bool {
        self.issue.is_none()
            && !self.submitted()
            && self.new_import()
            && (self.step == Step::Creating && self.advisory_entry_scan()
                || self.step == Step::Preparing
                    && (matches!(self.mode, ImportMode::Copy | ImportMode::ExtractRar)
                        || self.advisory_entry_scan())
                    && self
                        .prepared
                        .as_ref()
                        .is_some_and(|job| job.state == wdeck_storage::JobState::Pending))
    }

    pub fn editing_during_prepare(&self) -> bool {
        self.collecting_entries() && self.entry.is_some()
    }

    pub fn page_step(&self) -> Step {
        if self.editor.platform_review && self.editing_during_prepare() {
            Step::Confirm
        } else {
            self.step
        }
    }

    pub fn in_editor(&self) -> bool {
        matches!(self.step, Step::Metadata | Step::Artwork)
            || self.editing_during_prepare() && !self.editor.platform_review
    }

    pub fn in_gallery(&self) -> bool {
        self.step == Step::Artwork
            || self.editing_during_prepare() && self.editor.step() == Step::Artwork
    }

    pub fn clear_copied_entries(&mut self) {
        if self.submitted() || self.editor.frozen {
            // Keep the approved choice intact. The sealed manifest must prove
            // that a replacement extraction did not reuse its relative name.
            self.copied.clear();
            self.early_entries.clear();
            self.discovery_finished = false;
            return;
        }
        self.editor.platform_review = false;
        if self.mode == ImportMode::ExtractRar && !self.copied.is_empty() {
            // A repaired archive or a password retry may reuse every filename.
            // Keep typed fields and provider results, not the discarded file.
            self.entry = None;
            self.editor.entry_offset = 0;
            self.editor.overlay = crate::editor::Overlay::None;
            self.editor.loading = None;
            self.editor.undo = None;
            self.editor.art_undo = None;
            self.preview = None;
            self.reveal = None;
        }
        self.copied.clear();
        self.early_entries.clear();
        self.discovery_finished = false;
        self.reset_probe();
        self.icons.retire();
        self.pending_meta = None;
        if self.editor.overlay == crate::editor::Overlay::Entry {
            self.editor.overlay = crate::editor::Overlay::None;
        }
    }

    pub fn copied_entry(&self) -> Option<&std::sync::Arc<wdeck_storage::EntryPreview>> {
        match self.entry.as_ref() {
            Some(path) => self.copied.iter().find(|p| &p.candidate.path == path),
            None => None,
        }
    }

    pub fn add_early_entries(
        &mut self,
        entries: impl IntoIterator<Item = wdeck_storage::EntryCandidate>,
        limit: usize,
    ) -> bool {
        let before = self.early_entries.len();
        for entry in entries {
            if self.early_entries.len() >= limit {
                break;
            }
            if self
                .early_entries
                .iter()
                .all(|known| known.path != entry.path)
            {
                self.early_entries.push(entry);
            }
        }
        before != self.early_entries.len()
    }

    pub fn entry_choices(&self) -> impl Iterator<Item = &wdeck_storage::EntryCandidate> {
        let copy = self.mode == ImportMode::Copy;
        self.early_entries
            .iter()
            .chain(
                self.copied
                    .iter()
                    .filter(move |_| !copy)
                    .map(|p| &p.candidate),
            )
            .chain(
                self.prepared
                    .as_ref()
                    .and_then(|job| job.prepared.as_ref())
                    .into_iter()
                    .flat_map(|p| &p.entries),
            )
    }

    pub fn needs_entry(&self) -> bool {
        self.existing.is_none()
            && self.entry.is_none()
            && (self.copied.len() > 1
                || self
                    .prepared
                    .as_ref()
                    .is_some_and(|job| job.state == wdeck_storage::JobState::Ready))
    }

    pub fn can_number_folder(&self) -> bool {
        self.mode != ImportMode::Reference
            && self.existing.is_none()
            && self
                .relocation
                .as_ref()
                .is_none_or(|game| game.managed.is_none())
            && self
                .prepared
                .as_ref()
                .is_some_and(|job| job.state == wdeck_storage::JobState::Ready)
    }

    pub fn can_inspect_pe(&self) -> bool {
        if let Some(existing) = &self.existing {
            existing.runner != Runner::Steam
                && existing.origin.is_some()
                && existing.root.is_absolute()
                && existing.relative_entry().is_ok()
                && existing
                    .entry
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        } else {
            self.runner == Runner::Proton
                && self
                    .entry
                    .as_deref()
                    .and_then(wdeck_storage::EntryKind::from_name)
                    == Some(wdeck_storage::EntryKind::WindowsExe)
                && (self.editing_during_prepare()
                    || self
                        .prepared
                        .as_ref()
                        .is_some_and(|job| job.state == wdeck_storage::JobState::Ready))
        }
    }

    pub fn icon_choices(&self) -> Vec<(&wdeck_metadata::IconGroup, &wdeck_metadata::IconFrame)> {
        let mut choices = Vec::new();
        if let Some(pe) = &self.pe {
            let mut shown = std::collections::HashSet::new();
            for group in &pe.evidence.icon_groups {
                let mut frames = group.frames.iter().collect::<Vec<_>>();
                frames.sort_by_key(|frame| {
                    (
                        frame.id != group.preferred_frame,
                        std::cmp::Reverse(frame.width),
                    )
                });
                choices.extend(
                    frames
                        .into_iter()
                        .filter(|frame| shown.insert((frame.width, frame.height, frame.pixels)))
                        .map(|frame| (group, frame)),
                );
            }
        }
        choices.sort_by_key(|(g, f)| (g.preferred_frame != f.id, std::cmp::Reverse(f.width)));
        choices
    }

    /// A legacy installation, a directory reference, and Steam all accept logical
    /// categories, but those records cannot authorize an in-library rename.
    pub fn managed_target(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(old) = self.existing.as_ref() else {
            return Ok(None);
        };
        let Some(library) = &old.managed else {
            return Ok(None);
        };
        anyhow::ensure!(old.managed_location(), "请先核对原游戏目录");
        let target = library.root.join(wdeck_storage::game_destination(
            &self.category,
            &self.destination_name,
        )?);
        Ok((target != old.root).then_some(target))
    }

    pub fn installation(
        &self,
        published: Option<&wdeck_storage::Published>,
    ) -> anyhow::Result<Installation> {
        let work = self.details.sources.get("vndb").cloned();
        let release = self.details.releases.get("vndb").cloned();
        if let Some(existing) = &self.existing {
            anyhow::ensure!(self.managed_target()?.is_none(), "需要先完成目录移动");
            return Ok(Installation {
                name: self.name.trim().into(),
                developer: self.maker.trim().into(),
                category: self.category.clone(),
                details: self.details.clone(),
                art: self.art.clone(),
                vndb_work: work,
                vndb_release: release,
                ..existing.clone()
            });
        }
        let published = published.ok_or_else(|| anyhow::anyhow!("missing publication"))?;
        let job = self
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing prepared job"))?;
        let managed = match (
            &job.plan.library_root,
            &job.target_root,
            &job.plan.destination,
        ) {
            (Some(root), Some(origin), Some(dest))
                if job.plan.mode != ImportMode::Reference
                    && root.join(dest) == published.path
                    && dest
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|folder| {
                            wdeck_storage::game_destination(&self.category, folder)
                                .as_ref()
                                .ok()
                                == Some(dest)
                        }) =>
            {
                Some(ManagedRoot {
                    root: root.clone(),
                    origin: origin.clone(),
                })
            }
            _ => None,
        };
        if let Some(previous) = &self.relocation {
            let relative = previous.relative_entry()?;
            anyhow::ensure!(
                self.mode == ImportMode::Move
                    && self.source.as_ref() == Some(&previous.root)
                    && previous.origin.as_ref() == Some(&published.origin)
                    && self.entry.as_deref() == Some(relative)
                    && (previous.managed.is_none() || previous.managed == managed),
                "relocated installation identity mismatch"
            );
            let mut next = previous.clone();
            next.root = published.path.clone();
            next.entry = relative.to_owned();
            next.position_version = previous
                .position_version
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("position version exhausted"))?;
            next.managed = managed;
            next.category = self.category.clone();
            // Library imports of a former external entry only relocate it. An
            // editor-initiated move publishes the approved metadata in the same tx.
            if previous.managed.is_some() {
                next.name = self.name.trim().into();
                next.developer = self.maker.trim().into();
                next.details = self.details.clone();
                next.art = self.art.clone();
                next.vndb_work = work;
                next.vndb_release = release;
            }
            return Ok(next);
        }
        let prepared = job
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing prepared files"))?;
        let relative = self
            .entry
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("select an entry point"))?;
        anyhow::ensure!(
            prepared.contains_file(relative),
            "entry is absent from prepared file manifest"
        );
        let root = if job.plan.mode == ImportMode::Reference && !prepared.source_is_directory() {
            published
                .path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("invalid source path"))?
                .into()
        } else {
            published.path.clone()
        };
        Ok(Installation {
            native_id: self.native_id,
            id: self.id,
            name: self.name.trim().into(),
            developer: self.maker.trim().into(),
            entry: relative.clone(),
            category: self.category.clone(),
            details: self.details.clone(),
            managed,
            position_version: 0,
            origin: Some(published.origin.clone()),
            root,
            runner: self.runner,
            art: self.art.clone(),
            vndb_work: work,
            vndb_release: release,
        })
    }
}
