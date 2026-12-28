//! Independent host for management windows. The shared UI renders the
//! session's page projection while each tool migrates its own local state.
use wdeck_protocol::{Command, ManagementKind, Nav, Role};
use wdeck_ui::{Action, Application, Context};

pub struct Management {
    kind: ManagementKind,
}

impl Management {
    pub fn new(kind: ManagementKind) -> Self {
        Self { kind }
    }
}

impl Application for Management {
    fn handle(&mut self, c: &mut Context, event: Action) {
        debug_assert_eq!(c.role, Role::App(self.kind));
        match event {
            Action::Nav(Nav::B) => c.send(Command::Back),
            Action::Custom(action) if action == "Exit" => c.send(Command::Exit),
            _ => {}
        }
    }

    fn render(&mut self, c: &mut Context) {
        c.w.set_page(false);
    }
}
