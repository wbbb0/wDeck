use std::path::PathBuf;
use wdeck_protocol::*;
use wdeck_ui::{
    browser::{Browser, Operation},
    hints, Action, Context,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Files, Files::default())
}

#[derive(Default)]
struct Files {
    tabs: Vec<Browser>,
    index: usize,
    network: bool,
    import_choices: Vec<PickedPath>,
}

fn import_choices(selection: PickedPath) -> Vec<PickedPath> {
    if selection.directory
        || !selection
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return vec![selection];
    }
    let mut choices = selection
        .path
        .ancestors()
        .skip(1)
        .take(4)
        .take_while(|path| path.file_name().is_some())
        .map(|path| PickedPath {
            path: path.into(),
            directory: true,
        })
        .collect::<Vec<_>>();
    choices.push(selection);
    choices
}

impl Files {
    fn send_to_import(&mut self, c: &mut Context, selection: PickedPath) {
        let choices = import_choices(selection);
        if choices.len() == 1 {
            c.send(Command::Select {
                purpose: Pick::Source,
                selection: choices.into_iter().next().unwrap(),
            });
            return;
        }
        let mut page = Page::new("send-scope", "选择导入范围")
            .style(Style::Dialog)
            .note("只选 EXE 不会导入其他文件。多文件游戏请选择游戏目录。");
        for (index, item) in choices.iter().enumerate() {
            let name = item.path.file_name().unwrap().to_string_lossy();
            let label = if item.directory {
                format!("目录  {name}")
            } else {
                format!("仅此文件  {name}")
            };
            page.push(
                Field::new(format!("scope-{index}"), label)
                    .note(item.path.to_string_lossy())
                    .action(),
            );
        }
        self.import_choices = choices;
        c.show(page);
    }
    fn open(&mut self, c: &mut Context, path: PathBuf, force: bool, picker: Option<Pick>) {
        if !force {
            if let Some(n) = self
                .tabs
                .iter()
                .position(|b| b.path == path && b.picker == picker)
            {
                self.index = n;
                return;
            }
        }
        if self.tabs.len() >= 9 {
            c.message("已有 9 个标签页，请先关闭一个");
            return;
        }
        let mut b = Browser::default();
        b.picker = picker;
        b.path = path;
        b.refresh(c);
        self.index = self.tabs.len();
        self.tabs.push(b);
    }
    fn close(&mut self, c: &mut Context) {
        if self.tabs.len() > 1 {
            self.tabs.remove(self.index);
            self.index = self.index.min(self.tabs.len() - 1);
        } else {
            c.send(Command::Exit);
        }
    }
}
impl wdeck_ui::Application for Files {
    fn handle(&mut self, c: &mut Context, event: Action) {
        match event {
            Action::Receive(Event::OpenPath(path)) => self.open(c, path, false, None),
            Action::Receive(Event::Pick { path, purpose }) => {
                self.open(c, path, false, Some(purpose))
            }
            Action::Receive(Event::Activation { active: true, .. }) if self.tabs.is_empty() => {
                self.open(c, PathBuf::new(), false, None)
            }
            Action::Receive(Event::Browse(page)) => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.waiting_for(page.serial)) {
                    tab.receive(page);
                }
            }
            Action::Receive(_) | Action::Resize | Action::Render => {}
            _ if self.tabs.is_empty() => {}
            Action::Nav(Nav::Lb) => {
                self.index = (self.index + self.tabs.len() - 1) % self.tabs.len()
            }
            Action::Nav(Nav::Rb) => self.index = (self.index + 1) % self.tabs.len(),
            Action::Nav(Nav::X) if self.tabs[self.index].picker.is_none() => {
                self.open(c, PathBuf::new(), true, None)
            }
            Action::Nav(Nav::New) => self.open(c, PathBuf::new(), true, None),
            Action::Nav(Nav::Close) => self.close(c),
            Action::Tab(i) if i < self.tabs.len() => self.index = i,
            Action::Change(id, _) if id.starts_with("scope-") => {
                let choices = std::mem::take(&mut self.import_choices);
                if let Some(selection) = id[6..]
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| choices.into_iter().nth(i))
                {
                    c.send(Command::Select {
                        purpose: Pick::Source,
                        selection,
                    });
                }
            }
            Action::Change(id, _) if id == "close" => self.close(c),
            Action::Change(id, _) if id == "network" => {
                self.network = true;
                c.show(
                    Page::new("network", "网络存储")
                        .style(Style::Dialog)
                        .note("使用系统已配置的挂载点，打开目录时才连接。")
                        .fields([
                            Field::new("nas", "NAS").note("~/NasRoot").glyph("folder"),
                            Field::new("locations", "其他位置").glyph("folder"),
                        ]),
                );
            }
            Action::Change(id, _) if self.network => {
                self.network = false;
                let path = if id == "nas" {
                    PathBuf::from(":nas")
                } else {
                    PathBuf::new()
                };
                self.tabs[self.index].go(c, path);
            }
            Action::Dismiss => {
                self.network = false;
                self.import_choices.clear();
            }
            Action::Custom(id) if id == "Exit" => c.send(Command::Exit),
            ev => {
                let tab = &mut self.tabs[self.index];
                let action = match ev {
                    Action::Change(ref key, _) if key != "files.search" => tab.menu_action(c, key),
                    _ => tab.handle(c, ev),
                };
                match action {
                    Operation::Back if tab.picker.is_some() => {
                        c.send(Command::Back);
                        self.close(c);
                    }
                    Operation::Back => c.send(Command::Open(Route::Library)),
                    Operation::Menu => tab.menu(c, tab.picker.is_none()),
                    Operation::Select(selection) => {
                        if let Some(purpose) = tab.picker.take() {
                            c.send(Command::Select { purpose, selection });
                            self.close(c);
                        } else {
                            self.send_to_import(c, selection);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn render(&mut self, c: &mut Context) {
        if self.tabs.is_empty() {
            return;
        }
        let mut names: Vec<_> = self.tabs.iter().map(Browser::name).collect();
        if names.len() > 5 {
            for (i, name) in names.iter_mut().enumerate() {
                if i != self.index {
                    *name = (i + 1).to_string();
                }
            }
        }
        c.w.set_tab(self.index as i32);
        c.tabs(&names);
        let tab = &mut self.tabs[self.index];
        tab.render(c);
        if tab.picker.is_none() {
            hints(
                &c.w,
                &[
                    (Nav::Lb, "上一页"),
                    (Nav::Rb, "下一页"),
                    (Nav::X, "新建标签"),
                    (Nav::Y, "菜单"),
                    (Nav::B, "上一级"),
                    (Nav::A, "打开"),
                ],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn executable_choices_never_include_the_filesystem_root() {
        let pick = |s: &str, directory| {
            import_choices(PickedPath {
                path: s.into(),
                directory,
            })
        };
        let choices = pick("/one/two/three/four/five/Test.EXE", false);
        assert_eq!(choices.len(), 5);
        assert_eq!(choices[0].path, PathBuf::from("/one/two/three/four/five"));
        assert_eq!(choices[3].path, PathBuf::from("/one/two"));
        assert!(choices[..4].iter().all(|it| it.directory));
        assert!(!choices[4].directory);
        assert_eq!(pick("/game/test.exe", false).len(), 2);
        assert_eq!(pick("/game/test.exe", true).len(), 1);
        assert_eq!(pick("/game/test.rar", false).len(), 1);
    }
}
