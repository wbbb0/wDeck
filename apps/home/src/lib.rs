//! One process can present several management instances. Only the active
//! projection is installed in Context. Parked state is never dispatched.
mod gallery;
mod navigation;
pub mod tiles;

use navigation::{History, Route};
use std::collections::HashMap;
use wdeck_protocol::{Command, Event, ManagementKind, Nav, Page, Role, SettingsMove};
use wdeck_ui::{Action, Application, Context, SettingsSnapshot};

pub struct Management {
    kind: ManagementKind,
    gallery: Option<Box<gallery::Gallery>>,
    live: HashMap<String, Instance<SettingsSnapshot>>,
}

struct Instance<S> {
    history: History<S>,
    parked: Option<(S, bool)>,
    revision: u64,
    // A rejected push is never installed. Its matching Back can only
    // request a fresh projection of the entry we already had.
    declined: Option<u64>,
}

impl<S> Default for Instance<S> {
    fn default() -> Self {
        Self {
            history: History::default(),
            parked: None,
            revision: 0,
            declined: None,
        }
    }
}

enum Projection<S> {
    Reject,
    Full,
    Refresh,
    Restore(Option<S>),
}

impl<S: Default> Instance<S> {
    fn park(&mut self, dirty: bool, save: impl FnOnce() -> S) {
        // A second switch can arrive before the first one's Page.
        if self.parked.is_none() {
            self.parked = Some((save(), dirty));
        }
    }

    fn project(
        &mut self,
        kind: ManagementKind,
        task: &str,
        page: &Page,
        staging: bool,
        dirty: bool,
        save: impl FnOnce() -> S,
    ) -> Projection<S> {
        if page.revision < self.revision || self.declined.is_some_and(|r| page.revision <= r) {
            return Projection::Reject;
        }
        let plan = if kind == ManagementKind::Settings {
            // Transient Settings dialogs do not move the underlying route.
            page.settings_navigation
                .map(|p| (Route::Settings(p.route), p.movement))
        } else {
            let Some(p) = &page.management_navigation else {
                return Projection::Reject;
            };
            if p.task != task || p.entry == 0 {
                return Projection::Reject;
            }
            Some((Route::Entry(p.entry), p.movement))
        };
        let dirty = self.parked.as_ref().map_or(dirty, |(_, dirty)| *dirty);
        let reposition = staging
            && kind == ManagementKind::Settings
            && !self.history.staging()
            && page.cursor_request != 0
            && !dirty;
        let shown = self.history.shown();
        if let Some((route, movement)) = plan.filter(|(r, movement)| {
            Some(*r) != shown || (reposition && *movement == SettingsMove::Open)
        }) {
            if page.revision == self.revision && shown.is_some() && Some(route) != shown {
                return Projection::Reject;
            }
            if self.history.full(route, movement, dirty) {
                self.declined = Some(page.revision);
                self.park(dirty, save);
                return Projection::Full;
            }
            self.declined = None;
            let previous = std::mem::replace(&mut self.revision, page.revision);
            let parked = self.parked.take();
            if staging {
                let source = parked.map_or_else(save, |(s, _)| s);
                return Projection::Restore(
                    self.history.stage(route, movement, dirty, source, previous),
                );
            }
            if movement == SettingsMove::Category {
                self.history
                    .apply(route, movement, dirty, || unreachable!());
                // Keep Settings' category rail when only its contents changed.
                return parked.map_or(Projection::Refresh, |(s, _)| Projection::Restore(Some(s)));
            }
            return Projection::Restore(self.history.apply(route, movement, dirty, || {
                parked.map_or_else(save, |(s, _)| s)
            }));
        }
        self.declined = None;
        self.revision = page.revision;
        self.parked
            .take()
            .map_or(Projection::Refresh, |(s, _)| Projection::Restore(Some(s)))
    }

    fn finish(&mut self, committed: bool, save: impl FnOnce() -> S) -> bool {
        if !committed {
            self.declined = None;
        }
        let Some((source, dirty, previous)) = self.history.finish(committed, || {
            self.parked.take().map_or_else(save, |(s, _)| s)
        }) else {
            return false;
        };
        self.revision = previous;
        self.parked = self.history.current.map(|_| (source, dirty));
        true
    }

    fn back(&self, kind: ManagementKind, revision: u64) -> Option<Command> {
        if self.history.staging() || self.parked.is_some() || self.revision != revision {
            return None;
        }
        let target = self.history.previous();
        if kind == ManagementKind::Settings {
            Some(Command::SettingsReturn {
                revision,
                target: match target {
                    Some(Route::Settings(route)) => Some(route),
                    None => None,
                    _ => return None,
                },
            })
        } else {
            Some(Command::ManagementReturn {
                revision,
                target: match target {
                    Some(Route::Entry(entry)) => Some(entry),
                    None => None,
                    _ => return None,
                },
            })
        }
    }
}

impl Management {
    pub fn new(kind: ManagementKind) -> Self {
        Self {
            kind,
            live: HashMap::new(),
            gallery: None,
        }
    }

    fn request_return(&self, c: &mut Context, revision: u64) {
        let Some(instance) = self.live.get(&c.task) else {
            return;
        };
        if c.active && c.remote.is_none() && instance.declined == Some(revision) {
            if let Some(Route::Entry(entry)) = instance.history.current {
                c.send(Command::ManagementReturn {
                    revision,
                    target: Some(entry),
                });
            }
        } else if c.prepare_management_return(revision) {
            if let Some(cmd) = instance.back(self.kind, revision) {
                c.send(cmd);
            }
        }
    }

    fn park(&mut self, c: &mut Context) {
        if let Some(instance) = self.live.get_mut(&c.task) {
            if c.remote.is_some() {
                instance.park(c.settings_dirty(), || c.park_settings());
            }
        }
    }
}

impl Application for Management {
    fn finish_frame(&mut self, c: &mut Context, committed: bool) {
        if let Some(gallery) = &mut self.gallery {
            gallery.finish(c, committed);
        }
        let Some(state) = self.live.get_mut(&c.task) else {
            return;
        };
        if state.finish(committed, || c.park_settings()) {
            // Rollback only parks the old sheet. A fresh server projection
            // must authorize it again, even if the same task regains focus.
            c.clear_management();
        } else if committed && state.declined.is_some() && c.active {
            c.send(Command::Back);
        }
    }

    fn switching_task(&mut self, c: &mut Context, next: &str) {
        if self
            .live
            .get(&c.task)
            .is_some_and(|state| state.history.staging())
        {
            // A deactivation can detach the host before CancelFrame arrives.
            self.finish_frame(c, false);
        }
        self.park(c);
        if let Some(gallery) = &mut self.gallery {
            gallery.detach(c);
        }
        c.clear_management();
        // A host name on initial, unbound Activation is not an instance.
        if next.starts_with("app:") {
            if self.kind == ManagementKind::Gallery
                && self
                    .gallery
                    .as_ref()
                    .is_none_or(|gallery| gallery.task != next)
            {
                self.gallery = Some(Box::new(gallery::Gallery::new(next)));
            }
            self.live.entry(next.to_owned()).or_default();
        }
    }

    fn receive_page(&mut self, c: &mut Context, page: Option<Page>) {
        let Some(page) = page else {
            // Loss of a service projection does not close the task.
            if let Some(gallery) = &mut self.gallery {
                gallery.detach(c);
            }
            self.park(c);
            c.clear_management();
            return;
        };
        let Some(instance) = self.live.get_mut(&c.task) else {
            return;
        };
        let task = c.task.clone();
        match instance.project(
            self.kind,
            &task,
            &page,
            c.staging_management(),
            c.settings_dirty(),
            || c.park_settings(),
        ) {
            Projection::Reject => return,
            Projection::Full => {
                c.clear_management();
                c.message("打开的页面过多，请先返回");
                if c.active && !c.staging_management() {
                    c.send(Command::Back);
                }
            }
            Projection::Refresh => c.set_page(Some(page)),
            Projection::Restore(state) => {
                let state =
                    state.or_else(|| instance.history.committed_source()?.behind_dialog(&page));
                c.restore_settings(state, Some(page));
            }
        }
        if let Some(gallery) = &mut self.gallery {
            gallery.receive(c);
        }
    }

    fn handle(&mut self, c: &mut Context, event: Action) {
        debug_assert_eq!(c.role, Role::App(self.kind));
        match event {
            Action::Receive(Event::RetireManagement { task }) => {
                if let Some(mut gallery) = self.gallery.take_if(|g| g.task == task) {
                    gallery.detach(c);
                }
                self.live.remove(&task);
                c.forget_management(&task);
            }
            Action::Receive(Event::SettingsBack { revision })
                if self.kind == ManagementKind::Settings =>
            {
                self.request_return(c, revision);
            }
            Action::Receive(Event::ManagementBack { revision })
                if self.kind != ManagementKind::Settings =>
            {
                self.request_return(c, revision);
            }
            Action::Custom(action) if action == "Exit" => c.send(Command::Exit),
            event if self.gallery.is_some() => {
                if let Some(gallery) = &mut self.gallery {
                    gallery.handle(c, event);
                }
            }
            Action::Nav(Nav::B) => c.send(Command::Back),
            _ => {}
        }
    }

    fn scroll(&mut self, surface: wdeck_ui::scroll::Surface, delta: f32) -> bool {
        self.gallery
            .as_mut()
            .is_some_and(|g| g.scroll(surface, delta))
    }

    fn render(&mut self, c: &mut Context) {
        c.w.set_page(false);
        if let Some(gallery) = &mut self.gallery {
            gallery.render(c);
        }
    }
}

#[cfg(test)]
mod tests;
