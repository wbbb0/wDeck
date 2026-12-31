//! Whole-machine pressure, separate from per-scope accounting. Only sampled
//! while the switcher is active. The UI never enumerates processes or reads smaps.
use std::{collections::HashMap, fs};
use wdeck_protocol::TaskMemory;
use wdeck_ui::MemoryBar;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Default)]
pub(super) struct Memory {
    cards: HashMap<String, TaskMemory>,
}

impl Memory {
    pub fn update(&mut self, entries: Vec<TaskMemory>) -> MemoryBar {
        self.cards = entries
            .into_iter()
            .map(|item| (item.task.clone(), item))
            .collect();
        fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|buf| bar(&buf, zram()))
            .unwrap_or_default()
    }
    // Offer the shorter alternative only when a swap reading is present.
    pub fn label(&self, id: &str) -> (String, String) {
        let Some(item) = self.cards.get(id) else {
            return Default::default();
        };
        let mut label = size(item.anonymous);
        if item.estimated {
            label.insert_str(0, "约 ");
        }
        match item.swapped {
            Some(s) if s >= MIB => (format!("{label} · 换出 {}", size(s)), label),
            _ => (label, String::new()),
        }
    }
}

fn size(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes == 0 {
        "0".into()
    } else if bytes < MIB {
        "<1 MiB".into()
    } else {
        format!("{} MiB", bytes / MIB)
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
fn bar(info: &str, zram: Option<u64>) -> Option<MemoryBar> {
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
    let fraction = |n| n as f32 / total as f32;
    Some(MemoryBar {
        apps: size(anon).into(),
        other: size(other).into(),
        compressed: zram.map(size).unwrap_or_default().into(),
        available: size(available).into(),
        app_share: fraction(anon),
        other_share: fraction(other),
        compressed_share: fraction(compressed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const NORMAL: &str = "MemTotal: 8388608 kB\nMemAvailable: 4194304 kB\nAnonPages: 2097152 kB\n";
    #[test]
    fn ram_excludes_logical_swap_and_compression_has_no_double_charge() {
        let physical = physical("5368709120 800000000 1073741824 1 2 3");
        let value = bar(NORMAL, physical).unwrap();
        assert_eq!(value.compressed, "1.0 GiB");
        assert_eq!(value.app_share, 0.25);
        assert_eq!(value.other_share, 0.125);
        assert_eq!(value.compressed_share, 0.125);
        let value = bar(NORMAL, None).unwrap();
        assert!(value.compressed.is_empty());
        assert_eq!(value.other_share, 0.25);
        assert!(bar("", None).is_none());
        assert!(bar(NORMAL, Some(5 * GIB)).is_none());
        assert!(bar("MemTotal: 0 kB\nMemAvailable: 0 kB\nAnonPages: 0 kB", None).is_none());
    }
    #[test]
    fn logical_swap_is_explicit_and_never_survives_a_missing_sample() {
        let mut m = Memory::default();
        m.cards.insert(
            "files".into(),
            TaskMemory {
                task: "files".into(),
                anonymous: 210 * MIB,
                swapped: Some(GIB),
                estimated: false,
            },
        );
        assert_eq!(
            m.label("files"),
            ("210 MiB · 换出 1.0 GiB".into(), "210 MiB".into())
        );
        m.cards.get_mut("files").unwrap().estimated = true;
        assert_eq!(
            m.label("files"),
            ("约 210 MiB · 换出 1.0 GiB".into(), "约 210 MiB".into())
        );
        m.cards.get_mut("files").unwrap().swapped = Some(0);
        assert_eq!(m.label("files"), ("约 210 MiB".into(), String::new()));
        m.update(vec![]);
        assert_eq!(m.label("files"), Default::default());
    }
}
