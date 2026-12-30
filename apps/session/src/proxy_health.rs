//! A failure episode belongs to a configured route, not to one socket attempt.
use super::*;
use crate::warnings::{ProxyAction, ProxyWarning};
use std::{
    io,
    net::{IpAddr, SocketAddr, TcpStream},
    process::{Command as Process, Stdio},
    sync::Arc,
};
use wdeck_proxy::{
    network::{self, Primary},
    Endpoint, ResolveError, Target,
};

const STABLE: Duration = Duration::from_secs(3);
const CONFIRM: Duration = Duration::from_secs(10);
const PERIOD: Duration = Duration::from_secs(300);

#[derive(Clone, PartialEq, Eq)]
struct Key {
    network: String,
    profile: String,
    target: Target,
}
#[derive(Clone, PartialEq, Eq)]
struct Destination {
    key: Key,
    name: String,
    address: String,
    index: u32,
    link: Link,
}
#[derive(Clone, Default, PartialEq, Eq)]
struct Link {
    owner: String,
    active: String,
    ips: Vec<std::net::Ipv4Addr>,
    gateway: Option<std::net::Ipv4Addr>,
}
enum Outcome {
    Unknown,
    Direct,
    Current(Destination),
    Tested(Destination, Option<String>),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Refresh,
    Wake,
    Check,
    Manual,
}

struct Attempt {
    epoch: u64,
    revision: u64,
    stop: Arc<AtomicBool>,
    reply: Receiver<Outcome>,
}
impl Drop for Attempt {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release)
    }
}

#[derive(Default)]
pub(super) struct State {
    initialized: bool,
    refresh_pending: bool,
    accepted_epoch: Option<u64>,
    wake_due: bool,
    last_feedback: Option<Instant>,
    sleeping: bool,
    revision: u64,
    next: Option<(Instant, Trigger)>,
    flight: Option<Attempt>,
    target: Option<Destination>,
    failure: Option<Instant>,
    retry_at: Option<Instant>,
    confirmed: Option<ProxyWarning>,
    notice: Option<(String, u64)>,
    ticket: u64,
    uncertain: u8,
}

impl State {
    fn schedule(&mut self, now: Instant, trigger: Trigger) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(job) = &self.flight {
            job.stop.store(true, Ordering::Release)
        }
        self.uncertain = 0;
        self.next = Some((now, trigger));
    }
    fn suspend(&mut self, sleeping: bool, now: Instant) {
        if self.sleeping == sleeping {
            return;
        }
        self.sleeping = sleeping;
        self.wake_due = !sleeping;
        self.schedule(now + STABLE, Trigger::Wake);
        if sleeping {
            self.next = None
        }
    }
    fn reset(&mut self) {
        self.failure = None;
        self.retry_at = None;
        self.confirmed = None;
        self.next = None;
        self.last_feedback = None;
        self.uncertain = 0;
    }
    fn accept(&mut self, outcome: Outcome, now: Instant) {
        self.next = None;
        self.refresh_pending = false;
        if !matches!(outcome, Outcome::Unknown) {
            self.wake_due = false;
        }
        match outcome {
            Outcome::Unknown => {
                if let Some(w) = self.confirmed.as_mut() {
                    w.checking = false
                }
                self.uncertain = self.uncertain.saturating_add(1);
                self.next = match self.uncertain {
                    1..=3 => Some((now + CONFIRM, Trigger::Check)),
                    _ if self.failure.is_some() => Some((now + PERIOD, Trigger::Check)),
                    _ => None,
                };
            }
            Outcome::Direct => {
                self.reset();
                self.target = None;
            }
            Outcome::Current(d) => {
                self.uncertain = 0;
                if let Some(w) = self.confirmed.as_mut() {
                    w.name = d.name.clone();
                    w.checking = false
                }
                self.target = Some(d);
                self.next = self.failure.map(|since| {
                    (
                        if self.confirmed.is_some() {
                            self.retry_at.unwrap_or(now + PERIOD)
                        } else {
                            since + CONFIRM
                        },
                        Trigger::Check,
                    )
                })
            }
            Outcome::Tested(d, problem) => {
                self.uncertain = 0;
                let old = self.target.replace(d.clone());
                let moved = old.as_ref().is_some_and(|v| v.address != d.address);
                let same_mac_failure = self.confirmed.is_some()
                    && matches!(d.key.target.host(), wdeck_proxy::Host::Mac(_));
                if old.as_ref().is_some_and(|v| v.key != d.key) || moved && !same_mac_failure {
                    self.reset()
                }
                let Some(reason) = problem else {
                    self.reset();
                    return;
                };
                let since = *self.failure.get_or_insert(now);
                if now < since + CONFIRM {
                    self.next = Some((since + CONFIRM, Trigger::Check));
                    return;
                }
                if self.confirmed.as_ref().is_none_or(|w| {
                    w.checking
                        || w.endpoint != d.address
                        || w.reason != reason
                        || old
                            .as_ref()
                            .is_some_and(|v| v.link != d.link || v.index != d.index)
                }) {
                    self.ticket = self.ticket.wrapping_add(1);
                }
                self.confirmed = Some(ProxyWarning {
                    generation: self.ticket,
                    name: d.name,
                    endpoint: d.address,
                    reason,
                    checked_at: clock(),
                    checking: false,
                    actions: vec![ProxyAction::Retry, ProxyAction::OpenSettings],
                });
                self.retry_at = Some(now + PERIOD);
                self.next = Some((now + PERIOD, Trigger::Check));
            }
        }
    }
    fn start(&mut self, now: Instant, epoch: u64) -> bool {
        let Some((due, trigger)) = self.next else {
            return false;
        };
        if self.sleeping || now < due || self.flight.is_some() {
            return false;
        }
        self.next = None;
        let (tx, reply) = bounded(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let previous = self.target.clone();
        let check = match self.failure {
            Some(since) if self.confirmed.is_none() => now >= since + CONFIRM,
            _ => self.wake_due || trigger != Trigger::Refresh,
        };
        let manual = trigger == Trigger::Manual;
        if thread::Builder::new()
            .name("proxy-check".into())
            .spawn(move || {
                let result = inspect(previous.as_ref(), check, &cancel).unwrap_or(Outcome::Unknown);
                let _ = tx.send(result);
            })
            .is_err()
        {
            self.accept(Outcome::Unknown, now);
            return false;
        }
        self.flight = Some(Attempt {
            epoch,
            revision: self.revision,
            stop,
            reply,
        });
        if manual {
            if let Some(w) = self.confirmed.as_mut() {
                self.ticket = self.ticket.wrapping_add(1);
                w.generation = self.ticket;
                w.checking = true
            }
        }
        manual
    }
}

#[cfg(test)]
mod tests;

fn inspect(
    previous: Option<&Destination>,
    check: bool,
    cancel: &AtomicBool,
) -> io::Result<Outcome> {
    let settings = wdeck_proxy::Settings::load()?;
    if !settings.is_per_network()
        || ![
            wdeck_proxy::Scope::Armada,
            wdeck_proxy::Scope::Wdeck,
            wdeck_proxy::Scope::Steam,
            wdeck_proxy::Scope::System,
        ]
        .into_iter()
        .any(|s| settings.enabled(s))
    {
        return Ok(Outcome::Direct);
    }
    let primary = network::read(None)?.primary;
    let n = match &primary {
        Primary::Offline => return Ok(Outcome::Direct),
        Primary::Unknown => return Ok(Outcome::Unknown),
        Primary::Known(n) => n,
    };
    let settings = wdeck_proxy::Settings::load()?;
    let Some(p) = settings.effective_profile(&primary)? else {
        return Ok(Outcome::Direct);
    };
    let endpoint = p.endpoint.resolve(n);
    if matches!(endpoint, Err(ResolveError::Unavailable)) {
        return Ok(Outcome::Unknown);
    }
    let key = Key {
        network: n.uuid.clone(),
        profile: p.id.clone(),
        target: p.endpoint.clone(),
    };
    let address = endpoint
        .as_ref()
        .map(|e| e.authority().to_owned())
        .unwrap_or_else(|_| p.endpoint.label());
    let link = Link {
        owner: n.owner.clone(),
        active: n.active.clone(),
        ips: n
            .local
            .as_ref()
            .map(|d| d.addresses.clone())
            .unwrap_or_default(),
        gateway: n.local.as_ref().and_then(|d| d.gateway),
    };
    let d = Destination {
        key,
        name: p.name.clone(),
        address,
        link,
        index: n.local.as_ref().map_or(0, |v| v.index),
    };
    if !check
        && previous.is_some_and(|old| {
            old.key == d.key
                && old.link == d.link
                && old.index == d.index
                && old.address == d.address
        })
    {
        return Ok(Outcome::Current(d));
    }
    let problem = match endpoint {
        Err(err) => Some(err.to_string()),
        Ok(ep) => match reachable(&ep, cancel)? {
            Some(true) => None,
            Some(false) => Some("无法连接代理服务器".to_owned()),
            None => return Ok(Outcome::Unknown),
        },
    };
    Ok(Outcome::Tested(d, problem))
}

// A hostname can block in NSS. Keep it in a bounded, cancellable process.
// Numeric endpoints never need a resolver or a subprocess.
fn addresses(host: &str, stop: &AtomicBool) -> io::Result<Vec<IpAddr>> {
    if let Ok(ip) = host.parse() {
        return Ok(vec![ip]);
    }
    let mut child = Process::new("/usr/bin/getent")
        .args(["--", "ahosts", host])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline && !stop.load(Ordering::Acquire) => {
                thread::sleep(Duration::from_millis(25))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(vec![]);
            }
        }
    }
    let output = child.wait_with_output()?;
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(ip) = line.split_whitespace().next().and_then(|s| s.parse().ok()) {
            if !out.contains(&ip) {
                out.push(ip)
            }
        }
    }
    Ok(out)
}
fn reachable(ep: &Endpoint, stop: &AtomicBool) -> io::Result<Option<bool>> {
    let ips = addresses(ep.host(), stop)?;
    if ips.is_empty() || ips.len() > 16 {
        return Ok(None);
    }
    let budget = Duration::from_secs(4) / ips.len() as u32;
    let mut definite = true;
    for ip in ips {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        match TcpStream::connect_timeout(
            &SocketAddr::new(ip, ep.port()),
            budget.min(Duration::from_secs(2)),
        ) {
            Ok(_) => return Ok(Some(true)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(_) => definite = false,
        }
    }
    Ok(definite.then_some(false))
}

impl State {
    fn current(&self, epoch: u64) -> bool {
        !self.sleeping && !self.refresh_pending && self.accepted_epoch == Some(epoch)
    }
    pub(super) fn network_change(&mut self) {
        let now = Instant::now();
        self.refresh_pending = true;
        self.schedule(now + STABLE, Trigger::Refresh)
    }
    pub(super) fn edited(&mut self) {
        self.refresh_pending = true;
        self.schedule(Instant::now(), Trigger::Refresh)
    }
    pub(super) fn decorate(&self, mut page: Page) -> Page {
        if page.id == "proxy" && page.fields.iter().any(|f| f.key == "current") {
            if let Some(w) = &self.confirmed {
                let label = if w.checking {
                    "正在检测…"
                } else {
                    "立即重试"
                };
                page.push(
                    Field::new(format!("health.retry.{}", w.generation), label)
                        .section("代理异常")
                        .note(format!(
                            "{} · {} · {} · {}",
                            w.name, w.endpoint, w.reason, w.checked_at
                        ))
                        .action()
                        .off(w.checking),
                );
            }
        }
        page
    }
}

impl Core {
    pub(crate) fn proxy_evidence(&mut self, endpoint: &str, connected: bool) -> Result<()> {
        let now = Instant::now();
        let health = &mut self.health;
        if !health.current(self.services.networks.epoch.load(Ordering::Acquire))
            || !health
                .target
                .as_ref()
                .is_some_and(|d| d.address == endpoint)
        {
            return Ok(());
        }
        if connected {
            if health.failure.is_some() || health.flight.is_some() {
                health.schedule(now, Trigger::Check);
                health.reset();
                self.publish_health()?;
            }
        } else if health.flight.is_none()
            && health
                .last_feedback
                .is_none_or(|t| now.saturating_duration_since(t) >= CONFIRM)
            && (health.failure.is_none() || health.confirmed.is_some())
        {
            health.last_feedback = Some(now);
            health.schedule(now, Trigger::Check);
        }
        Ok(())
    }

    pub(super) fn proxy_retry(&mut self, generation: u64) -> Result<()> {
        if self
            .health
            .confirmed
            .as_ref()
            .is_some_and(|w| w.generation == generation && !w.checking)
            && !self.health.sleeping
            && !self.health.refresh_pending
            && self.health.flight.is_none()
        {
            self.health.schedule(Instant::now(), Trigger::Manual);
            self.proxy_health_tick()?;
        }
        Ok(())
    }
    pub(super) fn proxy_warning_action(
        &mut self,
        generation: u64,
        action: ProxyAction,
        revision: u64,
    ) -> Result<()> {
        if !self
            .health
            .current(self.services.networks.epoch.load(Ordering::Acquire))
            || !self
                .health
                .confirmed
                .as_ref()
                .is_some_and(|w| w.generation == generation && w.actions.contains(&action))
        {
            return Ok(());
        }
        match action {
            ProxyAction::Retry => self.proxy_retry(generation),
            ProxyAction::OpenSettings => self.warning_proxy_settings(revision),
        }
    }
    fn publish_health(&mut self) -> Result<()> {
        let warning = self.health.confirmed.clone();
        if warning.is_some() && self.health.notice.is_none() {
            let toast = self
                .notices
                .push_local("代理连接异常", "请在全局警告中查看详情");
            self.health.notice = Some((toast.id.clone(), toast.generation));
            self.toast(toast);
            self.update_notices()?;
        } else if warning.is_none() {
            if let Some((id, generation)) = self.health.notice.take() {
                if self
                    .overlays
                    .live()
                    .is_some_and(|t| t.id == id && t.generation == generation)
                {
                    self.hide_toast()?
                }
                if self.notices.withdraw_local(&id, generation) {
                    self.update_notices()?
                }
            }
        }
        self.set_proxy_warning(warning)?;
        if self.proxy_overview_visible() {
            self.render_page(pages::SETTINGS)?;
        }
        Ok(())
    }
    pub(super) fn proxy_health_tick(&mut self) -> Result<()> {
        if !self.managed {
            return Ok(());
        }
        let now = Instant::now();
        if !self.health.initialized {
            self.health.initialized = true;
            self.health.network_change()
        }
        self.health.suspend(
            self.control.idle.sleep_in_progress(now) || !self.monitor.seat.accepts_input(),
            now,
        );
        let epoch = self.services.networks.epoch.load(Ordering::Acquire);
        if let Some(job) = &self.health.flight {
            let answer = match job.reply.try_recv() {
                Ok(v) => Some(v),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
                Err(_) => Some(Outcome::Unknown),
            };
            if let Some(outcome) = answer {
                let accept = job.epoch == epoch && job.revision == self.health.revision;
                self.health.flight = None;
                if accept {
                    let before = self.health.confirmed.clone();
                    self.health.accepted_epoch =
                        (!matches!(outcome, Outcome::Unknown)).then_some(epoch);
                    self.health.accept(outcome, now);
                    let watch = self.health.target.as_ref().and_then(|d| {
                        let wdeck_proxy::Host::Mac(mac) = d.key.target.host() else {
                            return None;
                        };
                        let ip = d
                            .address
                            .parse::<SocketAddr>()
                            .ok()
                            .and_then(|a| match a.ip() {
                                IpAddr::V4(ip) => Some(ip),
                                _ => None,
                            });
                        Some((mac, d.index, ip))
                    });
                    self.watch_proxy_target(
                        watch
                            .as_ref()
                            .map(|(mac, index, ip)| (mac.as_str(), *index, *ip)),
                    );
                    if before != self.health.confirmed {
                        self.publish_health()?
                    }
                }
            }
        }
        if self.health.start(now, epoch) {
            self.publish_health()?
        }
        Ok(())
    }
}
