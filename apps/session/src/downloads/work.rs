//! Disk and network setup never run in the session loop.
use super::*;
use std::{fs::File, path::PathBuf};
use wdeck_storage::Issue;

pub(crate) enum Finish {
    Location(Result<Destination>),
    Open(Stage, File, wdeck_proxy::Route, u64),
    Planned(Plan),
    Published(Published),
    Unpublished,
    Removed,
    Verified(PathBuf),
    Failed(Problem),
    Collision,
}
pub(crate) struct Report {
    pub token: u64,
    pub result: Finish,
}
fn problem(e: anyhow::Error) -> Finish {
    match wdeck_storage::issue(&e) {
        Issue::Conflict => Finish::Collision,
        Issue::SourceUnavailable | Issue::MissingVolume => Finish::Failed(Problem::Volume),
        Issue::SourceChanged => Finish::Failed(Problem::Changed),
        Issue::Busy | Issue::Review => Finish::Failed(Problem::Review),
        Issue::NoSpace => Finish::Failed(Problem::NoSpace),
        Issue::UnsafePath => Finish::Failed(Problem::Denied),
        _ => Finish::Failed(Problem::Disk),
    }
}
fn perform(r: &Record, op: Op) -> Result<Finish> {
    if let Some(s) = &r.stage {
        ensure!(s.task() == r.id && s.attempt() == r.attempt && r.dest == *s.destination());
    }
    if let Some(plan) = &r.plan {
        ensure!(Some(plan.stage()) == r.stage.as_ref())
    }
    let stage = || r.stage.as_ref().context("missing temporary file");
    match op {
        Op::Opening => {
            let route = match wdeck_proxy::network::route(wdeck_proxy::Scope::Wdeck) {
                Ok(route) => route,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotConnected | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Ok(Finish::Failed(Problem::Offline))
                }
                Err(_) => return Ok(Finish::Failed(Problem::Proxy)),
            };
            if let Some(s) = &r.obsolete {
                ensure!(s.task() == r.id && s.attempt() < r.attempt);
                s.discard()?;
            }
            let (stage, file) = match &r.stage {
                Some(s) => (s.clone(), s.open()?),
                None => r.dest.create_fresh(r.id, r.attempt)?,
            };
            let avail = stage.destination().available()?;
            Ok(Finish::Open(stage, file, route, avail))
        }
        Op::Plan => Ok(Finish::Planned(match &r.plan {
            Some(p) => p.replan(&r.name)?,
            None => {
                stage()?.plan_sealed(&r.name, r.seal.as_ref().context("missing download seal")?)?
            }
        })),
        Op::Publish => Ok(Finish::Published(
            r.plan.as_ref().context("missing plan")?.publish()?,
        )),
        Op::Recover => Ok(match r.plan.as_ref().context("missing plan")?.recover()? {
            Recovery::Pending => Finish::Unpublished,
            Recovery::Published(file) => Finish::Published(file),
        }),
        Op::Remove => {
            ensure!(r.published.is_none() && r.plan.is_none());
            if let Some(s) = &r.obsolete {
                ensure!(s.task() == r.id && s.attempt() < r.attempt);
                s.discard()?;
            }
            if let Some(s) = &r.stage {
                s.discard()?;
            }
            Ok(Finish::Removed)
        }
        Op::Verify => Ok(
            match r.published.as_ref().context("not published")?.verify() {
                Ok(p) => Finish::Verified(p),
                Err(_) => Finish::Failed(Problem::Missing),
            },
        ),
        _ => anyhow::bail!("unexpected operation"),
    }
}
impl State {
    pub fn directory(&mut self, path: Option<PathBuf>) -> Result<u64> {
        ensure!(self.locations < 2, "正在读取目录，请稍后再试");
        let token = self.token();
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("download-location".into())
            .spawn(move || {
                let result = Finish::Location(
                    path.map_or_else(Destination::suggested, |p| Destination::select(&p)),
                );
                let _ = tx.send(Report { token, result });
            })?;
        self.locations += 1;
        Ok(token)
    }
    pub(super) fn dispatch(&mut self, i: usize, op: Op) {
        let token = self.token();
        let t = &mut self.tasks[i];
        let tx = self.tx.clone();
        let r = t.record.clone();
        t.token = token;
        t.op = op;
        if thread::Builder::new()
            .name("download-file".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| perform(&r, op))
                    .map_or(Finish::Failed(Problem::Review), |v| {
                        v.unwrap_or_else(problem)
                    });
                let _ = tx.send(Report { token, result });
            })
            .is_err()
        {
            t.op = Op::Idle;
            t.fail(Problem::Disk)
        }
    }
}
