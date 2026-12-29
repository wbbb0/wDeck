use super::*;
use std::{ffi::OsStr, sync::Weak};
use wdeck_launcher::LauncherError;
use wdeck_storage::{
    check_disjoint,
    fs::{Dir, Stamp},
    patch_archive::{self, Selection},
    Limits,
};

const INDEX_BUDGET: usize = 64 * 1024 * 1024;
const MAX_DRAFTS: usize = 4;

fn target_evidence<T>(evidence: wdeck_launcher::Result<T>, cancel: &Cancellation) -> Result<T> {
    cancel.check()?;
    evidence.map_err(|error| {
        let reason = match &error {
            LauncherError::SteamMountUnavailable => "无法核实 Steam 库挂载，请检查本地存储卷",
            LauncherError::SteamActivityUnknown => "无法核实 Steam 库清单、游戏类型或安装状态",
            LauncherError::InvalidAppId => "Steam 游戏编号无效，请重新扫描游戏库",
            LauncherError::SteamBusy => "此游戏需要更新或正在下载，请先在 Steam 中完成操作",
            _ => crate::run::reason(error.clone()),
        };
        anyhow::Error::new(error).context(reason)
    })
}

pub(super) fn current_origin(
    steam: &SteamRoot,
    target: &SteamPatchTarget,
    cancel: &Cancellation,
) -> Result<RootIdentity> {
    let file = target_evidence(
        target.revalidate_cancellable(steam.path(), &|| cancel.is_cancelled()),
        cancel,
    )?;
    let dir = Dir::from_file(file)?;
    let origin = RootIdentity::from_dir(&dir)?;
    ensure!(
        origin.open_verified(target.path())?.identity()? == dir.identity()?,
        "游戏目录已变化"
    );
    Ok(origin)
}

impl Game {
    fn check_client(&self) -> Result<()> {
        // A missing client in the actor's last census is not proof of exit.
        wdeck_launcher::verify_switch_steam(self.client.as_ref(), &[], &[]).map_err(|error| {
            let reason = match &error {
                LauncherError::SteamBusy if self.client.is_none() => "请先完全退出未接管的 Steam",
                LauncherError::ProcessUnavailable => "无法核实 Steam 进程状态",
                _ => crate::run::reason(error.clone()),
            };
            anyhow::Error::new(error).context(reason)
        })
    }

    fn capture(self, scope: &Scope, cancel: &Cancellation) -> Result<Arc<Checked>> {
        cancel.check()?;
        ensure!(
            wdeck_launcher::steam_root_state().ready() == Some(&self.steam),
            "Steam 库已变化"
        );
        check_disjoint(std::slice::from_ref(&self.path), &scope.common, cancel)?;
        self.check_client()?;
        let evidence = target_evidence(
            SteamPatchTarget::capture_cancellable(
                self.steam.path(),
                &self.app,
                &self.path,
                &|| cancel.is_cancelled(),
            ),
            cancel,
        )?;
        let origin = current_origin(&self.steam, &evidence, cancel)?;
        Ok(Arc::new(Checked {
            game: self,
            evidence,
            origin,
        }))
    }
}

impl Checked {
    fn verify(&self, cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        let state = wdeck_launcher::steam_root_state();
        ensure!(state.ready() == Some(&self.game.steam), "Steam 目录已变化");
        self.game.check_client()?;
        ensure!(
            current_origin(&self.game.steam, &self.evidence, cancel)? == self.origin,
            "游戏目录已变化"
        );
        cancel.check()
    }
}

impl Source {
    fn scan(
        check: Check,
        password: Option<Arc<SessionPassword>>,
        scope: &Scope,
        cancel: &Cancellation,
    ) -> Result<Arc<Self>> {
        cancel.check()?;
        ensure!(!check.remote, "请选择本地来源");
        let picked = check.clone().verify().context("文件选择已失效")?;
        let path = picked.path;
        let limits = Limits {
            keep_free_bytes: 128 * 1024 * 1024,
            ..Limits::default()
        };
        let check_path = || scope.protect(vec![path.clone()], None, cancel);
        let data = if picked.directory {
            let origin = RootIdentity::capture(&path)?;
            check_path()?;
            Input::Folder(Folder::scan(&path, &origin, limits, cancel)?)
        } else {
            let (parent, name) = Dir::follow_parent(&path)?;
            let origin = RootIdentity::from_dir(&parent)?;
            let file = Stamp::of(&parent.read_at(&name, true)?.metadata()?);
            check_path()?;
            if !patch_archive::supported(&path) {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
            }
            let data = Dir::open(&scope.data)?;
            data.check_private()?;
            let scratch = data.ensure_child(OsStr::new("patch-scratch"), 0o700)?;
            scratch.check_private()?;
            let archive = Archive::scan(
                &path,
                &scope.data.join("patch-scratch"),
                limits,
                password.as_deref(),
                cancel,
            )?;
            ensure!(archive.matches(&origin, &file), "压缩包已变化");
            Input::Archive(Box::new(archive), password)
        };
        let source = Arc::new(Self { path, data });
        scope.protect(source.paths(), None, cancel)?;
        // Recheck the exact delivered row or Current generation *after*
        // capturing the durable folder/volume identities.
        check.verify().context("文件选择已变化")?;
        Ok(source)
    }

    fn paths(&self) -> Vec<PathBuf> {
        match &self.data {
            Input::Folder(_) => vec![self.path.clone()],
            Input::Archive(archive, _) => archive.sources().collect(),
        }
    }
}

impl Scope {
    fn protect(
        &self,
        mut paths: Vec<PathBuf>,
        target: Option<&Checked>,
        cancel: &Cancellation,
    ) -> Result<()> {
        ensure!(!paths.is_empty(), "补丁来源不可用");
        let mut extra = crate::catalog::steam_protection_now()?;
        if let Some(game) = target {
            extra.push(game.game.path.clone());
        }
        extra.extend_from_slice(&self.source);
        extra.sort_unstable();
        extra.dedup();
        check_disjoint(&paths, &extra, cancel)?;
        if let Some(game) = target {
            paths.push(game.game.path.clone());
        }
        if !self.common.is_empty() {
            check_disjoint(&paths, &self.common, cancel)?;
        }
        cancel.check()
    }
}

impl Plan {
    // Full digests at handoff. On subsequent file boundaries recheck the
    // same volume group, stamps and directory without hashing it per file.
    fn verify(&self, scope: &Scope, cancel: &Cancellation, full: bool) -> Result<()> {
        scope.protect(self.source.paths(), Some(&self.target), cancel)?;
        if let Input::Archive(archive, _) = &self.source.data {
            if full {
                archive.verify(cancel)?;
            } else {
                archive.recheck(cancel)?;
            }
        }
        self.target.verify(cancel)
    }

    fn selection<'a>(
        &'a self,
        extracted: Option<&'a Selection>,
    ) -> Result<(&'a Folder, Option<MemberId>, &'a [MemberId])> {
        match (&self.source.data, extracted) {
            (Input::Folder(folder), None) => Ok((folder, self.parent, &self.ids)),
            (Input::Archive(..), Some(selected)) => Ok((selected.folder(), None, selected.ids())),
            _ => anyhow::bail!("请重新预览补丁"),
        }
    }
}

// Keep the exact extraction behind its preview. Weak ownership lets a closed
// or revised draft release all temporary files on this thread.
struct Approval {
    approved: Weak<Preview>,
    source: Weak<Source>,
    target: Weak<Checked>,
    parent: Option<MemberId>,
    ids: Vec<MemberId>,
    destination: Option<(PathBuf, RootIdentity)>,
    selection: Option<Selection>,
}

#[derive(Default)]
struct Worker {
    sources: Vec<Weak<Source>>,
    approvals: Vec<Approval>,
}

impl Worker {
    fn prune(&mut self) {
        self.sources.retain(|source| source.strong_count() != 0);
        self.approvals.retain(|a| {
            a.approved.strong_count() != 0
                && a.target.strong_count() != 0
                && a.source.strong_count() != 0
        });
    }

    fn budget(&self, extra: usize) -> Result<()> {
        let used = self
            .sources
            .iter()
            .filter_map(Weak::upgrade)
            .map(|s| s.retained_bytes())
            .chain(
                self.approvals
                    .iter()
                    .filter_map(|a| a.selection.as_ref())
                    .map(|s| s.folder().index().retained_bytes()),
            )
            .sum::<usize>();
        ensure!(
            used.saturating_add(extra) <= INDEX_BUDGET,
            "补丁目录索引总量超限，请先关闭其他补丁页面"
        );
        Ok(())
    }

    fn scan(
        &mut self,
        check: Check,
        password: Option<Arc<SessionPassword>>,
        scope: &Scope,
        cancel: &Cancellation,
    ) -> Result<Arc<Source>> {
        ensure!(self.sources.len() < MAX_DRAFTS, "补丁草稿过多");
        let source = Source::scan(check, password, scope, cancel)?;
        self.budget(source.retained_bytes())?;
        self.sources.push(Arc::downgrade(&source));
        Ok(source)
    }

    fn preview(
        &mut self,
        plan: Plan,
        scope: &Scope,
        cancel: &Cancellation,
    ) -> Result<Arc<Preview>> {
        ensure!(self.approvals.len() < MAX_DRAFTS, "请先关闭其他补丁预览");
        plan.verify(scope, cancel, false)?;
        let selection = match &plan.source.data {
            Input::Folder(_) => None,
            Input::Archive(archive, password) => {
                let selection =
                    archive.extract(plan.parent, &plan.ids, password.as_deref(), cancel)?;
                self.budget(selection.folder().index().retained_bytes())?;
                Some(selection)
            }
        };
        let (folder, parent, ids) = plan.selection(selection.as_ref())?;
        let preview = Arc::new(folder.preview(parent, ids, plan.destination(), cancel)?);
        plan.verify(scope, cancel, true)?;
        self.approvals.push(Approval {
            approved: Arc::downgrade(&preview),
            source: Arc::downgrade(&plan.source),
            target: Arc::downgrade(&plan.target),
            parent: plan.parent,
            ids: plan.ids,
            destination: plan.subdirectory,
            selection,
        });
        Ok(preview)
    }

    fn install(
        &mut self,
        id: Uuid,
        plan: Plan,
        approved: Arc<Preview>,
        scope: &Scope,
        cancel: &Cancellation,
        reports: &Sender<Reply>,
    ) -> Result<Outcome> {
        let index = self
            .approvals
            .iter()
            .position(|a| a.approved.ptr_eq(&Arc::downgrade(&approved)))
            .context("预览已失效，请重新核对")?;
        let approval = self.approvals.swap_remove(index);
        ensure!(
            approval.source.ptr_eq(&Arc::downgrade(&plan.source))
                && approval.target.ptr_eq(&Arc::downgrade(&plan.target))
                && approval.ids == plan.ids
                && approval.parent == plan.parent
                && approval.destination == plan.subdirectory,
            "预览内容已变化"
        );
        cancel.check()?;
        let install = plan.target.install();
        let store = wdeck_saves::SaveStore::open(&scope.saves)?;
        let roots = wdeck_saves::SaveRoots {
            game: plan.target.path().into(),
            entry_dir: None,
            prefix: None,
            emulator: None,
        };
        let _lock = store.lock_for(install, &roots, Some(plan.target.origin()))?;
        let (folder, parent, ids) = plan.selection(approval.selection.as_ref())?;
        let prepared =
            folder.prepare(parent, ids, plan.destination(), &approved, cancel, || {
                plan.verify(scope, cancel, false)
            })?;
        let (permit, gate) = bounded(1);
        let accepted = !cancel.is_cancelled()
            && reports
                .send(Reply::Ready(id, prepared.stage().clone(), permit))
                .is_ok()
            && gate.recv_timeout(Duration::from_secs(15)).ok() == Some(true);
        if !accepted {
            let discarded = prepared.discard();
            return Ok(Outcome {
                install,
                done: Some(Counts::default()),
                review: discarded.is_err(),
                result: discarded.and(Err(anyhow::anyhow!("未获安装许可，未写入游戏"))),
            });
        }
        let mut first = true;
        let report = prepared.publish(cancel, |_, _| {
            plan.verify(scope, cancel, std::mem::take(&mut first))
        });
        Ok(Outcome {
            install,
            done: Some(report.done),
            result: report.result,
            review: report.review,
        })
    }
}

pub(super) fn run(rx: Receiver<Request>, reports: Sender<Reply>) {
    let mut worker = Worker::default();
    loop {
        worker.prune();
        let request = if worker.approvals.iter().any(|a| a.selection.is_some()) {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(job) => job,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        } else if let Ok(job) = rx.recv() {
            job
        } else {
            break;
        };
        let Request {
            id,
            work,
            scope,
            cancel,
        } = request;
        worker.prune();
        let event = match work {
            Work::Check(game) => Event::Checked(id, game.capture(&scope, &cancel)),
            Work::Scan(check, password) => {
                Event::Scanned(id, worker.scan(check, password, &scope, &cancel))
            }
            Work::Preview(plan) => Event::Previewed(id, worker.preview(plan, &scope, &cancel)),
            Work::Install(plan, approved) => {
                let install = plan.target.install();
                let outcome = worker
                    .install(id, plan, approved, &scope, &cancel, &reports)
                    .unwrap_or_else(|error| Outcome {
                        install,
                        done: Some(Counts::default()),
                        review: wdeck_storage::issue(&error) == wdeck_storage::Issue::Review,
                        result: Err(error),
                    });
                Event::Finished(id, outcome)
            }
        };
        if reports.send(Reply::Complete(id, event)).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_errors_preserve_stage_and_cancellation() {
        let cancel = Cancellation::default();
        for (error, hint) in [
            (LauncherError::SteamMountUnavailable, "挂载"),
            (LauncherError::SteamLibraryChanged, "已变化"),
            (LauncherError::SteamActiveGame, "退出"),
            (LauncherError::SteamActivityUnknown, "清单"),
            (LauncherError::SteamBusy, "更新"),
        ] {
            let result = target_evidence::<()>(Err(error.clone()), &cancel).unwrap_err();
            assert_eq!(result.downcast_ref::<LauncherError>(), Some(&error));
            assert!(result.to_string().contains(hint));
        }
        cancel.cancel();
        let result =
            target_evidence::<()>(Err(LauncherError::SteamMountUnavailable), &cancel).unwrap_err();
        assert_eq!(
            wdeck_storage::issue(&result),
            wdeck_storage::Issue::Cancelled
        );
    }
}
