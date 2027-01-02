use super::*;

const PAGE: usize = 32;

struct Row {
    field: Field,
    bytes: u64,
    children: Vec<u64>,
}

impl Row {
    fn new(
        key: impl Into<String>,
        label: impl Into<String>,
        detail: impl Into<String>,
        bytes: u64,
    ) -> Self {
        Self {
            field: Field::new(key, label).child().note(detail),
            bytes,
            children: vec![],
        }
    }
    fn jump(mut self) -> Self {
        self.field = self.field.jump();
        self
    }
    fn group(part: Part, rows: &[Row]) -> Self {
        let mut row = Self::new(
            part.key(),
            part.title(),
            format!("{} 款游戏", rows.len()),
            total(rows),
        );
        row.children = rows.iter().take(PAGE).map(|r| r.bytes).collect();
        row
    }
}

fn total(rows: &[Row]) -> u64 {
    rows.iter().fold(0u64, |n, r| n.saturating_add(r.bytes))
}

fn sort(rows: &mut [Row]) {
    rows.sort_by_key(|r| std::cmp::Reverse(r.bytes));
}

fn kind(r: &Record) -> &'static str {
    if r.steam.is_some() {
        "Steam"
    } else if r.install.managed_location() {
        "托管安装"
    } else {
        "未托管"
    }
}

fn buttons(p: &mut Page, start: usize, count: usize) {
    if start > 0 {
        p.push(Field::new("prev", "上一页").action());
    }
    if start + PAGE < count {
        p.push(Field::new("next", "下一页").action());
    }
}

fn offset(start: usize, count: usize) -> usize {
    start.min(count.saturating_sub(1) / PAGE * PAGE)
}

fn distribution(
    v: &index::Volume,
    mut groups: Vec<Row>,
    mut other: Vec<Row>,
    full: bool,
) -> (Vec<Row>, Vec<Row>) {
    let used = v
        .total
        .saturating_sub(v.available)
        .saturating_sub(v.reserved);
    let rest = used
        .saturating_sub(total(&groups))
        .saturating_sub(total(&other));
    other.push(Row::new(
        "unclassified",
        "系统与未归类",
        "含文件系统开销和无法访问的项目",
        rest,
    ));
    sort(&mut other);
    let mut row = Row::new(
        "other",
        "其他文件与系统",
        "下载、资料与未归类空间",
        total(&other),
    );
    row.children = other.iter().map(|r| r.bytes).collect();
    groups.push(row);
    if full {
        groups.push(Row::new("free", "可用空间", "可供新安装使用", v.available));
        groups.push(Row::new(
            "reserved",
            "保留及不可用",
            "由文件系统报告",
            v.reserved,
        ));
    }
    sort(&mut groups);
    (groups, other)
}

fn capacity(p: &mut Page, v: &index::Volume, rows: Vec<Row>, start: usize) {
    let count = rows.len();
    let start = offset(start, count);
    let mut items = vec![];
    for row in rows.into_iter().skip(start).take(PAGE) {
        items.push(CapacityItem {
            key: row.field.key.clone(),
            bytes: row.bytes,
            children: row.children,
        });
        p.push(row.field);
    }
    p.capacity = Some(Capacity {
        total: v.total,
        available: v.available,
        reserved: v.reserved,
        items,
    });
    buttons(p, start, count);
    if count > PAGE {
        p.note = format!(
            "本页分布 · 第 {} / {} 页 · {}",
            start / PAGE + 1,
            count.div_ceil(PAGE),
            p.note
        );
    }
}

impl Core {
    fn by_part(&self, part: Part) -> Vec<Row> {
        let mut rows = Vec::new();
        for (games, retained) in [(&self.games, false), (&self.disk.retained, true)] {
            for r in games {
                let key = part.resource(r.install.id);
                let Some(size) = self.disk.size(&key) else {
                    continue;
                };
                if (retained && part == Part::Body) || (size == 0 && part != Part::Body) {
                    continue;
                }
                let detail = if retained {
                    "未安装 · 已保留"
                } else if self.tasks.present(&r.id()) {
                    "运行中或已挂起"
                } else if r.hidden {
                    "已隐藏"
                } else {
                    kind(r)
                };
                rows.push(Row::new(
                    format!("game:{}", r.install.id),
                    &r.install.name,
                    detail,
                    size,
                ));
            }
        }
        sort(&mut rows);
        rows
    }

    fn chart(&self, screen: &Screen, page: &mut Page) {
        let d = &self.disk;
        let Some(v) = d.selected() else {
            page.note = if d.report.finished {
                "没有可读取的本地存储卷"
            } else {
                "正在读取存储卷…"
            }
            .into();
            return;
        };
        page.note = if !d.report.finished {
            "正在统计已知目录…"
        } else if d.report.partial {
            "部分目录未能统计 · 占用为估算值"
        } else {
            "按实际分配空间估算 · 硬链接只计一次"
        }
        .into();
        if let Screen::Category(part, start) = screen {
            capacity(page, v, self.by_part(*part), *start);
            return;
        }
        let groups = PARTS
            .into_iter()
            .map(|part| Row::group(part, &self.by_part(part)))
            .collect();
        let other = [("downloads", "下载目录"), ("art", "游戏资料与图片")]
            .into_iter()
            .filter_map(|(key, name)| {
                self.disk
                    .size(key)
                    .filter(|n| *n > 0)
                    .map(|n| Row::new(key, name, "在文件管理中查看", n).jump())
            })
            .collect();
        let (rows, other) = distribution(v, groups, other, d.full);
        if screen == &Screen::Other {
            capacity(page, v, other, 0);
            return;
        }
        page.note = format!(
            "{} · {}",
            if d.full {
                "全盘分布"
            } else {
                "已用分布"
            },
            page.note
        );
        let volumes = &d.report.volumes;
        page.push(
            Field::new("volume", "存储卷").keep_edit().choice(
                volumes
                    .iter()
                    .enumerate()
                    .map(|(n, v)| format!("{} · {}", n + 1, v.label)),
                volumes
                    .iter()
                    .position(|v| v.key == d.volume)
                    .unwrap_or_default(),
            ),
        );
        capacity(page, v, rows, 0);
        page.push(
            Field::new(
                "scope",
                if d.full {
                    "已用分布"
                } else {
                    "全盘分布"
                },
            )
            .action()
            .footer(Nav::X, Emphasis::Normal),
        );
    }

    fn record_for_disk(&self, id: Uuid) -> Result<(&Record, bool)> {
        self.games
            .iter()
            .find(|r| r.install.id == id)
            .map(|r| (r, false))
            .or_else(|| {
                self.disk
                    .retained
                    .iter()
                    .find(|r| r.install.id == id)
                    .map(|r| (r, true))
            })
            .context("游戏记录已变化")
    }

    fn components(&self, id: Uuid, r: &Record, retained: bool) -> Page {
        let mut p = Page::new(format!("disk.game.{id}"), &r.install.name);
        let mut rows = vec![];
        for part in PARTS {
            let note = match part {
                Part::Body if retained => continue,
                Part::Body => kind(r),
                Part::Prefix if r.install.runner != Runner::Proton => continue,
                Part::Prefix => "可能包含存档和配置 · 卸载时保留",
                Part::Saves if r.steam.is_some() => continue,
                Part::Saves => "查看与管理",
            };
            let size = self.disk.report.sizes.get(&part.resource(id));
            let detail = size
                .and_then(|(key, _)| self.disk.report.volumes.iter().find(|v| &v.key == key))
                .map_or_else(
                    || format!("{note} · 未统计"),
                    |v| format!("{note} · {}", v.label),
                );
            let mut row = Row::new(
                part.key(),
                part.title(),
                detail,
                size.map_or(0, |(_, n)| *n),
            );
            if size.is_none() {
                row.field.value = "—".into();
            }
            if part == Part::Saves {
                row = row.jump();
                if !retained && r.install.origin.is_none() {
                    row.field = row.field.unavailable("缺少目录标识");
                }
            }
            rows.push(row);
        }
        sort(&mut rows);
        if let Some(v) = self.disk.selected() {
            p.note = format!("上方为{}容量 · 下方汇总本游戏各卷占用", v.label);
            capacity(&mut p, v, rows, 0);
        } else {
            p.fields.extend(rows.into_iter().map(|row| row.field));
        }
        if retained {
            p.push(
                Field::new("associate", "关联重新安装的游戏")
                    .child()
                    .note("保留原资料、设置、布局和存档"),
            );
        }
        p
    }

    pub(crate) fn disk_page(&self, screen: &Screen) -> Result<Page> {
        let mut p = match screen {
            Screen::Overview => {
                let mut p = Page::new("disk", "存储管理");
                self.chart(screen, &mut p);
                if self.disk.report.finished && self.games.iter().any(|r| self.unmeasured(r)) {
                    p.push(
                        Field::new("unmeasured", "未统计的游戏")
                            .child()
                            .note("所有卷 · 离线、未识别或超出统计范围"),
                    );
                }
                p.push(
                    Field::new("detached", "未安装")
                        .child()
                        .value(self.disk.retained.len().to_string())
                        .note("卸载后保留的游戏数据"),
                );
                if !self.disk.pending.is_empty() && !self.disk.busy() {
                    p.push(
                        Field::new("retry", "重试未完成的卸载事务")
                            .note("提交前还原目录，提交后清理隔离目录"),
                    );
                }
                p.push(
                    Field::new("rescan", "重新统计")
                        .action()
                        .footer(Nav::Y, Emphasis::Normal),
                );
                p
            }
            Screen::Category(part, _) => {
                let mut p = Page::new(format!("disk.{}", part.key()), part.title());
                self.chart(screen, &mut p);
                if p.fields.is_empty() && self.disk.report.finished {
                    p.note = "此卷暂无已统计的项目".into();
                }
                p
            }
            Screen::Other => {
                let mut p = Page::new("disk.other", "其他文件与系统");
                self.chart(screen, &mut p);
                p
            }
            Screen::Game(id) | Screen::Body(id) | Screen::Prefix(id) => {
                let Ok((r, retained)) = self.record_for_disk(*id) else {
                    return Ok(Page::new("disk.changed", "游戏记录已变化")
                        .fields([Field::new("back", "返回").cancel()]));
                };
                match screen {
                    Screen::Game(_) => self.components(*id, r, retained),
                    Screen::Prefix(_) => Page::new(format!("disk.prefix.{id}"), "Proton 前缀")
                        .note("独立环境可能包含当前存档和配置，卸载时将保留。")
                        .fields([
                            Field::new("folder", "查看前缀目录")
                                .jump()
                                .note(&r.install.name),
                            Field::new("saves", "管理存档").jump(),
                        ]),
                    _ => {
                        let mut p =
                            Page::new(format!("disk.body.{id}"), "游戏本体").note(&r.install.name);
                        if retained {
                            p.note = "游戏已卸载，可返回查看存档或重新关联。".into();
                        } else {
                            p.path("root", "安装目录", &r.install.root);
                            if r.steam.is_some() {
                                p.push(
                                    Field::new("steam", "在 Steam 中管理")
                                        .note("由 Steam 管理安装和卸载"),
                                );
                            } else if r.install.managed_location() {
                                p.push(Field::new("saves", "存档管理").jump());
                                p.push(
                                    Field::new("uninstall", "卸载并保留数据")
                                        .action()
                                        .danger()
                                        .unavailable_if(
                                            self.disk.busy() || self.disk.blocks(*id),
                                            "请先完成存储管理操作",
                                        )
                                        .unavailable_if(
                                            self.disk_in_use(r),
                                            "请先结束游戏、导入、编辑、更新和存档操作",
                                        ),
                                );
                            } else {
                                p.push(
                                    Field::new("hide", "从游戏库隐藏")
                                        .note("保留安装目录和存档")
                                        .off(r.hidden),
                                );
                            }
                        }
                        p
                    }
                }
            }
            Screen::Unmeasured(start) => {
                let mut p =
                    Page::new("disk.unmeasured", "未统计的游戏").note("所有卷 · 目录占用未知");
                let records = self
                    .games
                    .iter()
                    .filter(|r| self.unmeasured(r))
                    .collect::<Vec<_>>();
                let start = offset(*start, records.len());
                for r in records.iter().skip(start).take(PAGE) {
                    p.push(
                        Field::new(format!("game:{}", r.install.id), &r.install.name)
                            .child()
                            .note(kind(r)),
                    );
                }
                buttons(&mut p, start, records.len());
                p
            }
            Screen::Detached(start) => {
                let records = &self.disk.retained;
                let mut p = Page::new("disk.detached", "未安装").note(if records.is_empty() {
                    "暂无卸载后保留的游戏"
                } else {
                    "本机存档已保留，或在重新导入后手动关联"
                });
                let start = offset(*start, records.len());
                for r in records.iter().skip(start).take(PAGE) {
                    p.push(
                        Field::new(format!("game:{}", r.install.id), &r.install.name)
                            .child()
                            .note(r.install.id.to_string()),
                    );
                }
                buttons(&mut p, start, records.len());
                p
            }
            Screen::Candidates(id, start) => self.candidate_page(*id, *start)?,
            Screen::Confirm(intent) => return Ok(intent.page()),
            Screen::Info(key) => {
                let (label, note) = match key.as_str() {
                    "free" => ("可用空间", "文件系统报告的可用容量，可用于安装游戏。"),
                    "reserved" => ("保留及不可用", "文件系统为系统操作等用途保留的空间。"),
                    _ => (
                        "系统与未归类",
                        "含系统文件、文件系统开销和未统计的项目。这里只统计已知目录。",
                    ),
                };
                Page::new("disk.info", label).note(note)
            }
        };
        if self.disk.busy() {
            p.progress = "正在处理游戏数据，请稍候…".into();
        }
        if !self.disk.message.is_empty() {
            p.error.clone_from(&self.disk.message);
        }
        p.push(Field::new("back", "返回").cancel());
        Ok(p)
    }

    fn unmeasured(&self, r: &Record) -> bool {
        r.available
            && !self
                .disk
                .report
                .sizes
                .contains_key(&Part::Body.resource(r.install.id))
    }

    fn candidate_page(&self, id: Uuid, start: usize) -> Result<Page> {
        let mut p = Page::new(format!("disk.attach.{id}"), "选择新安装的游戏").note(
            "仅限同一运行器、从未启动且没有独立配置的新安装。模拟器游戏还需匹配平台游戏 ID。",
        );
        let Some(old) = self.disk.retained.iter().find(|r| r.install.id == id) else {
            return Ok(p);
        };
        let fresh = db::fresh_imports(&self.db)?;
        let mut count = 0;
        for r in &self.games {
            if fresh.contains(&r.install.id)
                && r.can_reattach(old)
                && r.install.managed_location()
                && !self.disk_in_use(r)
                && !r.hidden
                && r.available
                && r.options == db::Options::default()
            {
                if (start..start + PAGE).contains(&count) {
                    p.push(
                        Field::new(format!("attach:{}", r.install.id), &r.install.name)
                            .note(r.install.root.to_string_lossy()),
                    );
                }
                count += 1;
            }
        }
        if count == 0 {
            p.note = "暂无符合条件的安装。请先用同一运行器重新导入，不要启动或修改设置。".into();
        }
        buttons(&mut p, start, count);
        Ok(p)
    }

    pub(crate) fn disk_field(&mut self, screen: &Screen, key: &str, value: &str) -> Result<()> {
        self.disk.message.clear();
        let next = match (screen, key) {
            (_, "back") => return self.pop_back(STORAGE),
            (_, "prev" | "next") => {
                let advance = |n: usize| {
                    if key == "prev" {
                        n.saturating_sub(PAGE)
                    } else {
                        n + PAGE
                    }
                };
                let page = match screen {
                    Screen::Detached(n) => Screen::Detached(advance(*n)),
                    Screen::Unmeasured(n) => Screen::Unmeasured(advance(*n)),
                    Screen::Category(part, n) => Screen::Category(*part, advance(*n)),
                    Screen::Candidates(id, n) => Screen::Candidates(*id, advance(*n)),
                    _ => return Ok(()),
                };
                return self.replace_disk_screen(page);
            }
            (Screen::Overview, "volume") => {
                let v = self
                    .disk
                    .report
                    .volumes
                    .get(value.parse::<usize>()?)
                    .context("存储卷已变化")?;
                self.disk.volume.clone_from(&v.key);
                return self.refresh_disk();
            }
            (Screen::Overview, "scope") => {
                self.disk.full = !self.disk.full;
                return self.refresh_disk();
            }
            (Screen::Overview, "rescan") => {
                self.scan_disk(true)?;
                return self.refresh_disk();
            }
            (Screen::Overview, "detached") => Screen::Detached(0),
            (Screen::Overview, "unmeasured") => Screen::Unmeasured(0),
            (Screen::Overview, "retry") => Screen::Confirm(Box::new(Intent::Retry)),
            (Screen::Overview, "other") => Screen::Other,
            (Screen::Overview, "free" | "reserved") | (Screen::Other, "unclassified") => {
                Screen::Info(key.into())
            }
            (Screen::Overview, k) => Screen::Category(
                *PARTS
                    .iter()
                    .find(|part| part.key() == k)
                    .context("分类已变化")?,
                0,
            ),
            (Screen::Other, "downloads" | "art") => {
                let path = if key == "downloads" {
                    self.paths.home.join("Downloads")
                } else {
                    self.paths.art.clone()
                };
                return self.open(STORAGE, Route::Files(Some(path)));
            }
            (Screen::Category(..) | Screen::Detached(_) | Screen::Unmeasured(_), k) => {
                Screen::Game(k.strip_prefix("game:").context("游戏已变化")?.parse()?)
            }
            (Screen::Game(id), "games") => Screen::Body(*id),
            (Screen::Game(id), "prefix") => Screen::Prefix(*id),
            (Screen::Game(id), "associate") => Screen::Candidates(*id, 0),
            (Screen::Prefix(id), "folder") => {
                return self.open(
                    STORAGE,
                    Route::Files(Some(self.paths.prefixes.join(id.to_string()).join("pfx"))),
                )
            }
            (Screen::Body(_), "steam") => return self.steam(),
            (Screen::Body(id), "hide") => {
                return self.game_action(&id.to_string(), GameAction::Remove)
            }
            (Screen::Body(id) | Screen::Prefix(id) | Screen::Game(id), "saves") => {
                return self.open_management(
                    ManagementKind::Saves,
                    Some(*id),
                    Some(View::Saves(id.to_string())),
                )
            }
            (Screen::Body(id), "uninstall") => {
                let r = self.game(&id.to_string())?;
                Screen::Confirm(Box::new(Intent::Remove(Box::new(r))))
            }
            (Screen::Candidates(id, _), k) => {
                let (old, _) = self.record_for_disk(*id)?;
                let r = self.game(k.strip_prefix("attach:").context("游戏已变化")?)?;
                Screen::Confirm(Box::new(Intent::Attach(Box::new(old.clone()), Box::new(r))))
            }
            (Screen::Confirm(intent), "yes") => return self.start_disk_action(intent),
            _ => return Ok(()),
        };
        self.push(STORAGE, View::Disk(next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_and_full_preserve_reserved_bytes_and_separate_known_files() {
        let v = index::Volume {
            key: "a".into(),
            label: "a".into(),
            total: 100,
            available: 45,
            reserved: 5,
        };
        for (full, expected) in [(false, 50), (true, 100)] {
            let (rows, other) = distribution(
                &v,
                vec![Row::new("games", "g", "", 24)],
                vec![Row::new("art", "", "", 6).jump()],
                full,
            );
            assert_eq!(total(&rows), expected);
            assert_eq!(total(&other), 26);
            assert_eq!(other[0].bytes, 20);
            assert!(rows.iter().all(|row| row.field.control == Control::Link));
            assert_eq!(other[0].field.control, Control::Link);
            assert_eq!(other[1].field.control, Control::Jump);
            assert_eq!(rows.iter().any(|r| r.field.key == "free"), full);
        }
    }
}
