use crate::fs::{Dir, Identity, RootIdentity};
use crate::{problem, Cancellation, ImportMode, ImportPlan, Issue, Result, SourceKind};
use std::io;
use std::path::{Path, PathBuf};

pub fn lexical_overlap(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

/// A file registered in place shares the identity of its containing game
/// directory. Independent copies and archives only claim the input itself.
pub fn source_scope(plan: &ImportPlan) -> Result<PathBuf> {
    source_scope_with_kind(plan, None)
}

/// Uses the selected scope when opening a reference on the worker.
pub fn source_scope_with_kind(plan: &ImportPlan, expected: Option<SourceKind>) -> Result<PathBuf> {
    if plan.mode != ImportMode::Reference {
        return Ok(plan.source.clone());
    }
    let parent_path = plan
        .source
        .parent()
        .ok_or_else(|| problem(Issue::UnsafePath, "source has no parent"))?;
    let (_, _, _, binding) = crate::work::open_source(plan, expected)?;
    Ok(if binding.directory {
        plan.source.clone()
    } else {
        parent_path.into()
    })
}

fn existing_identity(path: &Path) -> io::Result<Identity> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            let directory = Dir::open(parent)?;
            Identity::of(&directory.read_at(name, false)?)
        }
        _ => Dir::open(path)?.identity(),
    }
}

fn claims(path: &Path, cancel: &Cancellation) -> Result<Vec<(Identity, PathBuf)>> {
    let mut existing = Vec::new();
    for ancestor in path.ancestors() {
        cancel.check()?;
        if let Ok(identity) = existing_identity(ancestor) {
            existing.push((identity, path.strip_prefix(ancestor)?.into()));
        }
    }
    Ok(existing)
}

fn mounted_location(path: &Path, cancel: &Cancellation) -> Result<Option<((u32, u32), PathBuf)>> {
    for ancestor in path.ancestors() {
        cancel.check()?;
        match RootIdentity::open_local_dir(ancestor) {
            Ok(directory) => {
                let (volume, location) = directory.local_mount_path()?;
                return Ok(Some((volume, location.join(path.strip_prefix(ancestor)?))));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

/// Validate lexical containment and aliases exposed by the same filesystem
/// object. Missing roots keep their lexical reservation. Run on an I/O worker.
pub fn check_disjoint(
    targets: &[PathBuf],
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<()> {
    let conflict = || {
        problem(
            Issue::Conflict,
            "source or destination overlaps a protected installation",
        )
    };
    let mut targets_with_identity = Vec::with_capacity(targets.len());
    for target in targets {
        if protected.iter().any(|other| lexical_overlap(target, other)) {
            return Err(conflict());
        }
        targets_with_identity.push((claims(target, cancel)?, mounted_location(target, cancel)?));
    }
    for protected_root in protected {
        let protected_identity = claims(protected_root, cancel)?;
        let root_location = mounted_location(protected_root, cancel)?;
        for (target, target_location) in &targets_with_identity {
            let same_location = target_location
                .as_ref()
                .zip(root_location.as_ref())
                .is_some_and(|((target_device, target_path), (root_device, root_path))| {
                    target_device == root_device && lexical_overlap(target_path, root_path)
                });
            if same_location
                || target.iter().any(|(target_id, target_tail)| {
                    protected_identity
                        .iter()
                        .any(|(protected_id, protected_tail)| {
                            target_id == protected_id
                                && lexical_overlap(target_tail, protected_tail)
                        })
                })
            {
                return Err(conflict());
            }
        }
    }
    Ok(())
}

/// Writable library containers may contain protected siblings such as games
/// and the reserved staging name. A container itself cannot be a protected
/// root or a descendant of one.
pub(crate) fn check_library_container(
    library: &Path,
    opened: &Dir,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<()> {
    let conflict = || {
        problem(
            Issue::Conflict,
            "library root is inside a protected installation or directory",
        )
    };
    if protected.iter().any(|root| library.starts_with(root)) {
        return Err(conflict());
    }
    let (volume, location) = opened.local_mount_path()?;
    let library_claims = claims(library, cancel)?;
    for root in protected {
        cancel.check()?;
        if let Some((protected_volume, protected_location)) = mounted_location(root, cancel)? {
            if volume == protected_volume && location.starts_with(protected_location) {
                return Err(conflict());
            }
        }
        let root_claims = claims(root, cancel)?;
        if library_claims.iter().any(|(library_id, library_tail)| {
            root_claims.iter().any(|(root_id, root_tail)| {
                library_id == root_id && library_tail.starts_with(root_tail)
            })
        }) {
            return Err(conflict());
        }
    }
    Ok(())
}
