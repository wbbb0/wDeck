//! Resource hints are independent of lifetime/termination authority. A handle
//! only refers to a leaf we created, never to a PID or a client-supplied path.
use super::*;
use std::sync::Arc;

#[derive(Clone)]
pub struct SessionGroups(PathBuf);

impl SessionGroups {
    /// Called once, before spawning any helpers. Leave a shared unit alone.
    pub fn enter() -> Option<Self> {
        let root = delegated_root()?;
        let unit = root
            .file_name()?
            .to_str()?
            .strip_prefix("wdeck-core-")?
            .strip_suffix(".scope")?;
        if unit.parse::<u32>().is_err()
            || fs::read_to_string(root.join("cgroup.procs")).ok()?.trim()
                != std::process::id().to_string()
            || !fs::read_to_string(root.join("cgroup.stat"))
                .ok()?
                .lines()
                .any(|s| s == "nr_descendants 0")
        {
            return None;
        }
        let controllers = fs::read_to_string(root.join("cgroup.controllers")).ok()?;
        if !controllers.split_whitespace().any(|v| v == "cpu") {
            return None;
        }
        let base = root.join("session");
        fs::create_dir(&base).ok()?;
        let control = root.join("cgroup.subtree_control");
        if fs::write(base.join("cgroup.procs"), "0").is_err() {
            let _ = fs::remove_dir(base);
            return None;
        }
        if fs::write(&control, "+cpu").is_err() {
            let _ = fs::write(root.join("cgroup.procs"), "0");
            let _ = fs::remove_dir(base);
            return None;
        }
        // Accounting is optional and does not impose a memory limit.
        if controllers.split_whitespace().any(|v| v == "memory") {
            let _ = fs::write(&control, "+memory");
        }
        Some(Self(root))
    }

    pub fn child(&self) -> Option<ResourceGroup> {
        OwnedScope::create(&self.0, Uuid::new_v4()).map(|s| ResourceGroup(Arc::new(s)))
    }
}

#[derive(Clone)]
pub struct ResourceGroup(pub(crate) Arc<OwnedScope>);

impl ResourceGroup {
    /// Only the new child moves, before exec. Failing the hint must not
    /// cancel or repeat the launch, including on hosts with partial delegation.
    pub fn attach(&self, command: &mut Command) {
        let Ok(file) = OpenOptions::new()
            .write(true)
            .open(self.0.pinned_path().join("cgroup.procs"))
        else {
            return;
        };
        unsafe {
            command.pre_exec(move || {
                libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1);
                Ok(())
            });
        }
    }

    pub fn foreground(&self, active: bool) {
        let _ = fs::write(
            self.0.pinned_path().join("cpu.weight"),
            if active { "400" } else { "100" },
        );
    }

    /// Anonymous resident bytes and logical bytes swapped out. Do not charge
    /// shared page cache to the first application that happened to read it.
    pub fn memory(&self) -> Option<(u64, Option<u64>)> {
        let path = self.0.pinned_path();
        let stat = fs::read_to_string(path.join("memory.stat")).ok()?;
        let anon = stat
            .lines()
            .find_map(|s| s.strip_prefix("anon "))?
            .parse()
            .ok()?;
        let swap = fs::read_to_string(path.join("memory.swap.current"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        Some((anon, swap))
    }
}
