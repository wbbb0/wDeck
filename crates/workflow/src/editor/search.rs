use super::*;

#[derive(Clone, Default)]
pub(crate) struct Results {
    pub query: String,
    pub page: u16,
    pub more: bool,
    pub works: Vec<WorkCandidate>,
    pub message: String,
}

impl Task {
    pub(crate) fn current_results(&self) -> Option<&Results> {
        self.editor.searches.get(&self.editor.provider?)
    }

    // Only a single, unambiguous candidate may fill an empty field. The
    // preview and the command use exactly the same projection.
    fn fills(&self, provider: Provider) -> Vec<(&'static str, usize, String)> {
        let Some((index, work)) = provider_works(self)
            .enumerate()
            .find(|(_, w)| w.provider() == provider)
        else {
            return vec![];
        };
        ["name", "released", "maker"]
            .into_iter()
            .filter(|k| {
                !self.details.provenance.contains_key(*k)
                    && (chosen(self, k).is_empty() || *k == "name" && self.editor.auto_title)
                    && (*k != "released"
                        || self.runner.platform().is_none_or(|platform| {
                            // A cross-platform work's first release may be years earlier.
                            // Only an explicit, dated release can fill this automatically.
                            work.selected_release.as_ref().is_some_and(|r| {
                                !r.platforms.is_empty()
                                    && !r.released.is_empty()
                                    && valid_date(&r.released)
                                    && work.platform_match(platform.aliases()) == Some(true)
                            })
                        }))
            })
            .filter_map(|key| {
                let options = choices(work, key);
                if key == "maker" && options.len() != 1 {
                    return None;
                }
                Some((key, index, options.first()?.clone()))
            })
            .collect()
    }

    pub(super) fn fill_from(&mut self, db: &Connection, p: Provider) -> Result<()> {
        let items = self.fills(p);
        self.editor.overlay = Overlay::None;
        if !items.is_empty() {
            let source = provider_works(self)
                .nth(items[0].1)
                .map(source_label)
                .ok_or_else(|| anyhow!("资料来源已失效"))?;
            self.editor.undo = Some(TextUndo::Fill {
                source,
                fields: items
                    .iter()
                    .map(|(key, _, value)| (*key, value.clone()))
                    .collect(),
                title: self.name.clone(),
                auto: self.editor.auto_title,
            });
            for (key, group, _) in items {
                self.adopt_candidate(db, key, group, 0)?;
            }
        }
        Ok(())
    }
}

pub(super) fn work_menu(page: &mut Page, t: &Task, p: Provider, busy: bool) {
    let Some(w) = provider_works(t).find(|w| w.provider() == p) else {
        return;
    };
    let fill = t.fills(p);
    page.title = w.title.clone();
    page.note = source_label(w);
    if matches!(t.editor.overlay, Overlay::Fill(_)) {
        page.style = Style::Confirm;
        page.title = "用此作品补充空缺？".into();
        for (key, _, value) in &fill {
            page.push(readonly(key, field_name(key), value));
        }
        page.push(
            action("fill", "补充空缺")
                .confirm(Emphasis::Primary)
                .off(fill.is_empty()),
        );
    } else {
        page.push(
            action("fill-preview", "只补空缺")
                .unavailable_if(fill.is_empty(), "没有可直接补充的空缺"),
        );
        page.push(action(&format!("bind-{}", p.key()), "关联此条目").off(busy));
        page.push(
            action(&format!("remove-{}", p.key()), "移除候选")
                .note("保留已采用的资料和关联")
                .off(busy),
        );
        if let Some(undo) = &t.editor.undo {
            let label = match undo {
                TextUndo::Fill { .. } => "撤销上次补充",
                TextUndo::Edit(..) => "撤销上次资料修改",
            };
            page.push(action("undo-fields", label));
        }
    }
}

pub(super) fn sources(page: &mut Page, t: &Task, busy: bool) {
    let selected = t.editor.provider;
    page.push(
        Field::new("query", "搜索名称或来源编号")
            .edit(240)
            .keep_edit()
            .value(&t.query),
    );
    for p in Provider::CATALOGUES {
        let chosen = provider_works(t).any(|w| w.provider() == p);
        let mut source = action(&format!("source-{}", p.key()), p.label());
        if chosen {
            source = source.value("已选");
        }
        page.push(if Some(p) == selected {
            source.primary()
        } else {
            source
        });
    }
    let local = action("source-local", "本地文件");
    page.push(if selected.is_none() {
        local.primary()
    } else {
        local
    });
    page.sources = Provider::CATALOGUES.len() + 1;
    let Some(p) = selected else {
        let status = t.entry_status();
        if !status.is_empty() {
            page.push(readonly("entry-status", "启动文件", status));
        }
        if matches!(t.probe, entry::Probe::Failed(_)) && (!t.can_inspect_pe() || t.retry_icon()) {
            page.push(action("retry-inspect", "重新读取"));
            if t.new_import() && t.runner.platform().is_some() && !t.editing_during_prepare() {
                page.push(action("reopen-plan", "更换文件来源"));
            }
        }
        if let Some(nup) = &t.nup {
            page.push(readonly(
                "package-id",
                "本体 ID",
                &format!("{:016X}", nup.native_id),
            ));
            if let Some(title) = &nup.title {
                page.push(action("package-title", title).note("本体名称"));
            }
            if let Some(publisher) = &nup.publisher {
                page.push(readonly("package-publisher", "发行商", publisher));
            }
        }
        if let Some(pe) =
            t.pe.as_ref()
                .filter(|pe| !pe.evidence.icon_groups.is_empty())
        {
            page.push(readonly(
                "icon-count",
                "EXE 图标组",
                &pe.evidence.icon_groups.len().to_string(),
            ));
        }
        pages::local_terms(page, t);
        return;
    };
    let key = p.key();
    let running = t
        .pending_meta
        .as_ref()
        .is_some_and(|q| q.provider == Some(p));
    let configured = p.configured();
    page.push(
        action(&format!("search-{key}"), "搜索")
            .primary()
            .off(busy || t.query.trim().is_empty() || !configured),
    );
    let result = t.current_results();
    let status = if !page.error.is_empty() {
        std::mem::take(&mut page.error)
    } else if !configured {
        "未配置此来源的访问凭据".to_owned()
    } else if running {
        "正在查询…".to_owned()
    } else if let Some(r) = result.filter(|r| !r.message.is_empty()) {
        r.message.clone()
    } else if let Some(r) = result.filter(|r| r.page > 0) {
        format!("第 {} 页 · {} 个结果", r.page, r.works.len())
    } else {
        String::new()
    };
    if !status.is_empty() {
        page.push(readonly("search-status", p.label(), &status));
    }
    let current = provider_works(t).find(|w| w.provider() == p);
    if let Some(w) = current {
        page.push(
            action(&format!("chosen-{key}"), &w.title)
                .note("已选作品")
                .off(busy),
        );
    }
    if let Some(r) = result {
        let stale = r.query != t.query;
        if stale && !r.works.is_empty() {
            page.push(readonly("prior-query", "上次搜索", &r.query));
        }
        for (i, w) in r.works.iter().enumerate() {
            let mut tags = vec![w.id.clone()];
            if let Some(date) = &w.released {
                tags.push(date.clone());
            }
            if !w.platforms.is_empty() {
                tags.push(
                    w.platforms
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" / "),
                );
            }
            if current.is_some_and(|picked| picked.id == w.id) {
                tags.insert(0, "已选".into());
            }
            page.push(
                action(&format!("work-{i}"), &w.title)
                    .note(tags.join(" · "))
                    .off(busy || stale),
            );
        }
        if !stale && r.page > 1 {
            page.push(action("works-prev", "上一页作品").off(busy));
        }
        if !stale && r.more {
            page.push(action("works-next", "更多作品").off(busy));
        }
    }
    if p == Provider::Vndb && current.is_some() {
        page.push(action("releases", "获取发行版本与封面").off(busy));
        for (i, r) in t.releases.iter().enumerate() {
            page.push(
                action(&format!("release-{i}"), r.display_title())
                    .note(format!("{} · {}", r.id, r.released))
                    .off(busy),
            );
        }
        if t.releases_more {
            page.push(action("more-releases", "更多发行版本").off(busy));
        }
    }
    if let Some(id) = t.details.sources.get(key) {
        page.push(
            action(&format!("reload-{key}"), "按关联重新获取")
                .note(t.details.releases.get(key).unwrap_or(id))
                .off(busy || !configured),
        );
        page.push(action(&format!("unlink-{key}"), "解除关联").off(busy));
    }
    if p == Provider::Steam {
        steam_art_button(page, t, busy);
    }
}
