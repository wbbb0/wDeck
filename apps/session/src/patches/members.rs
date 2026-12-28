//! A row is an offset into a single, immutable inventory, never a path from
//! the UI. Only direct children of the first selected directory can be changed.
use super::*;
use wdeck_storage::patch::{Index, MemberId};

const WINDOW: usize = 96;

#[derive(Default)]
struct Level {
    parent: Option<MemberId>,
    cursor: usize,
}

impl Level {
    fn window(&self, total: usize) -> std::ops::Range<usize> {
        // Members use explicit page links. Toggling the last row must not
        // silently replace most of the visible list with a new window.
        let start = self.cursor / WINDOW * WINDOW;
        start..(start + WINDOW).min(total)
    }
}

struct Selection {
    parent: Option<MemberId>,
    // Indexed by the complete children slice of the immutable parent.
    // No hash-table growth or member clones on an individual toggle.
    checked: Vec<bool>,
    count: usize,
}

#[derive(Default)]
pub(super) struct Members {
    level: Level,
    trail: Vec<Level>,
    selected: Option<Selection>,
}

#[derive(PartialEq, Debug)]
pub(super) enum Back {
    Ask,
    Up,
    Exit,
}

impl Members {
    pub(super) fn parent(&self) -> Option<MemberId> {
        self.level.parent
    }

    pub(super) fn has_selection(&self) -> bool {
        self.selected.is_some()
    }

    pub(super) fn path(&self, index: &Index) -> Result<String> {
        match self.parent() {
            Some(id) => Ok(index.member(id)?.path.to_string_lossy().into_owned()),
            None => Ok("补丁根目录".into()),
        }
    }

    fn editable(&self) -> bool {
        self.selected
            .as_ref()
            .is_none_or(|s| s.parent == self.parent())
    }

    pub(super) fn ids(&self, index: &Index) -> Result<Vec<MemberId>> {
        let selection = self.selected.as_ref().context("empty patch selection")?;
        ensure!(self.editable(), "selection belongs to another level");
        let layer = index.children(self.parent())?;
        ensure!(layer.len() == selection.checked.len(), "stale patch layer");
        let mut ids = Vec::with_capacity(selection.count);
        ids.extend(
            layer
                .iter()
                .zip(&selection.checked)
                .filter_map(|(m, &yes)| yes.then_some(m.id)),
        );
        Ok(ids)
    }

    pub(super) fn show(
        &self,
        index: &Index,
        ticket: PatchTicket,
        source: &str,
    ) -> Result<PatchPicker> {
        let layer = index.children(self.parent())?;
        let slice = self.level.window(layer.len());
        let editable = self.editable();
        let rows = slice
            .clone()
            .map(|i| {
                let m = &layer[i];
                PatchRow {
                    name: m
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    detail: m.bytes.map_or_else(|| "文件夹".into(), amount),
                    directory: m.bytes.is_none(),
                    selectable: editable,
                    selected: editable && self.selected.as_ref().is_some_and(|s| s.checked[i]),
                }
            })
            .collect();
        let count = self.selected.as_ref().map_or(0, |s| s.count);
        Ok(PatchPicker {
            ticket,
            title: "选择补丁内容".into(),
            subtitle: format!("{source} · {}", self.path(index)?),
            note: if !editable {
                "仅供查看，请返回已勾选的目录修改选择".into()
            } else if layer.is_empty() {
                "此目录为空".into()
            } else {
                format!(
                    "已选 {count} / {} 项 · 选中文件夹将包含全部内容",
                    layer.len()
                )
            },
            start: slice.start,
            total: layer.len(),
            cursor: self.level.cursor,
            content: PatchContent::Rows {
                mode: PatchMode::Members,
                rows,
                current: false,
                select_all: editable && !layer.is_empty(),
                all_selected: editable && count > 0 && count == layer.len(),
                done: editable && count > 0,
                hidden: true,
            },
        })
    }

    pub(super) fn act(&mut self, index: &Index, action: PatchAction) -> Result<bool> {
        let layer = index.children(self.parent())?;
        let total = layer.len();
        match action {
            PatchAction::Page(i) if i < total => self.level.cursor = i,
            PatchAction::SelectAll if self.editable() && total > 0 => {
                self.selected = if self.selected.as_ref().is_some_and(|s| s.count == total) {
                    None
                } else {
                    Some(Selection {
                        parent: self.parent(),
                        checked: vec![true; total],
                        count: total,
                    })
                };
            }
            PatchAction::Open(i) | PatchAction::Select(i)
                if self.level.window(total).contains(&i) =>
            {
                let member = &layer[i];
                if matches!(action, PatchAction::Open(_)) && member.bytes.is_none() {
                    self.level.cursor = i;
                    self.trail.push(std::mem::replace(
                        &mut self.level,
                        Level {
                            parent: Some(member.id),
                            cursor: 0,
                        },
                    ));
                } else if self.editable() {
                    self.level.cursor = i;
                    let selection = self.selected.get_or_insert_with(|| Selection {
                        parent: self.level.parent,
                        checked: vec![false; total],
                        count: 0,
                    });
                    selection.checked[i] = !selection.checked[i];
                    if selection.checked[i] {
                        selection.count += 1;
                    } else {
                        selection.count -= 1;
                        if selection.count == 0 {
                            self.selected = None;
                        }
                    }
                } else {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn back(&mut self, clear: bool) -> Back {
        if self.editable() && self.selected.is_some() {
            if !clear {
                return Back::Ask;
            }
            self.selected = None;
        }
        if let Some(parent) = self.trail.pop() {
            self.level = parent;
            Back::Up
        } else {
            Back::Exit
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_storage::{Cancellation, Limits};

    fn snapshot() -> Result<Index> {
        let mut headers = vec![
            ("Data/child".into(), Some(9)),
            ("Empty".into(), None),
            (".hidden".into(), Some(0)),
        ];
        headers.extend((0..229).map(|n| (format!("file{n}"), Some(1))));
        let count = headers.len();
        Index::from_archive(
            headers.into_iter().map(Ok),
            count,
            Limits::default(),
            &Cancellation::default(),
        )
    }

    #[test]
    fn select_all_includes_unseen_rows_empty_directories_and_hidden_files() -> Result<()> {
        let index = snapshot()?;
        let mut members = Members::default();
        assert!(members.ids(&index).is_err());
        assert!(!members.act(&index, PatchAction::Open(231))?);
        assert!(members.act(&index, PatchAction::SelectAll)?);
        let all = members.ids(&index)?;
        assert_eq!(all.len(), 232);
        assert_eq!(index.member(all[1])?.path.to_str(), Some("Empty"));
        assert_eq!(index.member(all[2])?.path.to_str(), Some(".hidden"));
        assert!(members.act(&index, PatchAction::Page(231))?);
        assert!(!members.act(&index, PatchAction::Select(1))?);
        assert!(members.act(&index, PatchAction::Open(231))?);
        assert_eq!(members.ids(&index)?, all[..231]);
        assert!(members.act(&index, PatchAction::SelectAll)?);
        assert!(members.act(&index, PatchAction::SelectAll)?);
        assert!(members.ids(&index).is_err());
        assert_eq!(members.back(false), Back::Exit);
        Ok(())
    }

    #[test]
    fn selected_layer_stays_locked_while_descendants_are_read_only() -> Result<()> {
        let index = snapshot()?;
        let mut members = Members::default();
        assert!(members.act(&index, PatchAction::Select(0))?);
        let selected = members.ids(&index)?;
        assert!(members.act(&index, PatchAction::Open(0))?);
        for action in [
            PatchAction::Open(0),
            PatchAction::Select(0),
            PatchAction::SelectAll,
        ] {
            assert!(!members.act(&index, action)?);
        }
        assert!(members.ids(&index).is_err());
        assert_eq!(members.back(false), Back::Up);
        assert_eq!(members.ids(&index)?, selected);
        assert_eq!(members.back(false), Back::Ask);
        assert!(members.act(&index, PatchAction::Select(0))?);
        assert!(members.act(&index, PatchAction::Open(0))?);
        assert!(members.act(&index, PatchAction::SelectAll)?);
        assert_eq!(members.back(false), Back::Ask);
        assert_eq!(members.back(true), Back::Up);
        assert!(members.ids(&index).is_err());
        Ok(())
    }
}
