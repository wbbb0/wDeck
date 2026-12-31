use super::{
    wrapper::{event_node, SCOPE_TOKEN},
    Registry, Reservation, SteamOwner,
};
use crate::{
    cgroup::OwnedScope,
    process::{self, Environment, Process, ProcessIdentity, GAME_TOKEN, STEAM_TOKEN},
    steam::{game_app_matches, main_candidate, steam_helper},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, Metadata},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Weak,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    filesystem: u64,
    inode: u64,
}

impl From<&Metadata> for FileIdentity {
    fn from(meta: &Metadata) -> Self {
        Self {
            filesystem: meta.dev(),
            inode: meta.ino(),
        }
    }
}

pub(crate) struct PrivateNode {
    path: PathBuf,
    file: FileIdentity,
    device: u64,
}

impl PrivateNode {
    pub(crate) fn capture(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        (event_node(path) && meta.file_type().is_char_device()).then(|| Self {
            path: path.into(),
            file: FileIdentity::from(&meta),
            device: meta.rdev(),
        })
    }

    pub(super) fn identity(&self) -> [u64; 3] {
        [self.file.filesystem, self.file.inode, self.device]
    }

    pub(crate) fn is_current(&self) -> bool {
        self.matches(&self.path)
    }

    fn matches(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_type().is_char_device()
                && self.file == FileIdentity::from(&meta)
                && self.device == meta.rdev()
        })
    }

    pub(crate) fn visible_to(&self, id: ProcessIdentity, host_mounts: FileIdentity) -> bool {
        let proc_dir = PathBuf::from(format!("/proc/{}", id.pid));
        let mounts = || {
            fs::metadata(proc_dir.join("ns/mnt"))
                .ok()
                .as_ref()
                .map(FileIdentity::from)
        };
        let Some(before) = mounts().filter(|mounts| *mounts != host_mounts) else {
            return false;
        };
        let input = proc_dir.join("root/dev/input");
        let Ok(mut entries) = fs::read_dir(&input) else {
            return false;
        };
        let Some(Ok(entry)) = entries.next() else {
            return false;
        };
        // An event number is only a pathname. The mount must expose the exact
        // saved character device and nothing else from the host input directory.
        Some(entry.file_name().as_os_str()) == self.path.file_name()
            && entries.next().is_none()
            && self.matches(&entry.path())
            && mounts() == Some(before)
            && process::same_process(id)
    }
}

pub(crate) struct SteamFreezeProof {
    reservation: Weak<Reservation>,
    registry: Weak<Registry>,
}

impl SteamFreezeProof {
    pub(super) fn new(
        reservation: &std::sync::Arc<Reservation>,
        registry: &std::sync::Arc<Registry>,
    ) -> Self {
        Self {
            reservation: std::sync::Arc::downgrade(reservation),
            registry: std::sync::Arc::downgrade(registry),
        }
    }

    pub(crate) fn verified_members(&self, scope: &OwnedScope) -> Option<Vec<ProcessIdentity>> {
        let reservation = self.reservation.upgrade()?;
        let registry = self.registry.upgrade()?;
        if !registry.unique(&reservation) {
            return None;
        }
        let processes = process::snapshot().ok()?;
        let proof = reservation.sample(&processes, reservation.owner.client)?;
        let members = proof.freezer_members(scope, reservation.id)?;
        registry.unique(&reservation).then_some(members)
    }
}

pub(super) struct RunSample<'a> {
    tree: RunTree<'a>,
    pub(super) private_members: Vec<ProcessIdentity>,
}

impl Reservation {
    pub(super) fn sample<'a>(
        &self,
        processes: &'a BTreeMap<u32, Process>,
        owner: ProcessIdentity,
    ) -> Option<RunSample<'a>> {
        let root = processes.get(&self.wrapper.pid)?;
        if !self.has_pad()
            || !self.node.is_current()
            || owner != self.owner.client
            || !self.owner.still_owned(processes)
            || !self.owner.game_ancestry(processes, root)
            || !self.owner.bwrap.is_process(root)
        {
            return None;
        }
        let run_token = self.id.to_string();
        let tree = classify_tree(processes, self.wrapper, &self.owner, &self.app, &run_token)?;
        let host_mounts = FileIdentity::from(&fs::metadata("/proc/self/ns/mnt").ok()?);
        let private_members = tree
            .proven
            .iter()
            .map(|process| process.identity)
            .filter(|id| self.node.visible_to(*id, host_mounts))
            .collect();
        Some(RunSample {
            tree,
            private_members,
        })
    }
}

impl RunSample<'_> {
    pub(super) fn freezer_members(
        &self,
        scope: &OwnedScope,
        run: uuid::Uuid,
    ) -> Option<Vec<ProcessIdentity>> {
        let (_, members) = self.exclusive_leaf(scope, run)?;
        Some(members.iter().map(|p| p.identity).collect())
    }

    pub(super) fn exclusive_leaf(
        &self,
        scope: &OwnedScope,
        run: uuid::Uuid,
    ) -> Option<(String, &[&Process])> {
        let (group, pids) = scope.members_for(run).ok()?;
        if self.private_members.is_empty() || !self.tree.matches_leaf(&group, &pids) {
            return None;
        }
        let members = self.tree.proven.as_slice();
        let (fresh_group, fresh_pids) = scope.members_for(run).ok()?;
        // A fresh census after inspecting the process views catches migration
        // and PID reuse in either direction before publishing authorization.
        (group == fresh_group
            && pids == fresh_pids
            && members.iter().all(|member| {
                process::info(member.identity.pid).is_some_and(|p| {
                    p.identity == member.identity
                        && p.ppid == member.ppid
                        && p.pgrp == member.pgrp
                        && !p.dead()
                        && p.cgroup.as_deref() == Some(&group)
                })
            }))
        .then_some((group, members))
    }
}

struct RunTree<'a> {
    proven: Vec<&'a Process>,
    freeze_exclusive: bool,
}

impl RunTree<'_> {
    fn matches_leaf(&self, group: &str, pids: &BTreeSet<u32>) -> bool {
        self.freeze_exclusive
            && self.proven.len() == pids.len()
            && self
                .proven
                .iter()
                .all(|p| pids.contains(&p.identity.pid) && p.cgroup.as_deref() == Some(group))
    }
}

fn classify_tree<'a>(
    processes: &'a BTreeMap<u32, Process>,
    root: ProcessIdentity,
    owner: &SteamOwner,
    app: &str,
    run_token: &str,
) -> Option<RunTree<'a>> {
    let root_process = processes.get(&root.pid)?;
    if root_process.identity != root || root_process.dead() {
        return None;
    }
    let mut tree = RunTree {
        proven: Vec::new(),
        freeze_exclusive: true,
    };
    for process in processes
        .values()
        .filter(|p| !p.dead() && p.identity.start_ticks >= owner.client.start_ticks)
    {
        let descendant = process::is_descendant(processes, process, root);
        let env = process::environment(process);
        let marked = env
            .as_ref()
            .is_some_and(|env| env.matches(GAME_TOKEN, run_token));
        if descendant {
            if process.identity == root {
                tree.freeze_exclusive &= env
                    .as_ref()
                    .is_some_and(|env| env.matches(SCOPE_TOKEN, run_token));
            }
            if marked
                && process.identity != owner.client
                && !main_candidate(process)
                && !steam_helper(process)
                && env.is_some_and(|env| game_environment(&env, &owner.token, app))
            {
                tree.proven.push(process);
            } else {
                // A private output can still go to verified PIDs. Freezing
                // requires provenance for every member of the game subtree.
                tree.freeze_exclusive = false;
            }
        } else {
            if marked {
                tree.freeze_exclusive = false;
            }
            if env.is_some_and(|env| {
                env.matches("SteamAppId", app)
                    && (env.matches(STEAM_TOKEN, &owner.token)
                        || process::is_descendant(processes, process, owner.client))
            }) && !process::is_descendant(processes, root_process, process.identity)
            {
                // A second launch of the same app can be missing its wrapper.
                // A genuine outer reaper is an ancestor without the run ID.
                return None;
            }
        }
    }
    tree.proven
        .iter()
        .any(|p| p.identity == root)
        .then_some(tree)
}

fn game_environment(env: &Environment, token: &str, app: &str) -> bool {
    env.matches(STEAM_TOKEN, token)
        && game_app_matches(env, app)
        && env.get("STEAM_COMPAT_APP_ID").is_none_or(|id| id == app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{steam::SteamSettings, steam_game::Executable};
    use std::{
        io::{BufRead, BufReader},
        os::unix::process::CommandExt,
        process::{Child, Command, Stdio},
    };
    use uuid::Uuid;

    struct Fixture(Child);

    impl Fixture {
        fn new(script: &str, run: Option<&str>) -> Self {
            Self::with_game_id(script, run, None)
        }

        fn with_game_id(script: &str, run: Option<&str>, game_id: Option<&str>) -> Self {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(script)
                .env(STEAM_TOKEN, "managed-client")
                .env("SteamAppId", "123")
                .env("STEAM_COMPAT_APP_ID", "123")
                .env_remove("SteamGameId")
                .env_remove(GAME_TOKEN)
                .env_remove(SCOPE_TOKEN)
                .process_group(0)
                .stdout(Stdio::piped());
            if let Some(run) = run {
                command.env(GAME_TOKEN, run).env(SCOPE_TOKEN, run);
            }
            if let Some(game_id) = game_id {
                command.env("SteamGameId", game_id);
            }
            Self(command.spawn().unwrap())
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn ready(&mut self) -> String {
            let mut line = String::new();
            BufReader::new(self.0.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            line
        }
    }

    #[test]
    fn steam_game_id_cannot_conflict_with_the_confirmed_app() {
        for (game_id, allowed) in [(None, true), (Some("123"), true), (Some("345"), false)] {
            let mut child = Fixture::with_game_id("echo ready; sleep 10; :", None, game_id);
            assert_eq!(child.ready().trim(), "ready");
            let process = process::info(child.pid()).unwrap();
            let env = process::environment(&process).unwrap();
            assert_eq!(game_environment(&env, "managed-client", "123"), allowed);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let group = i32::try_from(self.0.id()).unwrap();
            // Each fixture owns its separate group for its whole lifetime.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }

    #[test]
    fn mixed_or_escaped_scope_members_disable_only_freezing() {
        let run = Uuid::new_v4().to_string();
        let mut outer = Fixture::new("echo ready; sleep 10; :", None);
        assert_eq!(outer.ready().trim(), "ready");
        let mut root = Fixture::new("sleep 10 & echo $!; wait", Some(&run));
        let child: u32 = root.ready().trim().parse().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while process::info(child).is_some_and(|p| p.comm != "sleep") {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // The shells stay in the same executable after announcing readiness.
        let mut leaked = Fixture::new("echo ready; sleep 10; :", Some(&run));
        assert_eq!(leaked.ready().trim(), "ready");
        let client = process::inspect_process(std::process::id()).unwrap();
        let owner = SteamOwner {
            client,
            settings: SteamSettings::armada("/unused".into(), ":0".into()),
            token: "managed-client".into(),
            native: None,
            children: Default::default(),
            bwrap: Executable::open(Path::new("/bin/sh")).unwrap(),
        };
        let group = "/wdeck-test.scope";
        let mut processes = BTreeMap::new();
        for pid in [root.pid(), child, outer.pid(), leaked.pid()] {
            let mut record = process::info(pid).unwrap();
            // As if the kernel census saw the given process in our leaf.
            record.cgroup = Some(group.into());
            processes.insert(pid, record);
        }
        let leaked_process = processes.remove(&leaked.pid()).unwrap();
        // The fixture shells were launched as siblings. Give the game root an
        // outer ancestor in the simulated census.
        processes.get_mut(&root.pid()).unwrap().ppid = outer.pid();
        let root_identity = processes[&root.pid()].identity;
        let members = BTreeSet::from([root.pid(), child]);
        let tree = classify_tree(&processes, root_identity, &owner, "123", &run).unwrap();
        assert_eq!(
            tree.proven.iter().map(|p| p.identity).collect::<Vec<_>>(),
            members
                .iter()
                .map(|pid| processes[pid].identity)
                .collect::<Vec<_>>(),
        );
        assert!(tree.matches_leaf(group, &members));
        assert!(!tree.matches_leaf(group, &BTreeSet::from([root.pid()])));
        assert!(!tree.matches_leaf(group, &BTreeSet::from([root.pid(), child, outer.pid()])));
        processes.get_mut(&child).unwrap().cgroup = None;
        let tree = classify_tree(&processes, root_identity, &owner, "123", &run).unwrap();
        assert_eq!(tree.proven.len(), 2);
        assert!(!tree.matches_leaf(group, &members));
        assert!(classify_tree(
            &processes,
            ProcessIdentity {
                start_ticks: root_identity.start_ticks + 1,
                ..root_identity
            },
            &owner,
            "123",
            &run
        )
        .is_none());
        processes.get_mut(&root.pid()).unwrap().ppid = client.pid;
        assert!(classify_tree(&processes, root_identity, &owner, "123", &run).is_none());
        processes.get_mut(&root.pid()).unwrap().ppid = outer.pid();

        processes.insert(leaked.pid(), leaked_process);
        assert!(classify_tree(&processes, root_identity, &owner, "123", &run).is_none());
    }
}
