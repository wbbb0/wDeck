//! One waiting record per download. Only granted hops create workers. The
//! caller that coordinates the file never holds a worker/connection slot.
use crate::{driver::Stop, Error};
use std::{
    collections::VecDeque,
    sync::{Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connections: usize,
    pub per_origin: usize,
    pub bytes_per_second: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 12,
            per_origin: crate::MAX_WORKERS,
            bytes_per_second: None,
        }
    }
}

pub fn configure(limits: Limits) -> Result<(), Error> {
    let maximum = Limits::default();
    if !(1..=maximum.connections).contains(&limits.connections)
        || !(1..=maximum.per_origin).contains(&limits.per_origin)
        || limits.bytes_per_second == Some(0)
    {
        return Err(Error::InvalidRequest);
    }
    let mut pool = POOL.lock().unwrap();
    if limits.bytes_per_second != pool.limits.bytes_per_second {
        pool.rate = Rate::default();
    }
    pool.limits = limits;
    wake();
    Ok(())
}

const POLL: Duration = Duration::from_millis(50);
static POOL: LazyLock<Mutex<Pool>> = LazyLock::new(Mutex::default);
static EVENT: Condvar = Condvar::new();

pub(super) fn wake() {
    EVENT.notify_all();
}
pub(super) fn wait() {
    drop(EVENT.wait_timeout(POOL.lock().unwrap(), POLL).unwrap());
}

#[derive(Default)]
struct Pool {
    limits: Limits,
    users: VecDeque<User>,
    active: Vec<(u64, String)>,
    throttled: VecDeque<(String, Instant, u16)>,
    rate: Rate,
    next: u64,
}

struct User {
    id: u64,
    file: (u64, u64),
    waiting: Option<String>,
}

impl Pool {
    fn next_user(&self) -> Option<u64> {
        self.users
            .iter()
            .filter(|u| {
                u.waiting.as_ref().is_some_and(|origin| {
                    self.active
                        .iter()
                        .filter(|(_, host)| host == origin)
                        .count()
                        < self.limits.per_origin
                })
            })
            .min_by_key(|u| self.active.iter().filter(|(id, _)| *id == u.id).count())
            .map(|u| u.id)
    }
}

pub(super) struct Ticket(u64);

impl Ticket {
    pub fn register(file: (u64, u64)) -> Result<Self, Error> {
        let mut pool = POOL.lock().unwrap();
        if pool.users.len() >= 16 || pool.users.iter().any(|u| u.file == file) {
            return Err(Error::Busy);
        }
        pool.next += 1;
        let id = pool.next;
        pool.users.push_back(User {
            id,
            file,
            waiting: None,
        });
        Ok(Self(id))
    }

    /// Advertise demand only while ready to accept a slot. Disk sync,
    /// callbacks and error handling must never leave phantom demand.
    pub fn acquire(&self, origin: String) -> Result<Option<Slot>, Error> {
        let mut pool = POOL.lock().unwrap();
        let mut waited = false;
        loop {
            let index = pool.users.iter().position(|u| u.id == self.0).unwrap();
            let now = Instant::now();
            pool.throttled.retain(|(_, until, _)| *until > now);
            if let Some((_, until, status)) =
                pool.throttled.iter().find(|(host, _, _)| host == &origin)
            {
                let error = Error::Http {
                    status: *status,
                    retry_after: Some(*until - now),
                };
                pool.users[index].waiting = None;
                wake();
                return Err(error);
            }
            pool.users[index].waiting = Some(origin.clone());
            if pool.active.len() < pool.limits.connections && pool.next_user() == Some(self.0) {
                let mut user = pool.users.remove(index).unwrap();
                pool.active.push((user.id, user.waiting.take().unwrap()));
                pool.users.push_back(user);
                let concurrent = pool.active.iter().filter(|(id, _)| *id == self.0).count();
                return Ok(Some(Slot {
                    id: self.0,
                    origin,
                    concurrent,
                }));
            }
            if waited {
                pool.users[index].waiting = None;
                return Ok(None);
            }
            pool = EVENT.wait_timeout(pool, POLL).unwrap().0;
            waited = true;
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        POOL.lock().unwrap().users.retain(|u| u.id != self.0);
        wake();
    }
}

pub(super) struct Slot {
    id: u64,
    origin: String,
    pub concurrent: usize,
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut pool = POOL.lock().unwrap();
        let i = pool
            .active
            .iter()
            .position(|(id, host)| *id == self.id && *host == self.origin)
            .unwrap();
        pool.active.swap_remove(i);
        wake();
    }
}

pub(super) fn backoff(origin: String, status: u16, delay: Duration) {
    let mut pool = POOL.lock().unwrap();
    let until = Instant::now() + delay;
    if let Some(entry) = pool
        .throttled
        .iter_mut()
        .find(|(host, _, _)| *host == origin)
    {
        entry.1 = entry.1.max(until);
    } else {
        if pool.throttled.len() == 128 {
            pool.throttled.pop_front();
        }
        pool.throttled.push_back((origin, until, status));
    }
    wake();
}

#[derive(Default)]
struct Rate {
    updated: Option<Instant>,
    credit: f64,
    waiters: VecDeque<u64>,
}

/// Round-robin byte grants, with at most 50ms of credit (one byte minimum).
/// Each active worker may have only one outstanding reservation.
pub(super) fn charge(len: usize, stop: &Stop<'_>) -> Result<(), Error> {
    let mut pool = POOL.lock().unwrap();
    let Some(_) = pool.limits.bytes_per_second else {
        return stop.check();
    };
    pool.next += 1;
    let id = pool.next;
    let mut left = len as f64;
    while let Some(limit) = pool.limits.bytes_per_second {
        if let Err(error) = stop.check() {
            pool.rate.waiters.retain(|n| *n != id);
            wake();
            return Err(error);
        }
        let rate = &mut pool.rate;
        if !rate.waiters.contains(&id) {
            rate.waiters.push_back(id);
        }
        let mut pause = POLL;
        if rate.waiters.front() == Some(&id) {
            let speed = limit as f64;
            let cap = (0.05 * speed).clamp(1., 16_384.);
            let now = Instant::now();
            let elapsed = now - rate.updated.replace(now).unwrap_or(now);
            rate.credit = (rate.credit + elapsed.as_secs_f64() * speed).min(cap);
            let chunk = left.min(cap);
            if rate.credit >= chunk {
                rate.credit -= chunk;
                left -= chunk;
                rate.waiters.pop_front();
                wake();
                if left == 0. {
                    break;
                }
                continue;
            }
            pause = POLL.min(Duration::from_secs_f64((chunk - rate.credit) / speed));
        }
        pool = EVENT.wait_timeout(pool, pause).unwrap().0;
    }
    stop.check()
}
