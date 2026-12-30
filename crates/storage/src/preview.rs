use crate::fs::Dir;
use crate::relocation::{owned, same_mount};
use crate::work::{open_source, validate_plan};
use crate::{
    issue, Cancellation, ImportMode, ImportPlan, Issue, Limits, MoveRoots, RootIdentity,
    SourceKind, WorkOptions,
};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanBlock {
    Source(Issue),
    Target(Issue),
    ArchiveSource,
    NotArchive,
    NoDecoder,
    MoveRoots,
    MoveVolume,
    NoSpace,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportPreview {
    pub(crate) copy: Option<PlanBlock>,
    pub(crate) extract: Option<PlanBlock>,
    pub(crate) relocate: Option<PlanBlock>,
    move_identity: Option<(crate::tree::Binding, crate::fs::Identity)>,
    pub available: Option<u64>,
    pub source_bytes: Option<u64>,
}

impl ImportPreview {
    pub fn matches_move(&self, prepared: &crate::Prepared) -> bool {
        self.relocate.is_none()
            && crate::work::approved_move(prepared)
            && self.move_identity == Some((prepared.source, prepared.library))
    }

    pub fn blocked(self, mode: ImportMode) -> Option<PlanBlock> {
        match mode {
            ImportMode::Copy => self.copy,
            ImportMode::ExtractRar => self.extract,
            ImportMode::Move => self.relocate,
        }
    }

    pub fn write_bytes(self, mode: ImportMode) -> Option<u64> {
        match mode {
            ImportMode::Move => Some(0),
            ImportMode::Copy => self.source_bytes,
            ImportMode::ExtractRar => None,
        }
    }
}

/// Read-only preview. The actual import repeats source, destination and space checks.
pub fn preview_import(
    source: &Path,
    library: &Path,
    roots: &MoveRoots,
    decoder: bool,
    cancel: &Cancellation,
) -> ImportPreview {
    preview_import_with_source_kind(source, library, roots, decoder, None, cancel)
}

pub fn preview_import_with_source_kind(
    source: &Path,
    library: &Path,
    roots: &MoveRoots,
    decoder: bool,
    expected: Option<SourceKind>,
    cancel: &Cancellation,
) -> ImportPreview {
    let plan = ImportPlan {
        source: source.into(),
        library_root: library.into(),
        destination: None,
        mode: ImportMode::Copy,
    };
    let opened = cancel
        .check()
        .and_then(|()| crate::names::absolute_path(source))
        .and_then(|()| open_source(&plan, expected));
    let (parent, _, file, binding) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            let blocked = Some(PlanBlock::Source(issue(&error)));
            return ImportPreview {
                copy: blocked,
                extract: blocked,
                relocate: blocked,
                ..ImportPreview::default()
            };
        }
    };
    let archive = !binding.directory && crate::source_volume_group(source).is_some();
    let target = validate_plan(&plan, false).and_then(|()| {
        let dir = RootIdentity::open_local_dir(library)?;
        RootIdentity::from_dir(&dir)?;
        Ok(dir)
    });
    let target_block = target
        .as_ref()
        .err()
        .map(|error| PlanBlock::Target(issue(error)));
    let available = target.as_ref().ok().and_then(|dir| dir.available().ok());
    let mut relocate =
        if !binding.directory || !roots.allows(source) || !roots.allows_library(library) {
            Some(PlanBlock::MoveRoots)
        } else if let Ok(target) = &target {
            let dir = file.try_clone().and_then(Dir::from_file);
            dir.map_err(Into::into)
                .and_then(|dir| {
                    roots.check_source(source, &dir)?;
                    owned(&target.metadata()?)?;
                    same_mount(&dir, &parent)?;
                    same_mount(&dir, target)
                })
                .err()
                .map(|_| PlanBlock::MoveVolume)
        } else {
            target_block
        };
    let source_bytes = if binding.directory {
        let options = WorkOptions {
            limits: Limits {
                entries: 20_000,
                ..Limits::default()
            },
            ..WorkOptions::default()
        };
        match Dir::from_file(file)
            .map_err(Into::into)
            .and_then(|dir| crate::tree::scan_inventory(&dir, &options, cancel))
        {
            Ok(tree) => {
                if tree.items.len() >= crate::relocation::MAX_MOVE_ENTRIES {
                    relocate.get_or_insert(PlanBlock::Source(Issue::Limit));
                }
                Some(tree.bytes)
            }
            Err(error) => {
                relocate.get_or_insert(PlanBlock::Source(issue(&error)));
                None
            }
        }
    } else {
        file.metadata().ok().map(|metadata| metadata.len())
    };
    let move_identity = if relocate.is_none() {
        match target.as_ref().ok().and_then(|dir| dir.identity().ok()) {
            Some(identity) => Some((binding, identity)),
            None => {
                relocate = Some(PlanBlock::MoveVolume);
                None
            }
        }
    } else {
        None
    };
    let full = available
        .zip(source_bytes)
        .is_some_and(|(free, bytes)| free < bytes)
        .then_some(PlanBlock::NoSpace);
    ImportPreview {
        copy: if archive {
            Some(PlanBlock::ArchiveSource)
        } else {
            target_block.or(full)
        },
        extract: if !archive {
            Some(PlanBlock::NotArchive)
        } else if !decoder {
            Some(PlanBlock::NoDecoder)
        } else {
            target_block
        },
        relocate,
        move_identity,
        available,
        source_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn actual_source_type_and_target_access_control_modes() -> crate::Result<()> {
        let home = tempfile::tempdir()?;
        let downloads = home.path().join("Downloads");
        let games = home.path().join("Games");
        let game = downloads.join("directory.rar");
        fs::create_dir_all(&game)?;
        fs::create_dir(&games)?;
        fs::write(game.join("start.exe"), b"game")?;
        let packed = downloads.join("archive.part02.RAR");
        fs::write(&packed, b"fixture")?;
        let legacy = downloads.join("archive.R00");
        fs::write(&legacy, b"legacy fixture")?;
        let roots = MoveRoots::new(vec![downloads, games.clone()])?;
        let cancel = Cancellation::default();
        let local = preview_import(&game, &games, &roots, true, &cancel);
        assert_eq!(
            local.blocked(ImportMode::ExtractRar),
            Some(PlanBlock::NotArchive)
        );
        assert_eq!(local.blocked(ImportMode::Move), None);
        assert_eq!(local.write_bytes(ImportMode::Copy), Some(4));
        assert!(local.available.is_some());
        let rar = preview_import(&packed, &games, &roots, false, &cancel);
        assert_eq!(
            rar.blocked(ImportMode::ExtractRar),
            Some(PlanBlock::NoDecoder)
        );
        assert_eq!(rar.write_bytes(ImportMode::ExtractRar), None);
        assert_eq!(
            preview_import(&legacy, &games, &roots, true, &cancel).blocked(ImportMode::ExtractRar),
            None
        );
        let offline = preview_import(&game, &games.join("unavailable"), &roots, true, &cancel);
        assert!(matches!(
            offline.blocked(ImportMode::Copy),
            Some(PlanBlock::Target(_))
        ));
        assert!(offline.available.is_none());
        assert_eq!(fs::read_dir(&games)?.count(), 0);
        Ok(())
    }
}
