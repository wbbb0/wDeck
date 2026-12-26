//! Retire a verified direct child of an installation category.
use crate::{
    fs::{Dir, Stamp},
    relocation::{owned, DirectoryGuard},
    tree::scan_inventory,
    Cancellation, RootIdentity, WorkOptions,
};
use anyhow::{ensure, Context, Result};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub struct Target<'a> {
    pub library: &'a Path,
    pub library_id: &'a RootIdentity,
    pub category: &'a str,
    pub root: &'a Path,
    pub origin: &'a RootIdentity,
    pub ticket: Uuid,
}

struct Location {
    parent: Dir,
    name: OsString,
    retired: OsString,
}

impl Target<'_> {
    fn location(&self) -> Result<Location> {
        ensure!(
            self.origin.supports_relocation()
                && self.library_id.supports_relocation()
                && !self.ticket.is_nil(),
            "缺少持久的目录身份"
        );
        let name = self
            .root
            .file_name()
            .and_then(OsStr::to_str)
            .context("游戏目录名无效")?;
        let relative = crate::game_destination(self.category, name)?;
        ensure!(
            self.library.join(&relative) == self.root,
            "游戏不在登记的分类目录内"
        );
        let library = self.library_id.open_verified(self.library)?;
        let (parent, name) = library.path_parent(&relative, false)?;
        owned(&parent.metadata()?)?;
        let retired = OsString::from(format!(".wdeck-uninstall-{}", self.ticket));
        Ok(Location {
            parent,
            name,
            retired,
        })
    }

    /// Keep the source under change observation through the final save backup.
    pub fn prepare(&self, protected: &[PathBuf]) -> Result<Verified> {
        let loc = self.location()?;
        ensure!(!loc.parent.has_name(&loc.retired)?, "隔离目录已被占用");
        let source = loc.parent.child(&loc.name)?;
        ensure!(
            RootIdentity::from_dir(&source)? == *self.origin,
            "游戏目录已更换"
        );
        let cancel = Cancellation::default();
        crate::check_disjoint(
            &[self.root.to_owned(), self.root.with_file_name(&loc.retired)],
            protected,
            &cancel,
        )?;
        let stamp = Stamp::of(&source.metadata()?);
        let tree = scan_inventory(&source, &WorkOptions::default(), &cancel)?;
        let watch = DirectoryGuard::verify(self.root, &source, stamp, &tree, &cancel)?;
        Ok(Verified {
            watch,
            source,
            location: loc,
            ticket: self.ticket,
        })
    }

    /// Only the ticket whose proof witnessed the source may isolate it.
    pub fn isolate(&self, mut proof: Verified) -> Result<()> {
        ensure!(proof.ticket == self.ticket, "卸载凭据已失效");
        proof
            .watch
            .recheck_activity(self.root, &Cancellation::default())?;
        let loc = self.location()?;
        ensure!(
            loc.name == proof.location.name
                && loc.parent.identity()? == proof.location.parent.identity()?,
            "游戏分类目录已更换"
        );
        let live = loc.parent.child(&loc.name)?;
        ensure!(
            live.identity()? == proof.source.identity()?
                && RootIdentity::from_dir(&live)? == *self.origin,
            "游戏目录已变化"
        );
        proof.watch.check()?;
        loc.parent
            .rename_noreplace(&loc.name, &loc.parent, &loc.retired)?;
        ensure!(
            loc.parent.child(&loc.retired)?.identity()? == live.identity()?,
            "隔离期间游戏目录已变化"
        );
        loc.parent.sync()?;
        Ok(())
    }

    /// Until detachment commits, restore the old name without overwriting.
    /// After commit, only the isolated directory may be removed.
    pub fn recover(&self, committed: bool) -> Result<()> {
        let loc = self.location()?;
        if loc.parent.has_name(&loc.retired)? {
            let retired = loc.parent.child(&loc.retired)?;
            ensure!(
                RootIdentity::from_dir(&retired)? == *self.origin,
                "隔离目录已更换"
            );
            if committed {
                owned(&retired.metadata()?)?;
                // Keep the top-level handle pinned during recursive removal.
                for entry in retired.entries(250_000)? {
                    crate::fs::remove_child(&retired, &entry, 65)?;
                }
                retired.sync()?;
                ensure!(
                    retired.identity()? == loc.parent.child(&loc.retired)?.identity()?,
                    "清理期间隔离目录已变化"
                );
                loc.parent.unlink(&loc.retired, true)?;
            } else {
                loc.parent
                    .rename_noreplace(&loc.retired, &loc.parent, &loc.name)?;
            }
        }
        if !committed {
            ensure!(
                RootIdentity::from_dir(&loc.parent.child(&loc.name)?)? == *self.origin,
                "无法核对恢复后的游戏目录"
            );
        }
        loc.parent.sync()?;
        Ok(())
    }
}

pub struct Verified {
    watch: DirectoryGuard,
    source: Dir,
    location: Location,
    ticket: Uuid,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn interruption_before_and_after_commit_never_touches_reused_names() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let lib = tmp.path();
        let root = lib.join("VN/Test");
        fs::create_dir_all(&root)?;
        fs::write(root.join("play.exe"), b"test")?;
        let origin = RootIdentity::capture(&root)?;
        let library_id = RootIdentity::capture(lib)?;
        let target = Target {
            library: lib,
            library_id: &library_id,
            category: "VN",
            root: &root,
            origin: &origin,
            ticket: Uuid::new_v4(),
        };
        assert!(target.prepare(&[root.join("play.exe")]).is_err());
        let wrong = Target {
            ticket: Uuid::new_v4(),
            ..target
        };
        assert!(wrong.isolate(target.prepare(&[])?).is_err());

        let proof = target.prepare(&[])?;
        fs::write(root.join("changed"), b"late")?;
        assert!(target.isolate(proof).is_err());
        target.isolate(target.prepare(&[])?)?;
        assert!(!root.exists());
        fs::create_dir(&root)?;
        assert!(target.recover(false).is_err());
        fs::remove_dir(&root)?;
        target.recover(false)?;
        target.recover(false)?;
        assert!(root.join("play.exe").exists());

        target.isolate(target.prepare(&[])?)?;
        let quarantine = root.with_file_name(target.location()?.retired);
        let second = lib.join("second");
        fs::rename(&quarantine, &second)?;
        fs::create_dir(&quarantine)?;
        assert!(target.recover(true).is_err());
        fs::remove_dir(&quarantine)?;
        fs::rename(second, quarantine)?;
        fs::create_dir(&root)?;
        fs::write(root.join("keep"), b"another game")?;
        target.recover(true)?;
        target.recover(true)?;
        assert_eq!(fs::read(root.join("keep"))?, b"another game");
        Ok(())
    }
}
