//! Resource reads run on the existing local worker. Scope accounting costs
//! no process slots. A deferred fallback keeps its last complete observation
//! only while the original ownership and the switcher generation still match.
use crate::{resources::Policy, tasks::Tasks, workers::Work, Core};
use std::{
    collections::HashMap,
    fs,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use wdeck_launcher::{ProcessIdentity, ResourceGroup};
use wdeck_protocol::{Card, Event, Role, SystemMemory, TaskMemory};

const TASKS: usize = 31;
const PROCESSES: usize = 64;
const PERIOD: Duration = Duration::from_secs(2);
const EXPIRY: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Sampling {
    watch: Option<Watch>,
    mailbox: Mailbox,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Page {
    generation: u64,
    client: ProcessIdentity,
}

struct Watch {
    page: Page,
    pending: Option<Arc<Sample>>,
    due: Option<Instant>,
    snapshot: Snapshot,
}

#[derive(Default)]
struct Snapshot {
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
struct Sample {
    sources: Vec<Source>,
    next: Option<(usize, String)>,
}
pub(crate) struct Reading {
    request: Weak<Sample>,
    measured: Instant,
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

// A queued wakeup always reads the latest request. The watch owns the only
// strong reference while queued. Dropping it also releases all group handles.
#[derive(Default, Clone)]
pub(crate) struct Mailbox(Arc<Mutex<Option<Weak<Sample>>>>);

impl Mailbox {
    fn queued(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    fn submit(&self, sample: &Arc<Sample>, enqueue: impl FnOnce(Work) -> bool) -> bool {
        let mut slot = self.0.lock().unwrap();
        if slot.is_none() && !enqueue(Work::Memory(self.clone())) {
            return false;
        }
        *slot = Some(Arc::downgrade(sample));
        true
    }

    pub(super) fn read(&self) -> Option<Reading> {
        let request = self.0.lock().unwrap().take()?;
        let sample = request.upgrade()?;
        let measured = Instant::now();
        let mut budget = PROCESSES;
        let mut results = Vec::with_capacity(sample.sources.len());
        for source in &sample.sources {
            if Arc::strong_count(&sample) == 1 {
                return None;
            }
            let group = source.group.as_ref().and_then(ResourceGroup::memory);
            let result = source.measure(&mut budget, group, |pid| {
                if Arc::strong_count(&sample) == 1 {
                    return None;
                }
                wdeck_launcher::process_memory(pid)
            });
            let id = Identity {
                processes: if matches!(result, Outcome::Read(_, _, true)) {
                    source.id.processes.clone()
                } else {
                    Vec::new()
                },
                ..source.id
            };
            results.push((source.task.clone(), id, result));
        }
        if Arc::strong_count(&sample) == 1 {
            return None;
        }
        let system = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|info| parse(&info, zram()));
        Some(Reading {
            request,
            measured,
            next: resume_at(sample.next.as_ref(), &results),
            results,
            system,
        })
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

struct Ownership<'a> {
    policy: &'a Policy,
    tasks: &'a Tasks,
    files: Option<ProcessIdentity>,
}

impl Ownership<'_> {
    fn processes(&self, task: &str) -> &[ProcessIdentity] {
        if task == Role::Files.task() {
            self.files.as_slice()
        } else if (self.tasks.steam_games.contains(task) && !self.tasks.steam_census_current)
            || (self.tasks.local_runs.contains_key(task) && self.tasks.local_census_lost)
        {
            // Retained windows do not prove the old process list is complete.
            &[]
        } else {
            self.tasks.groups.get(task).map_or(&[], Vec::as_slice)
        }
    }

    fn counts(&self) -> HashMap<ProcessIdentity, usize> {
        let mut counts = process_counts(self.tasks);
        if let Some(process) = self.files {
            *counts.entry(process).or_default() += 1;
        }
        counts
    }

    fn source(&self, task: &str, counts: &HashMap<ProcessIdentity, usize>) -> Source {
        let binding = self.policy.binding(task);
        let ids = self.processes(task);
        Source {
            task: task.to_owned(),
            group: binding.map(|(_, g)| g.clone()),
            id: Identity {
                binding: binding.map(|(id, _)| id),
                run: self.tasks.incarnation(task),
                processes: if independent(ids, counts) {
                    ids.to_vec()
                } else {
                    Vec::new()
                },
            },
        }
    }
}

impl Snapshot {
    fn event(&self, generation: u64) -> Event {
        Event::TaskMemory {
            generation,
            entries: self.cache.values().map(|o| o.value.clone()).collect(),
            system: self.system.as_ref().map(|(_, v)| v.clone()),
        }
    }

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
        self.expire(now);
        if now >= reading.measured + EXPIRY {
            return;
        }
        let measured = reading.measured;
        self.next = reading.next;
        self.system = reading.system.map(|v| (measured, v));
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
                            measured,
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

fn resume_at(
    tail: Option<&(usize, String)>,
    results: &[(String, Identity, Outcome)],
) -> Option<String> {
    // A reserved Files slot beyond the cutoff must not jump over the tail.
    results
        .iter()
        .take(tail.map_or(results.len(), |(at, _)| *at))
        .find(|(_, _, outcome)| matches!(outcome, Outcome::Deferred))
        .map(|(key, _, _)| key)
        .or_else(|| tail.map(|(_, key)| key))
        .cloned()
}

fn rotate<T: AsRef<str>>(keys: &mut Vec<T>, first: Option<&str>) -> Option<(usize, String)> {
    if let Some(at) = first.and_then(|first| keys.iter().position(|k| k.as_ref() == first)) {
        keys.rotate_left(at);
    }
    // Files always has its own group slot, but its fallback must rotate
    // with the other tasks or a complete 64-process sum can never run.
    let mut tasks = 0;
    let mut next = None;
    let mut position = 0;
    keys.retain(|key| {
        let at = position;
        position += 1;
        if key.as_ref() == Role::Files.task() {
            return true;
        }
        tasks += 1;
        if tasks == TASKS + 1 {
            next = Some((at, key.as_ref().to_owned()));
        }
        tasks <= TASKS
    });
    next
}

impl Snapshot {
    fn prune(&mut self, owners: &Ownership, visible: impl Fn(&str) -> bool) -> bool {
        let size = self.cache.len();
        let mut counts = None;
        self.cache.retain(|task, old| {
            let id = &old.source;
            if !visible(task)
                || owners.policy.binding(task).map(|(serial, _)| serial) != id.binding
                || owners.tasks.incarnation(task) != id.run
            {
                return false;
            }
            if !old.value.estimated {
                return true;
            }
            let now = owners.processes(task);
            now == id.processes && independent(now, counts.get_or_insert_with(|| owners.counts()))
        });
        if size != self.cache.len() {
            self.schedule_expiry();
            return true;
        }
        false
    }
}

impl Watch {
    fn accept(&mut self, reading: Reading, now: Instant) -> bool {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| reading.request.ptr_eq(&Arc::downgrade(pending)))
        {
            return false;
        }
        self.pending = None;
        self.due = Some(reading.measured + PERIOD);
        self.snapshot.update(reading, now);
        true
    }
}

impl Core {
    fn memory_page(&self) -> Option<Page> {
        let generation = self.focus.epoch;
        if self.focus.page_receiver(generation, Role::Switcher) != Some(Role::Switcher) {
            return None;
        }
        let (window, client) = self.ui.bound(Role::Switcher)?;
        (self.focus.current.as_ref()?.switcher()? == window).then_some(Page { generation, client })
    }

    fn files_process(&self) -> Option<ProcessIdentity> {
        let (_, process) = self.ui.bound(Role::Files)?;
        self.known_task(Role::Files.task()).then_some(process)
    }

    // Reconcile after the selected event, including the frame commit. Only a
    // new owner or the existing coarse tick can plan work or expire a value.
    pub(super) fn sync_memory(&mut self, tick: Option<Instant>) {
        let page = self.memory_page();
        let state = &mut self.monitor.memory;
        let now = if state.watch.as_ref().map(|watch| watch.page) != page {
            state.watch = page.map(|page| Watch {
                page,
                pending: None,
                due: None,
                snapshot: Snapshot::default(),
            });
            Instant::now()
        } else if let Some(now) = tick {
            now
        } else {
            return;
        };
        let Some(watch) = &mut state.watch else {
            return;
        };
        let expired = watch.snapshot.expire(now);
        let due = watch.pending.is_none() && watch.due.is_none_or(|t| t <= now);
        if expired {
            self.send_memory(None);
        }
        if due {
            self.queue_memory();
        }
    }

    fn queue_memory(&mut self) {
        let state = &self.monitor.memory;
        if self.workers.library_full() && !state.mailbox.queued() {
            return;
        }
        let Some(watch) = &state.watch else { return };
        let files = self.files_process();
        let owners = Ownership {
            tasks: &self.tasks,
            policy: &self.ui.resources,
            files,
        };
        // The window registry already knows which tracked tasks have cards.
        // Do not regroup or sort all their windows on every sampling pass.
        let mut tasks: Vec<_> = self
            .tasks
            .groups
            .keys()
            .map(String::as_str)
            .filter(|&id| self.tasks.revision(id).is_some())
            .collect();
        if files.is_some() {
            tasks.push(Role::Files.task());
        }
        tasks.sort_unstable_by_key(|&id| self.task_order(id));
        let next = rotate(&mut tasks, watch.snapshot.next.as_deref());
        let sources = if tasks.is_empty() {
            Vec::new()
        } else {
            let counts = owners.counts();
            tasks
                .into_iter()
                .map(|id| owners.source(id, &counts))
                .collect()
        };
        let sample = Arc::new(Sample { sources, next });
        if state
            .mailbox
            .submit(&sample, |work| self.workers.queue(work))
        {
            self.monitor.memory.watch.as_mut().unwrap().pending = Some(sample);
            self.trace("memory-queued");
        }
    }

    pub(super) fn memory_ready(&mut self, reading: Reading) {
        let page = self.memory_page();
        let Some(watch) = &mut self.monitor.memory.watch else {
            return;
        };
        if Some(watch.page) == page && watch.accept(reading, Instant::now()) {
            self.send_memory(None);
        }
    }

    pub(super) fn reconcile_memory(&mut self, cards: &[Card]) {
        self.send_memory(Some(cards));
    }

    // Card changes only need a new event if they revoke a visible value.
    fn send_memory(&mut self, cards: Option<&[Card]>) {
        let Some(watch) = self.monitor.memory.watch.as_ref() else {
            return;
        };
        if cards.is_some() && watch.snapshot.cache.is_empty() {
            return;
        }
        let Some(page) = self.memory_page() else {
            return;
        };
        let owners = Ownership {
            policy: &self.ui.resources,
            tasks: &self.tasks,
            files: self.files_process(),
        };
        let watch = self.monitor.memory.watch.as_mut().unwrap();
        if watch.page != page {
            return;
        }
        let expired = watch.snapshot.expire(Instant::now());
        let revoked = watch.snapshot.prune(&owners, |task| {
            let live = if task == Role::Files.task() {
                owners.files.is_some()
            } else {
                owners.tasks.revision(task).is_some()
            };
            live && cards.is_none_or(|cards| cards.iter().any(|card| card.id == task))
        });
        if cards.is_none() || revoked || expired {
            self.ui
                .emit(Role::Switcher, watch.snapshot.event(page.generation));
            self.trace("memory-published");
        }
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
    fn sample() -> Arc<Sample> {
        Arc::new(Sample {
            sources: vec![],
            next: None,
        })
    }

    #[test]
    fn full_queue_recovers_and_rapid_handoffs_share_one_wakeup() {
        use crossbeam_channel::bounded;
        let (tx, rx) = bounded(3);
        let mailbox = Mailbox::default();
        for _ in 0..3 {
            assert!(tx.try_send(Work::Scan).is_ok());
        }
        let submit = |item: &Arc<Sample>| mailbox.submit(item, |work| tx.try_send(work).is_ok());
        assert!(!submit(&sample()));
        assert!(!mailbox.queued());
        rx.try_recv().unwrap();
        for _ in 0..100 {
            let old = sample();
            assert!(submit(&old));
            assert_eq!(rx.len(), 3);
        }
        let newest = sample();
        assert!(submit(&newest));
        assert!(matches!(rx.try_recv(), Ok(Work::Scan)));
        assert!(matches!(rx.try_recv(), Ok(Work::Scan)));
        let Work::Memory(wake) = rx.try_recv().unwrap() else {
            panic!()
        };
        let reading = wake.read().unwrap();
        assert!(reading.request.ptr_eq(&Arc::downgrade(&newest)));
        assert!(reading.system.is_some());
        assert!(rx.is_empty() && !mailbox.queued());
        assert!(submit(&sample()));
        let Work::Memory(cancelled) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(cancelled.read().is_none());
    }

    #[test]
    fn stale_replies_cannot_clear_pending_or_extend_a_snapshot() {
        let mailbox = Mailbox::default();
        let read = |request: &Arc<Sample>| {
            assert!(mailbox.submit(request, |_| true));
            mailbox.read().unwrap()
        };
        let old = read(&sample());
        let current = sample();
        let mut reading = read(&current);
        let measured = reading.measured;
        reading.results.push((
            "task".into(),
            Identity::default(),
            Outcome::Read(2, None, false),
        ));
        let mut watch = Watch {
            page: Page {
                generation: 7,
                client: ProcessIdentity {
                    pid: 12,
                    start_ticks: 48,
                },
            },
            pending: Some(current),
            due: None,
            snapshot: Snapshot::default(),
        };
        assert!(!watch.accept(old, measured));
        assert!(watch.pending.is_some());
        assert!(watch.accept(reading, measured + PERIOD));
        assert_eq!(watch.snapshot.cache["task"].measured, measured);
        let busy = sample();
        watch.pending = Some(busy.clone());
        let late = read(&busy);
        assert!(watch.snapshot.expire(measured + EXPIRY));
        assert!(watch.pending.is_some());
        let deadline = late.measured + EXPIRY;
        assert!(watch.accept(late, deadline));
        assert!(watch.snapshot.system.is_none() && watch.snapshot.cache.is_empty());
        assert!(watch.pending.is_none() && watch.snapshot.expires.is_none());
    }

    #[test]
    fn revoke_shared_or_replaced_sources_even_between_periods() {
        let mut tasks = Tasks::default();
        let policy = Policy::default();
        let ids = source(2).id.processes;
        tasks.groups.insert("task".into(), ids.clone());
        tasks.prune_windows();
        let run = tasks.incarnation("task");
        let mut snapshot = Snapshot::default();
        let mut revoked = |tasks: &Tasks, id: Identity, estimated: bool, visible: bool| {
            let measured = Instant::now();
            let reading = Reading {
                request: Weak::new(),
                measured,
                system: None,
                next: None,
                results: vec![("task".into(), id, Outcome::Read(2, None, estimated))],
            };
            snapshot.update(reading, measured);
            assert!(snapshot.system.is_none() && snapshot.cache.contains_key("task"));
            snapshot.prune(
                &Ownership {
                    tasks,
                    policy: &policy,
                    files: None,
                },
                |_| visible,
            )
        };
        let id = || Identity {
            run,
            ..source(2).id
        };
        assert!(!revoked(&tasks, id(), true, true));
        tasks.local_census_lost = true;
        assert!(!revoked(&tasks, id(), true, true));
        tasks.local_runs.insert("task".into(), uuid::Uuid::new_v4());
        assert!(revoked(&tasks, id(), true, true));
        assert!(!revoked(&tasks, id(), false, true));
        tasks.local_census_lost = false;
        assert!(!revoked(&tasks, id(), true, true));
        tasks.local_runs.remove("task");
        tasks.steam_games.insert("task".into());
        tasks.steam_census_current = true;
        assert!(!revoked(&tasks, id(), true, true));
        tasks.expire_steam_census();
        assert!(revoked(&tasks, id(), true, true));
        assert!(!revoked(&tasks, id(), false, true));
        tasks.steam_games.remove("task");
        assert!(revoked(&tasks, id(), true, false));
        assert!(revoked(
            &tasks,
            Identity {
                binding: Some(1),
                ..id()
            },
            false,
            true
        ));
        tasks.groups.insert("another".into(), ids);
        assert!(revoked(&tasks, id(), true, true));
        tasks.groups.remove("another");
        tasks.groups.get_mut("task").unwrap()[0].start_ticks += 1;
        assert!(revoked(&tasks, id(), true, true));
        tasks.local_runs.insert("task".into(), uuid::Uuid::new_v4());
        tasks.prune_windows();
        assert!(revoked(&tasks, id(), false, true));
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
    fn files_keeps_its_slot_without_starving_a_full_process_budget() {
        let ids: Vec<_> = std::iter::once(Role::Files.task().to_owned())
            .chain((0..40).map(|i| i.to_string()))
            .collect();
        let mut next = None;
        for expected in &ids {
            let mut keys = ids.clone();
            let tail = rotate(&mut keys, next.as_deref());
            assert_eq!(keys.len(), TASKS + 1);
            assert!(keys.iter().any(|id| id == Role::Files.task()));
            let mut budget = PROCESSES;
            let mut results = Vec::new();
            let mut completed = Vec::new();
            for key in keys {
                let task = source(if key == Role::Files.task() {
                    1
                } else {
                    PROCESSES as u32
                });
                let outcome = task.measure(&mut budget, None, |_| Some((1, 0)));
                if matches!(outcome, Outcome::Read(..)) {
                    completed.push(key.clone());
                }
                results.push((key, task.id, outcome));
            }
            assert_eq!(completed.as_slice(), std::slice::from_ref(expected));
            next = resume_at(tail.as_ref(), &results);
        }
        assert_eq!(next.as_deref(), Some(Role::Files.task()));
    }

    #[test]
    fn mixed_process_costs_cannot_skip_the_tail_before_files() {
        let mut ids: Vec<_> = (0..=TASKS).map(|i| i.to_string()).collect();
        for position in 0..=ids.len() {
            ids.insert(position, Role::Files.task().to_owned());
            let mut seen = std::collections::HashSet::new();
            let mut next = None;
            for _ in 0..ids.len() {
                let mut keys = ids.clone();
                let tail = rotate(&mut keys, next.as_deref());
                let mut budget = PROCESSES;
                let mut results = Vec::new();
                for key in keys {
                    let (n, group) = match key.as_str() {
                        "0" => (PROCESSES as u32, None),
                        id if id == Role::Files.task() => (1, None),
                        _ => (0, Some((1, None))),
                    };
                    let outcome = source(n).measure(&mut budget, group, |_| Some((1, 0)));
                    if matches!(outcome, Outcome::Read(..)) {
                        seen.insert(key.clone());
                    }
                    results.push((key, Identity::default(), outcome));
                }
                next = resume_at(tail.as_ref(), &results);
            }
            assert_eq!(seen.len(), ids.len(), "Files at {position}");
            ids.remove(position);
        }
    }

    #[test]
    fn stable_tail_rotation_and_deferred_readings() {
        let keys: Vec<_> = (0..40).map(|i| i.to_string()).collect();
        let mut first = keys.clone();
        let next = rotate(&mut first, None);
        assert_eq!(first.len(), 31);
        let mut tail = keys;
        rotate(&mut tail, next.as_ref().map(|(_, key)| key.as_str()));
        assert_eq!(tail[0], "31");
        assert_eq!(tail[8], "39");
        let mut monitor = Snapshot::default();
        let now = Instant::now();
        let result = |outcome| Reading {
            request: Weak::new(),
            measured: now,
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
