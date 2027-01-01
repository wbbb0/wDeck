//! Firefox is authoritative. A wire id is local to an authorized profile and
//! may be reused. Only wDeck ids and verified capabilities reach the UI.
use super::{
    model::{Task, TaskState},
    now_ns, SECOND,
};
use anyhow::{ensure, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(serde::Serialize, Deserialize, Clone, Copy, Eq, Hash, PartialEq, Debug)]
pub(super) struct Key {
    pub id: u64,
    pub started: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Item {
    pub id: u64,
    pub started: u64,
    pub name: String,
    pub received: u64,
    pub total: Option<u64>,
    pub state: String,
    pub resumable: bool,
    pub exists: bool,
    pub private: bool,
}

impl Item {
    pub fn validate(&self) -> Result<(Key, TaskState)> {
        let i = self;
        ensure!(
            !i.private
                && i.id < 1 << 53
                && (1..1 << 53).contains(&i.started)
                && !i.name.is_empty()
                && i.name.len() <= 512
                && !i.name.contains(['/', '\\'])
                && !matches!(i.name.as_str(), "." | "..")
                && !i.name.chars().any(char::is_control)
        );
        let key = Key {
            id: i.id,
            started: i.started,
        };
        use TaskState::*;
        let state = match i.state.as_str() {
            "active" => Running,
            "paused" => Paused,
            "complete" => Completed,
            "interrupted" => Interrupted,
            "cancelled" => Cancelled,
            _ => anyhow::bail!("unknown download state"),
        };
        Ok((key, state))
    }
}
#[derive(Default)]
pub(super) struct Snapshot {
    pub seq: u64,
    pub scanning: bool,
    pub settled: bool,
    pub overflow: bool,
    pub seen: HashSet<Key>,
    pub batch: Vec<Item>,
}
#[derive(Default)]
pub(super) struct List {
    pub rows: Vec<Task>,
    keys: HashMap<Uuid, (Uuid, Key)>,
    samples: HashMap<Uuid, (u64, u64)>,
    next_expiry: u64,
    pub overflow: bool,
    revision: u64,
}
impl List {
    // No periodic browser traffic for a stalled transfer. Retire its last estimate locally.
    pub fn expire_rates(&mut self, visible: bool, now: u64) -> bool {
        if self.samples.is_empty() || (visible && now < self.next_expiry) {
            return false;
        }
        self.next_expiry = u64::MAX;
        self.samples.retain(|_, (at, _)| {
            let until = at.saturating_add(2 * SECOND);
            if visible && now < until {
                self.next_expiry = self.next_expiry.min(until);
                true
            } else {
                false
            }
        });
        let mut changed = false;
        for t in &mut self.rows {
            if t.speed != 0 && !self.samples.contains_key(&t.id) {
                t.speed = 0;
                changed = true;
            }
        }
        changed
    }
    pub fn key(&self, id: Uuid) -> Option<(Uuid, Key)> {
        self.keys.get(&id).copied()
    }
    pub fn row(&self, id: Uuid) -> Option<&Task> {
        self.rows.iter().find(|t| t.id == id)
    }
    fn remove(&mut self, id: Uuid) {
        self.keys.remove(&id);
        self.samples.remove(&id);
        self.rows.retain(|r| r.id != id)
    }
    pub fn forget(&mut self, id: Uuid) {
        self.remove(id)
    }
    pub fn clear_profile(&mut self, profile: Uuid) {
        self.retain_profile(profile, |_| false);
    }
    pub fn retain_profile(&mut self, profile: Uuid, keep: impl Fn(Key) -> bool) {
        self.keys.retain(|_, (p, k)| *p != profile || keep(*k));
        self.rows.retain(|r| self.keys.contains_key(&r.id));
        self.samples.retain(|k, _| self.keys.contains_key(k));
    }
    pub fn offline(&mut self, profile: Uuid) {
        for t in self
            .rows
            .iter_mut()
            .filter(|t| self.keys[&t.id].0 == profile)
        {
            t.offline = true;
            t.pending = false;
            t.pause = false;
            t.resume = false;
            t.cancel = false;
            t.locate = false;
            t.speed = 0;
            self.samples.remove(&t.id);
            self.revision += 1;
            t.revision = self.revision;
        }
    }
    pub fn erase(&mut self, profile: Uuid, key: Key) {
        if let Some(id) = self.find(profile, key) {
            self.remove(id);
        }
    }
    fn find(&self, profile: Uuid, key: Key) -> Option<Uuid> {
        self.keys
            .iter()
            .find_map(|(&id, &k)| (k == (profile, key)).then_some(id))
    }
    pub fn record(&mut self, p: Uuid, generation: u64, i: Item) -> Result<Key> {
        use TaskState::*;
        let (key, state) = i.validate()?;
        if let Some(old) = self.keys.iter().find_map(|(&id, &(profile, k))| {
            (p == profile && k.id == i.id && k != key).then_some(id)
        }) {
            self.remove(old);
        }
        let done = matches!(state, Completed | Cancelled);
        let previous = self.find(p, key);
        let id = previous.unwrap_or_else(Uuid::new_v4);
        if done
            && self
                .rows
                .iter()
                .filter(|t| t.id != id && matches!(t.state, Completed | Cancelled))
                .count()
                >= 200
        {
            if let Some(old) = self
                .rows
                .iter()
                .rev()
                .find(|t| t.id != id && matches!(t.state, Completed | Cancelled))
                .map(|t| t.id)
            {
                self.remove(old);
            }
        }
        if !done
            && previous.is_none()
            && self
                .rows
                .iter()
                .filter(|t| !matches!(t.state, Completed | Cancelled))
                .count()
                >= 64
        {
            self.overflow = true;
            // A disconnected profile cannot pin all active slots indefinitely.
            if let Some(old) = self
                .rows
                .iter()
                .rev()
                .find(|t| t.offline && !matches!(t.state, Completed | Cancelled))
                .map(|t| t.id)
            {
                self.remove(old);
            } else {
                return Ok(key);
            }
        }
        if previous.is_none() {
            self.rows.insert(
                0,
                Task {
                    id,
                    ..Default::default()
                },
            );
            self.keys.insert(id, (p, key));
        }
        let t = self.rows.iter_mut().find(|t| t.id == id).unwrap();
        if t.state == Completed && state != Completed {
            return Ok(key);
        }
        let now = now_ns();
        let mut speed = 0;
        if state == Running && i.received > 0 {
            self.next_expiry = self.next_expiry.min(now.saturating_add(2 * SECOND));
            if let Some((at, start)) = self.samples.insert(id, (now, i.received)) {
                let elapsed = now.saturating_sub(at);
                if (250_000_000..=4 * SECOND).contains(&elapsed) && i.received >= start {
                    speed =
                        ((i.received - start) as u128 * SECOND as u128 / elapsed as u128) as u64;
                }
            }
        } else {
            self.samples.remove(&id);
        }
        let resume = matches!(state, Paused | Interrupted) && i.resumable;
        let exists = i.exists && state == Completed;
        if previous.is_none()
            || t.offline
            || generation != t.generation
            || t.name != i.name
            || state != t.state
            || exists != t.exists
            || t.resume != resume
        {
            self.revision += 1;
            t.revision = self.revision;
            t.error = None;
        }
        t.generation = generation;
        t.name = i.name;
        t.state = state;
        t.offline = false;
        t.received = i.received;
        t.total = i.total.filter(|n| *n >= i.received);
        t.speed = speed;
        t.pause = state == Running;
        t.resume = resume;
        t.cancel = matches!(state, Running | Paused);
        t.locate = exists;
        t.exists = exists;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(id: u64, state: &str) -> Item {
        Item {
            id,
            started: id + 1,
            name: "file.zip".into(),
            received: 5,
            total: None,
            state: state.to_owned(),
            resumable: true,
            exists: true,
            private: false,
        }
    }
    #[test]
    fn stale_rate_expires_and_unsubscribe_clears_sample() {
        let mut l = List::default();
        let p = Uuid::new_v4();
        l.record(p, 1, item(1, "active")).unwrap();
        let id = l.rows[0].id;
        let at = l.samples[&id].0;
        l.rows[0].speed = 50;
        assert!(!l.expire_rates(true, at + SECOND));
        assert!(l.expire_rates(true, at + 2 * SECOND));
        assert_eq!(l.rows[0].speed, 0);
        l.record(p, 1, item(1, "active")).unwrap();
        l.rows[0].speed = 100;
        assert!(l.expire_rates(false, at));
        assert!(l.samples.is_empty());
    }
    #[test]
    fn scoped_ids_and_terminal_snapshots() {
        let mut l = List::default();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        l.record(a, 1, item(4, "active")).unwrap();
        let first = l.rows[0].id;
        l.record(b, 2, item(4, "active")).unwrap();
        assert_ne!(first, l.rows[0].id);
        l.offline(a);
        assert!(l.rows[1].offline && !l.rows[0].offline);
        l.record(a, 3, item(4, "complete")).unwrap();
        assert_eq!(l.rows[1].id, first);
        l.record(a, 3, item(4, "active")).unwrap();
        assert_eq!(l.rows[1].state, TaskState::Completed);
        l.record(
            a,
            3,
            Item {
                started: 88,
                ..item(4, "active")
            },
        )
        .unwrap();
        assert!(l.row(first).is_none());
        assert!(l
            .record(
                a,
                3,
                Item {
                    private: true,
                    ..item(9, "active")
                }
            )
            .is_err());
        assert!(l
            .record(
                a,
                3,
                Item {
                    name: "/tmp/secret".into(),
                    ..item(9, "active")
                }
            )
            .is_err());
    }
    #[test]
    fn memory_is_bounded_and_overflow_visible() {
        let mut l = List::default();
        let p = Uuid::new_v4();
        for id in 0..66 {
            l.record(p, 1, item(id, "active")).unwrap();
        }
        assert!(l.overflow);
        assert_eq!(l.rows.len(), 64);
        l.offline(p);
        l.record(Uuid::new_v4(), 2, item(77, "active")).unwrap();
        assert_eq!(l.rows.iter().filter(|t| !t.offline).count(), 1);
        for id in 100..401 {
            l.record(p, 1, item(id, "complete")).unwrap();
        }
        assert_eq!(l.rows.len(), 264);
        assert_eq!(l.keys.len(), 264);
    }
}
