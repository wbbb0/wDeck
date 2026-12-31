//! A task holds only live window incarnations. Arrival order creates opaque
//! keys, never focus history. Only committed input focus advances a visit.
use super::*;
use std::cmp::Reverse;

#[derive(Default)]
pub(super) struct History {
    windows: HashMap<WindowIdentity, Visit>,
    revision: u64,
    incarnation: u64,
    run: Option<uuid::Uuid>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Visit {
    life: u64,
    lifetime: u64,
    confirmed: u64,
    app: u32,
    parent: Option<u32>,
    modal: bool,
    dialog: bool,
    titled: bool,
    delete: bool,
}

impl Tasks {
    pub fn prune_windows(&mut self) {
        let current: HashSet<_> = self
            .windows
            .iter()
            .filter(|w| w.mapped)
            .map(WindowIdentity::from)
            .collect();
        self.ephemeral.retain(|w| current.contains(w));
        let mut fresh = HashMap::<String, History>::new();
        let mut serial = self.serial_window;
        for task in self.groups.keys() {
            let run = self
                .local_runs
                .get(task)
                .copied()
                .or_else(|| self.desktop_runs.get(task).map(|d| d.token));
            let incarnation = self
                .selected
                .get(task)
                .filter(|h| h.run == run)
                .map_or_else(
                    || {
                        serial += 1;
                        serial
                    },
                    |h| h.incarnation,
                );
            fresh.insert(
                task.clone(),
                History {
                    run,
                    incarnation,
                    ..History::default()
                },
            );
        }
        for w in &self.windows {
            let Some(task) = self.candidate(w).filter(|_| application(w)) else {
                continue;
            };
            let id = WindowIdentity::from(w);
            let Some(history) = fresh.get_mut(task) else {
                continue;
            };
            let old = self
                .selected
                .get(task)
                .filter(|h| h.incarnation == history.incarnation)
                .and_then(|h| h.windows.get(&id))
                .filter(|v| v.app == w.app_id && v.lifetime == w.lifetime);
            let life = old.map_or_else(
                || {
                    serial += 1;
                    serial
                },
                |v| v.life,
            );
            history.windows.insert(
                id,
                Visit {
                    life,
                    lifetime: w.lifetime,
                    confirmed: old.map_or(0, |v| v.confirmed),
                    app: w.app_id,
                    parent: w.transient_for,
                    modal: w.modal,
                    dialog: w.dialog(),
                    titled: !w.title.is_empty(),
                    delete: w.supports_delete,
                },
            );
        }
        for (task, history) in &mut fresh {
            history.revision = match self.selected.get(task) {
                Some(old)
                    if old.incarnation == history.incarnation && old.windows == history.windows =>
                {
                    old.revision
                }
                _ => {
                    serial += 1;
                    serial
                }
            };
        }
        self.serial_window = serial;
        self.selected = fresh;
    }

    pub(crate) fn retire_windows(&mut self, retired: &[u32]) {
        self.ephemeral.retain(|w| !retired.contains(&w.window));
        for history in self.selected.values_mut() {
            let count = history.windows.len();
            history
                .windows
                .retain(|id, _| !retired.contains(&id.window));
            if count != history.windows.len() {
                self.serial_window += 1;
                history.revision = self.serial_window;
            }
        }
    }

    pub fn select(&mut self, task: &str, window: u32) {
        let Some(w) = self
            .windows
            .iter()
            .find(|w| w.window == window && application(w) && self.candidate(w) == Some(task))
        else {
            return;
        };
        let id = WindowIdentity::from(w);
        if self.visit(task, w).is_none() {
            self.prune_windows();
        }
        if let Some(history) = self.selected.get_mut(task) {
            if let Some(visit) = history.windows.get_mut(&id) {
                self.serial_window += 1;
                visit.confirmed = self.serial_window;
                history.revision = self.serial_window;
            }
        }
    }

    fn visit(&self, task: &str, w: &WindowInfo) -> Option<&Visit> {
        self.selected
            .get(task)?
            .windows
            .get(&w.into())
            .filter(|v| v.app == w.app_id && v.lifetime == w.lifetime)
    }

    pub(crate) fn life(&self, w: &WindowInfo) -> u64 {
        self.owner(w)
            .and_then(|task| self.visit(task, w))
            .map_or(0, |v| v.life)
    }

    pub(crate) fn incarnation(&self, task: &str) -> Option<u64> {
        self.selected.get(task).map(|h| h.incarnation)
    }

    pub(crate) fn revision(&self, task: &str) -> Option<u64> {
        self.selected
            .get(task)
            .filter(|h| !h.windows.is_empty())
            .map(|h| h.revision)
    }

    pub(super) fn grouped(&self) -> HashMap<&str, Vec<&WindowInfo>> {
        let mut groups = HashMap::<&str, Vec<_>>::new();
        for w in &self.windows {
            if let Some(task) = self.candidate(w).filter(|_| application(w)) {
                groups.entry(task).or_default().push(w);
            }
        }
        for (task, group) in &mut groups {
            self.order(task, group, None);
        }
        groups
    }

    pub(crate) fn ordered<'a>(
        &self,
        task: &str,
        inventory: &'a [WindowInfo],
        preferred: Option<WindowIdentity>,
    ) -> Vec<&'a WindowInfo> {
        let mut windows: Vec<_> = inventory
            .iter()
            .filter(|w| application(w) && self.candidate(w) == Some(task))
            .collect();
        self.order(task, &mut windows, preferred);
        windows
    }

    fn order(&self, task: &str, windows: &mut Vec<&WindowInfo>, preferred: Option<WindowIdentity>) {
        if windows.len() < 2 {
            return;
        }
        windows.sort_unstable_by_key(|&w| {
            Reverse((
                preferred == Some(w.into()),
                self.visit(task, w).map_or(0, |v| v.confirmed),
                w.dialog(),
                !w.title.is_empty(),
                w.supports_delete,
                w.window,
            ))
        });
        if !windows.iter().any(|w| w.modal) {
            return;
        }

        // A modal blocks its verified parent chain, not unrelated documents.
        // A parentless modal has application scope. Never infer a chain from
        // a title, a dangling foreign parent, or a cyclic transient graph.
        let parents: HashMap<_, _> = windows
            .iter()
            .map(|w| (w.window, w.transient_for))
            .collect();
        let mut blocked = HashMap::new();
        let mut global = false;
        let mut chain = Vec::new();
        for &modal in windows.iter().filter(|w| w.modal) {
            let Some(mut next) = modal.transient_for else {
                global = true;
                continue;
            };
            chain.clear();
            while let Some(parent) = parents.get(&next) {
                if next == modal.window || chain.len() == parents.len() {
                    chain.clear();
                    break;
                }
                chain.push(next);
                let Some(&parent) = parent.as_ref() else {
                    break;
                };
                next = parent;
            }
            for &ancestor in &chain {
                blocked.entry(ancestor).or_insert(modal);
            }
        }
        let mut first = windows[0];
        for _ in 0..blocked.len() {
            let Some(&child) = blocked.get(&first.window) else {
                break;
            };
            first = child;
        }
        windows.retain(|w| !blocked.contains_key(&w.window) && (!global || w.modal));
        if let Some(index) = windows.iter().position(|w| w.window == first.window) {
            windows[..=index].rotate_right(1);
        }
    }

    pub(crate) fn restored(
        &self,
        target: &Target,
        inventory: &[WindowInfo],
        preferred: Option<WindowIdentity>,
    ) -> Option<Target> {
        let w = *self.ordered(&target.task, inventory, preferred).first()?;
        Some(self.window_target(&target.task, w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::tests::window;

    fn fixture(ids: &[u32]) -> Tasks {
        let mut t = Tasks::default();
        let w = window();
        t.groups.insert(
            "steam".into(),
            vec![Process {
                pid: w.pid,
                start_ticks: w.start_time.unwrap(),
            }],
        );
        t.windows = ids
            .iter()
            .map(|&id| WindowInfo {
                window: id,
                ..window()
            })
            .collect();
        t.prune_windows();
        t
    }

    fn order(t: &Tasks) -> Vec<u32> {
        t.ordered("steam", &t.windows, None)
            .iter()
            .map(|w| w.window)
            .collect()
    }

    fn card(t: &Tasks) -> Card {
        let mut cards = t.cards(&[], &[], &HashSet::new(), &HashMap::new(), |_| false);
        assert_eq!(cards.len(), 1);
        cards.pop().unwrap()
    }

    #[test]
    fn confirmations_survive_reordering_and_unwind_three_windows() {
        let mut t = fixture(&[90, 70, 30]);
        for id in [90, 30, 70, 30] {
            t.select("steam", id);
        }
        let revision = t.revision("steam");
        assert_eq!(card(&t).windows, revision);
        assert_eq!(order(&t), [30, 70, 90]);
        t.windows.reverse();
        t.prune_windows();
        assert_eq!(revision, t.revision("steam"));
        assert_eq!(order(&t), [30, 70, 90]);
        t.windows[0].mapped = false;
        t.prune_windows();
        assert_ne!(revision, t.revision("steam"));
        assert_eq!(order(&t), [70, 90]);
        t.retire_windows(&[70]);
        t.windows.remove(1);
        t.prune_windows();
        assert_eq!(order(&t), [90]);
        assert_eq!(card(&t).windows, None);
        t.remove("steam");
        assert_eq!(t.revision("steam"), None);
    }

    #[test]
    fn remapped_xids_revoke_only_the_old_incarnation_and_its_pixels() {
        let mut t = fixture(&[90, 70, 30]);
        t.select("steam", 30);
        t.select("steam", 70);
        let old = card(&t);
        let close = t.window_close(&t.windows[1]);
        t.retire_windows(&[70]);
        t.prune_windows();
        assert_ne!(old.windows, card(&t).windows);
        assert_eq!(order(&t), [30, 90, 70]);
        t.select("steam", 70);
        assert_ne!(t.window_close(&t.windows[1]), close);
        assert_ne!(old.preview, card(&t).preview);
        t.windows[1].app_id = 42;
        t.prune_windows();
        assert_eq!(order(&t)[0], 30);
        t.select("steam", 70);
        t.groups.insert("other".into(), t.groups["steam"].clone());
        t.prune_windows();
        assert_eq!(t.revision("steam"), None);
        t.groups.remove("other");
        t.prune_windows();
        assert_eq!(order(&t)[0], 90);
    }

    #[test]
    fn blocking_requires_verified_modal_ancestry_and_never_borrows_parent_pixels() {
        let mut t = fixture(&[90, 70, 30, 20, 10]);
        t.select("steam", 70);
        t.select("steam", 90);
        t.windows[2].transient_for = Some(90);
        t.windows[3].transient_for = Some(30);
        t.windows[4].transient_for = Some(999);
        t.windows[4].modal = true;
        t.prune_windows();
        assert_eq!(order(&t)[0], 90);
        assert!(card(&t).preview.is_some());
        t.windows[3].modal = true;
        t.prune_windows();
        assert_eq!(order(&t), [20, 70, 10]);
        assert_eq!(card(&t).preview, None);
        t.select("steam", 70);
        assert_eq!(order(&t), [70, 20, 10]);
        let blocked = t.ordered("steam", &t.windows, Some((&t.windows[0]).into()));
        assert_eq!(blocked[0].window, 20);
        t.windows[3].mapped = false;
        t.prune_windows();
        assert_eq!(order(&t), [70, 90, 30, 10]);
        t.windows[4].transient_for = None;
        t.prune_windows();
        assert_eq!(order(&t), [10]);
        assert_eq!(card(&t).windows, None);
        t.windows[4].transient_for = Some(30);
        t.windows[2].transient_for = Some(10);
        t.prune_windows();
        assert_eq!(order(&t)[0], 70);
    }
}
