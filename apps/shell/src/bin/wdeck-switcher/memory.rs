//! Whole-machine pressure, separate from per-scope accounting. Only sampled
//! while the switcher is active. The UI never enumerates processes or reads smaps.
use std::collections::HashMap;
use wdeck_protocol::{Card, SystemMemory, TaskMemory};
use wdeck_ui::MemoryBar;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Default)]
pub(super) struct Memory {
    generation: Option<u64>,
    cards: HashMap<String, TaskMemory>,
}

impl Memory {
    pub fn stale(&self, generation: u64) -> bool {
        self.generation.is_some_and(|old| old != generation)
    }

    pub fn reconcile(&mut self, previous: &[Card], current: &[Card]) {
        self.cards.retain(|id, _| {
            let old = previous.iter().find(|card| card.id == *id);
            let new = current.iter().find(|card| card.id == *id);
            matches!((old, new), (Some(a), Some(b)) if super::run_id(a) == super::run_id(b))
        });
    }

    pub fn update(
        &mut self,
        generation: u64,
        entries: Vec<TaskMemory>,
        system: Option<SystemMemory>,
    ) -> MemoryBar {
        self.generation = Some(generation);
        self.cards = entries
            .into_iter()
            .map(|item| (item.task.clone(), item))
            .collect();
        system.and_then(bar).unwrap_or_default()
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
    fn readings_follow_ids_across_reorders_but_never_a_new_run_or_resurrected_card() {
        let mut m = Memory::default();
        let card = |id: &str, run: &str| Card {
            id: id.into(),
            pause_run: Some(run.into()),
            ..Default::default()
        };
        let tasks = [card("a", "old"), card("b", "unchanged")];
        let entries = tasks
            .iter()
            .enumerate()
            .map(|(i, c)| TaskMemory {
                task: c.id.clone(),
                anonymous: (i as u64 + 1) * MIB,
                swapped: None,
                estimated: false,
            })
            .collect();
        let bar = m.update(5, entries, None);
        assert!(bar.available.is_empty() && !m.stale(5) && m.stale(6));
        let reordered = [tasks[1].clone(), tasks[0].clone()];
        m.reconcile(&tasks, &reordered);
        assert_eq!(m.label("a").0, "1 MiB");
        assert_eq!(m.label("b").0, "2 MiB");
        let replacement = [card("a", "new")];
        m.reconcile(&reordered, &replacement);
        m.reconcile(&replacement, &tasks);
        assert_eq!(m.label("a"), Default::default());
        assert_eq!(m.label("b"), Default::default());
    }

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
        m.update(1, vec![], None);
        assert_eq!(m.label("files"), Default::default());
    }
}
