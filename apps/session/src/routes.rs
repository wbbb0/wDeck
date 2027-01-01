use super::{Core, Signal};
use crossbeam_channel::Sender;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

#[derive(Default)]
pub(super) struct Networks {
    pub(super) epoch: Arc<AtomicU64>,
    pub(super) wdeck: Arc<AtomicU64>,
    queued: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    _watch: Option<wdeck_proxy::network::Watch>,
}

impl Networks {
    pub fn start(managed: bool, tx: Sender<Signal>) -> Self {
        let mut state = Self::default();
        #[cfg(target_os = "linux")]
        if managed {
            let epoch = state.epoch.clone();
            let wdeck = state.wdeck.clone();
            let queued = state.queued.clone();
            state._watch = wdeck_proxy::network::watch(move || {
                epoch.fetch_add(1, Ordering::AcqRel);
                wdeck.fetch_add(1, Ordering::AcqRel);
                if !queued.swap(true, Ordering::AcqRel) {
                    let _ = tx.send(Signal::Network);
                }
            })
            .ok();
        }
        state
    }
}

impl Core {
    pub(crate) fn watch_proxy_target(
        &self,
        target: Option<(&str, u32, Option<std::net::Ipv4Addr>)>,
    ) {
        #[cfg(target_os = "linux")]
        if let Some(watch) = &self.services.networks._watch {
            watch.follow(target);
        }
    }

    pub(crate) fn network_epoch(&self) -> Arc<AtomicU64> {
        self.services.networks.epoch.clone()
    }

    pub(crate) fn proxy_routes_changed(&mut self, armada: bool, steam: bool, wdeck: bool) {
        self.health.edited();
        if wdeck {
            self.services.networks.wdeck.fetch_add(1, Ordering::AcqRel);
        }
        self.invalidate_routes(armada, steam, wdeck);
    }

    fn invalidate_routes(&mut self, armada: bool, steam: bool, wdeck: bool) {
        self.updater.invalidate(armada, steam);
        if wdeck {
            self.downloads.invalidate();
            self.updater.network_changed();
            self.workflow.invalidate_metadata_network();
        }
    }

    pub(super) fn network_changed(&mut self) -> anyhow::Result<()> {
        self.services
            .networks
            .queued
            .store(false, Ordering::Release);
        self.health.network_change();
        self.invalidate_routes(true, true, true);
        self.proxy_network_changed()
    }
}
