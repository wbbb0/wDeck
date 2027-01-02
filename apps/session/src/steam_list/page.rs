use super::*;
use wdeck_protocol::{Emphasis, Field, Page};

fn back() -> Field {
    Field::new("list-back", "返回").cancel()
}
fn client() -> Field {
    Field::new("list-client", "在 Steam 看完整库")
        .jump()
        .glyph("steam")
}
fn confirm(key: &str, label: &str) -> Field {
    Field::new(key, label).confirm(Emphasis::Primary)
}

fn pagination(page: usize, count: usize, fields: &mut Vec<Field>) {
    if count > PAGE_SIZE {
        fields.extend(Field::page_buttons(
            "list-prev",
            "list-next",
            page,
            count.div_ceil(PAGE_SIZE),
        ));
    }
}

fn state_label(state: SteamPresenceKind) -> &'static str {
    match state {
        SteamPresenceKind::Installed => "已检测到本机安装",
        SteamPresenceKind::Working => "请在 Steam 查看安装或更新",
        SteamPresenceKind::Absent => "未检测到安装",
        SteamPresenceKind::Unknown => "安装状态待核实",
    }
}

fn last_import(data: &Content) -> Option<String> {
    let (via, at) = data.last_import?;
    let days = store::now().saturating_sub(at) / 86_400;
    let when = if days == 0 {
        "近 24 小时".into()
    } else {
        format!("{days} 天前")
    };
    Some(format!("上次导入 · {} · {when}", via.label()))
}

fn confirm_page(id: &str, title: &str, note: impl Into<String>, key: &str, label: &str) -> Page {
    Page::new(id, title).note(note).confirmation(
        Field::new("list-back", "返回"),
        Field::new(key, label),
        Emphasis::Primary,
    )
}

impl Core {
    pub(crate) fn steam_list_page(&self) -> Page {
        let mut page = self.steam_list.page(&self.games);
        page.error = self.steam_list.message.into();
        if let Some((_, kind)) = self.steam_list.busy {
            let label = match kind {
                BusyKind::Lists | BusyKind::Load => "正在读取清单",
                BusyKind::Undo => "正在读取恢复点",
                BusyKind::Import => "正在核对清单文件",
                BusyKind::Write => "正在保存清单",
                BusyKind::Scan => "正在检查本机 Steam 安装",
            };
            if kind != BusyKind::Scan
                || matches!(self.steam_list.screen, Screen::Games | Screen::Detail(_))
            {
                page = page.waiting(label);
            }
        } else if self
            .steam_list
            .pending
            .as_ref()
            .is_some_and(|pending| pending.viewer.is_some())
        {
            page = page.waiting("正在核实 Steam 和本机安装");
        }
        page
    }
}

impl State {
    fn change_line(
        &self,
        kind: super::changes::Change,
        id: u32,
        before: Option<&Game>,
        next: Option<&Game>,
    ) -> Field {
        let title = next
            .or(before)
            .map(|game| self.title(game))
            .unwrap_or_default();
        let mut detail = format!("AppID {id}");
        if let Some(before) = before {
            detail.push_str(&format!(
                " · 原 {} · {}",
                self.title(before),
                before.source.label()
            ));
        }
        if let Some(next) = next {
            detail.push_str(&format!(
                " · 新 {} · {}",
                self.title(next),
                next.source.label()
            ));
        }
        Field::new(
            format!("change-{id}"),
            format!("{} · {title}", kind.label()),
        )
        .note(detail)
        .readonly()
    }

    fn title(&self, game: &Game) -> String {
        game.title
            .clone()
            .or_else(|| {
                self.presence
                    .as_ref()?
                    .scan
                    .products
                    .get(&game.appid)?
                    .name
                    .clone()
            })
            .unwrap_or_else(|| format!("AppID {}", game.appid))
    }

    pub(super) fn library_game<'a>(
        &self,
        app: u32,
        records: &'a [db::Record],
    ) -> Option<&'a db::Record> {
        if self.status(app) != SteamPresenceKind::Installed
            || !self.presence.as_ref()?.game_entry(app)
            || !self.content.as_ref()?.games.contains_key(&app)
        {
            return None;
        }
        let app = app.to_string();
        let id = db::steam_id(&app)?;
        records
            .iter()
            .find(|record| record.install.id == id && record.steam.as_deref() == Some(app.as_str()))
    }

    fn page(&self, records: &[db::Record]) -> Page {
        let list_name = self
            .selected
            .as_ref()
            .map_or("Steam 游戏清单", |h| h.name.as_str());
        match &self.screen {
            Screen::Lists => {
                let mut fields: Vec<_> = self
                    .lists
                    .iter()
                    .map(|h| {
                        Field::new(format!("list-open/{}", h.id), &h.name)
                            .note(format!("{} 项", h.count))
                            .child()
                    })
                    .collect();
                fields.extend([
                    Field::new("list-new", "新建清单")
                        .child()
                        .off(self.lists.len() >= store::MAX_LISTS),
                    Field::new("list-new-import", "导入清单")
                        .child()
                        .off(self.lists.len() >= store::MAX_LISTS),
                    client(),
                    back(),
                ]);
                Page::new("steam-lists", "Steam 游戏清单")
                    .note("在本机整理游戏清单。当前账号的完整库由 Steam 展示。")
                    .fields(fields)
            }
            Screen::Games => {
                let Some(data) = &self.content else {
                    let restore = self.selected.as_ref().is_some_and(|h| h.restorable);
                    return Page::new("steam-list-empty", list_name).fields([
                        Field::new("list-restore", "核对导入前恢复点")
                            .child()
                            .off(!restore),
                        Field::new("list-delete", "删除本地清单").danger(),
                        back(),
                        client(),
                    ]);
                };
                let default = Browse::default();
                let browse = self.current_browse().unwrap_or(&default);
                let matched = self
                    .sorted
                    .0
                    .iter()
                    .filter(|row| browse.filter.allows(self.status(row.id)))
                    .filter(|row| {
                        row.name_key.contains(&browse.query) || row.app_key.contains(&browse.query)
                    });
                let count = matched.clone().count();
                let index = browse.page.min(count.saturating_sub(1) / PAGE_SIZE);
                let mut fields: Vec<_> = vec![
                    Field::new("list-query", "搜索标题或 AppID")
                        .value(&browse.query)
                        .keep_edit()
                        .edit(120),
                    Field::new("list-filter", "安装状态").keep_edit().choice(
                        ["全部", "未检测到安装", "本机已安装", "待核实及处理中"],
                        browse.filter as usize,
                    ),
                ];
                fields.extend(
                    matched
                        .skip(index * PAGE_SIZE)
                        .take(PAGE_SIZE)
                        .filter_map(|row| {
                            let id = row.id;
                            let game = data.games.get(&id)?;
                            Some(
                                Field::new(format!("list-app/{id}"), &row.name)
                                    .note(format!(
                                        "{} · {}",
                                        state_label(self.status(id)),
                                        game.source.label()
                                    ))
                                    .child(),
                            )
                        }),
                );
                if let Some(note) = last_import(data) {
                    fields.push(Field::new("last-import", "导入来源").note(note).readonly());
                }
                fields.extend([
                    Field::new("list-add", "添加游戏")
                        .child()
                        .off(data.games.len() >= input::MAX_GAMES),
                    Field::new("list-pick", "导入清单").jump(),
                    Field::new("list-scan", "检查本机安装"),
                    Field::new("list-name", "重命名清单").child(),
                    Field::new("list-restore", "恢复导入前的清单")
                        .child()
                        .off(!self.selected.as_ref().is_some_and(|h| h.restorable)),
                    Field::new("list-delete", "删除本地清单").danger(),
                    client(),
                    back(),
                ]);
                pagination(index, count, &mut fields);
                let mut page = Page::new("steam-list-games", list_name)
                    .fields(fields)
                    .note(format!("{count} 项 · 第 {} 页", index + 1));
                if let Some(id) = browse.selected {
                    let key = format!("list-app/{id}");
                    if page.field(&key).is_some() {
                        page.cursor = key;
                    }
                }
                page
            }
            Screen::Detail(id) => {
                let Some(game) = self.content.as_ref().and_then(|data| data.games.get(id)) else {
                    return Page::new("steam-list-empty-detail", list_name).fields([back()]);
                };
                let state = self.status(*id);
                let kind = self
                    .presence
                    .as_ref()
                    .and_then(|scan| scan.scan.products.get(id));
                let mut fields = vec![
                    Field::new("mark", "清单标注")
                        .note(game.source.label())
                        .readonly(),
                    Field::new("origin", "来源")
                        .note(game.origin.label())
                        .readonly(),
                    Field::new("local", "本机安装")
                        .note(state_label(state))
                        .readonly(),
                ];
                if kind.is_some_and(|kind| !kind.game) {
                    fields.push(Field::new("app-kind", "本机目录将该条目标为非游戏").readonly());
                } else if state == SteamPresenceKind::Installed {
                    match self.library_game(*id, records) {
                        Some(r) => fields.push(
                            Field::new(
                                "list-game-details",
                                if r.hidden {
                                    "查看已隐藏游戏"
                                } else {
                                    "查看游戏库条目"
                                },
                            )
                            .jump(),
                        ),
                        None => fields.push(Field::new("sync", "游戏库同步中").readonly()),
                    }
                } else if state == SteamPresenceKind::Absent {
                    fields.push(Field::new("list-install", "用 Steam 安装"));
                    if kind.is_none() {
                        fields.push(Field::new("app-kind", "条目类型待 Steam 核实").readonly());
                    }
                }
                fields.extend([
                    Field::new("list-scan", "检查本机安装"),
                    client(),
                    Field::new("list-edit", "编辑标题和标注").child(),
                    Field::new("list-remove", "从清单移除").danger(),
                    back(),
                ]);
                Page::new("steam-list-detail", self.title(game))
                    .fields(fields)
                    .note(format!("{} · AppID {id}", list_name))
            }
            Screen::Draft(draft) => {
                let is_game = matches!(draft.edit, Edit::Add | Edit::Game(_));
                let label = match draft.edit {
                    Edit::New => "新建清单",
                    Edit::ImportNew => "导入到新清单",
                    Edit::Name => "重命名清单",
                    Edit::Add => "添加游戏",
                    Edit::Game(_) => "编辑游戏",
                };
                let id = input::identifier(&draft.text);
                let valid = if is_game {
                    id.is_some()
                        && (draft.title.trim().is_empty()
                            || clean_label(&draft.title, 120).is_some())
                } else {
                    clean_label(&draft.text, 60).is_some()
                };
                if draft.reviewed {
                    let detail = if is_game {
                        format!(
                            "{} · AppID {} · {}",
                            draft.title.trim(),
                            id.map_or_else(String::new, |id| id.to_string()),
                            draft.source.label()
                        )
                    } else {
                        draft.text.trim().to_owned()
                    };
                    let next = if matches!(draft.edit, Edit::ImportNew) {
                        "选择本地清单文件"
                    } else {
                        "保存"
                    };
                    let mut page = confirm_page(
                        "steam-list-draft-confirm",
                        label,
                        detail,
                        "list-draft-save",
                        next,
                    );
                    if let Some(field) = page.fields.iter_mut().find(|f| f.key == "list-draft-save")
                    {
                        field.disabled = !valid;
                    }
                    return page;
                }
                let mut fields = Vec::new();
                if is_game {
                    let identity =
                        Field::new("list-text", "AppID 或 Steam 商店链接").value(&draft.text);
                    fields.push(if matches!(draft.edit, Edit::Game(_)) {
                        identity.readonly()
                    } else {
                        identity.keep_edit().edit(540)
                    });
                    let source = match draft.source {
                        Source::Owned => 0,
                        Source::Family => 1,
                        Source::Unknown => 2,
                    };
                    fields.push(
                        Field::new("list-title", "标题（可选）")
                            .value(&draft.title)
                            .keep_edit()
                            .edit(120),
                    );
                    fields.push(Field::new("list-source", "来源标注").keep_edit().choice(
                        [
                            Source::Owned.label(),
                            Source::Family.label(),
                            Source::Unknown.label(),
                        ],
                        source,
                    ));
                } else {
                    fields.push(
                        Field::new("list-text", "清单名称")
                            .value(&draft.text)
                            .keep_edit()
                            .edit(60),
                    );
                }
                if matches!(draft.edit, Edit::ImportNew) {
                    fields.push(Field::new("format", "本地清单格式").note(
                        "TXT 每行一个 AppID 或 Steam 商店链接。支持已有 GetOwnedGames 响应。wDeck JSON 示例 {\"version\":1,\"games\":[{\"appid\":4200000001}]}。").readonly());
                }
                fields.extend([confirm("list-draft-review", "核对").off(!valid), back()]);
                Page::new("steam-list-draft", label).fields(fields)
            }
            Screen::Pick(..) | Screen::PendingImport(_) => {
                Page::new("steam-list-pending", "导入 Steam 游戏清单").fields([back()])
            }
            Screen::Review(review, new_name, index, replacing) => {
                let preview = &review.preview;
                let changes = &review.changes;
                let before = if new_name.is_some() {
                    None
                } else {
                    self.content.as_ref().map(|data| &data.games)
                };
                let count = if *replacing {
                    changes.len()
                } else {
                    changes.added.len()
                };
                let problem_count = preview.invalid.len()
                    + preview.conflicts.len()
                    + preview.excluded.len()
                    + usize::from(preview.count_mismatch);
                let total = count + problem_count;
                let page_index = (*index).min(total.saturating_sub(1) / PAGE_SIZE);
                let start = page_index * PAGE_SIZE;
                let mut fields: Vec<_> = changes
                    .rows()
                    .take(count)
                    .skip(start)
                    .take(PAGE_SIZE)
                    .map(|(kind, id)| {
                        self.change_line(
                            kind,
                            id,
                            before.and_then(|games| games.get(&id)),
                            preview.games.get(&id),
                        )
                    })
                    .collect();
                let problems = preview
                    .invalid
                    .iter()
                    .map(|n| format!("第 {n} 项无效"))
                    .chain(
                        preview
                            .conflicts
                            .iter()
                            .map(|id| format!("AppID {id} 的记录冲突")),
                    )
                    .chain(
                        preview
                            .excluded
                            .iter()
                            .map(|id| format!("AppID {id} 是非游戏项目")),
                    )
                    .chain(
                        preview
                            .count_mismatch
                            .then(|| "Valve 响应的声明条数与文件不同".to_owned()),
                    );
                fields.extend(
                    problems
                        .enumerate()
                        .skip(start.saturating_sub(count))
                        .take(PAGE_SIZE.saturating_sub(fields.len()))
                        .map(|(n, message)| Field::new(format!("issue-{n}"), message).readonly()),
                );
                if *replacing {
                    fields.push(confirm("list-replace-yes", "确认替换"));
                } else {
                    fields.push(
                        confirm("list-merge", "合并合格的新游戏").off(changes.added.is_empty()),
                    );
                    if new_name.is_none() {
                        fields.push(
                            Field::new("list-replace", "核对并替换清单")
                                .danger()
                                .off(!preview.can_replace()),
                        );
                    }
                }
                fields.push(back());
                pagination(page_index, total, &mut fields);
                let target = new_name.as_deref().unwrap_or(list_name);
                let summary = if *replacing {
                    changes.summary()
                } else {
                    format!("新增 {}", changes.added.len())
                };
                let mut page = Page::new(
                    if *replacing {
                        "steam-list-replace"
                    } else {
                        "steam-list-import"
                    },
                    target,
                )
                .fields(fields)
                .note(format!(
                    "{} · {summary} · 重复 {} · 第 {} 页",
                    preview.origin.label(),
                    preview.duplicates,
                    page_index + 1
                ));
                if *replacing {
                    page.cursor = "list-back".into();
                }
                page
            }
            Screen::RemoveGame(id) => confirm_page(
                "steam-list-remove",
                "从本地清单移除？",
                format!("{list_name} · AppID {id}"),
                "list-remove-yes",
                "移除",
            ),
            Screen::RemoveList => confirm_page(
                "steam-list-delete",
                "删除本地 Steam 清单？",
                format!(
                    "{list_name} · {} 项及导入恢复点",
                    self.selected.as_ref().map_or(0, |h| h.count)
                ),
                "list-delete-yes",
                "删除本地清单",
            ),
            Screen::Undo(data, changes, index) => {
                let before = self.content.as_ref().map(|c| &c.games);
                let index = (*index).min(changes.len().saturating_sub(1) / PAGE_SIZE);
                let mut fields: Vec<_> = changes
                    .rows()
                    .skip(index * PAGE_SIZE)
                    .take(PAGE_SIZE)
                    .map(|(kind, id)| {
                        self.change_line(
                            kind,
                            id,
                            before.and_then(|g| g.get(&id)),
                            data.games.get(&id),
                        )
                    })
                    .collect();
                fields.extend([confirm("list-restore-yes", "确认恢复"), back()]);
                pagination(index, changes.len(), &mut fields);
                let source = self
                    .content
                    .as_deref()
                    .and_then(last_import)
                    .unwrap_or_else(|| "当前版本或导入时间待核实".into());
                let mut page = Page::new("steam-list-restore", "恢复到导入前")
                    .fields(fields)
                    .note(format!(
                        "{list_name} · {source}\n{} · 第 {} 页",
                        changes.summary(),
                        index + 1
                    ));
                page.cursor = "list-back".into();
                page
            }
            Screen::Install(receipt) => {
                let name = self
                    .content
                    .as_ref()
                    .and_then(|data| data.games.get(&receipt.app))
                    .map_or_else(
                        || format!("AppID {}", receipt.app),
                        |game| {
                            format!(
                                "{} · AppID {} · {}",
                                self.title(game),
                                game.appid,
                                game.source.label()
                            )
                        },
                    );
                confirm_page("steam-list-install", "用 Steam 安装？",
                    format!("{list_name} · {name}\nSteam 会使用当前登录的账号核对许可和家庭访问，随后显示安装位置和进度。"),
                    "list-install-yes", "交给 Steam")
            }
        }
    }
}
