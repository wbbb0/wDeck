//! Independent host for management windows. The shared UI renders the
//! session's page projection while each tool migrates its own local state.
mod navigation;

use navigation::History;
use wdeck_protocol::{Command, Event, ManagementKind, Nav, Page, Role, SettingsMove};
use wdeck_ui::SettingsSnapshot;
use wdeck_ui::{Action, Application, Context};

pub struct Management {
    kind: ManagementKind,
    history: History<SettingsSnapshot>,
    revision: u64,
}

impl Management {
    pub fn new(kind: ManagementKind) -> Self {
        Self {
            kind,
            history: History::default(),
            revision: 0,
        }
    }
}

impl Application for Management {
    fn finish_frame(&mut self, c: &mut Context, committed: bool) {
        if let Some(original) = self.history.finish(committed, || c.park_settings()) {
            c.restore_settings(Some(original), None);
        }
    }

    fn receive_page(&mut self, c: &mut Context, mut page: Option<Page>) {
        if self.kind == ManagementKind::Settings {
            if let Some(next) = page.as_mut() {
                if next.revision < self.revision {
                    return;
                }
                self.revision = next.revision;
            }
            if let Some(plan) = page.as_mut().and_then(|p| p.settings_navigation.take()) {
                let reposition = c.staging_settings()
                    && !self.history.staging()
                    && plan.movement == SettingsMove::Open
                    && page.as_ref().is_some_and(|p| p.cursor_request != 0)
                    && !c.settings_dirty();
                if self.history.shown() != Some(plan.route) || reposition {
                    if c.staging_settings() {
                        let state = self
                            .history
                            .stage(plan, c.settings_dirty(), c.park_settings());
                        c.restore_settings(state, page);
                        return;
                    }
                    let state =
                        self.history
                            .apply(plan.route, plan.movement, c.settings_dirty(), || {
                                c.park_settings()
                            });
                    if plan.movement != SettingsMove::Category {
                        c.restore_settings(state, page);
                        return;
                    }
                }
            } else if page.is_none() {
                self.history = History::default();
            }
        }
        c.set_page(page);
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        debug_assert_eq!(c.role, Role::App(self.kind));
        match event {
            Action::Receive(Event::SettingsBack { revision })
                if self.kind == ManagementKind::Settings
                    && c.remote
                        .as_ref()
                        .is_some_and(|p| p.page.revision == revision) =>
            {
                c.send(Command::SettingsReturn {
                    revision,
                    target: self.history.previous(),
                });
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            Action::Custom(action) if action == "Exit" => c.send(Command::Exit),
            _ => {}
        }
    }

    fn render(&mut self, c: &mut Context) {
        c.w.set_page(false);
    }
}
