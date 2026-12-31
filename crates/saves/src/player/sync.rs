use super::*;
use crate::snapshot::Content;
use std::collections::BTreeSet;

pub(super) struct Incoming {
    pub(super) owned_game: bool,
    pub(super) directory: Dir,
    pub(super) tree: Tree,
}

fn live_path(path: &Path, emulator: bool) -> Result<&Path> {
    if emulator {
        path.strip_prefix("emulator").map_err(|_| unsafe_path())
    } else {
        Ok(path)
    }
}

impl Player<'_> {
    fn staging(&self, path: &Path, cancel: &Cancellation) -> Result<Dir> {
        let protected: Vec<_> = [
            Some(self.store.path.join(self.lock.install.to_string())),
            Some(self.roots.game.clone()),
            self.roots.prefix.clone(),
            self.roots.emulator.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        wdeck_storage::check_disjoint(&[path.to_path_buf()], &protected, cancel)?;
        let dir = Dir::open(path)?;
        dir.check_private()?;
        Ok(dir)
    }

    pub(super) fn export_files(
        &self,
        destination: &Path,
        cancel: &Cancellation,
    ) -> Result<Digest32> {
        let target = self.staging(destination, cancel)?;
        if !target.entries(1)?.is_empty() {
            return Err(unsafe_path());
        }
        let state = self.read(cancel)?;
        let revision = state.revision()?;
        if state.slots.iter().any(|s| !s.row.disabled && s.conflict) {
            return Err(changed());
        }
        for slot in state.slots.iter().filter(|s| s.active(self.roots)) {
            if slot.row.masked && slot.live.bytes == 0 {
                continue;
            }
            for (path, content) in &slot.live.entries {
                if !rules::sync_allowed(path, content.is_none()) {
                    continue;
                }
                let source = state.dir.as_ref().ok_or_else(changed)?;
                tree::copy(
                    source,
                    live_path(path, state.emulator)?,
                    &target,
                    path,
                    *content,
                    cancel,
                )?;
            }
        }
        self.verify_revision(revision, cancel)?;
        if self.staging(destination, cancel)?.identity()? != target.identity()? {
            return Err(changed());
        }
        Ok(revision)
    }

    pub(super) fn apply_files(
        &self,
        incoming: &Path,
        expected: Digest32,
        owned_game: bool,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        let state = self.read(cancel)?;
        if state.revision()? != expected
            || state.slots.iter().any(|s| !s.row.disabled && s.conflict)
        {
            return Err(changed());
        }
        let directory = self.staging(incoming, cancel)?;
        let tree = Tree::scan_incoming(&directory, self.store.limits, cancel)?;
        self.replace(
            state,
            Some(Incoming {
                directory,
                tree,
                owned_game,
            }),
            expected,
            cancel,
            authorize,
        )
    }

    // The remote manifest does not grant arbitrary new destinations. Accept
    // new canonical save locations only in a locally known launch directory.
    fn accept_new(&self, state: &mut State, path: &Path, directory: bool) -> Result<()> {
        let selection = if state.emulator {
            SaveSelection {
                base: SaveBase::Emulator,
                relative: live_path(path, true)?.to_owned(),
            }
        } else {
            let rel = path.strip_prefix("game").map_err(|_| unsafe_path())?;
            let sel = rules::portable(rel.to_owned());
            sel.validate()?;
            let parent = rel.parent().ok_or_else(unsafe_path)?;
            if !(parent.as_os_str().is_empty()
                || self.roots.entry_dir.as_deref() == Some(parent)
                || matches!(parent.to_str(), Some("www" | "game")))
                || !rules::can_receive(&sel, directory)
            {
                return Err(unsafe_path());
            }
            // Unknown local data, including ambiguous names, must not be
            // silently masked by a peer on first use.
            if optional(Dir::open(&self.roots.game)?.read_path(rel))?.is_some() {
                return Err(changed());
            }
            sel
        };
        let row = Row {
            selection,
            source: if state.emulator {
                Source::Emulator
            } else {
                Source::Automatic
            },
            directory,
            seed: None,
            disabled: false,
            masked: false,
            projected_directory: false,
        };
        row.validate(state.emulator, self.roots.entry_dir.as_deref())?;
        state.slots.push(Slot {
            row,
            live: Tree::default(),
            seed: None,
            install: false,
            conflict: false,
            stored_disabled: false,
            missing: false,
        });
        Ok(())
    }

    fn validate_incoming(&self, state: &mut State, incoming: &Tree) -> Result<()> {
        let mut active: BTreeSet<PathBuf> = state
            .slots
            .iter()
            .filter(|s| s.active(self.roots))
            .map(Slot::path)
            .collect();
        let mut parents: BTreeSet<PathBuf> = active
            .iter()
            .flat_map(|p| p.ancestors().skip(1).map(Path::to_owned))
            .collect();
        let mut unique = BTreeSet::new();
        for (path, content) in &incoming.entries {
            if !rules::sync_allowed(path, content.is_none())
                || !unique.insert(wdeck_storage::portable_path_key(
                    path,
                    self.store.limits.max_depth,
                )?)
            {
                return Err(unsafe_path());
            }
            if path.ancestors().any(|p| active.contains(p)) {
                continue;
            }
            if content.is_none()
                && (parents.contains(path)
                    || path == Path::new("game/www")
                    || path == Path::new("game/game")
                    || self
                        .roots
                        .entry_dir
                        .as_ref()
                        .is_some_and(|dir| Path::new("game").join(dir).starts_with(path)))
            {
                continue;
            }
            if state.slots.len() >= MAX_ROOTS {
                return Err(unsafe_path());
            }
            self.accept_new(state, path, content.is_none())?;
            active.insert(path.clone());
            parents.extend(path.ancestors().skip(1).map(Path::to_owned));
        }
        if incoming
            .entries
            .keys()
            .any(|path| !parents.contains(path) && !path.ancestors().any(|p| active.contains(p)))
        {
            return Err(unsafe_path());
        }
        for slot in &state.slots {
            if let Some(content) = incoming.entries.get(&slot.path()) {
                if content.is_none() != slot.row.directory {
                    return Err(unsafe_path());
                }
            }
        }
        state.validate(self.roots, self.store.limits)
    }

    pub(super) fn replace(
        &self,
        mut state: State,
        incoming: Option<Incoming>,
        expected: Digest32,
        cancel: &Cancellation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        let empty = Tree::default();
        let received = incoming.as_ref().map(|data| &data.tree).unwrap_or(&empty);
        self.validate_incoming(&mut state, received)?;
        let preflight = || -> Result<()> {
            if incoming.as_ref().is_some_and(|i| !i.owned_game) {
                let game = Dir::open(&self.roots.game)?;
                self.lock.check_game(&game)?;
                projected_slots(
                    &game,
                    state
                        .slots
                        .iter()
                        .filter(|s| s.active(self.roots))
                        .map(|slot| {
                            (
                                &slot.row.selection,
                                slot.row.directory,
                                !slot.live.entries.is_empty(),
                            )
                        }),
                )?;
            }
            Ok(())
        };
        preflight()?;
        let room = &self.lock.room;
        transaction::publish(
            room,
            state.host(room)?,
            state.emulator,
            Some(incoming.is_none()),
            cancel,
            |stage| {
                let mut names = Vec::new();
                let next = if state.emulator {
                    stage.clone_handle()?
                } else {
                    names.push(ACTIVE.to_string());
                    stage.mkdir(ACTIVE.as_ref(), 0o700)?
                };
                state.copy_private(&next, cancel)?;
                let mut rows = state.rows();
                let mut kept = Tree::default();
                for (slot, row) in state.slots.iter().zip(&mut rows) {
                    let path = slot.path();
                    if state.emulator {
                        names.push(
                            row.selection
                                .relative
                                .to_str()
                                .ok_or_else(unsafe_path)?
                                .to_owned(),
                        );
                    }
                    for (name, content) in &slot.live.entries {
                        if slot.active(self.roots) && rules::sync_allowed(name, content.is_none()) {
                            continue;
                        }
                        // A peer may not turn a directory containing local-only
                        // files into a file, or vice versa.
                        if name
                            .ancestors()
                            .any(|p| received.entries.get(p).is_some_and(Option::is_some))
                        {
                            return Err(unsafe_path());
                        }
                        let on_disk = stored(name, row.disabled);
                        let rel = live_path(&on_disk, state.emulator)?;
                        tree::copy(
                            state.dir.as_ref().ok_or_else(changed)?,
                            rel,
                            &next,
                            rel,
                            *content,
                            cancel,
                        )?;
                        kept.add(name, *content, self.store.limits)?;
                    }
                    if !state.emulator
                        && slot.active(self.roots)
                        && !received.entries.contains_key(&path)
                        && !kept.entries.contains_key(&path)
                    {
                        if row.directory {
                            tree::copy(&next, &path, &next, &path, None, cancel)?;
                            kept.add(&path, None, self.store.limits)?;
                        } else {
                            let (parent, name) = next.path_parent(&path, true)?;
                            parent.create_file(&name, 0o600)?.sync_all()?;
                            parent.sync()?;
                            row.masked = true;
                            kept.add(
                                &path,
                                Some(Content {
                                    bytes: 0,
                                    digest: Sha256::digest([]).into(),
                                }),
                                self.store.limits,
                            )?;
                        }
                    } else if received.entries.contains_key(&path) {
                        row.masked = false;
                    }
                }
                kept.extend(received, self.store.limits)?;
                if kept.bytes + state.private.bytes > self.store.limits.max_bytes
                    || kept.entries.len() + state.private.entries.len()
                        > self.store.limits.max_files
                {
                    return Err(fail(SaveIssue::Limit, "player data budget exceeded"));
                }
                if let Some(input) = &incoming {
                    for (name, content) in &received.entries {
                        tree::copy(
                            &input.directory,
                            name,
                            &next,
                            live_path(name, state.emulator)?,
                            *content,
                            cancel,
                        )?;
                    }
                    if Tree::scan_incoming(&input.directory, self.store.limits, cancel)?
                        != *received
                    {
                        return Err(changed());
                    }
                }
                if !state.emulator {
                    snapshot::write_record(&next, INDEX, &rows)?;
                }
                Ok(names)
            },
            || {
                self.verify_revision(expected, cancel)?;
                preflight()?;
                authorize()
            },
        )?;
        self.report(&self.read(&Cancellation::default())?)
    }
}
