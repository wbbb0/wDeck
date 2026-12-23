use crate::fs::{Dir, Identity};
use crate::{problem, Cancellation, ImportMode, ImportPlan, Issue, Result};
use std::io;
use std::path::{Path, PathBuf};

pub fn lexical_overlap(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

/// A file registered in place shares the identity of its containing game
/// directory. Independent copies and archives only claim the input itself.
pub fn source_scope(plan: &ImportPlan) -> Result<PathBuf> {
    if plan.mode != ImportMode::Reference {
        return Ok(plan.source.clone());
    }
    let (parent, name) = Dir::follow_parent(&plan.source)?;
    let file = parent.read_at(&name, false)?;
    Ok(if file.metadata()?.is_dir() {
        plan.source.clone()
    } else {
        plan.source.parent().unwrap().into()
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
        targets_with_identity.push(claims(target, cancel)?);
    }
    for protected_root in protected {
        let protected_identity = claims(protected_root, cancel)?;
        for target in &targets_with_identity {
            if target.iter().any(|(target_id, target_tail)| {
                protected_identity
                    .iter()
                    .any(|(protected_id, protected_tail)| {
                        target_id == protected_id && lexical_overlap(target_tail, protected_tail)
                    })
            }) {
                return Err(conflict());
            }
        }
    }
    Ok(())
}
