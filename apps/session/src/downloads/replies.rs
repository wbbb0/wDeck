use super::*;
use http::Error;
use transfer::Event;

impl State {
    pub fn receive(&mut self, db: &Connection, event: Event) {
        let token = match &event {
            Event::Progress { token, .. }
            | Event::Checkpoint { token, .. }
            | Event::Finished { token, .. } => *token,
        };
        let Some(i) = self
            .tasks
            .iter()
            .position(|t| t.token == token && matches!(t.op, Op::Fetch | Op::Stopping))
        else {
            return;
        };
        let t = &mut self.tasks[i];
        self.changed = true;
        match event {
            Event::Progress { progress: p, .. } => {
                if t.op != Op::Fetch {
                    return;
                }
                t.progress = p.bytes;
                t.rate.sample(p.bytes);
                t.record.total = p.total;
                t.record.workers = p.workers;
                t.record.resumable = p.resumable;
                if !t.record.manual {
                    if let Some(name) = p.filename {
                        t.record.name = safe_name(&name);
                    }
                }
                if let Some(n) = p.total.filter(|n| *n > t.available) {
                    t.shortage = n - t.available;
                    t.fail(Problem::NoSpace);
                    t.op = Op::Stopping;
                    self.pool.as_ref().unwrap().cancel(token);
                }
            }
            Event::Checkpoint {
                sequence,
                bytes,
                data,
                ..
            } => {
                let ok = !t.record.remove
                    && sequence > t.sequence
                    && data.len() <= MAX_CHECKPOINT
                    && bytes >= t.record.bytes
                    && t.record.replay
                    && !t.record.fallback
                    && bytes <= MAX_SIZE;
                let mut accepted = false;
                if ok {
                    let mut next = t.record.clone();
                    next.bytes = bytes;
                    next.resumable = true;
                    if t.commit(db, next, Some(data)).is_ok() {
                        t.sequence = sequence;
                        accepted = true
                    } else {
                        t.fail(Problem::Save);
                    }
                }
                self.pool.as_ref().unwrap().ack(token, sequence, accepted);
            }
            Event::Finished { result, lost, .. } => {
                if let Err(Error::Http {
                    status: 429 | 503,
                    retry_after: Some(delay),
                }) = &result
                {
                    if let Some(origin) = t.origin() {
                        let until = Instant::now() + (*delay).min(Duration::from_secs(3600));
                        if self.cooldowns.len() >= MAX_OPEN && !self.cooldowns.contains_key(origin)
                        {
                            if let Some(earliest) = self
                                .cooldowns
                                .iter()
                                .min_by_key(|(_, at)| **at)
                                .map(|(key, _)| key.clone())
                            {
                                self.cooldowns.remove(&earliest);
                            }
                        }
                        self.cooldowns
                            .entry(origin.into())
                            .and_modify(|at| *at = (*at).max(until))
                            .or_insert(until);
                    }
                }
                let was_active = t.op == Op::Fetch;
                let transferred = t.progress;
                t.stopped();
                if t.record.remove {
                    return;
                }
                if result.is_err() && (!was_active || !t.live() || self.sleeping || !self.live) {
                    if t.record.problem.is_none() && t.needs_reset() {
                        t.fail(if t.record.replay {
                            Problem::Restart
                        } else {
                            Problem::RequestUsed
                        });
                    }
                    t.save(db);
                    return;
                }
                match result {
                    Ok((out, seal)) => {
                        // A completed file is independent of the request permission.
                        // Preserve it even if Close wins before we can plan publication.
                        t.record.seal = Some(seal);
                        t.record.plain = None;
                        t.url = None;
                        t.checkpoint = None;
                        t.record.bytes = out.bytes;
                        t.progress = out.bytes;
                        t.record.total = Some(out.bytes);
                        t.record.workers = out.workers;
                        t.record.problem = None;
                        if !t.record.manual {
                            if let Some(name) = out.filename {
                                t.record.name = safe_name(&name);
                            }
                        }
                        t.retries = 0;
                        if t.save(db) && t.live() && self.live && !self.sleeping && !self.closing {
                            self.dispatch(i, Op::Plan);
                        }
                        return;
                    }
                    Err(Error::RangeIgnored)
                        if !t.resumed
                            && t.record.replay
                            && t.checkpoint.is_some()
                            && !t.record.fallback =>
                    {
                        // Single clean fallback. Checkpoint identifies the old entity, never
                        // prefixes of the replacement file. Keep it until final publication.
                        let mut r = t.record.clone();
                        r.issued = false;
                        r.bytes = 0;
                        r.resumable = false;
                        r.fallback = true;
                        r.obsolete = r.stage.take();
                        if let Some(n) = r.attempt.checked_add(1) {
                            r.attempt = n;
                            if t.commit(db, r, t.checkpoint.clone()).is_ok() {
                                t.progress = 0;
                                return;
                            }
                        }
                        t.fail(Problem::Save)
                    }
                    Err(_) if !t.record.replay => t.fail(Problem::RequestUsed),
                    Err(err) => {
                        let (problem, delay) = classify(err);
                        if (lost || delay.is_some())
                            && t.retries < 3
                            && !t.record.fallback
                            && (t.checkpoint.is_some() || transferred == 0)
                        {
                            // A single-stream transfer can leave an unacknowledged tail.
                            // Retire that identity before a fresh attempt.
                            if t.checkpoint.is_none() {
                                t.record.obsolete = t.record.stage.take();
                                t.record.attempt = t.record.attempt.saturating_add(1);
                                t.record.issued = false;
                            }
                            let seconds = [2, 5, 15][usize::from(t.retries)];
                            t.retries += 1;
                            t.wait = Some(
                                Instant::now()
                                    + Duration::from_secs(seconds).max(
                                        delay.unwrap_or_default().min(Duration::from_secs(3600)),
                                    )
                                    + Duration::from_millis(token % 311),
                            );
                        } else {
                            t.fail(problem);
                        }
                    }
                }
                t.save(db);
            }
        }
    }
}
fn classify(e: Error) -> (Problem, Option<Duration>) {
    match e {
        Error::Timeout | Error::Network => (Problem::Network, Some(Duration::ZERO)),
        Error::Http {
            status: 429 | 500..=599,
            retry_after,
        } => (Problem::Network, Some(retry_after.unwrap_or_default())),
        Error::Http {
            status: 401 | 403 | 404 | 410,
            ..
        }
        | Error::Redirect => (Problem::Link, None),
        Error::Proxy => (Problem::Proxy, None),
        Error::Io(std::io::ErrorKind::StorageFull) => (Problem::NoSpace, None),
        Error::Io(_) => (Problem::Disk, None),
        Error::Changed | Error::InvalidCheckpoint | Error::RangeIgnored | Error::InvalidTarget => {
            (Problem::Restart, None)
        }
        Error::CheckpointRejected => (Problem::Save, None),
        Error::Tls | Error::Protocol | Error::InvalidRequest => (Problem::Invalid, None),
        _ => (Problem::Error, None),
    }
}
