use super::{
    stage::{matches_renamed, name, regular, Stage},
    *,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub directories: usize,
    pub added: usize,
    pub replaced: usize,
}

#[derive(Debug)]
pub struct PublishReport {
    /// Confirmed mutations only, even on cancellation or partial failure.
    pub done: Counts,
    pub result: Result<()>,
    /// Keep the task marker. The last mutation or cleanup is uncertain.
    pub review: bool,
}

#[must_use = "persist the stage identity before publishing, or discard on the worker"]
pub struct Prepared {
    stage: Stage,
    plan: Preview,
    folder: Folder,
    parent: Option<MemberId>,
    ids: Vec<MemberId>,
    origin: RootIdentity,
    subdirectory: Option<(PathBuf, RootIdentity)>,
}

impl Folder {
    /// Rebuild the exact selection. No game entries are written here. Retain
    /// the source (including a decoder's verified folder) through publication.
    pub fn prepare(
        &self,
        parent: Option<MemberId>,
        ids: &[MemberId],
        target: Target<'_>,
        approved: &Preview,
        cancel: &Cancellation,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<Prepared> {
        cancel.check()?;
        check()?;
        let plan = self.preview(parent, ids, target, cancel)?;
        if &plan != approved {
            return Err(changed());
        }
        check()?;
        cancel.check()?;
        let mut stage = Stage::new(&plan)?;
        let result = stage.fill(self, &plan, cancel).and_then(|()| {
            cancel.check()?;
            check()?;
            self.verify(cancel)
        });
        if let Err(error) = result {
            stage
                .clean()
                .map_err(|_| problem(Issue::Review, "cannot settle patch preparation"))?;
            return Err(error);
        }
        Ok(Prepared {
            stage,
            plan,
            folder: self.clone(),
            parent,
            ids: ids.to_vec(),
            origin: target.origin.clone(),
            subdirectory: target
                .subdirectory
                .map(|(p, id)| (p.to_owned(), id.clone())),
        })
    }
}

// The planner examined equivalent names once per parent. Keep full directory
// stamps, advancing only a parent we just changed, instead of rescanning all
// siblings for every file.
struct Parents {
    game: OsString,
    stamps: HashMap<PathBuf, Stamp>,
}

impl Parents {
    fn new(plan: &Preview, subdirectory: Option<&Path>) -> Result<Self> {
        let mut stamps = HashMap::from([(PathBuf::new(), plan.game_stamp)]);
        let mut base = PathBuf::new();
        if let Some(relative) = subdirectory {
            for (name, &stamp) in relative.iter().zip(&plan.ancestors) {
                base.push(name);
                stamps.insert(base.clone(), stamp);
            }
        }
        for change in &plan.changes {
            if change.action == Action::MergeDirectory {
                stamps.insert(
                    change.destination.clone(),
                    change.previous.ok_or_else(changed)?,
                );
            }
        }
        Ok(Self {
            game: plan.game.file_name().ok_or_else(changed)?.to_owned(),
            stamps,
        })
    }

    // A rename updates its parent's stamp and can mask a simultaneous alias
    // creation. Check each modified directory once, even on a partial stop.
    // The original listing and newly published names have separate budgets.
    fn check_names(
        &self,
        stage: &Stage,
        committed: HashMap<&Path, Vec<&Path>>,
        entries: usize,
    ) -> Result<()> {
        let mut budget = NameBudget {
            entries_left: entries,
            names_left: PATH_BYTES * 2,
        };
        let settle = Cancellation::default();
        for (base, paths) in committed {
            let dir = self.open(stage, base)?;
            let names = budget.read(&dir, base, &settle)?;
            for path in paths {
                if !require_exact(&names, path).with_context(|| ConflictAt(path.into()))? {
                    return Err(changed()).context(ConflictAt(path.into()));
                }
            }
            self.open(stage, base)?;
        }
        Ok(())
    }

    fn open(&self, stage: &Stage, path: &Path) -> Result<Dir> {
        let mut directory = stage.current_parent()?.child(&self.game)?;
        let mut base = PathBuf::new();
        let mut names = path.iter();
        loop {
            let info = directory.metadata()?;
            stage::directory_mode(&info, false)?;
            if self.stamps.get(&base) != Some(&Stamp::of(&info)) {
                return Err(changed());
            }
            let Some(name) = names.next() else {
                return Ok(directory);
            };
            base.push(name);
            directory = directory.child(name)?;
        }
    }
}

impl Prepared {
    pub fn stage(&self) -> &StageIdentity {
        &self.stage.identity
    }

    pub fn discard(mut self) -> Result<()> {
        self.stage.clean()
    }

    /// The caller must durably register stage() first. Reauthorize each
    /// game-relative destination on the worker, including directory creation.
    pub fn publish(
        mut self,
        cancel: &Cancellation,
        mut check: impl FnMut(&Path, Counts) -> Result<()>,
    ) -> PublishReport {
        let mut done = Counts::default();
        let result = self.run(cancel, &mut check, &mut done);
        let cleanup = self.stage.clean();
        PublishReport {
            done,
            review: cleanup.is_err(),
            result: result.and(cleanup),
        }
    }

    fn run(
        &mut self,
        cancel: &Cancellation,
        check: &mut impl FnMut(&Path, Counts) -> Result<()>,
        done: &mut Counts,
    ) -> Result<()> {
        let target = Target {
            game: &self.plan.game,
            origin: &self.origin,
            subdirectory: self.subdirectory.as_ref().map(|(p, id)| (p.as_path(), id)),
        };
        let (current, watch) =
            self.folder
                .watched_preview(self.parent, &self.ids, target, cancel)?;
        if current != self.plan {
            return Err(changed());
        }
        drop(current);
        let mut parents = Parents::new(&self.plan, target.subdirectory.map(|(p, _)| p))?;
        // Resolve existing ancestors and all staged identities before the
        // first mutation, including parents of later independent subtrees.
        for path in parents.stamps.keys() {
            cancel.check()?;
            parents.open(&self.stage, path)?;
        }
        for (&id, item) in &self.stage.items {
            cancel.check()?;
            if stamp(&self.stage.dir, &name(id))? != item.stamp {
                return Err(changed());
            }
        }
        crate::tree::check_space(&self.stage.dir, 0, self.folder.index.limits.keep_free_bytes)?;
        let mut committed: HashMap<&Path, Vec<&Path>> = HashMap::new();
        let result = self
            .plan
            .changes
            .iter()
            .try_for_each(|change| -> Result<()> {
                cancel.check()?;
                if change.action == Action::MergeDirectory {
                    return Ok(());
                }
                let path = &change.destination;
                check(path, *done)?;
                cancel.check()?;
                if let Some(watch) = &watch {
                    watch.changes.check()?;
                }
                let member = self.folder.index.member(change.member)?;
                let source = self.folder.open_current()?.metadata_path(&member.path)?;
                if member.stamp != Some(Stamp::of(&source))
                    || (source.is_file() && source.nlink() != 1)
                {
                    return Err(changed());
                }
                self.stage
                    .install(change, &mut parents, cancel, done)
                    .with_context(|| ConflictAt(path.clone()))?;
                committed
                    .entry(path.parent().ok_or_else(changed)?)
                    .or_default()
                    .push(path);
                Ok(())
            });
        if !self.stage.review && !committed.is_empty() {
            self.stage.review = true;
            let entries = self.folder.index.limits.entries + done.added + done.directories;
            parents.check_names(&self.stage, committed, entries)?;
            self.stage.review = false;
        }
        result
    }
}

fn stamp(dir: &Dir, leaf: &OsStr) -> Result<Stamp> {
    let info = dir.probe_child(leaf)?.metadata()?;
    if info.is_dir() {
        Ok(Stamp::of(&info))
    } else {
        regular(&info)
    }
}

impl Stage {
    fn install(
        &mut self,
        change: &Change,
        parents: &mut Parents,
        cancel: &Cancellation,
        done: &mut Counts,
    ) -> Result<()> {
        let relative = &change.destination;
        let parent = relative.parent().ok_or_else(changed)?;
        let leaf = relative.file_name().ok_or_else(changed)?;
        let staged = name(change.member);
        let item = self.items[&change.member];
        let dir = parents.open(self, parent)?;
        if stamp(&self.dir, &staged)? != item.stamp {
            return Err(changed());
        }
        if let Some(previous) = change.previous {
            if stamp(&dir, leaf)? != previous {
                return Err(changed());
            }
        }
        cancel.check()?;
        #[cfg(test)]
        race::run(false);
        // From a successful rename until *both* sides and their durability
        // are verified, neither cancellation nor Drop may remove evidence.
        if change.action == Action::Replace {
            self.dir.rename_exchange(&staged, &dir, leaf)?;
        } else {
            self.dir.rename_noreplace(&staged, &dir, leaf)?;
        }
        self.review = true;
        #[cfg(test)]
        race::run(true);
        parents
            .stamps
            .insert(parent.to_owned(), Stamp::of(&dir.metadata()?));
        // Persist both directory updates even if verification has to leave
        // an ambiguous exchange for review. Attempt both syncs on I/O error.
        dir.sync().and(self.dir.sync())?;
        parents.open(self, parent)?;
        let installed = stamp(&dir, leaf)?;
        if !matches_renamed(
            &dir,
            leaf,
            installed,
            item.stamp,
            item.digest,
            &mut self.buffer,
        )? {
            return Err(changed());
        }
        if let Some(previous) = change.previous {
            let displaced = stamp(&self.dir, &staged)?;
            if !matches_renamed(
                &self.dir,
                &staged,
                displaced,
                previous,
                item.original,
                &mut self.buffer,
            )? {
                // Only undo this one exchange. A later writer owns any
                // changed destination; leave both sides untouched in that case.
                parents.open(self, parent)?;
                if stamp(&self.dir, &staged)? != displaced || stamp(&dir, leaf)? != installed {
                    return Err(changed());
                }
                self.dir.rename_exchange(&staged, &dir, leaf)?;
                parents
                    .stamps
                    .insert(parent.to_owned(), Stamp::of(&dir.metadata()?));
                dir.sync().and(self.dir.sync())?;
                let restored = stamp(&self.dir, &staged)?;
                if !matches_renamed(
                    &self.dir,
                    &staged,
                    restored,
                    installed,
                    item.digest,
                    &mut self.buffer,
                )? || !stamp(&dir, leaf)?.same_after_rename(displaced)
                {
                    return Err(changed());
                }
                self.items
                    .get_mut(&change.member)
                    .ok_or_else(changed)?
                    .stamp = restored;
                self.review = false;
                return Err(changed());
            }
            self.items
                .get_mut(&change.member)
                .ok_or_else(changed)?
                .stamp = displaced;
        } else {
            self.items.remove(&change.member);
        }
        parents.open(self, parent)?;
        if stamp(&dir, leaf)? != installed {
            return Err(changed());
        }
        match change.action {
            Action::CreateDirectory => {
                parents.stamps.insert(relative.to_owned(), installed);
                done.directories += 1;
            }
            Action::Replace => done.replaced += 1,
            Action::Add => done.added += 1,
            Action::MergeDirectory => unreachable!(),
        }
        self.review = false;
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod race {
    use std::cell::RefCell;
    type Hook = Box<dyn FnOnce()>;
    thread_local! { static HOOKS: RefCell<[Option<Hook>;2]> = const { RefCell::new([None,None]) }; }
    pub fn inject(after: bool, hook: impl FnOnce() + 'static) {
        HOOKS.with_borrow_mut(|hooks| hooks[after as usize] = Some(Box::new(hook)));
    }
    pub fn run(after: bool) {
        if let Some(hook) = HOOKS.with_borrow_mut(|hooks| hooks[after as usize].take()) {
            hook();
        }
    }
}
