//! Whole-machine pressure, separate from per-scope accounting. Only sampled
//! while the switcher is active. The UI never enumerates processes or reads smaps.
use std::collections::HashMap;
use wdeck_protocol::{SystemMemory, TaskMemory};
use wdeck_ui::MemoryBar;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Default)]
pub(super) struct Memory {
    cards: HashMap<String, TaskMemory>,
}

impl Memory {
    pub fn update(&mut self, entries: Vec<TaskMemory>, system: Option<SystemMemory>) -> MemoryBar {
        self.cards = entries
            .into_iter()
            .map(|item| (item.task.clone(), item))
            .collect();
        system.and_then(bar).unwrap_or_default()
    }
    pub fn label(&self, id: &str) -> String {
        let Some(item) = self.cards.get(id) else {
            return String::new();
        };
        let label = match item.swapped {
            Some(s) if s >= MIB => format!("{} · 换出 {}", size(item.anonymous), size(s)),
            _ => size(item.anonymous),
        };
        if item.estimated {
            format!("约 {label}")
        } else {
            label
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

fn bar(data: SystemMemory) -> Option<MemoryBar> {
    let SystemMemory {
        anonymous: anon,
        other,
        compressed: zram,
        available,
    } = data;
    let compressed = zram.unwrap_or(0);
    let total = anon
        .checked_add(compressed)?
        .checked_add(other)?
        .checked_add(available)?;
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
    #[test]
    fn shares_use_the_same_machine_snapshot() {
        let value = bar(SystemMemory {
            anonymous: 2 * GIB,
            other: GIB,
            compressed: Some(GIB),
            available: 4 * GIB,
        })
        .unwrap();
        assert_eq!(value.compressed, "1.0 GiB");
        assert_eq!(value.app_share, 0.25);
        assert_eq!(value.other_share, 0.125);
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
        assert_eq!(m.label("files"), "210 MiB · 换出 1.0 GiB");
        m.cards.get_mut("files").unwrap().estimated = true;
        assert!(m.label("files").starts_with("约 "));
        m.update(vec![], None);
        assert!(m.label("files").is_empty());
    }
}
