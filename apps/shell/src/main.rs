mod sidebar;
mod touch;

use wdeck_protocol::Role;
use wdeck_ui::{Action, Application, Context};

fn main() -> anyhow::Result<()> {
    if std::env::args_os().any(|x| x == "--bottom") {
        wdeck_ui::run(Role::Bottom, touch::Bottom::default())
    } else {
        wdeck_ui::run(Role::Shell, Shell::default())
    }
}

#[derive(Default)]
struct Shell {
    sidebar: sidebar::Sidebar,
    keyboard: touch::Overlay,
}

impl Application for Shell {
    fn handle(&mut self, c: &mut Context, event: Action) {
        if !self.keyboard.handle(c, &event) {
            self.sidebar.handle(c, event);
        }
    }

    fn render(&mut self, c: &mut Context) {
        self.sidebar.render(c);
    }
}
