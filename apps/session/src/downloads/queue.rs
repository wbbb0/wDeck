use super::*;
use work::Finish;

impl State {
    pub fn accepting(&self) -> bool {
        self.live && !self.closing
    }
    pub fn pause(&mut self, id: Option<Uuid>) {
        for t in &mut self.tasks {
            if id.is_none_or(|v| v == t.id()) && t.live() {
                t.permit = false;
                t.wait = None;
                if matches!(t.record.problem, Some(Problem::Offline | Problem::Volume)) {
                    t.record.problem = None;
                    t.dirty = true;
                }
                if t.op == Op::Fetch {
                    t.op = Op::Stopping;
                    self.pool.as_ref().unwrap().cancel(t.token);
                }
            }
        }
        self.changed = true;
    }
    pub fn close(&mut self) {
        self.live = false;
        self.closing = false;
        self.pause(None);
    }
    pub fn resume(&mut self, id: Option<Uuid>) -> usize {
        if !self.accepting() {
            return 0;
        }
        let mut skip = 0;
        for t in &mut self.tasks {
            if id.is_some_and(|v| v != t.id())
                || t.active()
                || t.done()
                || t.live()
                || t.record.remove
            {
                continue;
            }
            if t.needs_link()
                || t.needs_reset()
                || matches!(t.record.problem, Some(Problem::Changed | Problem::Review))
                || (id.is_none() && t.record.problem.is_some())
            {
                skip += 1;
                continue;
            }
            t.permit = true;
            t.wait = None;
            t.retries = 0;
            t.shortage = 0;
            t.record.problem = None;
            t.dirty = true;
        }
        self.changed = true;
        skip
    }
    pub fn prioritize(&mut self, id: Uuid) {
        let priority = self.token();
        if let Some(t) = self
            .tasks
            .iter_mut()
            .find(|t| t.id() == id && t.live() && !t.active())
        {
            t.priority = priority;
            self.changed = true;
        }
    }
    pub fn restart(&mut self, db: &Connection, id: Uuid, link: Option<&str>) -> Result<()> {
        ensure!(self.accepting());
        let t = self
            .tasks
            .iter_mut()
            .find(|t| t.id() == id)
            .context("下载已移除")?;
        ensure!(
            !t.active()
                && !t.done()
                && !t.record.remove
                && !t.finishing()
                && t.record.obsolete.is_none()
        );
        let mut r = t.record.clone();
        let new = Link::parse(link.or(t.url.as_deref()).context("请更换链接")?)?;
        let restore =
            r.replay && new.source == r.source && t.checkpoint.is_some() && !t.needs_reset();
        if !restore {
            r.obsolete = r.stage.take();
            r.bytes = 0;
            r.total = None;
            r.resumable = false;
            r.fallback = false;
            r.issued = false;
            r.attempt = r.attempt.checked_add(1).context("无法重新下载")?;
            r.workers = 0;
        }
        r.site = new.site;
        r.plain = new.plain;
        r.source = new.source;
        if !r.manual {
            r.name = new.name;
        }
        r.problem = None;
        t.commit(db, r, if restore { t.checkpoint.clone() } else { None })?;
        if !restore {
            t.sequence = 0;
        }
        t.url = Some(new.url);
        t.progress = t.record.bytes;
        t.retries = 0;
        t.permit = true;
        t.wait = None;
        t.shortage = 0;
        self.changed = true;
        Ok(())
    }
    pub fn remove(&mut self, db: &Connection, id: Uuid) -> Result<()> {
        let t = self
            .tasks
            .iter_mut()
            .find(|t| t.id() == id)
            .context("下载已移除")?;
        ensure!(!t.done() && !t.finishing() && !t.record.remove);
        let mut r = t.record.clone();
        r.remove = true;
        r.problem = None;
        t.commit(db, r, None)?;
        t.wait = None;
        t.permit = false;
        if t.op == Op::Fetch {
            t.op = Op::Stopping;
            self.pool.as_ref().unwrap().cancel(t.token);
        }
        self.changed = true;
        Ok(())
    }
    pub fn verify(&mut self, id: Uuid) -> Result<u64> {
        let i = self
            .tasks
            .iter()
            .position(|t| t.id() == id && t.done() && !t.active())
            .context("文件不可用")?;
        self.dispatch(i, Op::Verify);
        Ok(self.tasks[i].token)
    }
    pub fn invalidate(&mut self) {
        for t in &mut self.tasks {
            if !t.live() {
                continue;
            }
            t.wait = None;
            match t.op {
                Op::Opening => t.interrupted = true,
                Op::Fetch => {
                    t.interrupted = true;
                    t.op = Op::Stopping;
                    self.pool.as_ref().unwrap().cancel(t.token);
                }
                _ => {}
            }
        }
        self.changed = true;
    }
    pub fn sleep(&mut self, sleeping: bool) {
        if self.sleeping != sleeping {
            self.sleeping = sleeping;
            if sleeping {
                self.invalidate()
            }
        }
    }
    pub fn take_change(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
    pub fn schedule(&mut self, db: &Connection) {
        let now = Instant::now();
        for t in &mut self.tasks {
            if t.dirty {
                t.save(db);
            }
        }
        self.cooldowns.retain(|_, until| *until > now);
        for t in self
            .tasks
            .iter_mut()
            .filter(|t| t.live() && !t.active() && !t.finishing())
        {
            if let Some(&until) = t.origin().and_then(|origin| self.cooldowns.get(origin)) {
                t.wait = Some(t.wait.unwrap_or(until).max(until));
            }
        }
        let mut room = 4usize.saturating_sub(self.tasks.iter().filter(|t| t.active()).count());
        let running = self
            .tasks
            .iter()
            .filter(|t| matches!(t.op, Op::Opening | Op::Fetch | Op::Stopping))
            .count();
        let mut free = self.config.simultaneous.saturating_sub(running);
        while room > 0 {
            let next = self
                .tasks
                .iter()
                .enumerate()
                .filter_map(|(i, t)| {
                    if t.active() || t.dirty || t.done() || t.wait.is_some_and(|at| at > now) {
                        return None;
                    }
                    let op = if t.record.plan.is_some() && !t.recovered {
                        Op::Recover
                    } else if t.record.remove
                        && !matches!(t.record.problem, Some(Problem::Review | Problem::Changed))
                    {
                        Op::Remove
                    } else if self.accepting() && !self.sleeping && t.live() {
                        if t.record.plan.is_some() {
                            Op::Publish
                        } else if t.record.seal.is_some() {
                            Op::Plan
                        } else if free > 0 {
                            Op::Opening
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    };
                    Some((i, op, t.priority, std::cmp::Reverse(t.record.created)))
                })
                .max_by_key(|(_, _, p, at)| (*p, *at));
            let Some((i, op, _, _)) = next else { break };
            if op == Op::Opening {
                free -= 1;
            }
            let t = &mut self.tasks[i];
            t.wait = None;
            t.interrupted = false;
            if op == Op::Opening {
                if t.needs_link() {
                    t.fail(Problem::Link);
                    continue;
                }
                if t.needs_reset() {
                    t.fail(if t.record.replay {
                        Problem::Restart
                    } else {
                        Problem::RequestUsed
                    });
                    continue;
                }
                t.record.problem = None;
            }
            self.dispatch(i, op);
            self.changed = true;
            room -= 1;
        }
    }
    pub fn io_done(&mut self, db: &Connection, report: work::Report) -> Result<()> {
        let Some(i) = self
            .tasks
            .iter()
            .position(|t| t.token == report.token && t.active())
        else {
            return Ok(());
        };
        let allowed = self.accepting() && !self.sleeping;
        self.changed = true;
        let t = &mut self.tasks[i];
        let op = t.op;
        t.op = Op::Idle;
        match report.result {
            Finish::Open(stage, file, route, avail) => {
                t.record.dest = stage.destination().clone();
                t.record.stage = Some(stage);
                t.record.obsolete = None;
                t.available = avail.saturating_add(t.record.bytes);
                if let Some(&until) = t
                    .origin()
                    .and_then(|o| self.cooldowns.get(o))
                    .filter(|&&at| at > Instant::now())
                {
                    if t.live() {
                        t.wait = Some(until);
                    }
                    t.save(db);
                    return Ok(());
                }
                if !allowed || !t.live() || t.interrupted {
                    t.save(db);
                    return Ok(());
                }
                if let Some(n) = t.record.total.filter(|n| *n > t.available) {
                    t.shortage = n - t.available;
                    t.fail(Problem::NoSpace);
                    t.save(db);
                    return Ok(());
                }
                // Never emit a request until this attempt and file identity are durable.
                t.resumed = t.checkpoint.is_some();
                let mut record = t.record.clone();
                record.issued = true;
                if t.commit(db, record, t.checkpoint.clone()).is_err() {
                    t.fail(Problem::Save);
                    return Ok(());
                }
                let (resume, fallback) = if t.record.fallback {
                    (None, t.checkpoint.clone())
                } else {
                    (t.checkpoint.clone(), None)
                };
                let job = transfer::Job {
                    file,
                    url: t.url.clone().context("missing URL")?,
                    replay: if t.record.replay {
                        http::Replay::Allowed
                    } else {
                        http::Replay::Once
                    },
                    direct: t.record.direct,
                    proxy: route.endpoint().map(|e| e.url().to_owned()),
                    no_proxy: route.no_proxy().to_string(),
                    max_bytes: MAX_SIZE,
                    resume,
                    fallback,
                };
                t.op = Op::Fetch;
                if !self.pool().start(report.token, job) {
                    self.tasks[i].stopped();
                    self.tasks[i].fail(Problem::Error)
                }
            }
            Finish::Planned(plan) => {
                t.record.plan = Some(plan);
                t.record.seal = None;
                t.record.problem = None;
                t.recovered = true;
                if t.save(db) && t.live() && allowed {
                    self.dispatch(i, Op::Publish)
                }
            }
            Finish::Published(file) => {
                let path = file.path();
                if let Some(name) = path.file_name().and_then(|v| v.to_str()) {
                    t.record.name = name.to_owned();
                }
                t.record.published = Some(file);
                t.record.completed = Some(db::now());
                t.record.stage = None;
                t.record.plan = None;
                t.record.plain = None;
                t.url = None;
                t.record.problem = None;
                t.checkpoint = None;
                t.permit = false;
                t.save(db);
                self.trim_history(db)?;
            }
            Finish::Unpublished => {
                t.recovered = true;
                t.record.problem = None;
                t.dirty = true;
            }
            Finish::Removed => {
                let tx = db::try_write(db)?;
                tx.execute("DELETE FROM downloads WHERE id=?1", [t.id().to_string()])?;
                tx.commit()?;
                self.tasks.remove(i);
            }
            Finish::Collision if op == Op::Publish => {
                if t.retries < 8 {
                    t.retries += 1;
                    self.dispatch(i, Op::Plan)
                } else {
                    t.fail(Problem::Review);
                }
            }
            Finish::Failed(Problem::Offline) if t.live() => {
                t.wait = Some(Instant::now() + Duration::from_secs(60));
                t.record.problem = Some(Problem::Offline);
            }
            Finish::Failed(Problem::Volume) if t.live() || t.record.remove || op == Op::Recover => {
                t.wait = Some(Instant::now() + Duration::from_secs(10));
                t.record.problem = Some(Problem::Volume);
            }
            Finish::Failed(problem) => {
                t.recovered = true;
                t.fail(if t.record.remove || op == Op::Recover {
                    Problem::Review
                } else {
                    problem
                });
                t.save(db);
            }
            Finish::Verified(_) => {
                t.record.problem = None;
                t.save(db);
            }
            _ => {
                t.fail(Problem::Review);
            }
        }
        Ok(())
    }
}
