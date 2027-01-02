use super::*;
use std::path::Path;
use wdeck_storage::patch::{Action, Change, Preview};

pub(super) fn summary(
    game: &str,
    source: &Path,
    parent: &str,
    target: &Path,
    subdirectory: Option<&Path>,
    input: u64,
    plan: Option<&Preview>,
) -> Page {
    let mut page = Page::new("patch.preview", "安装补丁")
        .note("同名文件会被替换，其他文件保留。此操作不备份，无法撤销。")
        .fields([
            Field::new("patch.game", "游戏").value(game).readonly(),
            Field::new("patch.source", "补丁来源")
                .note(source.display().to_string())
                .readonly(),
            Field::new("patch.parent", "选取位置")
                .note(parent)
                .readonly(),
            Field::new("patch.destination", "安装到")
                .note(target.display().to_string())
                .readonly(),
        ]);
    let back = Field::new("back", "返回修改").cancel();
    let location = Field::new("patch.target", "更改安装目录")
        .child()
        .footer(Nav::X, Emphasis::Normal);
    let Some(plan) = plan else {
        page.note = "未通过安装检查，请返回修改或更改安装目录。".into();
        page.push(back);
        page.push(location);
        return page;
    };
    page.push(
        Field::new("patch.details", "查看写入明细")
            .value(format!(
                "{} 个文件 · {} 个目录",
                plan.added + plan.replaced,
                plan.directories
            ))
            .note(format!(
                "新增 {} 个文件 · 替换 {} 个文件",
                plan.added, plan.replaced
            ))
            .child(),
    );
    page.push(
        Field::new("patch.space", "游戏盘预计峰值空间")
            .value(amount(plan.peak_bytes))
            .note(format!("写入 {}，已计入暂存和预留空间", amount(plan.bytes)))
            .readonly(),
    );
    if input != 0 {
        page.push(
            Field::new("patch.archive", "解压暂存空间")
                .value(amount(input.saturating_add(plan.bytes)))
                .note(format!(
                    "归档输入 {} · 解压内容 {}",
                    amount(input),
                    amount(plan.bytes)
                ))
                .readonly(),
        );
    }
    // Archive members in Preview refer to the private extraction. Display
    // paths relative to P using the same T/relative relationship as storage.
    if let Some(change) = plan.changes.first() {
        if let Ok(relative) = change
            .destination
            .strip_prefix(subdirectory.unwrap_or(Path::new("")))
        {
            page.push(
                Field::new("patch.example", "写入示例（相对游戏目录）")
                    .note(format!(
                        "{} → {}",
                        relative.display(),
                        change.destination.display()
                    ))
                    .readonly(),
            );
        }
    }
    page.push(back);
    page.push(location);
    page.push(Field::new("patch.install", "安装补丁").confirm(Emphasis::Danger));
    page
}

const LIMIT: usize = 36;

// Planner visits each selected directory immediately before its subtree.
// Skip that contiguous subtree without rescanning it or duplicating a large
// preview as another tree. Keep only previous page boundaries for Back.
struct Directory {
    parent: Option<usize>,
    start: usize,
    end: usize,
    previous: Vec<usize>,
}

impl Directory {
    fn rows<'a>(
        &self,
        plan: &'a Preview,
    ) -> impl Iterator<Item = (usize, &'a Change, usize)> + use<'a> {
        let mut cursor = self.start;
        let end = self.end;
        std::iter::from_fn(move || {
            if cursor >= end {
                return None;
            }
            let row = cursor;
            let change = &plan.changes[row];
            cursor += 1;
            if matches!(
                change.action,
                Action::CreateDirectory | Action::MergeDirectory
            ) {
                cursor += plan.changes[cursor..end]
                    .partition_point(|c| c.destination.starts_with(&change.destination));
            }
            Some((row, change, cursor))
        })
        .take(LIMIT)
    }
}

pub(super) struct Details(Vec<Directory>);

impl Details {
    pub(super) fn new(plan: &Preview) -> Self {
        Self(vec![Directory {
            parent: None,
            start: 0,
            end: plan.changes.len(),
            previous: vec![],
        }])
    }

    pub(super) fn back(&mut self) -> bool {
        if self.0.len() > 1 {
            self.0.pop();
            true
        } else {
            false
        }
    }

    pub(super) fn page(&self, plan: &Preview) -> Page {
        let dir = self.0.last().expect("preview root");
        let name = dir.parent.map_or_else(
            || "安装目录".into(),
            |i| plan.changes[i].destination.display().to_string(),
        );
        let mut page = Page::new(format!("patch.details.{}", dir.start), "写入明细").note(name);
        let mut next = false;
        for (i, change, after) in dir.rows(plan) {
            next = after < dir.end;
            let field = Field::new(
                format!("patch.entry.{i}"),
                change
                    .destination
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
            );
            page.push(match change.action {
                Action::CreateDirectory => field.value("创建目录").glyph("folder").child(),
                Action::MergeDirectory => field.value("合并目录").glyph("folder").child(),
                Action::Add => field.value("新增").readonly(),
                Action::Replace => field.value("替换").readonly(),
            });
        }
        if dir.start == dir.end {
            page.push(Field::new("patch.empty", "空目录").readonly());
        }
        if !dir.previous.is_empty() || next {
            let index = dir.previous.len();
            for field in Field::page_buttons(
                "patch.prev",
                "patch.next",
                index,
                index + 1 + usize::from(next),
            ) {
                page.push(field);
            }
        }
        page.push(Field::new("back", "返回").cancel());
        page
    }

    pub(super) fn act(&mut self, plan: &Preview, key: &str) {
        let dir = self.0.last_mut().expect("preview root");
        match key {
            "patch.prev" => {
                if let Some(previous) = dir.previous.pop() {
                    dir.start = previous;
                }
            }
            "patch.next" => {
                if let Some((_, _, next)) =
                    dir.rows(plan).last().filter(|(_, _, next)| *next < dir.end)
                {
                    dir.previous.push(dir.start);
                    dir.start = next;
                }
            }
            _ => {
                let Some(row) = key
                    .strip_prefix("patch.entry.")
                    .and_then(|i| i.parse::<usize>().ok())
                else {
                    return;
                };
                let found = dir.rows(plan).find(|(i, c, _)| {
                    *i == row
                        && matches!(c.action, Action::CreateDirectory | Action::MergeDirectory)
                });
                if let Some((i, _, end)) = found {
                    self.0.push(Directory {
                        parent: Some(i),
                        start: i + 1,
                        end,
                        previous: vec![],
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_storage::{
        patch::{Folder, Target},
        Cancellation, Limits, RootIdentity,
    };

    #[test]
    fn write_permission_is_exclusive_to_the_summary_not_the_detail_tree() -> Result<()> {
        if !crate::test_process::isolated()? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("patch");
        let game = tmp.path().join("game");
        fs::create_dir_all(source.join("Data/Empty"))?;
        fs::create_dir_all(game.join("Game/Data"))?;
        let target = game.join("Game");
        fs::write(target.join("Data/x"), "old")?;
        fs::write(source.join("Data/x"), "replacement")?;
        for i in 0..(LIMIT + 3) {
            fs::write(source.join(format!("{i}.dat")), "new")?;
        }
        let cancel = Cancellation::default();
        let folder = Folder::scan(
            &source,
            &RootIdentity::capture(&source)?,
            Limits::default(),
            &cancel,
        )?;
        let ids: Vec<_> = folder
            .index()
            .children(None)?
            .iter()
            .map(|m| m.id)
            .collect();
        let plan = folder.preview(
            None,
            &ids,
            Target {
                game: &game,
                origin: &RootIdentity::capture(&game)?,
                subdirectory: Some((Path::new("Game"), &RootIdentity::capture(&target)?)),
            },
            &cancel,
        )?;
        let page = summary(
            "Game",
            &source,
            "补丁根目录",
            &target,
            Some(Path::new("Game")),
            0,
            Some(&plan),
        );
        let blocked = summary("Game", &source, "补丁根目录", &target, None, 0, None);
        assert!(
            blocked.field("patch.install").is_none() && blocked.field("patch.details").is_none()
        );
        assert_eq!(
            blocked.field("patch.target").unwrap().control,
            Control::Link
        );
        assert_eq!(
            blocked.field("patch.target").unwrap().footer.unwrap().nav,
            Nav::X
        );
        let footer = page.field("patch.install").unwrap().footer.unwrap();
        assert_eq!(footer.nav, Nav::Y);
        assert_eq!(footer.emphasis, Emphasis::Danger);
        let mut detail = Details::new(&plan);
        let first = detail.page(&plan);
        assert!(first.field("patch.install").is_none());
        assert!(first.field("patch.entry.1").is_none());
        detail.act(&plan, "patch.next");
        assert!(detail.page(&plan).field("patch.entry.0").is_none());
        detail.act(&plan, "patch.prev");
        assert_eq!(detail.page(&plan), first);
        detail.act(&plan, "patch.entry.0");
        let nested = detail.page(&plan);
        assert_eq!(nested.field("patch.entry.2").unwrap().value, "替换");
        assert!(nested.field("patch.entry.3").is_none());
        detail.act(&plan, "patch.entry.1");
        assert!(detail.page(&plan).field("patch.empty").is_some());
        assert!(detail.back());
        assert_eq!(detail.page(&plan), nested);
        assert!(detail.back());
        assert!(!detail.back());
        assert_eq!(fs::read(target.join("Data/x"))?, b"old");
        Ok(())
    }
}
