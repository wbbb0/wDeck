use super::{
    history::{Commit, History, Kind},
    payload::{chunks, Transfer, Tree},
    *,
};

/// Capture what was actually launched, including a deliberately offline
/// launch. Never infer a parent from a remote tip the game did not use.
pub fn launch_base(
    game: Uuid,
    local: Option<&Path>,
    previous: Option<&Baseline>,
    cancel: &Cancellation,
) -> Result<Baseline> {
    check_cancel(cancel)?;
    if game.is_nil() || previous.is_some_and(|b| b.game != game) {
        return Err(changed());
    }
    let tree = local
        .map(|path| Tree::scan(path, cancel)?.id())
        .transpose()?;
    // Starting from scratch after a local-only clear did not use the
    // previous save. Do not let this new branch silently replace it.
    let previous = previous.filter(|base| tree.is_some() || base.tree.is_none());
    Ok(Baseline {
        game,
        parent: previous.and_then(|b| b.parent.clone()),
        tree: previous.and_then(|b| b.tree.clone()),
        start: Start { tree },
    })
}

pub fn run(
    store: &mut dyn Store,
    request: Request<'_>,
    cancel: &Cancellation,
    progress: impl FnMut(u64, u64),
) -> Result<Outcome> {
    run_inner(store, request, cancel, progress, None)
}

/// Reconcile a lost acknowledgement without ever staging a download, choosing
/// a branch, or writing a remote object.
pub fn inspect_commit(
    store: &mut dyn Store,
    request: Request<'_>,
    proof: &CommitProof,
    cancel: &Cancellation,
) -> Result<Outcome> {
    if request.operation != Operation::Inspect
        || request.game != proof.group
        || request.device.id != proof.device
    {
        return Err(changed());
    }
    run_inner(store, request, cancel, |_, _| {}, Some(proof))
}

/// Confirm a fresh user choice after an interrupted publication. The proof
/// comes from the same installation and target, never from the UI ticket.
pub fn confirm_choice(
    store: &mut dyn Store,
    request: Request<'_>,
    proof: &CommitProof,
    cancel: &Cancellation,
    progress: impl FnMut(u64, u64),
) -> Result<Outcome> {
    if !matches!(request.operation, Operation::Choose { .. })
        || request.game != proof.group
        || request.device.id != proof.device
    {
        return Err(changed());
    }
    run_inner(store, request, cancel, progress, Some(proof))
}

fn protected_choice(
    proof: &CommitProof,
    history: &History,
    base: Option<&Baseline>,
) -> Result<Option<ProtectedChoice>> {
    let Some(mut choice) = proof.protection.clone() else {
        return Ok(None);
    };
    // A completed resolution supersedes its protective publication. A
    // competing descendant must also be offered on its own current terms.
    if proof.publication == Some(Kind::Resolve) && history.get(&proof.version).is_ok() {
        return Ok(None);
    }
    let saved = choice.saved.get_or_insert_with(|| proof.version.clone());
    if !history.heads.contains(saved) {
        return Ok(None);
    }
    let record = history.get(saved)?;
    let parent = base.and_then(|b| b.parent.as_ref());
    if record.kind != Kind::Save
        || record.device.id != proof.device
        || record.parents.iter().ne(parent)
        || choice
            .old_head
            .as_ref()
            .is_some_and(|id| Some(id) != parent)
    {
        return Err(changed());
    }
    if let Some(selected) = &choice.selected {
        history.get(selected)?;
    }
    Ok(Some(choice))
}

fn run_inner(
    store: &mut dyn Store,
    request: Request<'_>,
    cancel: &Cancellation,
    mut progress: impl FnMut(u64, u64),
    proof: Option<&CommitProof>,
) -> Result<Outcome> {
    check_cancel(cancel)?;
    request.device.validate()?;
    let game = request.game;
    if game.is_nil() {
        return Err(invalid());
    }
    let local = request
        .local
        .map(|path| Tree::scan(path, cancel))
        .transpose()?;
    let id = local.as_ref().map(Tree::id).transpose()?;
    let history = History::load(store, game, cancel)?;
    history.check_base(request.base)?;
    let protection = proof
        .map(|p| protected_choice(p, &history, request.base))
        .transpose()?
        .flatten();
    // A missing tip manifest or missing object is a transport/data error,
    // never a reason to silently roll back to an older complete version.
    if !history.heads.is_empty() {
        let available = chunks(store, game)?;
        let old_head = protection
            .as_ref()
            .and_then(|choice| choice.old_head.as_ref());
        for head in history.heads.iter().chain(old_head) {
            check_cancel(cancel)?;
            let c = history.get(head)?;
            if let Some(tree) = &c.tree {
                Tree::fetch(store, game, tree, c.bytes)?.present(&available)?;
            }
        }
    }
    let mut worker = Worker {
        io: Transfer {
            store,
            game,
            cancel,
            progress: &mut progress,
        },
        request: &request,
        history,
        protection,
        local,
        id,
        base: request.base.cloned(),
    };
    if let Some(proof) = proof.filter(|_| request.operation == Operation::Inspect) {
        return worker.reconcile(proof);
    }
    worker.execute()
}

struct Worker<'a, 'b> {
    io: Transfer<'a>,
    request: &'a Request<'b>,
    history: History,
    protection: Option<ProtectedChoice>,
    local: Option<Tree>,
    id: Option<String>,
    base: Option<Baseline>,
}

impl Worker<'_, '_> {
    fn ticket(&self) -> Ticket {
        Ticket {
            game: self.io.game,
            device: self.request.device.id,
            heads: self.history.heads.clone(),
            base: self.base.clone(),
            local: self.id.clone(),
        }
    }

    fn outcome(&self, status: Status) -> Result<Outcome> {
        check_cancel(self.io.cancel)?;
        Ok(Outcome {
            status,
            base: self.base.clone(),
            ticket: self.ticket(),
            heads: self.history.versions(),
            undo: self.history.undo(self.request.now_ms),
        })
    }

    fn parent(&self) -> Option<&String> {
        self.base.as_ref()?.parent.as_ref()
    }

    fn dirty(&self) -> bool {
        self.id.is_some() && self.id.as_ref() != self.base.as_ref().and_then(|b| b.tree.as_ref())
    }

    fn adopt(&mut self, id: &str) -> Result<()> {
        let tree = self.history.get(id)?.tree.clone();
        self.base = Some(Baseline {
            game: self.io.game,
            parent: Some(id.into()),
            tree: tree.clone(),
            start: Start { tree: tree.clone() },
        });
        self.id = tree;
        Ok(())
    }

    fn refresh(&mut self) -> Result<bool> {
        let prior = self.history.heads.clone();
        self.history.refresh(self.io.store, self.io.cancel)?;
        Ok(prior == self.history.heads)
    }

    fn recheck_local(&self) -> Result<()> {
        check_cancel(self.io.cancel)?;
        if let Some(path) = self.request.local {
            if Tree::scan(path, self.io.cancel)?.id()? != *self.id.as_ref().ok_or_else(changed)? {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn reconcile(&mut self, proof: &CommitProof) -> Result<Outcome> {
        if proof.protection.is_some() && proof.publication == Some(Kind::Save)
            || self.protection.is_some()
        {
            // Even a matching unique head only proves that the backup exists.
            // The prior head remains selectable, but is not a live tip.
            let mut result = self.outcome(Status::Stale)?;
            if let Some(id) = self.protection.as_ref().and_then(|p| p.old_head.as_ref()) {
                result.heads.insert(0, self.history.get(id)?.version(id));
            }
            return Ok(result);
        }
        if let [head] = self.history.heads.as_slice() {
            let record = self.history.get(head)?;
            if head == &proof.version
                && record.tree == proof.tree
                && self.id == proof.tree
                && proof
                    .publication
                    .is_none_or(|kind| kind == record.kind && record.device.id == proof.device)
            {
                self.adopt(&proof.version)?;
                return self.outcome(Status::Current);
            }
        }
        // Only an unissued ordinary save with both inputs unchanged may be
        // scheduled again. Decisions, tombstones and applies need a fresh ticket.
        if proof.publication == Some(Kind::Save)
            && self.id == proof.before
            && self.history.get(&proof.version).is_err()
            && proof.heads == Some(digest(&serde_json::to_vec(&self.history.heads)?))
        {
            return self.execute();
        }
        self.outcome(Status::Stale)
    }

    fn execute(&mut self) -> Result<Outcome> {
        use Operation::*;
        use Status::*;
        let operation = &self.request.operation;
        match operation {
            Choose { ticket, .. } | Delete { ticket } | Undo { ticket, .. } => {
                if *ticket != self.ticket() {
                    return self.outcome(Stale);
                }
                return self.confirm(operation);
            }
            _ => {}
        }
        // Lost response after a successful put: recover this exact branch,
        // even if another device has meanwhile published a competing head.
        if self.dirty() {
            let mut matches = self.history.heads.iter().filter(|id| {
                self.history.get(id).is_ok_and(|c| {
                    c.kind == Kind::Save
                        && c.device.id == self.request.device.id
                        && c.tree == self.id
                        && c.parents.iter().eq(self.parent())
                })
            });
            if let Some(id) = matches.next().cloned() {
                if matches.next().is_none() {
                    self.adopt(&id)?;
                }
            }
        }
        let status = match self.history.heads.as_slice() {
            [] if self.id.is_none() => Current,
            [] => Ahead,
            [head] => {
                let remote = self.history.get(head)?;
                if self.id.is_none() {
                    if remote.tree.is_none() {
                        Current
                    } else {
                        Behind
                    }
                } else if self.parent() == Some(head) {
                    if self.dirty() {
                        Ahead
                    } else {
                        Current
                    }
                } else if self.dirty() {
                    Conflict
                } else if remote.tree == self.id {
                    Current
                } else {
                    Behind
                }
            }
            _ => Conflict,
        };
        match status {
            Current => {
                if let [head] = self.history.heads.as_slice() {
                    self.adopt(&head.clone())?;
                }
                self.outcome(Current)
            }
            Ahead if !matches!(operation, Inspect) => self.upload(),
            Conflict if matches!(operation, Upload) && self.dirty() && self.base.is_some() => {
                self.upload()
            }
            Behind if matches!(operation, Sync) => {
                let id = self.history.heads[0].clone();
                let result = self.stage(&id)?;
                self.recheck_local()?;
                if !self.refresh()? {
                    return self.outcome(Stale);
                }
                self.adopt(&id)?;
                self.outcome(result)
            }
            _ => self.outcome(status),
        }
    }

    fn record(&self, kind: Kind, parents: Vec<String>, tree: Option<String>, bytes: u64) -> Commit {
        Commit {
            game: self.io.game,
            device: self.request.device.clone(),
            time_ms: self.request.now_ms,
            parents,
            tree,
            bytes,
            kind,
            start: self.base.as_ref().map(|b| b.start.clone()),
        }
    }

    // Save is a child of the actual parent only, even if another device
    // finished while the game was running. Never absorb an unseen branch.
    fn save(&mut self, protection: Option<ProtectedChoice>) -> Result<Option<String>> {
        let confirmed = protection.is_some();
        // An unpublished choice needs a protective save and a resolution.
        self.history
            .reserve_versions(self.io.store, if confirmed { 2 } else { 1 })?;
        let path = self.request.local.ok_or_else(invalid)?;
        let local = self.local.as_ref().ok_or_else(invalid)?;
        let known = if let Some(parent) = self.parent() {
            let c = self.history.get(parent)?;
            c.tree
                .as_ref()
                .map(|t| Tree::fetch(self.io.store, self.io.game, t, c.bytes))
                .transpose()?
        } else {
            None
        };
        let id = local.upload(&mut self.io, path, known.as_ref())?;
        let record = self.record(
            Kind::Save,
            self.parent().cloned().into_iter().collect(),
            Some(id),
            local.bytes(),
        );
        self.recheck_local()?;
        let unchanged = self.refresh()?;
        if confirmed && !unchanged {
            return Ok(None);
        }
        let id = self.history.commit(
            self.io.store,
            record,
            self.id.clone(),
            protection,
            self.io.cancel,
        )?;
        self.adopt(&id)?;
        Ok(Some(id))
    }

    fn upload(&mut self) -> Result<Outcome> {
        let id = self.save(None)?.ok_or_else(changed)?;
        if self.history.heads.len() > 1 {
            self.outcome(Status::Conflict)
        } else if self.history.heads.first() == Some(&id) {
            self.outcome(Status::Uploaded)
        } else {
            self.outcome(Status::Behind)
        }
    }

    // Materialize in the private output only. The caller must apply it in
    // its own guarded transaction and persist the matching baseline together.
    fn stage(&mut self, id: &str) -> Result<Status> {
        let record = self.history.get(id)?;
        let Some(tree) = &record.tree else {
            return Ok(Status::Deleted);
        };
        if Some(tree) == self.id.as_ref() {
            return Ok(Status::Current);
        }
        let tree = Tree::fetch(self.io.store, self.io.game, tree, record.bytes)?;
        tree.download(
            &mut self.io,
            self.request.local.zip(self.local.as_ref()),
            self.request.output,
        )?;
        Ok(Status::Downloaded)
    }

    fn confirm(&mut self, operation: &Operation) -> Result<Outcome> {
        use Status::*;
        let mut parents = self.history.heads.clone();
        let mut protection = None;
        let (kind, choice) = match operation {
            Operation::Delete { .. } => (Kind::Delete, None),
            Operation::Undo { version, .. } => {
                if self.dirty()
                    || !self
                        .history
                        .undo(self.request.now_ms)
                        .iter()
                        .any(|v| v.id == *version)
                {
                    return self.outcome(Stale);
                }
                (Kind::Undo, Some(version.clone()))
            }
            Operation::Choose { version, .. } => {
                if let Some(mut earlier) = self.protection.take() {
                    if let Some(old) = &earlier.old_head {
                        parents.push(old.clone());
                    }
                    let saved = earlier.saved.as_ref().ok_or_else(changed)?;
                    if self.id == self.history.get(saved)?.tree {
                        self.adopt(saved)?;
                    }
                    earlier.selected.clone_from(version);
                    protection = Some(earlier);
                }
                if parents.is_empty()
                    || version.as_ref().is_some_and(|id| !parents.contains(id))
                    || (version.is_none() && self.id.is_none())
                {
                    return self.outcome(Stale);
                }
                // Preserve a previously unpublished local choice before a
                // remote selection, so either full set can be recovered.
                if self.dirty() {
                    let mut expected = self.history.heads.clone();
                    let old_head = self.parent().filter(|id| parents.contains(id)).cloned();
                    if let Some(parent) = &old_head {
                        expected.retain(|id| id != parent);
                    }
                    let mut evidence = ProtectedChoice {
                        selected: version.clone(),
                        old_head,
                        saved: None,
                    };
                    let Some(id) = self.save(Some(evidence.clone()))? else {
                        return self.outcome(Stale);
                    };
                    evidence.saved = Some(id.clone());
                    protection = Some(evidence);
                    expected.push(id.clone());
                    expected.sort();
                    if self.history.heads != expected {
                        return self.outcome(Conflict);
                    }
                    parents.push(id);
                } else if let Some(id) = self.parent() {
                    parents.push(id.clone());
                }
                (
                    Kind::Resolve,
                    version.clone().or_else(|| self.parent().cloned()),
                )
            }
            _ => return Err(invalid()),
        };
        self.history.reserve_versions(self.io.store, 1)?;
        parents.sort();
        parents.dedup();
        let (tree, bytes, status) = if let Some(id) = choice {
            let status = self.stage(&id)?;
            let c = self.history.get(&id)?;
            (c.tree.clone(), c.bytes, status)
        } else {
            (None, 0, Deleted)
        };
        self.recheck_local()?;
        if !self.refresh()? {
            return self.outcome(Stale);
        }
        let record = self.record(kind, parents, tree, bytes);
        let id = self.history.commit(
            self.io.store,
            record,
            self.id.clone(),
            protection,
            self.io.cancel,
        )?;
        if self.history.heads != [id.clone()] {
            return self.outcome(Conflict);
        }
        self.adopt(&id)?;
        self.outcome(if status == Current { Uploaded } else { status })
    }
}
