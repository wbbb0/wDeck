use super::*;

fn slots(art: &Artwork) -> [&str; 4] {
    [&art.cover, &art.hero, &art.logo, &art.icon]
}

pub(super) fn staged<'a>(root: &'a Path, art: &'a Artwork) -> impl Iterator<Item = Uuid> + 'a {
    slots(art)
        .into_iter()
        .filter_map(|s| local_worker::stage_id(root, Path::new(s)))
}

pub(crate) struct Promotion {
    pub(super) root: PathBuf,
    pub(super) art: Artwork,
    pub(super) stamps: Vec<Stamp>,
    pub(super) revision: u64,
    pub(super) move_epoch: Option<u64>,
}

impl Promotion {
    pub(crate) fn run(self, cancel: &Cancellation) -> Completion {
        let result = (|| {
            let mut art = self.art;
            ensure!(
                selected_stamps(&self.root, &art)? == self.stamps,
                "所选图片已变化"
            );
            for id in staged(&self.root, &art).collect::<BTreeSet<_>>() {
                cancel.check()?;
                let keys = slots(&art)
                    .into_iter()
                    .map(Path::new)
                    .filter(|p| local_worker::stage_id(&self.root, p) == Some(id))
                    .filter_map(|p| p.file_name()?.to_str())
                    .collect::<Vec<_>>();
                local_worker::promote(&self.root, id, &keys)?;
            }
            for slot in [&mut art.cover, &mut art.hero, &mut art.logo, &mut art.icon] {
                let path = Path::new(slot);
                if local_worker::stage_id(&self.root, path).is_some() {
                    *slot = self
                        .root
                        .join(path.file_name().unwrap())
                        .to_string_lossy()
                        .into_owned();
                }
            }
            let stamps = image_stamps(&self.root, &art)?;
            Ok((art, stamps))
        })();
        Completion::Promoted(self.revision, self.move_epoch, result)
    }
}

impl Workflow {
    pub(crate) fn transfer_art(
        &self,
        tx: &Transaction<'_>,
        from: &str,
        to: &str,
        art: &Artwork,
    ) -> Result<()> {
        for id in staged(&self.art_dir, art).collect::<BTreeSet<_>>() {
            ensure!(
                tx.execute(
                    "UPDATE workflow_art_stages SET owner=? WHERE id=? AND owner=?",
                    params![to, id.to_string(), from],
                )? == 1,
                "图片暂存归属已变化"
            );
        }
        Ok(())
    }

    // An edited draft may already have removed a slot from its in-memory
    // selection. Use the committed row to decide which old batches to retire.
    pub(crate) fn previous_art(&self, db: &Connection, key: &str) -> Option<Artwork> {
        let t = self.tasks.get(key)?;
        if let Some(confirmed) = &t.retained_metadata {
            return Some(confirmed.art.clone());
        }
        if t.submitted() && !t.approved_selection() {
            let stored: String = db
                .query_row(
                    "SELECT json_extract(data,'$.art') FROM workflow_tasks WHERE task_key=?",
                    [key],
                    |row| row.get(0),
                )
                .ok()?;
            return serde_json::from_str(&stored).ok();
        }
        Some(t.art.clone())
    }

    pub(crate) fn art_promoted(
        &mut self,
        db: &Connection,
        key: &str,
        revision: u64,
        move_epoch: Option<u64>,
        result: Result<(Artwork, Vec<Stamp>)>,
    ) -> Result<Vec<Outcome>> {
        let mut next = self.tasks[key].clone();
        if next.step != Step::Preparing
            || !next.approved_selection()
            || next
                .submission
                .as_ref()
                .is_none_or(|s| s.revision != revision)
        {
            return Ok(vec![]);
        }
        let result = result.and_then(|(art, images)| {
            let selection = next.selection(&art)?;
            let approval = next.submission.as_mut().unwrap();
            approval.selection = selection;
            approval.images = images;
            next.art = art;
            next.bump();
            save(db, key, &next)
        });
        if result.is_err() {
            return self.publication_failed(db, key, Issue::Io);
        }
        let previous = self.tasks.insert(key.to_owned(), next).unwrap();
        self.release_art(db, &previous.art);
        self.advance_submission(db, key, move_epoch == Some(self.protection_epoch))
    }

    pub(crate) fn release_art(&self, db: &Connection, art: &Artwork) {
        for id in staged(&self.art_dir, art).collect::<BTreeSet<_>>() {
            self.release_stage(db, id);
        }
    }

    pub(super) fn release_stage(&self, db: &Connection, id: Uuid) {
        if self
            .tasks
            .values()
            .any(|t| staged(&self.art_dir, &t.art).any(|i| i == id))
        {
            return;
        }
        if db
            .query_row(
                "SELECT 1 FROM workflow_art_stages s WHERE s.id=? AND NOT EXISTS(
                     SELECT 1 FROM workflow_tasks t WHERE t.task_key=s.owner AND instr(t.data,s.id)>0
                 )",
                [id.to_string()],
                |_| Ok(()),
            )
            .is_ok()
        {
            local_worker::reap(&self.art_dir, id, &self.send);
        }
    }

    pub(crate) fn reap_interrupted_stages(&self, db: &Connection) -> Result<()> {
        let mut query = db.prepare(
            "SELECT s.id FROM workflow_art_stages s WHERE NOT EXISTS(
                SELECT 1 FROM workflow_tasks t WHERE t.task_key=s.owner AND instr(t.data,s.id)>0
            ) ORDER BY s.rowid LIMIT 64",
        )?;
        let ids = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for raw in ids {
            if let Ok(id) = Uuid::parse_str(&raw) {
                self.release_stage(db, id);
            }
        }
        Ok(())
    }
}
