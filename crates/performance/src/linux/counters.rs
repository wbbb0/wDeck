//! Process-local counters from the verified window owner. Failure to prove
//! attribution in one subsystem does not manufacture a zero in the other.
use super::{process_start, start_ticks};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Threads = BTreeMap<(u32, u64), (u64, u64)>; // (tid, start) -> (run ns, wait ns)
type Engines = BTreeMap<(u64, u64), (u64, u64)>; // (device, client) -> (work ns, capacity)

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CounterSelection {
    pub cpu: bool,
    pub queue: bool,
    pub gpu: bool,
}

impl CounterSelection {
    pub fn any(self) -> bool {
        self.cpu || self.queue || self.gpu
    }
}

pub struct Reading {
    threads: Option<Threads>,
    wait_available: bool,
    engines: Option<Engines>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CounterDelta {
    pub cpu_percent: Option<u8>,
    pub queue_ms_per_sec: Option<u32>,
    pub gpu_percent: Option<u8>,
    pub gpu_ns: Option<u64>,
}

impl Reading {
    pub fn matches(pid: u32, start: u64) -> bool {
        pid != 0 && process_start(pid) == Some(start)
    }

    /// Anchor frame coverage at the GPU read, excluding time spent walking
    /// the thread list. CPU-only readers use the midpoint of the thread scan.
    pub fn read(pid: u32, start: u64, selection: CounterSelection) -> Option<(Instant, Self)> {
        if !Self::matches(pid, start) {
            return None;
        }
        let root = PathBuf::from(format!("/proc/{pid}"));
        let begin = Instant::now();
        let threads = if selection.cpu || selection.queue {
            threads(&root, begin + Duration::from_millis(40))
        } else {
            None
        };
        let gpu = Instant::now();
        let engines = if selection.gpu {
            engines(&root, gpu + Duration::from_millis(40))
        } else {
            None
        };
        let at = if engines.is_some() {
            gpu + gpu.elapsed() / 2
        } else {
            begin + gpu.duration_since(begin) / 2
        };
        // Runtime still advances when schedstats is disabled. Queue wait
        // may then stay frozen at zero, which is not a measurement.
        let wait_available = selection.queue
            && text(Path::new("/proc/sys/kernel/sched_schedstats"))
                .is_some_and(|s| s.trim() == "1");
        Self::matches(pid, start).then_some((
            at,
            Self {
                threads,
                wait_available,
                engines,
            },
        ))
    }

    /// Keep this reading as the next baseline. Driver counters may briefly
    /// go backwards, in which case the previous high-water mark wins.
    pub fn delta(&mut self, previous: &Self, elapsed_ns: u64) -> CounterDelta {
        let mut out = CounterDelta::default();
        if !(500_000_000..=2_000_000_000).contains(&elapsed_ns) {
            return out;
        }
        if let (Some(before), Some(after)) = (&previous.threads, &self.threads) {
            let busiest = after
                .iter()
                .filter_map(|(thread, &(run, wait))| {
                    let &(old, old_wait) = before.get(thread)?;
                    Some((run.checked_sub(old)?, wait.checked_sub(old_wait)))
                })
                .max_by_key(|&(run, _)| run);
            if let Some((run, wait)) = busiest {
                out.cpu_percent = percent(run, elapsed_ns);
                if out.cpu_percent.is_some() && self.wait_available && previous.wait_available {
                    out.queue_ms_per_sec = wait
                        .filter(|&ns| ns <= elapsed_ns + elapsed_ns / 10)
                        .map(|ns| ((ns * 1000 + elapsed_ns / 2) / elapsed_ns).min(1000) as u32);
                }
            }
        }
        if let (Some(before), Some(after)) = (&previous.engines, &mut self.engines) {
            if let Some((work, capacity)) = gpu_delta(before, after) {
                if let Some(duration) = elapsed_ns.checked_mul(capacity) {
                    out.gpu_percent = percent(work, duration);
                    out.gpu_ns = out.gpu_percent.map(|_| work);
                }
            }
        }
        out
    }
}

fn percent(amount: u64, total: u64) -> Option<u8> {
    if total == 0 || amount > total.saturating_add(total / 10) {
        return None;
    }
    let rounded = (u128::from(amount) * 100 + u128::from(total / 2)) / u128::from(total);
    Some(rounded.min(100) as u8)
}

fn gpu_delta(before: &Engines, after: &mut Engines) -> Option<(u64, u64)> {
    let (&(device, _), &(_, capacity)) = before.first_key_value()?;
    let mut comparable = before.len() == after.len();
    let mut work = 0_u64;
    for (key, (now, units)) in after {
        let Some(&(old, old_units)) = before.get(key) else {
            comparable = false;
            continue;
        };
        if *now < old {
            *now = old;
            comparable = false;
        }
        comparable &= key.0 == device && *units == capacity && old_units == capacity;
        work = work.checked_add(*now - old)?;
    }
    comparable.then_some((work, capacity))
}

fn text(path: &Path) -> Option<String> {
    const LIMIT: u64 = 16 * 1024;
    let mut data = String::new();
    fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut data)
        .ok()?;
    (data.len() as u64 <= LIMIT).then_some(data)
}

fn threads(root: &Path, deadline: Instant) -> Option<Threads> {
    let mut values = Threads::new();
    for (index, entry) in fs::read_dir(root.join("task")).ok()?.enumerate() {
        if index >= 256 || Instant::now() >= deadline {
            return None;
        }
        let entry = entry.ok()?;
        let tid = entry.file_name().to_str()?.parse().ok()?;
        let path = entry.path();
        let stat = path.join("stat");
        let Some(start) = text(&stat).and_then(|s| start_ticks(&s)) else {
            continue;
        };
        let Some(data) = text(&path.join("schedstat")) else {
            continue;
        };
        let mut fields = data.split_ascii_whitespace();
        let run = fields.next()?.parse().ok()?;
        let wait = fields.next()?.parse().ok()?;
        if text(&stat).and_then(|s| start_ticks(&s)) == Some(start) {
            values.insert((tid, start), (run, wait));
        }
    }
    (!values.is_empty()).then_some(values)
}

fn engines(root: &Path, deadline: Instant) -> Option<Engines> {
    let mut values = Engines::new();
    for (index, entry) in fs::read_dir(root.join("fd")).ok()?.enumerate() {
        if index >= 1024 || Instant::now() >= deadline {
            return None;
        }
        let entry = entry.ok()?;
        // Do not follow unrelated descriptors to files on network mounts.
        let path = entry.path();
        if !fs::read_link(&path).is_ok_and(|name| name.starts_with("/dev/dri")) {
            continue;
        }
        let meta = fs::metadata(&path).ok()?;
        if !meta.file_type().is_char_device() {
            continue;
        }
        let info = text(&root.join("fdinfo").join(entry.file_name()))?;
        if fs::metadata(&path).ok()?.rdev() != meta.rdev() {
            return None;
        }
        insert_engine(&mut values, meta.rdev(), &info)?;
    }
    (!values.is_empty()).then_some(values)
}

fn insert_engine(values: &mut Engines, device: u64, data: &str) -> Option<()> {
    let mut client = None;
    let mut work = None;
    let mut capacity = 1_u64;
    for (key, raw) in data.lines().filter_map(|line| line.split_once(':')) {
        let raw = raw.trim();
        match key {
            "drm-client-id" => client = Some(raw.parse::<u64>().ok()?),
            "drm-engine-gpu" => work = Some(raw.strip_suffix(" ns")?.parse::<u64>().ok()?),
            "drm-engine-capacity-gpu" => capacity = raw.parse().ok()?,
            _ => {}
        }
    }
    let Some(ns) = work else {
        return Some(());
    };
    if capacity == 0 {
        return None;
    }
    let slot = values.entry((device, client?)).or_insert((ns, capacity));
    if slot.1 != capacity {
        return None;
    }
    slot.0 = slot.0.max(ns);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(ticks: u64, busy: u64, wait: u64, gpu: u64) -> Reading {
        Reading {
            wait_available: true,
            threads: Some(BTreeMap::from([((7, ticks), (busy, wait))])),
            engines: Some(BTreeMap::from([((1, 8), (gpu, 1))])),
        }
    }

    #[test]
    fn cpu_wait_follows_the_busiest_thread_and_zero_is_not_missing() {
        let mut before = record(11, 0, 0, 0);
        let mut after = record(11, 700_000_000, 30_000_000, 0);
        before.threads.as_mut().unwrap().insert((9, 33), (0, 0));
        after
            .threads
            .as_mut()
            .unwrap()
            .insert((9, 33), (600_000_000, 90_000_000));
        let sample = after.delta(&before, 1_000_000_000);
        assert_eq!(sample.cpu_percent, Some(70));
        assert_eq!(sample.queue_ms_per_sec, Some(30));
        assert_eq!(sample.gpu_percent, Some(0));
        assert_eq!(sample.gpu_ns, Some(0));
        let reused = record(12, 999_000_000, 0, 2_000_000);
        assert_eq!(after.delta(&reused, 1_000_000_000).cpu_percent, None);
    }

    #[test]
    fn disabled_wait_statistics_are_distinct_from_zero_and_do_not_hide_cpu() {
        let before = record(11, 0, 0, 0);
        let mut after = record(11, 500_000_000, 0, 0);
        after.wait_available = false;
        let sample = after.delta(&before, 1_000_000_000);
        assert_eq!(sample.cpu_percent, Some(50));
        assert_eq!(sample.queue_ms_per_sec, None);
        let mut next = record(11, 700_000_000, 0, 0);
        assert_eq!(next.delta(&after, 1_000_000_000).queue_ms_per_sec, None);
        assert_eq!(next.delta(&before, 1_000_000_000).queue_ms_per_sec, Some(0));
        assert_eq!(next.delta(&before, 5_000_000_000), CounterDelta::default());
    }

    #[test]
    fn gpu_client_changes_and_rollbacks_cannot_invent_utilization() {
        let first = record(11, 0, 0, 400_000_000);
        let mut next = record(11, 0, 0, 300_000_000);
        let sample = next.delta(&first, 1_000_000_000);
        assert_eq!(sample.gpu_percent, None);
        assert_eq!(sample.cpu_percent, Some(0));
        let mut recovered = record(11, 0, 0, 600_000_000);
        assert_eq!(recovered.delta(&next, 1_000_000_000).gpu_percent, Some(20));
        let mut changed = record(11, 0, 0, 810_000_000);
        changed.engines.as_mut().unwrap().insert((1, 10), (4, 1));
        assert_eq!(changed.delta(&recovered, 1_000_000_000).gpu_percent, None);
    }

    #[test]
    fn drm_client_is_counted_once_per_device_and_capacity_is_not_work_time() {
        let info = "drm-client-id: 8\ndrm-engine-capacity-gpu: 2\ndrm-engine-gpu: 600000000 ns\n";
        let mut engines = BTreeMap::new();
        insert_engine(&mut engines, 1, info).unwrap();
        insert_engine(&mut engines, 1, info).unwrap();
        assert_eq!(engines.len(), 1);
        let mut before = record(11, 0, 0, 0);
        before.engines.as_mut().unwrap().insert((1, 8), (0, 2));
        let mut next = record(11, 0, 0, 0);
        next.engines = Some(engines);
        let sample = next.delta(&before, 1_000_000_000);
        assert_eq!(sample.gpu_percent, Some(30));
        assert_eq!(sample.gpu_ns, Some(600_000_000));
        let mut engines = BTreeMap::new();
        assert!(insert_engine(&mut engines, 1, "drm-engine-gpu: 10 ns").is_none());
        assert!(
            insert_engine(&mut engines, 1, "drm-client-id: 8\ndrm-engine-gpu: 10 ms").is_none()
        );
        assert!(insert_engine(
            &mut engines,
            1,
            "drm-client-id: 8\ndrm-engine-capacity-gpu: 0\ndrm-engine-gpu: 1 ns"
        )
        .is_none());
    }

    #[test]
    fn disabled_counter_groups_are_never_enumerated() {
        let pid = std::process::id();
        let ticks = process_start(pid).unwrap();
        let (_, reading) = Reading::read(pid, ticks, CounterSelection::default()).unwrap();
        assert!(reading.threads.is_none() && reading.engines.is_none());
        assert!(!reading.wait_available);
        let cpu = CounterSelection {
            cpu: true,
            ..Default::default()
        };
        let (_, reading) = Reading::read(pid, ticks, cpu).unwrap();
        assert!(reading.engines.is_none());
        assert!(!reading.wait_available);
        let gpu = CounterSelection {
            gpu: true,
            ..Default::default()
        };
        let (_, reading) = Reading::read(pid, ticks, gpu).unwrap();
        assert!(reading.threads.is_none());
        assert!(!reading.wait_available);
    }

    #[test]
    fn no_identity_no_sample_and_threads_never_follow_a_reused_pid() {
        let pid = std::process::id();
        let ticks = super::super::process_start(pid).unwrap();
        assert!(Reading::read(pid, ticks + 1, CounterSelection::default()).is_none());
        assert!(Reading::read(0, 0, CounterSelection::default()).is_none());
    }
}
