//! Only the owner of a committed management page may bind an internal
//! keyboard. No text or draft content crosses this registration boundary.
use super::*;

pub(super) struct Grant {
    role: Role,
    task: String,
    client: u64,
    generation: u64,
    revision: u64,
    key: String,
    token: u64,
}

impl Grant {
    fn foreground(
        &self,
        focus: &crate::focus::Focus,
        client: Option<u64>,
        window: Option<u32>,
    ) -> bool {
        self.token != 0
            && client == Some(self.client)
            && focus.page_receiver(self.generation, self.role) == Some(self.role)
            && focus.base().is_some_and(|base| {
                base.role == Some(self.role)
                    && base.task == self.task
                    && Some(base.window) == window
            })
    }
}

impl Pages {
    pub(super) fn forget_management_editor(&mut self, role: Role) {
        self.management_editor.take_if(|g| g.role == role);
    }

    fn release_management_editor(&mut self, grant: &Grant) -> bool {
        // Page replacement may have revoked the permit before the client
        // closes its editor. The close only surrenders an existing token.
        self.management_editor
            .take_if(|g| {
                g.role == grant.role
                    && g.task == grant.task
                    && g.client == grant.client
                    && g.generation == grant.generation
                    && g.token == grant.token
            })
            .is_some()
    }

    // Steam list and archive editors use the same public text control.
    // Keep their field contracts as narrow as the originating page builders.
    fn public_editor_permit(&self, grant: &Grant) -> Option<&Permit> {
        let p = self.permits.get(&grant.role)?;
        if p.wire.revision != grant.revision || self.view(grant.role).as_ref() != Some(&p.view) {
            return None;
        }
        let field = p.wire.field(&grant.key).filter(|f| !f.disabled)?;
        let Control::Text {
            limit,
            secret: false,
        } = field.control
        else {
            return None;
        };
        let allowed = match (grant.role, &p.view) {
            (Role::App(ManagementKind::Saves), View::Saves(id)) => {
                p.wire.id.strip_prefix("saves:") == Some(id.as_str())
                    && grant.key == "manual-path"
                    && limit == 1024
            }
            (Role::App(ManagementKind::SteamList), View::SteamList) => matches!(
                (p.wire.id.as_str(), grant.key.as_str(), limit),
                ("steam-list-games", "list-query", 120)
                    | ("steam-list-draft", "list-text", 60 | 540)
                    | ("steam-list-draft", "list-title", 120)
            ),
            _ => false,
        };
        allowed.then_some(p)
    }
}

impl Core {
    fn editor_owner_live(&self, grant: &Grant) -> bool {
        grant.foreground(
            &self.focus,
            self.ui.epoch(grant.role),
            self.ui.window(grant.role),
        ) && self.management.role(&grant.task) == Some(grant.role)
            && (grant.role == SETTINGS
                || self.pages.management_task(grant.role) == Some(grant.task.as_str()))
    }

    fn editor_field_live(&self, grant: &Grant) -> bool {
        let (revision, key) = (grant.revision, grant.key.as_str());
        match grant.role {
            SETTINGS => self.pages.settings_editor_allowed(revision, key),
            Role::App(ManagementKind::Game) => self.game_editor_allowed(revision, key),
            Role::App(ManagementKind::Storage) => self.pages.storage_editor_allowed(revision, key),
            Role::App(ManagementKind::Layouts) => {
                self.pages.layout_editor_allowed(revision, key)
                    && self
                        .pages
                        .permits
                        .get(&grant.role)
                        .is_some_and(|p| self.layout_target_live(&p.view))
            }
            Role::App(ManagementKind::Saves) => {
                self.pages.public_editor_permit(grant).is_some_and(|p| {
                    self.pages.archive.is_some_and(|owner| {
                        self.archive_visible(owner)
                            && self.archives.current_revision(owner, p.original)
                    })
                })
            }
            Role::App(ManagementKind::SteamList) => {
                self.pages.public_editor_permit(grant).is_some()
            }
            _ => false,
        }
    }

    pub(crate) fn management_editor(
        &mut self,
        role: Role,
        task: String,
        revision: u64,
        key: String,
        token: u64,
        keyboard: Option<KeyboardEdge>,
    ) -> Result<()> {
        let Some(client) = self.ui.epoch(role) else {
            return Ok(());
        };
        let grant = Grant {
            role,
            task,
            client,
            generation: self.focus.epoch,
            revision,
            key,
            token,
        };
        if !self.editor_owner_live(&grant) {
            return Ok(());
        }
        if revision == 0 {
            if !grant.key.is_empty() || keyboard.is_some() {
                return Ok(());
            }
            if self.managed {
                if !self.pages.release_management_editor(&grant) {
                    return Ok(());
                }
                self.editor_target(role, 0, false)?;
            }
            self.release_editor_bounds(role, token)?;
        } else if self.editor_field_live(&grant) {
            if self.managed {
                self.pages.management_editor = Some(grant);
                self.editor_target(role, token, keyboard.is_some())?;
            }
            self.editor_bounds(role, token, keyboard)?;
        }
        Ok(())
    }

    pub(crate) fn management_editor_live(&self, role: Role, token: u64) -> bool {
        self.pages.management_editor.as_ref().is_some_and(|grant| {
            grant.role == role
                && grant.token == token
                && self.editor_owner_live(grant)
                && self.editor_field_live(grant)
        })
    }

    pub(crate) fn retire_management_editor(&mut self) {
        self.pages.management_editor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::{Focus, Layer, Scene, Target};

    const LIST: Role = Role::App(ManagementKind::SteamList);

    fn registration() -> Grant {
        Grant {
            role: LIST,
            task: "list:1".into(),
            client: 7,
            generation: 17,
            revision: 8,
            key: "list-query".into(),
            token: 9,
        }
    }

    #[test]
    fn an_editor_requires_the_same_client_window_confirmed_task_and_uncovered_scene() {
        let grant = registration();
        let mut focus = Focus::default();
        focus.epoch = grant.generation;
        focus.current = Some(Scene {
            base: Target::ui(LIST, 11, grant.task.clone()),
            layer: None,
        });
        assert!(!grant.foreground(&focus, Some(7), Some(11)));
        focus.confirmed = true;
        assert!(grant.foreground(&focus, Some(7), Some(11)));
        let zero = Grant {
            token: 0,
            ..registration()
        };
        assert!(!zero.foreground(&focus, Some(7), Some(11)));
        assert!(!grant.foreground(&focus, Some(8), Some(11)));
        assert!(!grant.foreground(&focus, Some(7), Some(12)));
        assert!(!grant.foreground(&focus, Some(7), None));
        for role in [Role::Shell, Role::Switcher] {
            focus.current.as_mut().unwrap().layer = Some(Layer::new(role, 12, false));
            assert!(!grant.foreground(&focus, Some(7), Some(11)));
        }
        focus.current.as_mut().unwrap().layer = None;
        focus.current.as_mut().unwrap().base.task = "list:2".into();
        assert!(!grant.foreground(&focus, Some(7), Some(11)));
        focus
            .current
            .as_mut()
            .unwrap()
            .base
            .task
            .clone_from(&grant.task);
        focus.epoch += 1;
        assert!(!grant.foreground(&focus, Some(7), Some(11)));
    }

    #[test]
    fn a_delayed_release_or_unrelated_client_exit_cannot_clear_another_editor() {
        let mut pages = Pages {
            management_editor: Some(registration()),
            ..Pages::default()
        };
        pages.forget_management_editor(SETTINGS);
        assert!(!pages.release_management_editor(&Grant {
            token: 8,
            ..registration()
        }));
        assert!(!pages.release_management_editor(&Grant {
            role: SETTINGS,
            ..registration()
        }));
        assert!(!pages.release_management_editor(&Grant {
            task: "list:2".into(),
            ..registration()
        }));
        assert!(!pages.release_management_editor(&Grant {
            generation: 18,
            ..registration()
        }));
        assert!(!pages.release_management_editor(&Grant {
            client: 8,
            ..registration()
        }));
        assert!(pages.release_management_editor(&registration()));
        assert!(!pages.release_management_editor(&registration()));
        pages.management_editor = Some(registration());
        pages.forget_management_editor(LIST);
        assert!(pages.management_editor.is_none());
    }

    #[test]
    fn list_and_save_editors_are_bound_to_their_page_field_and_privacy_contract() {
        let mut pages = Pages::default();
        let saves = Role::App(ManagementKind::Saves);
        for (role, view, id, key, limit) in [
            (LIST, View::SteamList, "steam-list-games", "list-query", 120),
            (LIST, View::SteamList, "steam-list-draft", "list-text", 60),
            (LIST, View::SteamList, "steam-list-draft", "list-text", 540),
            (LIST, View::SteamList, "steam-list-draft", "list-title", 120),
            (
                saves,
                View::Saves("install".into()),
                "saves:install",
                "manual-path",
                1024,
            ),
        ] {
            pages.stacks.insert(role, vec![view.clone()]);
            let mut grant = Grant {
                role,
                key: key.into(),
                ..registration()
            };
            let page = Page::new(id, "test").fields([Field::new(key, "text").edit(limit)]);
            grant.revision = pages.grant(role, view.clone(), page.clone()).revision;
            assert!(pages.public_editor_permit(&grant).is_some());
            let renewed = pages.grant(role, view.clone(), page.clone());
            assert!(pages.public_editor_permit(&grant).is_none());
            grant.revision = renewed.revision;
            assert!(pages.public_editor_permit(&grant).is_some());
            grant.role = SETTINGS;
            assert!(pages.public_editor_permit(&grant).is_none());
            grant.role = role;
            pages.stacks.remove(&role);
            assert!(pages.public_editor_permit(&grant).is_none());
            pages.stacks.insert(role, vec![view.clone()]);
            let mut wrong_page = page;
            wrong_page.id = "other".into();
            grant.revision = pages.grant(role, view.clone(), wrong_page).revision;
            assert!(pages.public_editor_permit(&grant).is_none());
            for invalid in [
                Field::new(key, "text").edit(limit).off(true),
                Field::new(key, "text").edit(limit + 1),
                Field::new(key, "text").password(),
                Field::new(key, "text").readonly(),
                Field::new("other", "text").edit(limit),
            ] {
                let next = pages.grant(role, view.clone(), Page::new(id, "test").fields([invalid]));
                assert!(pages.public_editor_permit(&grant).is_none());
                grant.revision = next.revision;
                assert!(pages.public_editor_permit(&grant).is_none());
            }
        }
    }
}
