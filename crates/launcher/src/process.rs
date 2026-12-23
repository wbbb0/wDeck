use crate::{game::RuntimeFingerprint, read_bounded, LauncherError, Result};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    path::PathBuf,
};
use uuid::Uuid;

pub(crate) const GAME_TOKEN: &str = "WDECK_GAME_RUN_ID";
pub(crate) const STEAM_TOKEN: &str = "WDECK_STEAM_CLIENT_ID";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_ticks: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessMatch {
    OriginalProcess,
    Descendant,
    RunToken,
    DedicatedCgroup,
    ProcessGroup,
    SteamClient,
    SteamApp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessEvidence {
    pub identity: ProcessIdentity,
    pub parent_pid: u32,
    pub process_group: u32,
    pub cgroup: Option<String>,
    pub matched_by: ProcessMatch,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunIdentity {
    pub run_id: Uuid,
    pub install_id: Uuid,
    pub root: ProcessIdentity,
    pub process_group: u32,
    pub cgroup: Option<String>,
    pub dedicated_cgroup: Option<String>,
    pub runtime: Option<RuntimeFingerprint>,
}

impl RunIdentity {
    pub fn processes(&self) -> Result<Vec<ProcessEvidence>> {
        Ok(ProcessSnapshot::capture()?.processes(self))
    }
}

/// One same-user /proc enumeration. A run-token read is shared by all queries on this
/// snapshot, and unrelated environment values are discarded immediately. Capture again
/// on the next polling tick because ancestry, ownership, and environments can change.
pub struct ProcessSnapshot {
    processes: BTreeMap<u32, Process>,
    tokens: RefCell<HashMap<ProcessIdentity, Option<Uuid>>>,
}

impl ProcessSnapshot {
    pub fn capture() -> Result<Self> {
        Ok(Self {
            processes: snapshot()?,
            tokens: RefCell::new(HashMap::new()),
        })
    }

    pub fn processes(&self, run: &RunIdentity) -> Vec<ProcessEvidence> {
        let processes = &self.processes;
        let original_alive = processes
            .get(&run.root.pid)
            .is_some_and(|process| process.identity == run.root && !process.dead());
        let mut own = Vec::new();
        for process in processes.values().filter(|process| {
            !process.dead() && process.identity.start_ticks >= run.root.start_ticks
        }) {
            let matched_by = if process.identity == run.root {
                ProcessMatch::OriginalProcess
            } else if run.dedicated_cgroup.as_deref().is_some_and(|scope| {
                process
                    .cgroup
                    .as_deref()
                    .is_some_and(|group| cgroup_contains(scope, group))
            }) {
                ProcessMatch::DedicatedCgroup
            } else if is_descendant(processes, process, run.root) {
                ProcessMatch::Descendant
            } else if original_alive
                && run.process_group == run.root.pid
                && run.process_group == process.pgrp
            {
                ProcessMatch::ProcessGroup
            } else if self.game_token(process) == Some(run.run_id) {
                ProcessMatch::RunToken
            } else {
                continue;
            };
            own.push(process.evidence(matched_by));
        }
        own
    }

    fn game_token(&self, process: &Process) -> Option<Uuid> {
        *self
            .tokens
            .borrow_mut()
            .entry(process.identity)
            .or_insert_with(|| {
                let env = environment(process)?;
                Uuid::parse_str(env.get(GAME_TOKEN)?).ok()
            })
    }
}

pub fn inspect_process(pid: u32) -> Result<ProcessIdentity> {
    info(pid)
        .map(|record| record.identity)
        .ok_or(LauncherError::ProcessUnavailable)
}

pub(crate) fn cgroup_contains(scope: &str, process: &str) -> bool {
    scope != "/"
        && (process == scope
            || process
                .strip_prefix(scope)
                .is_some_and(|suffix| suffix.starts_with('/')))
}

#[derive(Clone)]
pub(crate) struct Process {
    pub(crate) identity: ProcessIdentity,
    pub(crate) ppid: u32,
    pub(crate) pgrp: u32,
    pub(crate) comm: String,
    pub(crate) cgroup: Option<String>,
    state: u8,
}

impl Process {
    pub(crate) fn evidence(&self, matched_by: ProcessMatch) -> ProcessEvidence {
        ProcessEvidence {
            identity: self.identity,
            parent_pid: self.ppid,
            process_group: self.pgrp,
            cgroup: self.cgroup.clone(),
            matched_by,
        }
    }

    pub(crate) fn dead(&self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x')
    }

    pub(crate) fn exe(&self) -> Option<PathBuf> {
        let executable = fs::read_link(proc_path(self.identity.pid, "exe")).ok()?;
        same_process(self.identity).then_some(executable)
    }

    pub(crate) fn has_args(&self, values: &[&str]) -> bool {
        read_bounded(&proc_path(self.identity.pid, "cmdline"), 32 * 1024).is_ok_and(|bytes| {
            values.iter().all(|value| {
                bytes
                    .split(|byte| *byte == 0)
                    .any(|part| part == value.as_bytes())
            }) && same_process(self.identity)
        })
    }
}

pub(crate) fn same_process(expected: ProcessIdentity) -> bool {
    stat(expected.pid).is_some_and(|process| process.identity == expected && !process.dead())
}

fn proc_path(pid: u32, item: &str) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}")).join(item)
}

fn stat(pid: u32) -> Option<Process> {
    if pid <= 1 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::geteuid() };
        if fs::metadata(proc_path(pid, "")).ok()?.uid() != uid {
            return None;
        }
    }
    let stat = read_bounded(&proc_path(pid, "stat"), 4096).ok()?;
    parse_stat(pid, &String::from_utf8_lossy(&stat))
}

pub(crate) fn info(pid: u32) -> Option<Process> {
    let mut process = stat(pid)?;
    process.cgroup = cgroup_for_proc(&proc_path(pid, "cgroup"));
    Some(process)
}

pub(crate) fn cgroup_for_proc(path: &std::path::Path) -> Option<String> {
    read_bounded(path, 8192)
        .ok()
        .and_then(|content| String::from_utf8(content).ok())
        .and_then(|value| {
            value.lines().find_map(|line| {
                let path = line.strip_prefix("0::")?;
                path.starts_with('/').then(|| path.to_owned())
            })
        })
}

fn parse_stat(pid: u32, stat: &str) -> Option<Process> {
    let (pid_field, command_and_fields) = stat.split_once(" (")?;
    if pid_field.parse::<u32>().ok()? != pid {
        return None;
    }
    let (comm, fields) = command_and_fields.rsplit_once(") ")?;
    let mut fields = fields.split_ascii_whitespace();
    let state = *fields.next()?.as_bytes().first()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    let start_ticks = fields.nth(16)?.parse().ok()?;
    Some(Process {
        identity: ProcessIdentity { pid, start_ticks },
        ppid,
        pgrp,
        state,
        comm: comm.to_owned(),
        cgroup: None,
    })
}

pub(crate) fn snapshot() -> Result<BTreeMap<u32, Process>> {
    let entries = fs::read_dir("/proc").map_err(|_| LauncherError::ProcessUnavailable)?;
    let mut processes = BTreeMap::new();
    for (index, entry) in entries.enumerate() {
        if index == 32_768 {
            return Err(LauncherError::ProcessUnavailable);
        }
        let Ok(entry) = entry else {
            continue;
        };
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|value| value.parse::<u32>().ok());
        if let Some(process) = pid.and_then(info) {
            processes.insert(process.identity.pid, process);
        }
    }
    Ok(processes)
}

pub(crate) fn is_descendant(
    processes: &BTreeMap<u32, Process>,
    child: &Process,
    ancestor: ProcessIdentity,
) -> bool {
    let mut current = child;
    for _ in 0..64 {
        if current.identity == ancestor {
            return true;
        }
        let Some(parent) = processes.get(&current.ppid) else {
            return false;
        };
        if parent.identity == current.identity
            || parent.identity.start_ticks > current.identity.start_ticks
        {
            return false;
        }
        current = parent;
    }
    false
}

pub(crate) struct Environment(Vec<u8>);

impl Environment {
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.0.split(|byte| *byte == 0).find_map(|field| {
            let value = field.strip_prefix(key.as_bytes())?.strip_prefix(b"=")?;
            std::str::from_utf8(value).ok()
        })
    }

    pub(crate) fn matches(&self, key: &str, expected: &str) -> bool {
        self.get(key) == Some(expected)
    }
}

pub(crate) fn environment(process: &Process) -> Option<Environment> {
    let data = read_bounded(&proc_path(process.identity.pid, "environ"), 128 * 1024).ok()?;
    same_process(process.identity).then_some(Environment(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_process_ticks_and_cgroup_boundaries() {
        let me = std::process::id();
        let process = info(me).unwrap();
        assert!(process.identity.start_ticks > 0);
        assert!(process.ppid > 0 && process.pgrp > 0);
        assert!(same_process(process.identity));
        assert!(!same_process(ProcessIdentity {
            pid: me,
            start_ticks: process.identity.start_ticks + 1
        }));
        assert!(cgroup_contains("/test.scope", "/test.scope/wine"));
        assert!(!cgroup_contains("/test.scope", "/test.scope-other"));
        assert!(!cgroup_contains("/", "/test.scope"));
    }
}
