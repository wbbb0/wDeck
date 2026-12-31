//! Resource reads run on the existing local worker. Scope accounting costs
//! no process slots. A deferred fallback keeps its last complete observation
//! only while the original ownership and the switcher generation still match.
use super::Policy;
use crate::{tasks::Tasks, workers::Work, Core};
use std::{
    collections::HashMap,
    fs,
    time::{Duration, Instant},
};
use wdeck_launcher::{ProcessIdentity, ResourceGroup};
use wdeck_protocol::{Card, Event, Role, SystemMemory, TaskMemory};

const TASKS: usize = 31;
const PROCESSES: usize = 64;
const PERIOD: Duration = Duration::from_secs(2);
const EXPIRY: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Monitor {
    sampled: Option<Instant>,
    pending: Option<u64>,
    next: Option<String>,
    cache: HashMap<String, Observation>,
    system: Option<(Instant, SystemMemory)>,
    expires: Option<Instant>,
}

struct Observation {
    measured: Instant,
    source: Identity,
    value: TaskMemory,
}

#[derive(Default, PartialEq, Eq)]
struct Identity {
    binding: Option<u64>,
    run: Option<u64>,
    processes: Vec<ProcessIdentity>,
}

struct Source {
    task: String,
    group: Option<ResourceGroup>,
    id: Identity,
}
pub(crate) struct Sample {
    generation: u64,
    sources: Vec<Source>,
    next: Option<String>,
}
pub(crate) struct Reading {
    generation: u64,
    next: Option<String>,
    results: Vec<(String, Identity, Outcome)>,
    system: Option<SystemMemory>,
}
enum Outcome {
    Read(u64, Option<u64>, bool),
    Deferred,
    Invalid,
}

impl Source {
    fn measure(
        &self,
        budget: &mut usize,
        group: Option<(u64, Option<u64>)>,
        mut read: impl FnMut(ProcessIdentity) -> Option<(u64, u64)>,
    ) -> Outcome {
        if let Some((ram, swap)) = group.filter(|(ram, swap)| *ram > 0 || swap.unwrap_or(0) > 0) {
            return Outcome::Read(ram, swap, false);
        }
        let ids = &self.id.processes;
        if ids.is_empty() {
            return Outcome::Invalid;
        }
        if ids.len() > *budget {
            return Outcome::Deferred;
        }
        let sum = ids.iter().try_fold((0u64, 0u64), |(a, s), &pid| {
            *budget -= 1;
            let (resident, paged) = read(pid)?;
            Some((a.checked_add(resident)?, s.checked_add(paged)?))
        });
        match sum {
            Some((a, s)) => Outcome::Read(a, Some(s), true),
            None => Outcome::Invalid,
        }
    }
}

impl Sample {
    pub fn read(self) -> Reading {
        let mut budget = PROCESSES;
        let mut first_skipped = None;
        let results = self
            .sources
            .into_iter()
            .map(|mut source| {
                let group = source.group.as_ref().and_then(ResourceGroup::memory);
                let result = source.measure(&mut budget, group, wdeck_launcher::process_memory);
                if matches!(result, Outcome::Deferred) && first_skipped.is_none() {
                    first_skipped = Some(source.task.clone());
                }
                if !matches!(result, Outcome::Read(_, _, true)) {
                    source.id.processes = Vec::new();
                }
                (source.task, source.id, result)
            })
            .collect();
        let system = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|info| parse(&info, zram()));
        Reading {
            generation: self.generation,
            results,
            next: first_skipped.or(self.next),
            system,
        }
    }
}

fn process_counts(tasks: &Tasks) -> HashMap<ProcessIdentity, usize> {
    let mut counts = HashMap::new();
    for &pid in tasks.groups.values().flatten() {
        *counts.entry(pid).or_default() += 1;
    }
    counts
}

fn independent(ids: &[ProcessIdentity], counts: &HashMap<ProcessIdentity, usize>) -> bool {
    !ids.is_empty() && ids.len() <= PROCESSES && ids.iter().all(|id| counts.get(id) == Some(&1))
}

impl Policy {
    fn source(
        &self,
        task: &str,
        tasks: &Tasks,
        counts: &HashMap<ProcessIdentity, usize>,
    ) -> Source {
        let binding = self.bindings.get(task);
        let processes = tasks
            .groups
            .get(task)
            .filter(|ids| independent(ids, counts))
            .cloned()
            .unwrap_or_default();
        Source {
            task: task.to_owned(),
            group: binding.map(|(_, g)| g.clone()),
            id: Identity {
                binding: binding.map(|(id, _)| *id),
                run: tasks.incarnation(task),
                processes,
            },
        }
    }

    fn snapshot(&self, generation: u64) -> Event {
        Event::TaskMemory {
            generation,
            entries: self
                .memory
                .cache
                .values()
                .map(|o| o.value.clone())
                .collect(),
            system: self.memory.system.as_ref().map(|(_, v)| v.clone()),
        }
    }
}

impl Monitor {
    // The shared worker may be occupied. Expiration must not depend on its reply.
    fn expire(&mut self, now: Instant) -> bool {
        if self.expires.is_none_or(|deadline| now < deadline) {
            return false;
        }
        let old = self.cache.len();
        self.cache.retain(|_, entry| now < entry.measured + EXPIRY);
        let expired = self.system.take_if(|(at, _)| now >= *at + EXPIRY).is_some();
        self.schedule_expiry();
        expired || old != self.cache.len()
    }

    fn schedule_expiry(&mut self) {
        self.expires = self
            .cache
            .values()
            .map(|v| v.measured)
            .chain(self.system.as_ref().map(|(at, _)| *at))
            .min()
            .map(|first| first + EXPIRY);
    }

    fn update(&mut self, reading: Reading, now: Instant) {
        self.next = reading.next;
        self.system = reading.system.map(|v| (now, v));
        for (task, id, outcome) in reading.results {
            match outcome {
                Outcome::Read(anonymous, swapped, estimated) => {
                    let value = TaskMemory {
                        task: task.clone(),
                        anonymous,
                        swapped,
                        estimated,
                    };
                    self.cache.insert(
                        task,
                        Observation {
                            measured: now,
                            source: id,
                            value,
                        },
                    );
                }
                Outcome::Invalid => {
                    self.cache.remove(&task);
                }
                Outcome::Deferred => {}
            }
        }
        let capacity = TASKS + usize::from(self.cache.contains_key(Role::Files.task()));
        while self.cache.len() > capacity {
            let key = self
                .cache
                .iter()
                .filter(|(task, _)| task.as_str() != Role::Files.task())
                .min_by_key(|(_, v)| v.measured)
                .unwrap()
                .0
                .clone();
            self.cache.remove(&key);
        }
        self.schedule_expiry();
    }
}

fn rotate<T: AsRef<str>>(keys: &mut Vec<T>, first: Option<&str>) -> Option<String> {
    if let Some(at) = first.and_then(|first| keys.iter().position(|k| k.as_ref() == first)) {
        keys.rotate_left(at);
    }
    let next = keys.get(TASKS).map(|k| k.as_ref().to_owned());
    keys.truncate(TASKS);
    next
}

impl Policy {
    fn prune_memory(&mut self, tasks: &Tasks, visible: impl Fn(&str) -> bool) -> bool {
        let cache = &mut self.memory.cache;
        if cache.is_empty() {
            return false;
        }
        let size = cache.len();
        let mut counts = None;
        cache.retain(|task, old| {
            let id = &old.source;
            if old.measured.elapsed() >= EXPIRY
                || !visible(task)
                || self.bindings.get(task).map(|(serial, _)| *serial) != id.binding
                || tasks.incarnation(task) != id.run
            {
                return false;
            }
            if !old.value.estimated {
                return true;
            }
            tasks.groups.get(task).is_some_and(|now| {
                now == &id.processes
                    && independent(now, counts.get_or_insert_with(|| process_counts(tasks)))
            })
        });
        size != cache.len()
    }
}

impl Core {
    pub(crate) fn reconcile_memory(&mut self, cards: &[Card]) {
        if self
            .ui
            .resources
            .prune_memory(&self.tasks, |task| cards.iter().any(|card| card.id == task))
            && self.focus.page_receiver(self.focus.epoch, Role::Switcher) == Some(Role::Switcher)
        {
            self.ui
                .emit(Role::Switcher, self.ui.resources.snapshot(self.focus.epoch));
        }
    }

    pub(crate) fn sample_memory(&mut self, opening: bool) {
        let generation = self.focus.epoch;
        if !opening
            && self.ui.resources.memory.expire(Instant::now())
            && self.focus.page_receiver(generation, Role::Switcher) == Some(Role::Switcher)
        {
            self.ui
                .emit(Role::Switcher, self.ui.resources.snapshot(generation));
        }
        let monitor = &self.ui.resources.memory;
        if (!opening
            && (monitor.pending.is_some() || monitor.sampled.is_none_or(|t| t.elapsed() < PERIOD)))
            || self.focus.page_receiver(generation, Role::Switcher) != Some(Role::Switcher)
        {
            return;
        }
        let mut tasks: Vec<_> = self.tasks.visible_tasks().into_keys().collect();
        tasks.sort_unstable_by_key(|&id| self.task_order(id));
        let policy = &mut self.ui.resources;
        if opening {
            policy.memory = Monitor::default();
        }
        policy.memory.sampled = Some(Instant::now());
        let next = rotate(&mut tasks, policy.memory.next.as_deref());
        let counts = process_counts(&self.tasks);
        let files = Role::Files.task();
        let sources = std::iter::once(files)
            .filter(|_| policy.bindings.contains_key(files))
            .chain(tasks)
            .map(|id| policy.source(id, &self.tasks, &counts))
            .collect();
        if self.workers.queue(Work::Memory(Sample {
            generation,
            sources,
            next,
        })) {
            policy.memory.pending = Some(generation);
        } else if opening {
            let event = policy.snapshot(generation);
            self.ui.emit(Role::Switcher, event);
        }
    }

    pub(crate) fn memory_ready(&mut self, reading: Reading) {
        let generation = reading.generation;
        let monitor = &mut self.ui.resources.memory;
        if monitor.pending != Some(generation) {
            return;
        }
        monitor.pending = None;
        if self.focus.page_receiver(generation, Role::Switcher) != Some(Role::Switcher) {
            return;
        }
        monitor.update(reading, Instant::now());
        let files = self.window_for(Role::Files).is_some() && self.known_task("files");
        let visible = self.tasks.visible_tasks();
        self.ui.resources.prune_memory(&self.tasks, |id| {
            if id == "files" {
                files
            } else {
                visible.contains_key(id)
            }
        });
        self.ui
            .emit(Role::Switcher, self.ui.resources.snapshot(generation));
    }
}
// Only sum active zram swaps. mm_stat's third field includes the allocator
// overhead; neither the logical swap size nor compressed payload is RAM usage.
fn zram() -> Option<u64> {
    let swaps = fs::read_to_string("/proc/swaps").ok()?;
    let mut total = None::<u64>;
    for line in swaps.lines().skip(1) {
        let Some(n) = line.split_whitespace().next()?.strip_prefix("/dev/zram") else {
            continue;
        };
        let index = n.parse::<u32>().ok()?;
        let stat = fs::read_to_string(format!("/sys/block/zram{index}/mm_stat")).ok()?;
        total = Some(total.unwrap_or(0).checked_add(physical(&stat)?)?);
    }
    total
}
fn physical(stat: &str) -> Option<u64> {
    stat.split_whitespace().nth(2)?.parse().ok()
}
fn parse(info: &str, zram: Option<u64>) -> Option<SystemMemory> {
    let field = |name: &str| -> Option<u64> {
        let mut fields = info
            .lines()
            .find_map(|s| s.strip_prefix(name))?
            .split_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
        (fields.next()? == "kB").then_some(value)
    };
    let total = field("MemTotal:")?;
    let available = field("MemAvailable:")?;
    let used = total.checked_sub(available)?;
    let compressed = zram.unwrap_or(0);
    let anon = field("AnonPages:")?;
    let other = used.checked_sub(compressed)?.checked_sub(anon)?;
    if total == 0 {
        return None;
    }
    Some(SystemMemory {
        anonymous: anon,
        other,
        compressed: zram,
        available,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_estimates_are_revoked_even_between_samples() {
        let mut tasks = Tasks::default();
        let ids = source(2).id.processes;
        tasks.groups.insert("task".into(), ids.clone());
        let mut policy = Policy::default();
        let value = || Reading {
            generation: 5,
            next: None,
            system: None,
            results: vec![("task".into(), source(2).id, Outcome::Read(2, Some(0), true))],
        };
        policy.memory.update(value(), Instant::now());
        assert!(!policy.prune_memory(&tasks, |_| true));
        tasks.groups.insert("another".into(), ids);
        assert!(policy.prune_memory(&tasks, |_| true));
        tasks.groups.remove("another");
        policy.memory.update(value(), Instant::now() - EXPIRY);
        assert!(policy.prune_memory(&tasks, |_| true));
        policy.memory.update(value(), Instant::now());
        assert!(policy.prune_memory(&tasks, |_| false));
        policy.memory.update(value(), Instant::now());
        tasks.groups.get_mut("task").unwrap()[0].start_ticks += 1;
        assert!(policy.prune_memory(&tasks, |_| true));
    }
    #[test]
    #[ignore = "needs isolated X11"]
    fn frame_actor_memory_ignores_late_and_inactive_samples() -> anyhow::Result<()> {
        anyhow::ensure!(crate::enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            tx,
            updates,
        )?;
        crate::pages::present_actor(&mut core, Role::Home)?;
        let generation = core.focus.epoch;
        let result = |generation| Reading {
            generation,
            next: Some("old".into()),
            system: None,
            results: vec![],
        };
        core.ui.resources.memory.pending = Some(generation);
        core.memory_ready(result(generation + 1));
        assert_eq!(core.ui.resources.memory.pending, Some(generation));
        core.memory_ready(result(generation));
        assert!(core.ui.resources.memory.pending.is_none());
        assert!(core.ui.resources.memory.next.is_none());
        let grid = crate::focus::Scene {
            base: core.focus.base().unwrap().clone(),
            layer: Some(crate::focus::Layer::new(Role::Switcher, 99, false)),
        };
        let nested = grid.with_sidebar(true).unwrap();
        core.focus.current = Some(nested.clone());
        core.ui.resources.focus(&nested);
        core.sample_memory(true);
        core.sample_memory(false);
        assert!(core.ui.resources.memory.sampled.is_none());
        core.focus.current = Some(grid.clone());
        core.ui.resources.focus(&grid);
        core.sample_memory(true);
        assert!(core.ui.resources.memory.sampled.is_some());
        let state = &mut core.ui.resources.memory;
        state.pending = Some(generation);
        let mut blocked = result(generation);
        blocked
            .results
            .push(("task".into(), source(1).id, Outcome::Read(8, None, false)));
        blocked.system = Some(SystemMemory {
            anonymous: 8,
            other: 2,
            available: 20,
            compressed: None,
        });
        state.update(blocked, Instant::now() - EXPIRY);
        core.sample_memory(false);
        let state = &core.ui.resources.memory;
        assert_eq!(state.pending, Some(generation));
        assert!(state.cache.is_empty() && state.system.is_none() && state.expires.is_none());
        core.ui.resources.focus(&nested);
        assert!(core.ui.resources.memory.sampled.is_none());
        Ok(())
    }
    fn source(n: u32) -> Source {
        Source {
            task: "task".into(),
            group: None,
            id: Identity {
                processes: (0..n)
                    .map(|pid| ProcessIdentity {
                        pid,
                        start_ticks: 1,
                    })
                    .collect(),
                ..Default::default()
            },
        }
    }
    #[test]
    fn fallback_charges_only_actual_reads_and_never_sums_part_of_a_task() {
        let mut left = 64;
        let large = source(64);
        assert!(matches!(
            large.measure(&mut left, Some((123, None)), |_| panic!()),
            Outcome::Read(123, None, false)
        ));
        assert_eq!(left, 64);
        assert!(matches!(
            source(1).measure(&mut left, None, |_| Some((8, 2))),
            Outcome::Read(8, Some(2), true)
        ));
        assert!(matches!(
            large.measure(&mut left, None, |_| panic!()),
            Outcome::Deferred
        ));
        assert_eq!(left, 63);
        assert!(matches!(
            source(4).measure(&mut left, None, |id| (id.pid < 1).then_some((4, 0))),
            Outcome::Invalid
        ));
        assert_eq!(left, 61);
        assert!(matches!(
            source(3).measure(&mut left, None, |_| Some((u64::MAX, 0))),
            Outcome::Invalid
        ));
    }
    #[test]
    fn reject_shared_and_oversized_candidates_before_copy() {
        let ids = source(65).id.processes;
        let mut counts = ids.iter().map(|&pid| (pid, 1)).collect();
        assert!(!independent(&ids, &counts));
        assert!(independent(&ids[..64], &counts));
        counts.insert(ids[0], 2);
        assert!(!independent(&ids[..64], &counts));
    }
    #[test]
    fn stable_tail_rotation_and_deferred_readings() {
        let keys: Vec<_> = (0..40).map(|i| i.to_string()).collect();
        let mut first = keys.clone();
        let next = rotate(&mut first, None);
        assert_eq!(first.len(), 31);
        let mut tail = keys;
        rotate(&mut tail, next.as_deref());
        assert_eq!(tail[0], "31");
        assert_eq!(tail[8], "39");
        let mut monitor = Monitor::default();
        let now = Instant::now();
        let result = |outcome| Reading {
            generation: 4,
            system: None,
            next: None,
            results: vec![("a".into(), Identity::default(), outcome)],
        };
        monitor.update(result(Outcome::Read(12, None, false)), now);
        monitor.update(result(Outcome::Deferred), now + PERIOD);
        assert_eq!(monitor.cache["a"].measured, now);
        monitor.update(result(Outcome::Invalid), now + 2 * PERIOD);
        assert!(monitor.cache.is_empty());
    }
    const NORMAL: &str = "MemTotal: 8388608 kB\nMemAvailable: 4194304 kB\nAnonPages: 2097152 kB\n";
    #[test]
    fn ram_excludes_logical_swap_and_compression_has_no_double_charge() {
        let physical = physical("5368709120 800000000 1073741824 1 2 3");
        let value = parse(NORMAL, physical).unwrap();
        assert_eq!(value.compressed, Some(1 << 30));
        assert_eq!(value.anonymous, 2 << 30);
        assert_eq!(value.other, 1 << 30);
        let value = parse(NORMAL, None).unwrap();
        assert!(value.compressed.is_none());
        assert_eq!(value.other, 2 << 30);
        assert!(parse("", None).is_none());
        assert!(parse(NORMAL, Some(5 << 30)).is_none());
        assert!(parse("MemTotal: 0 kB\nMemAvailable: 0 kB\nAnonPages: 0 kB", None).is_none());
    }
}
