//! Route explicit online checks and local reads to the same per-source tasks
//! used by startup, automatic checks and update notifications.
use super::{Core, Request, Screen};

impl Core {
    pub(crate) fn update_checking(&self) -> bool {
        let u = &self.updater;
        u.system.checking() || u.client.checking() || u.frontend.checking() || u.banana.checking()
    }

    pub(crate) fn check_updates(&mut self, screen: &Screen) {
        let u = &mut self.updater;
        if matches!(screen, Screen::Hub | Screen::Frontend) {
            u.frontend.request(Request::Check);
        }
        if matches!(screen, Screen::Hub | Screen::Banana(..)) {
            u.banana.check(false);
        }
        if matches!(screen, Screen::Hub | Screen::Armada) {
            if u.armada_supported()
                && !u.active()
                && !u.armada_locked()
                && !u.unverified_deployment()
                && u.missed_boot.is_none()
            {
                u.job_error.clear();
            }
            u.os_probe(Request::Check);
        }
        if matches!(screen, Screen::Hub | Screen::Steam) {
            u.resume_steam();
            u.client_probe(&self.paths.home, Request::Check);
        }
    }

    pub(crate) fn can_refresh_updates(&self, screen: &Screen) -> bool {
        match screen {
            Screen::Hub | Screen::Steam => true,
            Screen::Armada | Screen::ArmadaAdvanced => self.updater.armada_supported(),
            Screen::Components => {
                self.updater.armada_supported()
                    || self.startup_supported()
                    || self.updater.frontend.running().is_some()
            }
            Screen::Frontend | Screen::FrontendAdvanced => {
                self.updater.frontend.running().is_some()
            }
            Screen::Banana(..) | Screen::BananaAdvanced => self.updater.banana.supported(),
            _ => false,
        }
    }

    pub(crate) fn probe_updates(&mut self, screen: &Screen) {
        self.read_updates(screen, false);
    }

    pub(crate) fn refresh_update_screen(&mut self, screen: &Screen) {
        self.read_updates(screen, true);
    }

    fn read_updates(&mut self, screen: &Screen, explicit: bool) {
        if !self.can_refresh_updates(screen) {
            return;
        }
        if matches!(screen, Screen::Components | Screen::Hub) {
            self.shortcut_task(None);
            self.read_startup();
        }
        let u = &mut self.updater;
        if matches!(
            screen,
            Screen::Hub | Screen::Frontend | Screen::FrontendAdvanced | Screen::Components
        ) {
            if explicit {
                u.frontend.inspect();
            } else {
                u.frontend.request(Request::Local);
            }
        }
        if matches!(
            screen,
            Screen::Hub | Screen::Armada | Screen::ArmadaAdvanced | Screen::Components
        ) {
            if explicit {
                u.refresh_handoff();
            }
            u.os_probe(Request::Local);
        }
        if matches!(screen, Screen::Hub | Screen::Steam) {
            u.resume_steam();
            u.client_probe(&self.paths.home, Request::Local);
        }
        if explicit
            && matches!(
                screen,
                Screen::Hub | Screen::Banana(..) | Screen::BananaAdvanced
            )
        {
            u.banana.inspect();
        }
    }
}
