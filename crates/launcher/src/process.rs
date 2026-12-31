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

/// A local launch marker without a known live run may denote a game that
/// cannot safely be stopped or restored. This scan grants no process rights.
pub fn verify_switch_local_games(planned: &[Uuid]) -> Result<()> {
    if snapshot()?.values().filter(|p| !p.dead()).any(|process| {
        environment(process).is_some_and(|env| {
            env.get(crate::game::INSTALL_TOKEN).is_some()
                && env.get(STEAM_TOKEN).is_none()
                && env
                    .get(GAME_TOKEN)
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .is_some_and(|run| !planned.contains(&run))
        })
    }) {
        return Err(LauncherError::ProcessUnavailable);
    }
    Ok(())
}

/// Read only a tracked process. Recheck start time across the procfs reads
/// so an exiting game cannot donate a recycled PID to another card.
#[cfg(target_os = "linux")]
pub fn process_memory(id: ProcessIdentity) -> Option<(u64, u64)> {
    if stat(id.pid)?.identity != id {
        return None;
    }
    let raw = read_bounded(&proc_path(id.pid, "status"), 32 * 1024).ok()?;
    let status = std::str::from_utf8(&raw).ok()?;
    let kb = |name: &str| -> Option<u64> {
        let mut fields = status
            .lines()
            .find_map(|s| s.strip_prefix(name))?
            .split_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
        (fields.next()? == "kB").then_some(value)
    };
    let result = (kb("RssAnon:")?, kb("VmSwap:")?);
    (stat(id.pid)?.identity == id).then_some(result)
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
        self.matches_args(values, &[])
    }

    pub(crate) fn matches_args(&self, required: &[&str], forbidden: &[&str]) -> bool {
        read_bounded(&proc_path(self.identity.pid, "cmdline"), 32 * 1024).is_ok_and(|bytes| {
            let has = |value: &&str| {
                bytes
                    .split(|byte| *byte == 0)
                    .any(|part| part == value.as_bytes())
            };
            required.iter().all(has) && !forbidden.iter().any(has) && same_process(self.identity)
        })
    }
}

pub(crate) fn same_process(expected: ProcessIdentity) -> bool {
    stat(expected.pid).is_some_and(|process| process.identity == expected && !process.dead())
}

/// Absence from the filtered census does not prove that a process exited.
pub fn process_exited(expected: ProcessIdentity) -> bool {
    exited(expected)
}

pub(crate) fn exited(expected: ProcessIdentity) -> bool {
    match read_bounded(&proc_path(expected.pid, "stat"), 4096) {
        Ok(bytes) => parse_stat(expected.pid, &String::from_utf8_lossy(&bytes))
            .is_some_and(|process| process.identity != expected || process.dead()),
        Err(error) => {
            error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH)
        }
    }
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

#[cfg(target_os = "linux")]
pub(crate) fn termination_targets(
    run: &RunIdentity,
    group: &str,
    members: &std::collections::BTreeSet<u32>,
    nested_children: Option<&[ProcessIdentity]>,
) -> Result<Vec<TerminationTarget>> {
    if run.process_group <= 1 || run.process_group != run.root.pid {
        return Err(LauncherError::ProcessUnavailable);
    }
    if members.is_empty() {
        return Ok(Vec::new());
    }
    let snapshot = ProcessSnapshot::capture()?;
    let mut owned_groups = std::collections::BTreeSet::from([run.process_group]);
    let mut eligible = Vec::with_capacity(members.len());
    for pid in members {
        let process = snapshot
            .processes
            .get(pid)
            .ok_or(LauncherError::ProcessUnavailable)?;
        if process.pgrp <= 1
            || (process.identity == run.root && process.pgrp != run.process_group)
            || environment(process).is_some_and(|env| env.get(STEAM_TOKEN).is_some())
            || process.identity.start_ticks < run.root.start_ticks
            || !in_termination_scope(process, process.identity, process.pgrp, group)
            || !(is_descendant(&snapshot.processes, process, run.root)
                || snapshot.game_token(process) == Some(run.run_id))
        {
            return Err(LauncherError::ProcessUnavailable);
        }
        owned_groups.insert(process.pgrp);
        eligible.push(process);
    }
    // Membership in a process group or scope alone does not establish that
    // the process belongs to this run. Both also have to remain exclusive.
    if snapshot.processes.values().any(|process| {
        !process.dead()
            && !members.contains(&process.identity.pid)
            && (owned_groups.contains(&process.pgrp)
                || (process.identity.start_ticks >= run.root.start_ticks
                    && (is_descendant(&snapshot.processes, process, run.root)
                        || snapshot.game_token(process) == Some(run.run_id))))
    }) {
        return Err(LauncherError::ProcessUnavailable);
    }
    // Nested games commonly call setsid(). The trusted subreaper identified
    // these descendants by exact PID + start time. Never signal the outer
    // compositor, its X server, the reaper, or a non-descendant helper.
    if nested_children.is_some_and(|ids| {
        ids.is_empty()
            || ids.iter().any(|id| {
                !members.contains(&id.pid)
                    || id.pid == run.root.pid
                    || !snapshot.processes.get(&id.pid).is_some_and(|p| {
                        p.identity == *id && is_descendant(&snapshot.processes, p, run.root)
                    })
            })
    }) {
        return Err(LauncherError::ProcessUnavailable);
    }
    pin_termination_targets(
        group,
        run.root,
        &snapshot.processes,
        eligible
            .into_iter()
            .filter(|process| nested_children.is_none_or(|ids| ids.contains(&process.identity))),
    )
}

#[cfg(target_os = "linux")]
fn in_termination_scope(
    process: &Process,
    expected: ProcessIdentity,
    pgid: u32,
    group: &str,
) -> bool {
    !process.dead()
        && process.identity == expected
        && process.identity.pid != std::process::id()
        && process.pgrp == pgid
        && process.cgroup.as_deref() == Some(group)
        && !crate::steam::main_candidate(process)
        && !crate::steam::steam_helper(process)
}

#[cfg(target_os = "linux")]
pub(crate) struct TerminationTarget {
    identity: ProcessIdentity,
    pgid: u32,
    pidfd: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
pub(crate) fn pin_termination_targets<'a>(
    group: &str,
    root: ProcessIdentity,
    processes: &BTreeMap<u32, Process>,
    members: impl IntoIterator<Item = &'a Process>,
) -> Result<Vec<TerminationTarget>> {
    let mut targets = members
        .into_iter()
        .map(|member| TerminationTarget::open(member.identity, member.pgrp, group))
        .collect::<Result<Vec<_>>>()?;
    // Parents and children can have the same start tick. Order by the
    // verified ancestry, with the run root last even for reparented members.
    targets.sort_by_cached_key(|target| {
        let mut process = &processes[&target.identity.pid];
        let mut depth = 0;
        while process.identity != root && depth < 64 {
            let Some(parent) = processes.get(&process.ppid) else {
                break;
            };
            if parent.identity == process.identity
                || parent.identity.start_ticks > process.identity.start_ticks
            {
                break;
            }
            depth += 1;
            process = parent;
        }
        (target.identity == root, std::cmp::Reverse(depth))
    });
    Ok(targets)
}

#[cfg(target_os = "linux")]
pub(crate) fn deliver_termination(
    group: &str,
    targets: Vec<TerminationTarget>,
    deadline: std::time::Instant,
) -> Result<crate::EndDelivery> {
    use crate::EndDelivery;

    let mut delivered = false;
    for target in targets {
        match target.terminate(group, deadline) {
            Ok(signaled) => delivered |= signaled,
            Err(_) if delivered => return Ok(EndDelivery::Partial),
            Err(error) => return Err(error),
        }
    }
    delivered
        .then_some(EndDelivery::Complete)
        .ok_or(LauncherError::ProcessUnavailable)
}

#[cfg(target_os = "linux")]
impl TerminationTarget {
    fn open(identity: ProcessIdentity, pgid: u32, group: &str) -> Result<Self> {
        use std::os::fd::FromRawFd;

        let pid =
            libc::pid_t::try_from(identity.pid).map_err(|_| LauncherError::ProcessUnavailable)?;
        if pid <= 1 || pgid <= 1 || identity.pid == std::process::id() {
            return Err(LauncherError::ProcessUnavailable);
        }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd < 0 {
            return Err(LauncherError::ProcessUnavailable);
        }
        let target = Self {
            identity,
            pgid,
            pidfd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as _) },
        };
        // Open the pidfd first, then verify the live numeric lookup. Even if
        // the PID is recycled later, this descriptor cannot address its replacement.
        if !info(identity.pid)
            .is_some_and(|process| in_termination_scope(&process, identity, pgid, group))
            || target.signal(0).is_err()
        {
            return Err(LauncherError::ProcessUnavailable);
        }
        Ok(target)
    }

    fn terminate(&self, group: &str, deadline: std::time::Instant) -> Result<bool> {
        match info(self.identity.pid) {
            Some(process) if in_termination_scope(&process, self.identity, self.pgid, group) => (),
            Some(process) if process.identity == self.identity && process.dead() => {
                return Ok(false)
            }
            _ => {
                return match self.signal(0) {
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
                    _ => Err(LauncherError::ProcessUnavailable),
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(LauncherError::ProcessUnavailable);
        }
        match self.signal(libc::SIGKILL) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(_) => Err(LauncherError::ProcessUnavailable),
        }
    }

    fn signal(&self, signal: libc::c_int) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn memory_accounting_refuses_a_stale_identity() {
        let mut me = inspect_process(std::process::id()).unwrap();
        assert!(process_memory(me).is_some());
        me.start_ticks += 1;
        assert!(process_memory(me).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pidfd_rejects_a_stale_process_identity_before_signaling() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("2")
            .process_group(0)
            .spawn()
            .unwrap();
        let current = info(child.id()).unwrap();
        let Some(group) = current.cgroup.as_deref() else {
            child.wait().unwrap();
            return;
        };
        let stale = ProcessIdentity {
            start_ticks: current.identity.start_ticks + 1,
            ..current.identity
        };
        assert!(TerminationTarget::open(stale, current.pgrp, group).is_err());
        assert!(
            TerminationTarget::open(current.identity, current.pgrp, "/unrelated.scope").is_err()
        );
        assert!(child.try_wait().unwrap().is_none());
        let target = TerminationTarget::open(current.identity, current.pgrp, group).unwrap();
        let now = std::time::Instant::now();
        assert_eq!(
            target.terminate(group, now),
            Err(LauncherError::ProcessUnavailable)
        );
        assert!(child.try_wait().unwrap().is_none());
        target
            .terminate(group, now + std::time::Duration::from_secs(3))
            .unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_naturally_exited_target_does_not_count_as_signal_delivery() {
        use std::{
            os::unix::process::{CommandExt, ExitStatusExt},
            process::{Command, Stdio},
            time::{Duration, Instant},
        };

        let start = || {
            Command::new("/bin/cat")
                .process_group(0)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut natural = start();
        let member = info(natural.id()).unwrap();
        let Some(group) = member.cgroup.as_deref() else {
            assert!(natural.wait().unwrap().success());
            return;
        };
        let natural_target =
            || TerminationTarget::open(member.identity, member.pgrp, group).unwrap();
        let gone = natural_target();
        let gone_before_error = natural_target();
        let mixed = natural_target();
        assert!(natural.wait().unwrap().success());

        let deadline = || Instant::now() + Duration::from_secs(3);
        assert_eq!(
            deliver_termination(group, vec![gone], deadline()),
            Err(LauncherError::ProcessUnavailable)
        );
        let mut live = start();
        let current = info(live.id()).unwrap();
        let live_target =
            || TerminationTarget::open(current.identity, current.pgrp, group).unwrap();
        assert_eq!(
            deliver_termination(
                "/unrelated.scope",
                vec![gone_before_error, live_target()],
                deadline()
            ),
            Err(LauncherError::ProcessUnavailable)
        );
        assert!(live.try_wait().unwrap().is_none());
        assert_eq!(
            deliver_termination(group, vec![mixed, live_target()], deadline()),
            Ok(crate::EndDelivery::Complete)
        );
        assert_eq!(live.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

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
