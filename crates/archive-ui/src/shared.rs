use super::*;
use wdeck_protocol::Style;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedChange {
    pub name: String,
    pub before: u64,
    pub after: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedCandidate {
    pub id: Uuid,
    pub title: String,
    pub changes: Vec<SharedChange>,
}

#[derive(Default)]
pub(super) struct Shared {
    pub candidate: Option<SharedCandidate>,
    pub busy: bool,
    detail: bool,
    offset: usize,
    confirm: Option<bool>,
}

impl Shared {
    pub fn update(&mut self, candidate: Option<SharedCandidate>, busy: bool) -> bool {
        if self.candidate == candidate && self.busy == busy {
            return false;
        }
        if self.candidate != candidate {
            self.detail = false;
            self.offset = 0;
        }
        self.confirm = None;
        self.candidate = candidate;
        self.busy = busy;
        true
    }

    pub fn back(&mut self) -> bool {
        if self.confirm.take().is_some() {
            return true;
        }
        std::mem::take(&mut self.detail)
    }

    pub fn pending(&self) -> bool {
        self.confirm.is_some()
    }

    pub fn page(&self, owner: ViewRef, revision: u64, attached: bool) -> Option<Page> {
        let candidate = self.candidate.as_ref()?;
        if !self.detail {
            return None;
        }
        let mut page =
            Page::new(format!("saves:{}", owner.install), "待恢复存档").style(Style::Reader);
        page.revision = revision;
        if let Some(apply) = self.confirm {
            page.title = if apply {
                "确认恢复存档"
            } else {
                "删除待恢复存档"
            }
            .into();
            return Some(
                page.note(if apply {
                    "将用已查看的回传文件替换本机对应进度，其余文件保留。"
                } else {
                    "仅删除这份待恢复内容，不改变当前游戏进度。"
                })
                .confirmation(
                    Field::new("shared-cancel", "取消"),
                    Field::new(
                        "shared-confirm",
                        if apply {
                            "恢复这些进度"
                        } else {
                            "删除待恢复内容"
                        },
                    ),
                    Emphasis::Danger,
                ),
            );
        }
        page.note = format!(
            "{} · {} 个文件{}",
            candidate.title,
            candidate.changes.len(),
            if self.busy { " · 正在处理" } else { "" }
        );
        page.body = candidate
            .changes
            .iter()
            .skip(self.offset)
            .take(PAGE)
            .map(|change| {
                format!(
                    "{}\n{} 字节 → {} 字节",
                    change.name, change.before, change.after
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if self.offset > 0 {
            page.push(Field::new("shared-previous", "上一页变更").action());
        }
        let more = self.offset + PAGE < candidate.changes.len();
        if more {
            page.push(Field::new("shared-next", "下一页变更").action());
        } else {
            page.push(
                Field::new("shared-apply", "应用待恢复存档")
                    .action()
                    .unavailable_if(
                        !attached || self.busy,
                        if !attached {
                            "重新导入并关联原游戏后可恢复"
                        } else {
                            "请等待当前存档操作完成"
                        },
                    ),
            );
        }
        page.push(
            Field::new("shared-delete", "删除待恢复内容")
                .action()
                .danger()
                .off(self.busy),
        );
        page.push(Field::new("shared-back", "返回存档管理").cancel());
        Some(page)
    }

    pub fn entry(&self) -> Option<Field> {
        self.candidate.as_ref().map(|candidate| {
            Field::new("shared-open", "待恢复存档")
                .note(format!(
                    "{} · {} 个文件",
                    candidate.title,
                    candidate.changes.len()
                ))
                .action()
        })
    }

    pub fn edit(&mut self, owner: ViewRef, revision: u64, key: &str) -> Option<Outcome> {
        let candidate = self.candidate.as_ref()?;
        match key {
            "shared-open" => {
                self.detail = true;
                self.offset = 0;
            }
            "shared-back" => {
                self.back();
            }
            "shared-next" => self.offset += PAGE,
            "shared-previous" => self.offset = self.offset.saturating_sub(PAGE),
            "shared-apply" => self.confirm = Some(true),
            "shared-delete" => self.confirm = Some(false),
            "shared-cancel" => {
                self.confirm = None;
            }
            "shared-confirm" => {
                let apply = self.confirm.take()?;
                return Some(Outcome::SharedRestore {
                    owner,
                    revision,
                    id: candidate.id,
                    apply,
                });
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate(id: Uuid, count: usize) -> SharedCandidate {
        SharedCandidate {
            id,
            title: "回传进度".into(),
            changes: (0..count)
                .map(|i| SharedChange {
                    name: format!("进度/{i}.sav"),
                    before: i as u64,
                    after: i as u64 + 10,
                })
                .collect(),
        }
    }

    #[test]
    fn full_changes_are_paged_before_apply_and_unattached_only_deletes() {
        let owner = ViewRef {
            install: Uuid::new_v4(),
            generation: 1,
        };
        let mut shared = Shared::default();
        shared.update(Some(candidate(Uuid::new_v4(), PAGE + 1)), false);
        shared.edit(owner, 1, "shared-open");
        let first = shared.page(owner, 2, true).unwrap();
        assert_eq!(first.body.matches(" 字节 → ").count(), PAGE);
        assert!(first.field("shared-apply").is_none());
        shared.edit(owner, 2, "shared-next");
        let last = shared.page(owner, 3, true).unwrap();
        assert_eq!(last.body.matches(" 字节 → ").count(), 1);
        assert!(last.field("shared-apply").is_some_and(|f| !f.disabled));
        assert!(
            shared
                .page(owner, 3, false)
                .unwrap()
                .field("shared-apply")
                .unwrap()
                .disabled
        );
        shared.update(shared.candidate.clone(), true);
        assert!(
            shared
                .page(owner, 4, true)
                .unwrap()
                .field("shared-delete")
                .unwrap()
                .disabled
        );
    }

    #[test]
    fn candidate_replacement_revokes_confirmation_and_stale_page() -> Result<()> {
        let mut archive = Archives::open(PathBuf::new())?;
        let install = Uuid::new_v4();
        archive.view(install, None, false);
        let owner = archive.view_ref(install).unwrap();
        let first_id = Uuid::new_v4();
        archive.shared_candidate(install, Some(candidate(first_id, 1)), false);
        let revision = archive.page(install).unwrap().revision;
        archive.edit(owner, revision, "shared-open", String::new())?;
        let revision = archive.page(install).unwrap().revision;
        archive.edit(owner, revision, "shared-delete", String::new())?;
        let confirmation = archive.page(install).unwrap().revision;
        assert!(archive.busy_for_repair(install));
        archive.shared_candidate(install, Some(candidate(Uuid::new_v4(), 1)), false);
        assert!(archive
            .edit(owner, confirmation, "shared-confirm", String::new())?
            .is_empty());
        assert!(!archive.busy_for_repair(install));
        let revision = archive.page(install).unwrap().revision;
        archive.edit(owner, revision, "shared-open", String::new())?;
        let revision = archive.page(install).unwrap().revision;
        archive.edit(owner, revision, "shared-delete", String::new())?;
        let revision = archive.page(install).unwrap().revision;
        let result = archive.edit(owner, revision, "shared-confirm", String::new())?;
        assert!(
            matches!(result.as_slice(), [Outcome::SharedRestore { owner: current, revision: inner, apply: false, .. }] if *current == owner && *inner == revision)
        );
        assert!(!archive.busy_for_repair(install));
        assert!(archive
            .edit(owner, revision, "shared-confirm", String::new())?
            .is_empty());
        archive.close_view(install);
        assert!(!archive.current_revision(owner, revision));
        Ok(())
    }
}
