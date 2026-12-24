//! The same directory navigation and embedded picker are used by Files and Import.
use crate::{hints, Action, Context, Panel};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use wdeck_protocol::*;

static SERIAL: AtomicU64 = AtomicU64::new(1);
#[derive(Default)]
pub struct Browser {
    pub path: PathBuf,
    pub entries: Vec<Item>,
    pub panel: Panel,
    pub hidden: bool,
    pub loading: bool,
    stack: Vec<PathBuf>,
    memory: HashMap<PathBuf, (PathBuf, usize)>,
    serial: u64,
    pub error: String,
    pub filter: String,
    pub picker: Option<Pick>,
    pub ready: bool,
}
pub enum Operation {
    Back,
    Menu,
    Select(PickedPath),
    None,
}
impl Browser {
    pub fn name(&self) -> String {
        if self.path.as_os_str().is_empty() {
            "位置".into()
        } else {
            self.path
                .file_name()
                .and_then(|p| p.to_str())
                .unwrap_or("文件系统")
                .into()
        }
    }
    pub fn selected(&self) -> Option<&Item> {
        let key = &self.panel.field()?.key;
        self.entries.get(key.parse::<usize>().ok()?)
    }
    fn remember(&mut self) {
        if let Some(item) = self.selected() {
            let path = item.path.clone();
            if self.memory.len() >= 100 {
                self.memory.clear();
            }
            self.memory
                .insert(self.path.clone(), (path, self.panel.offset));
        }
    }
    pub fn go(&mut self, c: &mut Context, path: PathBuf) {
        self.remember();
        if self.path != path {
            if self.stack.len() >= 64 {
                self.stack.remove(0);
            }
            self.stack.push(self.path.clone());
            self.filter.clear();
        }
        self.path = path;
        self.refresh(c);
    }
    pub fn refresh(&mut self, c: &mut Context) {
        self.remember();
        self.serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        self.loading = true;
        self.error.clear();
        self.entries.clear();
        self.rebuild();
        c.send(Command::Browse {
            serial: self.serial,
            path: self.path.clone(),
            hidden: self.hidden,
        });
    }
    pub fn receive(&mut self, result: Listing) {
        if self.serial == result.serial && self.path == Path::new(":nas") {
            self.path = result.path.clone();
        }
        if result.serial != self.serial || result.path != self.path {
            return;
        }
        self.ready = true;
        self.loading = false;
        self.error = if result.truncated {
            "当前目录仅显示前 5000 项".into()
        } else {
            result.error
        };
        self.entries = result.entries;
        self.rebuild();
        if let Some((path, offset)) = self.memory.get(&self.path) {
            if let Some(i) = self.entries.iter().position(|e| e.path == *path) {
                self.panel.locate(&i.to_string());
                self.panel.offset = *offset;
            }
        }
    }
    pub fn waiting_for(&self, serial: u64) -> bool {
        self.serial == serial
    }
    pub fn search(&mut self, q: String) {
        self.filter = q;
        self.rebuild();
    }
    fn rebuild(&mut self) {
        let title = match self.picker {
            Some(Pick::Source) => "选择游戏文件或文件夹",
            Some(Pick::Icon) => "选择图标",
            Some(Pick::Hero) => "选择横向背景",
            Some(Pick::Cover) => "选择竖版封面",
            Some(Pick::Entry) => "选择启动程序",
            Some(Pick::Save) => "选择存档目录",
            Some(Pick::Root) | Some(Pick::Directory) => "选择文件夹",
            None if self.path.as_os_str().is_empty() => "位置",
            None => "文件管理",
        };
        let mut page = Page::new("files", title).style(Style::Browser);
        page.note = if self.loading {
            "读取中…".into()
        } else if !self.filter.is_empty() {
            format!("搜索   {}", self.filter)
        } else if self.path.as_os_str().is_empty() {
            "本机与已挂载的存储".into()
        } else {
            self.path.to_string_lossy().into()
        };
        page.error = self.error.clone();
        let q = self.filter.to_lowercase();
        for (i, item) in self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| q.is_empty() || e.name.to_lowercase().contains(&q))
        {
            let info = if !item.detail.is_empty() {
                item.detail.clone()
            } else if item.directory {
                "文件夹".into()
            } else {
                item.size.map(crate::uri::bytes).unwrap_or_default()
            };
            page.push(
                Field::new(i.to_string(), &item.name)
                    .glyph(if item.directory { "folder" } else { "file" })
                    .value(info)
                    .action(),
            );
        }
        if page.fields.is_empty() && !self.loading {
            page.push(
                Field::new(
                    "empty",
                    if self.error.is_empty() {
                        "这里没有可显示的文件"
                    } else {
                        "无法列出文件"
                    },
                )
                .readonly(),
            );
        }
        self.panel = Panel::new(page);
    }
    pub fn up(&mut self, c: &mut Context) -> bool {
        if !self.filter.is_empty() {
            self.filter.clear();
            self.rebuild();
            return true;
        }
        if let Some(p) = self.stack.pop() {
            self.remember();
            self.path = p;
            self.refresh(c);
            true
        } else if !self.path.as_os_str().is_empty() {
            self.remember();
            self.path = PathBuf::new();
            self.refresh(c);
            true
        } else {
            false
        }
    }
    pub fn select(&self, current: bool) -> Option<PickedPath> {
        if self.loading {
            return None;
        }
        if current {
            return (!self.path.as_os_str().is_empty()).then(|| PickedPath {
                path: self.path.clone(),
                directory: true,
            });
        }
        let item = self.selected()?;
        let allowed = match self.picker {
            Some(Pick::Directory | Pick::Root | Pick::Save) => item.directory,
            Some(Pick::Icon | Pick::Cover | Pick::Hero | Pick::Entry) => !item.directory,
            _ => true,
        };
        allowed.then(|| PickedPath {
            path: item.path.clone(),
            directory: item.directory,
        })
    }
    pub fn handle(&mut self, c: &mut Context, event: Action) -> Operation {
        use Operation::*;
        let mut nav = match event {
            Action::Nav(nav) => nav,
            Action::Wheel(_, dy) => {
                self.panel.pan(-dy, false);
                return None;
            }
            Action::Gesture(op, _, dy) if op == "sheet-pan" => {
                self.panel.pan(dy, true);
                return None;
            }
            Action::Click(id) => {
                if !self.panel.locate(&id) {
                    return None;
                }
                Nav::A
            }
            Action::Context(id) => {
                if !self.panel.locate(&id) {
                    return None;
                }
                return Menu;
            }
            Action::Change(key, value) if key == "files.search" => {
                self.search(value);
                return None;
            }
            Action::Receive(Event::Browse(result)) => {
                self.receive(result);
                return None;
            }
            _ => return None,
        };
        if nav == Nav::Left {
            nav = Nav::B;
        }
        if nav == Nav::Right {
            nav = Nav::A;
        }
        match nav {
            Nav::Up | Nav::Down | Nav::Lt | Nav::Rt => {
                self.panel.step(nav);
            }
            Nav::B => {
                if !self.up(c) {
                    return Back;
                }
            }
            Nav::A => {
                if let Some(item) = self.selected() {
                    if item.directory {
                        self.go(c, item.path.clone());
                    } else if self.picker.is_none() {
                        return Menu;
                    } else if let Some(p) = self.select(false) {
                        return Select(p);
                    }
                } else if !self.error.is_empty() {
                    self.refresh(c);
                }
            }
            Nav::Y if self.picker.is_some() => {
                if let Some(p) = self.select(false) {
                    return Select(p);
                } else {
                    c.message("请选择可用项目");
                }
            }
            Nav::X | Nav::Y => return Menu,
            Nav::Search => c.edit("files.search", "搜索当前目录", &self.filter, 180, false),
            _ => {}
        }
        None
    }
    pub fn menu(&self, c: &mut Context, files: bool) {
        let mut p = Page::new(
            "file-actions",
            self.selected().map_or("文件管理", |it| &it.name),
        )
        .style(Style::Dialog);
        if files {
            p.push(
                Field::new("send", "发送到导入器")
                    .off(self.selected().is_none())
                    .action(),
            );
        }
        if !files
            && matches!(
                self.picker,
                Some(Pick::Source | Pick::Root | Pick::Directory | Pick::Save)
            )
        {
            p.push(
                Field::new("current", "选择当前目录")
                    .off(self.path.as_os_str().is_empty())
                    .action(),
            );
        }
        p.push(Field::new("roots", "所有位置").glyph("folder").action());
        p.push(Field::new("search", "搜索当前目录").action());
        p.push(Field::new("refresh", "重新读取").action());
        p.push(
            Field::new(
                "hidden",
                if self.hidden {
                    "隐藏点文件"
                } else {
                    "显示隐藏文件"
                },
            )
            .action(),
        );
        if files {
            p.push(Field::new("network", "网络存储"));
            p.push(Field::new("close", "关闭标签页").action());
        } else {
            p.push(Field::new("done", "返回向导").action());
        }
        c.show(p);
    }
    pub fn menu_action(&mut self, c: &mut Context, key: &str) -> Operation {
        match key {
            "roots" => self.go(c, PathBuf::new()),
            "search" => c.edit("files.search", "搜索当前目录", &self.filter, 180, false),
            "refresh" => self.refresh(c),
            "hidden" => {
                self.hidden = !self.hidden;
                self.refresh(c);
            }
            "send" | "current" => {
                if let Some(p) = self.select(key == "current") {
                    return Operation::Select(p);
                }
            }
            "done" => return Operation::Back,
            _ => {}
        }
        Operation::None
    }
    pub fn render(&mut self, c: &mut Context) {
        c.w.set_page(true);
        let content = c.render_panel(&mut self.panel, true);
        c.w.set_data(content);
        let picker = self.picker.is_some();
        let up = if self.path.as_os_str().is_empty() {
            "返回"
        } else {
            "上一级"
        };
        hints(
            &c.w,
            &[
                (Nav::B, up),
                (
                    Nav::A,
                    if self.selected().is_some_and(|it| !it.directory) {
                        "打开"
                    } else {
                        "进入"
                    },
                ),
                (Nav::X, if picker { "菜单" } else { "新建标签" }),
                (Nav::Y, if picker { "选择" } else { "菜单" }),
                (Nav::Lt, "回到顶部"),
                (Nav::Rt, "下翻"),
            ],
        );
    }
}
pub fn is_root(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_result_and_visible_selection() {
        let mut b = Browser {
            serial: 19,
            picker: Some(Pick::Cover),
            ..Default::default()
        };
        let mut r = Listing {
            serial: 18,
            path: PathBuf::new(),
            entries: vec![
                Item {
                    name: "a".into(),
                    directory: true,
                    ..Default::default()
                },
                Item {
                    name: "B.PNG".into(),
                    path: "/b".into(),
                    ..Default::default()
                },
            ],
            error: String::new(),
            truncated: false,
        };
        b.receive(r.clone());
        assert!(b.entries.is_empty());
        r.serial = 19;
        b.receive(r);
        assert_eq!(b.select(false), None);
        b.search("png".into());
        assert_eq!(
            b.select(false),
            Some(PickedPath {
                path: "/b".into(),
                directory: false,
            })
        );
        b.path = "/folder.rar".into();
        b.picker = Some(Pick::Source);
        assert!(b.select(true).unwrap().directory);
    }
}
