//! Jobs for installed games share the import transaction and publication recovery.
use super::*;

impl Workflow {
    pub fn outside_library(&self, game: &Installation) -> bool {
        game.runner != Runner::Steam && game.managed.is_none() && !game.root.starts_with(&self.root)
    }

    pub fn relocating(&self, id: &Uuid) -> bool {
        self.tasks.values().any(|task| {
            (task.step != Step::Done && task.relocation.as_ref().is_some_and(|game| game.id == *id))
                || (task.editor.frozen
                    && task.step == Step::MoveConfirm
                    && task.existing.as_ref().is_some_and(|game| game.id == *id))
        })
    }

    pub fn relocate(&mut self, db: &Connection, game: Installation) -> Result<Vec<Outcome>> {
        if let Some(key) = self.editing_key(&game.id).map(str::to_owned) {
            if self.tasks[&key].existing.is_some() {
                return Ok(vec![Outcome::Inform("请先完成或取消资料编辑")]);
            }
            self.parked.remove(&key);
            return Ok(vec![Outcome::Show(key)]);
        }
        ensure!(self.outside_library(&game), "请选择游戏库外的本地游戏");
        if !self.move_roots.allows(&game.root) || !self.move_roots.allows_library(&self.root) {
            return Ok(vec![Outcome::Inform(
                "移动仅支持 Downloads 或 Games 内的本地游戏目录和目标库",
            )]);
        }
        ensure!(
            self.protected_roots.contains(&game.root) && game.origin.is_some(),
            "无法核对原游戏目录"
        );
        // Reference-to-file owns only the executable, never the surrounding directory.
        let original = storage::load(db, game.id)?
            .ok_or_else(|| anyhow!("缺少原始登记记录，无法核对移动范围"))?;
        if original.plan.mode == ImportMode::Reference
            && !original
                .prepared
                .as_ref()
                .is_some_and(|p| p.source_is_directory())
        {
            return Ok(vec![Outcome::Inform(
                "仅登记了单个文件，不能移动它所在的整个目录。",
            )]);
        }
        let current = storage::current_directory_proof(db, game.id)?;
        ensure!(
            original.state == JobState::Published
                && original.published.as_ref().is_some_and(|p| match current {
                    Some((position, ref proof)) =>
                        position <= game.position_version && Some(proof) == game.origin.as_ref(),
                    None => Some(&p.origin) == game.origin.as_ref(),
                }),
            "登记记录与当前目录身份不一致"
        );
        let mut task = Task::new(self.root.clone());
        task.mode = ImportMode::Move;
        task.source = Some(game.root.clone());
        task.source_directory = Some(true);
        task.name = game.name.clone();
        task.maker = game.developer.clone();
        task.category = game.category.clone();
        task.details = game.details.clone();
        task.runner = game.runner;
        task.art = game.art.clone();
        task.entry = Some(game.relative_entry()?.into());
        task.destination_name = game
            .root
            .file_name()
            .and_then(|p| p.to_str())
            .unwrap_or_default()
            .into();
        task.step = Step::Creating;
        let plan = ImportPlan {
            source: game.root.clone(),
            library_root: Some(task.root.clone()),
            destination: None,
            mode: ImportMode::Move,
        };
        task.relocation = Some(game);
        let key = task_key(task.id);
        let protected = self.protected_except(&key, Some(&plan.source));
        ensure!(
            !protected
                .iter()
                .any(|path| storage::lexical_overlap(&plan.source, path)
                    || self.root.starts_with(path)),
            "游戏目录与受保护的位置重叠"
        );
        save(db, &key, &task)?;
        self.tasks.insert(key.clone(), task);
        self.queue_creation(&key)?;
        Ok(vec![Outcome::Show(key)])
    }

    /// The session revalidates the live record and takes the save lock before
    /// accepting this action. No filesystem mutation occurs on the preview page.
    pub fn move_confirmation(&self, key: &str, field: &str) -> Option<&Installation> {
        let t = self.tasks.get(key)?;
        if field != "confirm-move" || t.step != Step::MoveConfirm {
            return None;
        }
        t.existing.as_ref().or(t.relocation.as_ref())
    }

    pub(super) fn begin_managed_move(
        &mut self,
        db: &Connection,
        key: &str,
    ) -> Result<Vec<Outcome>> {
        let mut next = self.tasks[key].clone();
        let target = next
            .managed_target()?
            .ok_or_else(|| anyhow!("目标目录未改变"))?;
        let game = next
            .existing
            .take()
            .ok_or_else(|| anyhow!("找不到当前安装"))?;
        let library = game
            .managed
            .as_ref()
            .ok_or_else(|| anyhow!("此游戏不由游戏库管理"))?;
        ensure!(
            key == task_key(next.id)
                && next.step == Step::MoveConfirm
                && next.root == library.root
                && next.source.as_ref() == Some(&game.root)
                && self.protected_roots.contains(&game.root)
                && game.runner != Runner::Steam
                && next.runner == game.runner,
            "原安装位置已变，请重新核对"
        );
        let move_roots = self.install_move_roots(&game)?;
        if !move_roots.allows(&game.root) || !move_roots.allows_library(&library.root) {
            return Ok(vec![Outcome::Inform(
                "此位置不支持移动，可撤销位置修改后保存其他资料",
            )]);
        }
        let protected = self.protected_except(key, Some(&game.root));
        if protected.iter().any(|path| {
            storage::lexical_overlap(&game.root, path)
                || storage::lexical_overlap(&target, path)
                || library.root.starts_with(path)
        }) {
            return Ok(vec![Outcome::Inform("目标已占用，请修改分类或文件夹名称")]);
        }
        next.mode = ImportMode::Move;
        next.source_directory = Some(true);
        next.entry = Some(game.relative_entry()?.into());
        next.relocation = Some(game);
        next.step = Step::Creating;
        next.bump();
        let plan = initial_plan(&next)?;
        if self.destination_reserved(key, &plan) {
            return Ok(vec![Outcome::Inform("目标目录已由其他任务预留")]);
        }
        save(db, key, &next)?;
        self.approved_moves.insert(next.id);
        self.tasks.insert(key.into(), next);
        self.queue_creation(key)
    }

    /// A failed in-library rename has no staged payload. Return to the shared
    /// editor only while the operation is known never to have started.
    pub(super) fn reopen_managed(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let mut next = self.tasks[key].clone();
        let previous = next
            .relocation
            .take()
            .ok_or_else(|| anyhow!("安装信息缺失"))?;
        ensure!(
            previous.managed.is_some()
                && !self.operations.contains_key(key)
                && !self.active.as_ref().is_some_and(|a| a.key == key)
                && !self.pending.iter().any(|(k, _)| k == key),
            "正在处理文件，请稍候"
        );
        let tx = db.unchecked_transaction()?;
        if let Some(job) = storage::load(&tx, next.id)? {
            ensure!(
                job.plan.mode == ImportMode::Move
                    && matches!(
                        job.state,
                        JobState::Ready | JobState::Pending | JobState::Waiting
                    ),
                "移动结果待核对"
            );
            let cancelled = storage::request_cancel(&tx, next.id)?;
            storage::finish_cleanup(&tx, next.id, cancelled.generation)?;
        }
        tx.execute("DELETE FROM workflow_tasks WHERE task_key=?1", [key])?;
        tx.commit()?;
        self.approved_moves.remove(&next.id);
        self.tasks.remove(key);
        next.id = Uuid::new_v4();
        next.mode = ImportMode::Reference;
        next.existing = Some(previous);
        next.prepared = None;
        next.issue = None;
        next.step = Step::Metadata;
        next.bump();
        let new_key = task_key(next.id);
        self.tasks.insert(new_key.clone(), next);
        Ok(vec![Outcome::Show(new_key)])
    }

    pub(super) fn destination_reserved(&self, key: &str, plan: &ImportPlan) -> bool {
        let (Some(library), Some(dest)) = (&plan.library_root, &plan.destination) else {
            return false;
        };
        self.tasks.iter().any(|(other, t)| {
            if other == key || matches!(t.step, Step::Done | Step::TrashConfirm) {
                return false;
            }
            let other_plan = t.prepared.as_ref().map(|j| j.plan.clone()).or_else(|| {
                (t.step == Step::Creating)
                    .then(|| initial_plan(t).ok())
                    .flatten()
            });
            other_plan.is_some_and(|p| {
                p.library_root.as_ref() == Some(library)
                    && p.destination
                        .as_deref()
                        .is_some_and(|d| storage::equivalent_destination(d, dest))
            })
        })
    }

    pub(super) fn replace(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let job = task
            .prepared
            .clone()
            .ok_or_else(|| anyhow!("无待入库文件"))?;
        let approval = task
            .replacement
            .clone()
            .ok_or_else(|| anyhow!("请重新核对目标"))?;
        ensure!(
            task.step == Step::ReplaceConfirm
                && job.state == JobState::Ready
                && destination_for_plan(&job.plan).as_ref() == Some(&approval.path),
            "目标已改变"
        );
        self.check_reservation(key, &job.plan)?;
        self.transition(db, key, Step::Publishing)?;
        self.queue(key, Work::Replace((*job).clone(), Box::new(approval)));
        Ok(Vec::new())
    }

    pub(super) fn trash(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let task = &self.tasks[key];
        let job = storage::load(db, task.id)?.ok_or_else(|| anyhow!("无法核对来源"))?;
        let sources = storage::cleanup_sources(&job, &self.move_roots);
        ensure!(
            task.step == Step::TrashConfirm
                && job.state == JobState::Published
                && !sources.is_empty()
                && task.cleanup_message.is_none(),
            "请重新核对原件"
        );
        let protected = self.protected_for(key);
        if sources.iter().any(|source| {
            protected
                .iter()
                .any(|path| storage::lexical_overlap(source, path))
        }) {
            return Ok(vec![Outcome::Inform("原件正被其他游戏或任务使用")]);
        }
        self.transition(db, key, Step::Trashing)?;
        self.queue(key, Work::Trash(job));
        Ok(Vec::new())
    }
}
