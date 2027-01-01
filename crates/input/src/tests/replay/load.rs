use evdev::{raw_stream::RawDevice, uinput::VirtualDevice, InputEvent as E};
use std::{
    collections::BTreeMap,
    fs,
    os::fd::AsRawFd,
    path::Path,
    thread,
    time::{Duration, Instant},
};

// Called only inside the existing isolated, authorized kernel handoff test.
pub(in crate::tests) fn gamepad(source: &mut VirtualDevice, output: &RawDevice, node: &Path) {
    let wait = |values: &[i32]| {
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            let axes = output.get_abs_state().unwrap();
            if values.iter().enumerate().all(|(i, &v)| axes[i].value == v) {
                break;
            }
            assert!(
                Instant::now() < end,
                "axis readback did not settle at {values:?}"
            );
            thread::sleep(Duration::from_micros(100));
        }
    };
    thread::sleep(Duration::from_millis(250));
    phase("idle", |_| thread::sleep(Duration::from_secs(5)));
    for (label, count) in [("axis", 1), ("six-axes", 6)] {
        let mut reader = RawDevice::open(node).unwrap();
        let mut trace = Vec::with_capacity(1250 * count * 2);
        let mut values = [0; 6];
        phase(label, |start| {
            for n in 1..=1250 {
                let stick = 7000 + n % 300;
                let trigger = 32 + n % 80;
                values = [stick, -stick, trigger, -stick, stick, trigger];
                let events: [E; 6] = std::array::from_fn(|i| E::new(3, i as u16, values[i]));
                source.emit(&events[..count]).unwrap();
                thread::sleep(
                    (start + Duration::from_millis(n as u64 * 4))
                        .saturating_duration_since(Instant::now()),
                );
                drain(&mut reader, &mut trace);
            }
        });
        wait(&values[..count]);
        drain(&mut reader, &mut trace);
        verify_axes(label, &trace, count);
    }
    let neutral: [E; 6] = std::array::from_fn(|i| E::new(3, i as u16, 0));
    source.emit(&neutral).unwrap();
    wait(&[0; 6]);
    check_edges(source, node);
    wait(&[0; 6]);
    resources("before-source-replacement");
}

// Read only available reports. A final EVIOCGABS snapshot cannot prove
// that the game received every sample from the 250 Hz producer.
fn drain(reader: &mut RawDevice, trace: &mut Vec<E>) {
    loop {
        let mut fds = [crate::wake::readable(reader.as_raw_fd())];
        crate::wake::wait(&mut fds, Some(Duration::ZERO)).unwrap();
        if fds[0].revents == 0 {
            return;
        }
        trace.extend(reader.fetch_events().unwrap());
        assert!(trace.len() <= 1250 * 6 * 2, "unexpected Xbox output flood");
    }
}

fn verify_axes(label: &str, trace: &[E], count: usize) {
    let mut axes = 0;
    let mut reports = 0;
    for event in trace {
        match (event.event_type().0, event.code(), event.value()) {
            (0, 0, 0) => reports += 1,
            (0, 3, _) => panic!("{label}: evdev reader lost events at sample {axes}"),
            (3, code, value) => {
                let n = (axes / count + 1) as i32;
                let stick = 7000 + n % 300;
                let trigger = 32 + n % 80;
                let axis = axes % count;
                let expected = [stick, -stick, trigger, -stick, stick, trigger][axis];
                assert_eq!((code, value), (axis as u16, expected), "{label} sample {n}");
                axes += 1;
            }
            _ => panic!("{label}: unexpected output {event:?}"),
        }
    }
    assert_eq!(axes, 1250 * count);
    assert_eq!(trace.last().unwrap().event_type().0, 0);
    println!("phase={label} verified_axes={axes} reports={reports} lost_axes=0");
}

// A fresh evdev cursor excludes earlier high-rate axis reports. Read through
// a final axis marker so an extra key transition cannot escape the check.
fn check_edges(source: &mut VirtualDevice, node: &Path) {
    use crate::wake::{readable, wait};
    let mut reader = RawDevice::open(node).unwrap();
    let mut edges = Vec::new();
    let start = Instant::now();
    let end = start + Duration::from_secs(2);
    let mut marker = false;
    for i in 0..=64 {
        if i == 64 {
            source.emit(&[E::new(3, 0, 12000)]).unwrap();
        } else {
            source.emit(&[E::new(1, 304, 1 - (i % 2) as i32)]).unwrap();
        }
        while edges.len() <= i && !marker {
            assert!(Instant::now() < end, "digital readback timed out");
            let mut fds = [readable(reader.as_raw_fd())];
            wait(
                &mut fds,
                Some(end.saturating_duration_since(Instant::now())),
            )
            .unwrap();
            if fds[0].revents == 0 {
                continue;
            }
            for event in reader.fetch_events().unwrap() {
                match (event.event_type().0, event.code(), event.value()) {
                    (0, 3, _) => panic!("digital readback overrun"),
                    (1, code, value) => edges.push((code, value)),
                    (3, 0, 12000) => marker = true,
                    _ => (),
                }
            }
        }
        assert_eq!(marker, i == 64);
        assert_eq!(edges.len(), (i + 1).min(64));
        thread::sleep(
            (start + Duration::from_millis((i + 1) as u64 * 4))
                .saturating_duration_since(Instant::now()),
        );
    }
    assert!(edges.into_iter().eq((0..64).map(|i| (304, 1 - i % 2))));
    source.emit(&[E::new(3, 0, 0)]).unwrap();
    println!("verified_key_edges=64");
}

struct Task {
    name: String,
    cpu_ns: u64,
    voluntary: u64,
    involuntary: u64,
    wakes: Option<u64>,
}

fn value(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (label, n) = line.split_once(':')?;
        if label.trim() != key {
            return None;
        }
        n.split_whitespace().next()?.parse().ok()
    })
}

fn tasks() -> BTreeMap<String, Task> {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let read = |name: &str| fs::read_to_string(path.join(name)).ok();
            let status = read("status")?;
            let name = read("comm")?.trim().to_owned();
            let cpu_ns = read("schedstat")?.split_whitespace().next()?.parse().ok()?;
            let wakes = read("sched").and_then(|s| value(&s, "se.statistics.nr_wakeups"));
            Some((
                entry.file_name().into_string().unwrap(),
                Task {
                    name,
                    cpu_ns,
                    wakes,
                    voluntary: value(&status, "voluntary_ctxt_switches")?,
                    involuntary: value(&status, "nonvoluntary_ctxt_switches")?,
                },
            ))
        })
        .collect()
}

pub(in crate::tests) fn phase(label: &str, run: impl FnOnce(Instant)) {
    let cpu_ticks = || {
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        stat.rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .skip(11)
            .take(2)
            .map(|n| n.parse::<u64>().unwrap())
            .sum::<u64>()
    };
    let before = tasks();
    let ticks = cpu_ticks();
    let start = Instant::now();
    run(start);
    let wall = start.elapsed();
    let ticks = cpu_ticks() - ticks;
    let after = tasks();
    let mut input = false;
    let mut total = 0;
    for (tid, t) in &after {
        let Some(prev) = before.get(tid) else {
            continue;
        };
        let cpu = t.cpu_ns - prev.cpu_ns;
        total += cpu;
        input |= t.name == "wdeck-input";
        // Some kernels expose zero-filled schedstats while accounting is off.
        let wakes = t
            .wakes
            .zip(prev.wakes)
            .filter(|&(a, _)| a != 0)
            .map(|(a, b)| a - b);
        println!("phase={label} tid={tid} name={} cpu_us={} voluntary={} involuntary={} sched_wakeups={wakes:?}",
            t.name,cpu/1000,t.voluntary-prev.voluntary,t.involuntary-prev.involuntary);
    }
    assert!(input, "missing input thread");
    println!(
        "phase={label} wall_us={} proc_cpu_ticks={ticks} surviving_threads_cpu_us={} threads_before={} threads_after={}",
        wall.as_micros(),
        total / 1000,
        before.len(),
        after.len()
    );
}

pub(in crate::tests) fn resources(label: &str) {
    let count = |path: &str| fs::read_dir(path).unwrap().count();
    let mem = fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    println!(
        "phase={label} threads={} fd={} rss_kib={:?} pss_kib={:?}",
        count("/proc/self/task"),
        count("/proc/self/fd"),
        value(&mem, "Rss"),
        value(&mem, "Pss")
    );
}
