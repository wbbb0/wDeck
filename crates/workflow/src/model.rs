use serde::{Deserialize, Serialize, Serializer};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use wdeck_metadata::{ImageCandidate, PeEvidence, Release, WorkCandidate};
use wdeck_protocol::{Artwork, Runner};
use wdeck_storage::{ImportMode, Issue, Job, Progress};

pub const DRAFT_TASK: &str = "import:draft";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Installation {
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
    Icon,
}

#[derive(Clone)]
pub(crate) struct PeInspection {
    pub evidence: PeEvidence,
    pub stamp: wdeck_storage::fs::Stamp,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Task {
    pub id: Uuid,
    pub revision: u64,
    #[serde(serialize_with = "persist_step")]
    pub step: Step,
    pub source: Option<PathBuf>,
    #[serde(default)]
    pub source_directory: Option<bool>,
    pub root: PathBuf,
    #[serde(default)]
    pub root_custom: bool,
    pub mode: ImportMode,
    pub vn_folder: bool,
    pub existing: Option<Installation>,
    /// A relocation uses its own storage job but retains the library identity.
    #[serde(default)]
    pub relocation: Option<Installation>,
    #[serde(skip)]
    pub replacement: Option<wdeck_storage::Replacement>,
    #[serde(default)]
    pub cleanup_message: Option<String>,
    pub entry: Option<PathBuf>,
    pub runner: Runner,
    pub name: String,
    pub maker: String,
    pub destination_name: String,
    pub art: Artwork,
    pub query: String,
    pub work: Option<WorkCandidate>,
    pub release: Option<Release>,
    pub hidden: bool,
    #[serde(skip)]
    pub prepared: Option<Job>,
    #[serde(skip)]
    pub progress: Option<Progress>,
    #[serde(skip)]
    pub issue: Option<Issue>,
    #[serde(skip)]
    pub message: String,
    #[serde(skip)]
    pub works: Vec<WorkCandidate>,
    #[serde(skip)]
    pub releases: Vec<Release>,
    #[serde(skip)]
    pub releases_page: u16,
    #[serde(skip)]
    pub releases_more: bool,
    #[serde(skip)]
    pub pe: Option<PeInspection>,
    #[serde(skip)]
    pub pending_meta: Option<u64>,
    #[serde(skip)]
    pub reveal: Option<(Slot, ImageCandidate)>,
    #[serde(skip)]
    pub preview: Option<Slot>,
    #[serde(skip)]
    pub remember_password: bool,
}

impl Task {
    pub fn new(root: PathBuf) -> Self {
        Self {
            id: Uuid::new_v4(),
            revision: 1,
            step: Step::Source,
            source: None,
            source_directory: None,
            root,
            root_custom: false,
            mode: ImportMode::Reference,
            vn_folder: false,
            existing: None,
            relocation: None,
            replacement: None,
            cleanup_message: None,
            entry: None,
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
            issue: None,
            message: String::new(),
            works: Vec::new(),
            releases: Vec::new(),
            releases_page: 0,
            releases_more: false,
            pe: None,
            pending_meta: None,
            reveal: None,
            preview: None,
            remember_password: false,
        }
    }

    pub fn edit(installation: Installation, root: PathBuf) -> Self {
        Self {
            source: Some(installation.root.clone()),
            name: installation.name.clone(),
            maker: installation.developer.clone(),
            art: installation.art.clone(),
            runner: installation.runner,
            query: installation
                .vndb_release
                .as_ref()
                .or(installation.vndb_work.as_ref())
                .cloned()
                .unwrap_or_default(),
            existing: Some(installation),
            ..Self::new(root)
        }
    }

    pub fn bump(&mut self) {
        self.revision = self.revision.saturating_add(1);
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
            format!("补充资料 · {}", self.name)
        } else {
            format!("导入 {source}")
        }
    }

    pub fn image_list(&self, slot: Slot) -> Vec<ImageCandidate> {
        let Some(work) = &self.work else {
            return Vec::new();
        };
        let list = work.artwork(self.release.as_ref());
        match slot {
            Slot::Cover => list.portrait,
            Slot::Hero => list.landscape.into_iter().chain(list.screenshots).collect(),
            Slot::Icon => Vec::new(),
        }
    }

    pub fn art_mut(&mut self, slot: Slot) -> &mut String {
        match slot {
            Slot::Cover => &mut self.art.cover,
            Slot::Hero => &mut self.art.hero,
            Slot::Icon => &mut self.art.icon,
        }
    }

    pub fn can_inspect_pe(&self) -> bool {
        if let Some(existing) = &self.existing {
            existing.runner != Runner::Steam
                && existing.origin.is_some()
                && existing.root.is_absolute()
                && existing.entry.is_absolute()
                && existing.entry.starts_with(&existing.root)
                && existing
                    .entry
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        } else {
            self.runner == Runner::Proton && self.entry.is_some() && self.prepared.is_some()
        }
    }

    pub fn icon_choices(&self) -> Vec<(&wdeck_metadata::IconGroup, &wdeck_metadata::IconFrame)> {
        let mut choices = Vec::new();
        if let Some(pe) = &self.pe {
            for group in pe.evidence.icon_groups.iter().take(12) {
                let mut frames = group.frames.iter().collect::<Vec<_>>();
                frames.sort_by_key(|frame| {
                    (
                        frame.id != group.preferred_frame,
                        std::cmp::Reverse(frame.width),
                    )
                });
                choices.extend(frames.into_iter().take(12).map(|frame| (group, frame)));
            }
        }
        choices.truncate(48);
        choices
    }

    pub fn installation(
        &self,
        published: Option<&wdeck_storage::Published>,
    ) -> anyhow::Result<Installation> {
        let work = self.work.as_ref().map(|work| work.id.clone());
        let release = self.release.as_ref().map(|release| release.id.clone());
        if let Some(existing) = &self.existing {
            return Ok(Installation {
                name: self.name.trim().into(),
                developer: self.maker.trim().into(),
                art: self.art.clone(),
                vndb_work: work.or_else(|| existing.vndb_work.clone()),
                vndb_release: if self.work.is_some() {
                    release
                } else {
                    existing.vndb_release.clone()
                },
                ..existing.clone()
            });
        }
        let published = published.ok_or_else(|| anyhow::anyhow!("missing publication"))?;
        if let Some(previous) = &self.relocation {
            let relative = previous.entry.strip_prefix(&previous.root)?;
            anyhow::ensure!(
                self.mode == ImportMode::Move
                    && self.source.as_ref() == Some(&previous.root)
                    && previous.origin.as_ref() == Some(&published.origin)
                    && self.entry.as_deref() == Some(relative),
                "relocated installation identity mismatch"
            );
            return Ok(Installation {
                root: published.path.clone(),
                entry: published.path.join(relative),
                ..previous.clone()
            });
        }
        let job = self
            .prepared
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing prepared job"))?;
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
            id: self.id,
            name: self.name.trim().into(),
            developer: self.maker.trim().into(),
            entry: root.join(relative),
            origin: Some(published.origin.clone()),
            root,
            runner: self.runner,
            art: self.art.clone(),
            vndb_work: work,
            vndb_release: release,
        })
    }
}
