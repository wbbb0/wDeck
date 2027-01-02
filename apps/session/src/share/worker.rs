use super::authority::Authority;
use super::*;
use wdeck_device::links::{self, Hotspot, HotspotTarget, Link, Watch};
use wdeck_share::{
    inbox::{Inbox, UploadBudget},
    media::Media,
    Request, Scope, Zone,
};

pub(super) enum Action {
    Network(String),
    Cancel(String),
}

pub(super) struct Session {
    pub id: u64,
    pub paths: Paths,
    pub library: wdeck_storage::media::Library,
    pub selection: Option<(Arc<Vec<Entry>>, GallerySelection)>,
    pub gate: Arc<Gate>,
    pub rx: Receiver<Action>,
}
pub(super) struct Finished(pub(super) Arc<Gate>);
impl Drop for Finished {
    fn drop(&mut self) {
        self.0.stop(false);
        let gate = self.0.clone();
        let _ = self.0.send.send(Box::new(move |core| {
            core.share.workers -= 1;
            if core
                .share
                .current
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.gate, &gate))
            {
                core.end_share(false)
            }
        }));
    }
}

struct Running {
    scope: Arc<Scope>,
    server: Arc<Server>,
    watch: Option<Watch>,
    media: Arc<Media>,
    saves: Option<Arc<wdeck_share::saves::Saves>>,
    inbox: Option<Arc<Inbox>>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.server.close()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Network {
    Lan(Link),
    Ap(HotspotTarget),
}
impl Network {
    fn label(&self) -> String {
        match self {
            Self::Lan(l) => l.label(),
            Self::Ap(t) => format!(
                "临时热点 · {}{}",
                t.interface,
                if t.connected {
                    "（断开当前无线）"
                } else {
                    ""
                }
            ),
        }
    }

    fn choose(
        options: &[Self],
        requested: Option<&Self>,
        initial: bool,
        gallery: bool,
    ) -> Option<usize> {
        if initial {
            let mut lan = options
                .iter()
                .enumerate()
                .filter(|(_, n)| matches!(n, Self::Lan(_)));
            let first = lan.next()?.0;
            return (gallery || lan.next().is_none()).then_some(first);
        }
        let requested = requested?;
        options.iter().position(|n| n == requested)
    }
}

// A hotspot already owns a monitor for AP mode. The ordinary LAN monitor
// would require station mode on this same interface and reject the AP.
fn network_valid(watch: &mut Option<Watch>, ap: Option<&mut Hotspot>) -> bool {
    match (watch, ap) {
        (Some(w), None) => w.valid(),
        (None, Some(h)) => h.valid(),
        _ => false,
    }
}

impl Session {
    fn publish(&self, view: &ShareView) {
        let gate = self.gate.clone();
        let message = view.clone();
        let _ = self.gate.send.send(Box::new(move |c| {
            if let Some(s) = c
                .share
                .current
                .as_mut()
                .filter(|s| Arc::ptr_eq(&s.gate, &gate) && gate.open())
            {
                c.ui.emit(s.role, Event::Share(message));
            }
        }));
    }

    fn start_ap(&self, target: HotspotTarget) -> std::result::Result<Hotspot, String> {
        let (reply, rx) = bounded(1);
        let live = self.gate.live.clone();
        self.gate
            .send
            .send(Box::new(move |c| c.share_ap_start(target, live, reply)))
            .map_err(|_| "会话已关闭")?;
        rx.recv().map_err(|_| "热点未启动")?
    }

    fn release(&self, ap: Hotspot, restore: bool) {
        let (reply, rx) = bounded(1);
        if self
            .gate
            .send
            .send(Box::new(move |c| c.share_ap_stop(ap, restore, reply)))
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn listen(&self, link: &Link, mut ap: Option<&mut Hotspot>) -> wdeck_share::Result<Running> {
        let mut watch = if ap.is_none() {
            Some(Watch::start(link).map_err(|_| Failure::Expired)?)
        } else {
            None
        };
        let auth = Arc::new(Authority {
            gate: self.gate.clone(),
            generation: Arc::new(AtomicBool::new(true)),
        });
        let (scope, inbox, media, saves) = if let Some((items, selection)) = &self.selection {
            let mut exceptions: std::collections::HashSet<_> =
                selection.exceptions.iter().collect();
            if exceptions.len() != selection.exceptions.len() {
                return Err(Failure::Expired);
            }
            let chosen: Vec<_> = items
                .iter()
                .filter(|e| selection.all != exceptions.remove(&e.id))
                .cloned()
                .collect();
            if !exceptions.is_empty() || chosen.is_empty() {
                return Err(Failure::Expired);
            }
            let media = Arc::new(Media::selection(chosen, auth.clone())?);
            (
                Scope::selection(media.clone(), auth.clone()),
                None,
                media,
                None,
            )
        } else {
            let budget = Arc::new(UploadBudget::default());
            let home = &self.paths.home;
            let name = if enabled("WDECK_TRIAL") {
                "wDeck Inbox Trial"
            } else {
                "wDeck Inbox"
            };
            let inbox = Arc::new(
                Inbox::open(
                    home,
                    &self.paths.data,
                    &[home.join("Downloads").join(name), home.join(name)],
                    auth.clone(),
                )?
                .with_budget(budget.clone()),
            );
            let path = inbox.path().to_owned();
            auth.send(move |core| {
                if core
                    .workflow
                    .library_claims()
                    .iter()
                    .any(|p| wdeck_storage::lexical_overlap(&path, p))
                {
                    return Err(Failure::Expired);
                }
                core.share.inbox = Some(path);
                Ok(())
            })?;
            let media = Arc::new(Media::new(
                self.library.clone(),
                auth.clone(),
                budget.clone(),
            ));
            let saves = Arc::new(wdeck_share::saves::Saves::new(
                self.paths.saves.clone(),
                auth.clone(),
                budget.clone(),
            ));
            let services: Vec<(Zone, Arc<dyn Service>)> = vec![
                (Zone::Inbox, inbox.clone()),
                (Zone::Media, media.clone()),
                (
                    Zone::Games,
                    Arc::new(wdeck_share::games::Games::new(auth.clone())),
                ),
                (Zone::Saves, saves.clone()),
            ];
            (
                Scope::management(services, auth.clone()),
                Some(inbox),
                media,
                Some(saves),
            )
        };
        if !network_valid(&mut watch, ap.as_deref_mut()) || !self.gate.open() {
            return Err(Failure::Expired);
        }
        let scope = Arc::new(scope);
        let entry = if self.selection.is_some() {
            wdeck_share::Entry::Selection
        } else {
            wdeck_share::Entry::Files
        };
        let server = Arc::new(
            wdeck_share::serve_on(
                entry,
                link.address,
                &link.interface,
                link.index,
                scope.clone(),
            )
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AddrInUse && self.selection.is_none() {
                    Failure::Conflict("文件管理端口被占用，请关闭占用程序后重试")
                } else {
                    Failure::Conflict("无法在此网络开启共享")
                }
            })?,
        );
        {
            let mut current = self.gate.server.lock().unwrap();
            if !self.gate.open() || !network_valid(&mut watch, ap) {
                return Err(Failure::Expired);
            }
            *current = Some((Arc::downgrade(&server), Arc::downgrade(&scope)));
        }
        Ok(Running {
            scope,
            server,
            watch,
            media,
            inbox,
            saves,
        })
    }

    pub(super) fn run(self) {
        let mut view = ShareView {
            id: self.id,
            ..Default::default()
        };
        let mut requested = None;
        let mut initial = true;
        let mut revision = 0_u64;
        while self.gate.open() {
            let mut options: Vec<_> = links::list()
                .unwrap_or_default()
                .into_iter()
                .map(Network::Lan)
                .collect();
            if let Ok(seat) = std::env::var("WDECK_SESSION_ID") {
                if let Ok(targets) = links::hotspots(&seat) {
                    options.extend(targets.into_iter().map(Network::Ap));
                }
            }
            revision = revision.wrapping_add(1);
            view.networks = options
                .iter()
                .enumerate()
                .map(|(i, n)| (format!("{revision}-{i}"), n.label()))
                .collect();
            let selected = Network::choose(
                &options,
                requested.as_ref(),
                initial,
                self.selection.is_some(),
            );
            let choice = selected.map(|i| &options[i]);
            initial = false;
            view.selected = selected
                .map(|i| view.networks[i].0.clone())
                .unwrap_or_default();
            if view.selected.is_empty() {
                view.networks
                    .insert(0, (String::new(), "请选择网络".into()))
            }
            let mut ap = None;
            let mut current = None;
            let link = match choice {
                Some(Network::Lan(link)) => Some(link.clone()),
                Some(Network::Ap(target)) => {
                    view.note = "正在启动临时热点…".into();
                    self.publish(&view);
                    match self.start_ap(target.clone()) {
                        Ok(h) => {
                            let link = h.link.clone();
                            ap = Some(h);
                            Some(link)
                        }
                        Err(e) => {
                            view.note = e;
                            None
                        }
                    }
                }
                None => {
                    view.note = "请选择可用的网络".into();
                    None
                }
            };
            if let Some(link) = link {
                match self.listen(&link, ap.as_mut()) {
                    Ok(run) => {
                        view.note = "关闭此页将停止共享".into();
                        view.address = run.server.url().to_owned();
                        if let Some(h) = &ap {
                            view.hotspot =
                                Some(format!("WIFI:T:WPA;S:{};P:{};;", h.ssid, h.password));
                            view.note = format!("先连接热点 {}，再扫码访问", h.ssid)
                        }
                        current = Some(run)
                    }
                    Err(e) => {
                        view.note = match e {
                            Failure::Conflict(s) => s,
                            _ => "无法开启共享，请重新选择网络",
                        }
                        .into();
                        if let Some(h) = ap.take() {
                            self.release(h, true)
                        }
                    }
                }
            }
            if current.is_none() && !view.selected.is_empty() {
                view.selected.clear();
                view.networks
                    .insert(0, (String::new(), "请选择网络".into()));
            }
            let mut last = None;
            let mut sweep = Instant::now();
            let mut lost = false;
            requested = None;
            while self.gate.open() {
                if let Some(run) = current.as_mut() {
                    if !run.server.running() || !network_valid(&mut run.watch, ap.as_mut()) {
                        lost = true;
                        break;
                    }
                    if sweep <= Instant::now() {
                        sweep = Instant::now() + Duration::from_secs(15);
                        if let Some(inbox) = &run.inbox {
                            inbox.sweep();
                            view.free = wdeck_storage::fs::Dir::open(inbox.path())
                                .ok()
                                .and_then(|d| d.available().ok());
                        }
                        run.media.sweep();
                        if let Some(s) = &run.saves {
                            s.sweep()
                        }
                    }
                    view.transfers = run
                        .inbox
                        .iter()
                        .flat_map(|b| b.transfers())
                        .chain(run.media.transfers())
                        .chain(run.saves.iter().flat_map(|s| s.transfers()))
                        .map(|t| ShareTransfer {
                            group: t.group,
                            name: t.name,
                            received: t.received,
                            bytes: t.bytes,
                            status: t.status,
                            cancellable: t.cancellable,
                        })
                        .collect();
                    view.transfers.sort_by_key(|t| {
                        matches!(t.status.as_str(), "cancelled" | "failed" | "done")
                    });
                    view.transfers.truncate(32);
                }
                if last.as_ref() != Some(&view) {
                    self.publish(&view);
                    last = Some(view.clone());
                }
                match self.rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(Action::Network(key)) => {
                        let Some((i, _)) = options
                            .iter()
                            .enumerate()
                            .find(|(i, _)| key == format!("{revision}-{i}"))
                        else {
                            continue;
                        };
                        requested = Some(options[i].clone());
                        break;
                    }
                    Ok(Action::Cancel(group)) => {
                        if let Some(run) = &current {
                            let _ = run.scope.request(Request::Cancel { group });
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    _ => {}
                }
            }
            drop(current);
            view = ShareView {
                id: self.id,
                note: "正在切换网络…".into(),
                ..Default::default()
            };
            if requested.is_some() {
                self.publish(&view)
            }
            if let Some(h) = ap.take() {
                self.release(
                    h,
                    !lost && (self.gate.open() || self.gate.restore.load(Ordering::Acquire)),
                )
            }
            if requested.is_none() && !lost {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn link(index: u32, generation: &str) -> Network {
        Network::Lan(
            serde_json::from_value(serde_json::json!({
                "interface":"lan","index":index,"address":"192.0.2.1","wireless":true,
                "generation":generation,"device":"device"
            }))
            .unwrap(),
        )
    }

    #[test]
    fn network_choice_is_bound_to_the_observed_connection() {
        let a = link(1, "one");
        let changed = link(1, "two");
        let other = link(2, "three");
        assert_eq!(
            Network::choose(std::slice::from_ref(&a), None, true, false),
            Some(0)
        );
        let options = [other, changed];
        assert_eq!(Network::choose(&options, None, true, false), None);
        assert_eq!(Network::choose(&options, None, true, true), Some(0));
        assert_eq!(Network::choose(&options, Some(&a), false, false), None);
        assert_eq!(
            Network::choose(&options, Some(&options[1]), false, false),
            Some(1)
        );
        assert!(!network_valid(&mut None, None));
    }
}
