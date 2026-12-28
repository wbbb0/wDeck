//! Read-only CPU and GPU zones. Never infer either from a battery or SoC sensor.
use super::text;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const RESCAN: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChipTemperatures {
    pub cpu_tenths_c: Option<i32>,
    pub gpu_tenths_c: Option<i32>,
}

/// Called only by the device sampling worker. Cache zone paths across changes
/// of foreground application, never readings, open files or sampling requests.
pub fn chip_temperatures(cpu: bool, gpu: bool) -> ChipTemperatures {
    static ZONES: LazyLock<Mutex<Zones>> = LazyLock::new(Default::default);
    if !cpu && !gpu {
        return ChipTemperatures::default();
    }
    ZONES
        .lock()
        .unwrap()
        .read(Path::new("/sys/class/thermal"), Instant::now(), cpu, gpu)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Cpu,
    Gpu,
}

fn number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn kind(zone: &Path) -> Option<Kind> {
    let name = text(&zone.join("type"))?;
    let id = name.strip_suffix("-thermal")?;
    if let Some(n) = id.strip_prefix("gpuss") {
        return number(n.strip_prefix('-').unwrap_or(n)).then_some(Kind::Gpu);
    }
    // Core probes can carry a die position or a cluster/core/probe triple.
    let cpu = match id.split_once('-') {
        Some(("cpu", indices)) => indices.split('-').count() == 3 && indices.split('-').all(number),
        Some(("cpuss", indices)) => {
            indices.split('-').count() == 2 && indices.split('-').all(number)
        }
        Some((core, "top" | "middle" | "bottom")) => core.strip_prefix("cpu").is_some_and(number),
        Some(_) => false,
        None => {
            id.strip_prefix("cpu").is_some_and(number)
                || id.strip_prefix("cpuss").is_some_and(number)
        }
    };
    cpu.then_some(Kind::Cpu)
}

#[derive(Default)]
struct Zones {
    scanned: Option<Instant>,
    paths: Vec<(Kind, PathBuf)>,
}

impl Zones {
    fn discover(&mut self, root: &Path, now: Instant) {
        self.scanned = Some(now);
        self.paths.clear();
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.take(512).flatten() {
            if !entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("thermal_zone"))
                .is_some_and(number)
            {
                continue;
            }
            let path = entry.path();
            if let Some(chip) = kind(&path) {
                self.paths.push((chip, path));
            }
        }
    }

    fn read(&mut self, root: &Path, now: Instant, cpu: bool, gpu: bool) -> ChipTemperatures {
        if self
            .scanned
            .is_none_or(|last| now.duration_since(last) >= RESCAN)
        {
            self.discover(root, now);
        }
        let mut result = ChipTemperatures::default();
        for (chip, zone) in &self.paths {
            let hottest = match chip {
                Kind::Cpu if cpu => &mut result.cpu_tenths_c,
                Kind::Gpu if gpu => &mut result.gpu_tenths_c,
                _ => continue,
            };
            // A zone number can be recycled. Check its class before using
            // the value, and apply the existing thermal helper's m°C range.
            let Some(mc) = text(&zone.join("temp"))
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|v| (1_000..=150_000).contains(v))
            else {
                continue;
            };
            if kind(zone) == Some(*chip) {
                *hottest = (*hottest).max(Some((mc + 50) / 100));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(root: &Path, n: usize, name: &str, value: &str) {
        let path = root.join(format!("thermal_zone{n}"));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("type"), name).unwrap();
        fs::write(path.join("temp"), value).unwrap();
    }

    #[test]
    fn hottest_valid_cpu_and_gpu_probes_are_selected_independently() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (n, (name, value)) in [
            ("cpu0-thermal", "35000"),
            ("cpu3-top-thermal", "36500"),
            ("cpu7-middle-thermal", "33800"),
            ("cpu4-bottom-thermal", "37400"),
            ("cpuss0-thermal", "36100"),
            ("gpuss-7-thermal", "31800"),
            ("cpu-1-1-1-thermal", "39350\n"),
            ("cpuss-0-1-thermal", "30900"),
            ("gpuss0-thermal", "35149"),
            ("gpuss1-thermal", "-274000"),
            ("cpuss2-thermal", "150001"),
            ("cpu1-thermal", "invalid"),
            ("gpuss-2-thermal", "0"),
            ("soc-thermal", "99000"),
            ("cpu-skin-thermal", "99000"),
            ("gpuss-regulator-thermal", "99000"),
            ("battery", "99000"),
        ]
        .into_iter()
        .enumerate()
        {
            zone(root, n, name, value);
        }
        let mut zones = Zones::default();
        let now = Instant::now();
        let both = zones.read(root, now, true, true);
        assert_eq!(zones.paths.len(), 13);
        assert_eq!(both.cpu_tenths_c, Some(394));
        assert_eq!(both.gpu_tenths_c, Some(351));
        assert_eq!(zones.read(root, now, true, false).gpu_tenths_c, None);
        assert_eq!(zones.read(root, now, false, true).cpu_tenths_c, None);
    }

    #[test]
    fn discovery_is_bounded_but_readings_do_not_survive_loss_or_reassignment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = Instant::now();
        let mut zones = Zones::default();
        zone(root, 0, "gpuss-0-thermal", "31800");
        zone(root, 1, "cpu-0-5-1-thermal", "33800");
        let sample = zones.read(root, now, true, true);
        assert_eq!(sample.cpu_tenths_c, Some(338));
        assert_eq!(sample.gpu_tenths_c, Some(318));
        zone(root, 0, "battery", "24000");
        fs::remove_file(root.join("thermal_zone1/temp")).unwrap();
        zone(root, 2, "cpuss-1-1-thermal", "42300");
        assert_eq!(
            zones.read(root, now + Duration::from_secs(2), true, true),
            ChipTemperatures::default()
        );
        let sample = zones.read(root, now + RESCAN, true, true);
        assert_eq!(sample.cpu_tenths_c, Some(423));
        assert_eq!(sample.gpu_tenths_c, None);
    }
}
