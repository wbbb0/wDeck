//! Inventory only. A UUID-shaped directory and an old job are useful clues,
//! never permission to attach a prefix or restore saves to a new installation.
use super::*;
use crate::pages::{View, STORAGE};
use std::{collections::BTreeMap, ffi::OsStr};
use uuid::Uuid;
use wdeck_storage::fs::Dir;

const PER_PAGE: usize = 24;
const LIMIT: usize = 8192;
#[derive(Default)]
struct Folders {
    prefix: bool,
    snapshots: bool,
}
#[derive(Default)]
pub(super) struct Inventory {
    entries: BTreeMap<Uuid, Folders>,
    partial: bool,
}

impl Inventory {
    pub(super) fn scan(prefixes: &std::path::Path, saves: &std::path::Path) -> Self {
        let mut result = Self::default();
        for (base, prefix) in [(prefixes, true), (saves, false)] {
            let Ok(parent) = Dir::open(base) else {
                result.partial = true;
                continue;
            };
            let Ok(entries) = parent.read_dir() else {
                result.partial = true;
                continue;
            };
            for (i, entry) in entries.enumerate() {
                if i == LIMIT {
                    result.partial = true;
                    break;
                }
                let Ok(entry) = entry else {
                    result.partial = true;
                    continue;
                };
                let name = entry.file_name();
                let Some(id) = name.to_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                    continue;
                };
                if name != id.to_string().as_str() {
                    continue;
                }
                let Ok(root) = parent.child(&name) else {
                    result.partial = true;
                    continue;
                };
                let child = if prefix { "pfx" } else { "snapshots" };
                match root.child(OsStr::new(child)) {
                    Ok(dir) => {
                        if !prefix {
                            match dir.read_dir().and_then(|mut d| d.next().transpose()) {
                                Ok(Some(_)) => {}
                                Ok(None) => continue,
                                Err(_) => {
                                    result.partial = true;
                                    continue;
                                }
                            }
                        }
                        let f = result.entries.entry(id).or_default();
                        if prefix {
                            f.prefix = true
                        } else {
                            f.snapshots = true
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => result.partial = true,
                }
            }
        }
        result
    }
}

#[derive(Default)]
pub(super) struct LegacyView {
    serial: u64,
    pending: bool,
    data: Option<Inventory>,
    offset: usize,
}
impl LegacyView {
    pub(super) fn leave(&mut self) {
        self.pending = false;
        self.data = None;
        self.offset = 0;
    }

    fn page(&self, games: &[db::Record]) -> Page {
        let mut page = Page::new("legacy", "未关联的本地数据");
        if self.pending {
            return page.note("正在检查前缀与快照目录…");
        }
        page.push(Field::new("refresh", "重新检查").action());
        let Some(data) = &self.data else {
            return page.note("检查队列繁忙，请稍后再试");
        };
        let known = games.iter().map(|g| g.install.id).collect::<HashSet<_>>();
        let rows = data
            .entries
            .iter()
            .filter(|(id, _)| !known.contains(id))
            .collect::<Vec<_>>();
        let count = rows.len();
        let offset = self
            .offset
            .min(count.saturating_sub(1) / PER_PAGE * PER_PAGE);
        page.note = match (count, data.partial) {
            (_, true) => format!("检查不完整 · 已找到 {count} 项，只列出目录"),
            (0, _) => "没有找到未关联的前缀或快照目录".into(),
            _ => format!("{count} 项 · 仅供核对，未验证内容，不会自动关联"),
        };
        if offset > 0 {
            page.push(Field::new("previous", "上一页").action());
        }
        for (id, folders) in rows.into_iter().skip(offset).take(PER_PAGE) {
            let label = match (folders.prefix, folders.snapshots) {
                (true, true) => "前缀与快照目录",
                (true, _) => "前缀目录",
                _ => "快照目录",
            };
            page.push(
                Field::new(format!("folder-{id}"), label)
                    .note(id.to_string())
                    .readonly(),
            );
        }
        if offset + PER_PAGE < count {
            page.push(Field::new("next", "下一页").action());
        }
        page
    }
}
impl Core {
    pub(super) fn legacy_page(&self) -> Page {
        let Ok(mut known) = db::detached(&self.db) else {
            return Page::new("legacy", "未关联的本地数据").note("暂时无法核对已保留的游戏");
        };
        known.extend_from_slice(&self.games);
        self.monitor.legacy.page(&known)
    }
    pub(super) fn legacy_request(&mut self, key: &str) {
        let view = &mut self.monitor.legacy;
        match key {
            "next" => view.offset = view.offset.saturating_add(PER_PAGE),
            "previous" => view.offset = view.offset.saturating_sub(PER_PAGE),
            "refresh" if !view.pending => {
                view.offset = 0;
                view.serial += 1;
                view.pending = self.workers.queue(Work::Legacy(view.serial));
                if !view.pending {
                    view.data = None;
                }
            }
            _ => {}
        }
    }
    pub(super) fn legacy_complete(&mut self, ticket: u64, data: Inventory) -> Result<()> {
        let view = &mut self.monitor.legacy;
        if view.pending && view.serial == ticket {
            view.data = Some(data);
            view.pending = false;
            if self.pages.view(STORAGE) == Some(View::Legacy) {
                self.render_page(STORAGE)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_is_read_only_and_does_not_follow_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let prefixes = root.path().join("prefixes");
        let saves = root.path().join("saves");
        let id = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        let snap = saves.join(&id).join("snapshots");
        fs::create_dir_all(&snap)?;
        fs::write(snap.join("unknown"), "leave me")?;
        fs::create_dir_all(prefixes.join(&id).join("pfx"))?;
        fs::create_dir_all(saves.join(&other).join("snapshots"))?;
        std::os::unix::fs::symlink(prefixes.join(&id), prefixes.join(&other))?;
        let data = Inventory::scan(&prefixes, &saves);
        assert_eq!(data.entries.len(), 1);
        assert!(data.partial);
        let view = LegacyView {
            data: Some(data),
            ..Default::default()
        };
        let p = view.page(&[]);
        assert!(p
            .fields
            .iter()
            .any(|f| f.detail == id && f.disabled && f.label.contains("前缀与快照")));
        assert_eq!(fs::read_to_string(snap.join("unknown"))?, "leave me");
        Ok(())
    }
}
