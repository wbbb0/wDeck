//! The importer owns one of these per suspended task. No input token, key
//! state, pointer capture, composition or password travels with the panels.
use super::*;

pub struct ImportContext {
    remote: Option<Panel>,
    underlay: Option<Panel>,
    local: Option<Panel>,
    draft: Option<(Edit, SharedString, SharedString, usize)>,
}

impl Context {
    pub fn take_import_context(&mut self) -> ImportContext {
        debug_assert_eq!(self.role, Role::Import);
        let draft = self
            .edit
            .take()
            .filter(|_| !self.w.get_secret())
            .map(|edit| {
                (
                    edit,
                    self.w.get_editor_title(),
                    self.w.get_value(),
                    self.editor_limit,
                )
            });
        let state = ImportContext {
            remote: self.remote.take(),
            underlay: self.underlay.take(),
            local: self.local.take(),
            draft,
        };
        self.end_edit();
        self.set_page(None);
        self.w.set_progress_open(false);
        self.transfer = Default::default();
        self.last_y = None;
        state
    }

    /// Called only after the session has granted a page for the new task.
    /// Reuse normal page reconciliation for field identity, menu and scroll.
    pub fn restore_import_context(&mut self, state: ImportContext, fresh: Page) {
        debug_assert_eq!(self.role, Role::Import);
        self.remote = state.remote;
        self.underlay = state.underlay;
        self.local = state.local;
        if let Some((edit, title, value, limit)) = state.draft {
            self.editor(&title, &value, limit, false, edit);
        }
        self.set_page(Some(fresh));
    }
}
