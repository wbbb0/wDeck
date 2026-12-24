//! Jobs for installed games share the import transaction and publication recovery.
use super::*;

impl Workflow {
    pub fn outside_library(&self, game: &Installation) -> bool {
        game.runner != Runner::Steam && !game.root.starts_with(&self.root)
    }

    pub fn relocating(&self, id: &Uuid) -> bool {
        self.tasks.values().any(|task| {
            task.step != Step::Done && task.relocation.as_ref().is_some_and(|game| game.id == *id)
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
                "仅登记了单个文件。请移出库后选择完整游戏目录重新添加。",
            )]);
        }
        ensure!(
            original.state == JobState::Published
                && original
                    .published
                    .as_ref()
                    .is_some_and(|p| Some(&p.origin) == game.origin.as_ref()),
            "登记记录与当前目录身份不一致"
        );
        let mut task = Task::new(self.root.clone());
        task.mode = ImportMode::Move;
        task.source = Some(game.root.clone());
        task.source_directory = Some(true);
        task.name = game.name.clone();
        task.maker = game.developer.clone();
        task.runner = game.runner;
        task.art = game.art.clone();
        task.entry = Some(game.entry.strip_prefix(&game.root)?.into());
        task.destination_name = game
            .root
            .file_name()
            .and_then(|p| p.to_str())
            .unwrap_or_default()
            .into();
        task.step = Step::Preparing;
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
        let tx = db.unchecked_transaction()?;
        let job = storage::create_move_idempotent(&tx, task.id, &plan, &self.move_roots)?;
        task.prepared = Some(job.clone());
        save(&tx, &key, &task)?;
        tx.commit()?;
        self.tasks.insert(key.clone(), task);
        self.queue(&key, Work::Prepare(job, Vec::new()));
        Ok(vec![Outcome::Show(key)])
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
        self.queue(key, Work::Replace(job, Box::new(approval)));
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
