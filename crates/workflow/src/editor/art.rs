use super::*;
use wdeck_metadata::{IconFrame, IconGroup, ImageKind};

pub(crate) fn pe_key(_g: &IconGroup, f: &IconFrame) -> String {
    let pixels = sha2::digest::Output::<sha2::Sha256>::from(f.pixels);
    format!("exe|{}x{}|{pixels:x}", f.width, f.height)
}

pub(super) fn resolution(t: &Task, path: &str, fallback: (u32, u32)) -> String {
    let (w, h) = t.editor.dimensions.get(path).copied().unwrap_or(fallback);
    if w == 0 || h == 0 {
        "待获取".into()
    } else {
        format!("{w} × {h}")
    }
}

fn tile(
    t: &Task,
    key: &str,
    title: &str,
    path: &str,
    size: (u32, u32),
    source: &str,
    busy: bool,
) -> Field {
    let used = art_slots(&t.art)
        .into_iter()
        .filter_map(|(_, label, value)| (!path.is_empty() && path == value).then_some(label))
        .collect::<Vec<_>>();
    let mut field = Field::new(key, title)
        .image(path)
        .value(resolution(t, path, size))
        .off(path.is_empty() && busy);
    if used.is_empty() {
        field = field.note(source);
    } else {
        field = field
            .primary()
            .note(format!("{} · {}", source, used.join(" / ")));
    }
    field
}

pub(super) fn gallery(page: &mut Page, t: &Task, busy: bool) {
    let mut tools = vec![action("local-cover", "添加本地图片").off(busy)];
    if t.editor.art_undo.is_some() {
        tools.push(action("undo-art", "撤销图片修改"));
    }
    page.row(tools);
    let mut shown = BTreeSet::new();
    let pics = pictures(t);
    let mut tiles = Vec::new();
    for (i, (path, name)) in t.editor.local_images.iter().enumerate() {
        if shown.insert(path.as_str()) {
            tiles.push(tile(
                t,
                &format!("local-picture-{i}"),
                name,
                path,
                (0, 0),
                "本地",
                false,
            ));
        }
    }
    if let Some(icon) = t.nup.as_ref().and_then(|e| e.icon.as_ref()) {
        if let Some(path) = icon.thumbnail.to_str() {
            if shown.insert(path) {
                tiles.push(tile(
                    t,
                    "nup-icon",
                    "游戏图标",
                    path,
                    (icon.width, icon.height),
                    "NUP",
                    false,
                ));
            }
        }
    }
    for (i, (g, f)) in t.icon_choices().into_iter().enumerate() {
        let key = pe_key(g, f);
        let path = t.editor.images.get(&key).map_or("", String::as_str);
        if !path.is_empty() && !shown.insert(path) {
            continue;
        }
        let source = if t.editor.failed.contains(&key) {
            "EXE · 重试"
        } else if path.is_empty() && i >= IMAGE_PAGE_SIZE {
            "EXE · 按需读取"
        } else if f.id == g.preferred_frame {
            "EXE · 推荐"
        } else {
            "EXE"
        };
        tiles.push(tile(
            t,
            &format!("pe-icon-{i}"),
            &format!("图标 {} · {}", g.id, f.id),
            path,
            (f.width, f.height),
            source,
            busy,
        ));
    }
    for (i, pic) in pics.iter().enumerate() {
        let image = &pic.image;
        let path = t.editor.images.get(&pic.key).map_or("", String::as_str);
        if !path.is_empty() && !shown.insert(path) {
            continue;
        }
        let kind = match image.kind {
            ImageKind::Logo => "标题图",
            ImageKind::PackageFront => "包装封面",
            ImageKind::WorkCover => "作品封面",
            ImageKind::DigitalCover if image.width > image.height => "横版封面",
            ImageKind::DigitalCover => "数字封面",
            ImageKind::Screenshot => "截图",
        };
        let note = match image.visibility() {
            _ if t.editor.failed.contains(&pic.key) => " · 重试",
            Visibility::Visible => "",
            Visibility::Unknown => " · 未评级",
            Visibility::Sensitive => " · 敏感内容",
            Visibility::Spoiler => " · 剧透",
        };
        tiles.push(tile(
            t,
            &format!("picture-{i}"),
            &format!("{kind} {}", i + 1),
            path,
            (image.width, image.height),
            &format!("{}{note}", pic.provider.label()),
            busy,
        ));
    }
    for (key, label, path) in art_slots(&t.art) {
        if !path.is_empty() && shown.insert(path) {
            let origin = t
                .details
                .provenance
                .get(key)
                .map_or("已采用", String::as_str);
            tiles.push(tile(
                t,
                &format!("show-{key}"),
                label,
                path,
                (0, 0),
                origin,
                false,
            ));
        }
    }
    if tiles.is_empty() && !t.can_inspect_pe() {
        page.note = if t.runner.platform().is_some() {
            t.entry_status().into()
        } else {
            "可添加本地图片，或先在资料搜索中选定作品。".into()
        };
    }
    page.fields.extend(tiles);
    if t.can_inspect_pe() {
        if t.pe
            .as_ref()
            .is_none_or(|pe| pe.evidence.icon_groups.is_empty())
        {
            page.note = t.entry_status().into();
        }
        if matches!(
            page.exe_feedback.as_deref(),
            Some(wdeck_protocol::ExeFeedback::Limit { .. })
        ) {
            page.push(action("exe-limit", "查看 EXE 图标读取限制"));
        }
        if t.retry_icon() {
            page.push(action("inspect-pe", "重新读取 EXE 图标").off(busy));
        }
    }
    for w in gallery_sources(t) {
        let p = w.provider();
        let current = *t.editor.gallery_page.get(p.key()).unwrap_or(&0);
        let list = catalogue_artwork(t, w);
        let count = list.portrait.len() + list.landscape.len() + list.logos.len();
        if count > IMAGE_PAGE_SIZE {
            page.row([
                action(&format!("prev-{}", p.key()), "上一页图片")
                    .section(p.label())
                    .off(current == 0 || busy),
                action(&format!("next-{}", p.key()), "下一页图片")
                    .off((current + 1) * IMAGE_PAGE_SIZE >= count || busy),
            ]);
        }
    }
    if steam_art_query(t).is_some() || t.editor.supplemental.is_some() {
        steam_art_button(page, t, busy);
    }
    if t.work.is_some() {
        let mut controls = vec![action("releases", "获取 VNDB 发行版封面").off(busy)];
        if t.releases_more {
            controls.push(action("more-releases", "获取更多发行版封面").off(busy));
        }
        page.row(controls);
    } else if let Some(bound) = t.details.sources.get(Provider::Vndb.key()) {
        page.push(
            action("reload-vndb", "按关联获取 VNDB 图片")
                .note(
                    t.details
                        .releases
                        .get(Provider::Vndb.key())
                        .unwrap_or(bound),
                )
                .off(busy),
        );
    }
}

pub(super) fn preview(page: &mut Page, t: &Task) {
    let platform = t.runner.platform().map_or("", |p| p.label());
    page.game_preview = Some(wdeck_protocol::GamePreview {
        title: t.name.clone(),
        art: t.art.clone(),
        platform: platform.into(),
    });
    let origin = |key: &str| t.details.provenance.get(key).map_or("", String::as_str);
    let makers = t
        .details
        .makers
        .iter()
        .map(|m| m.name.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    page.push(readonly("title", "游戏名称", display(&t.name)).note(origin("name")));
    if !t.details.aliases.is_empty() {
        page.push(
            readonly("aliases", "别名", &t.details.aliases.join(" / ")).note(origin("aliases")),
        );
    }
    page.push(readonly("type", "游戏分类", category_name(&t.category)));
    let makers = if makers.is_empty() { &t.maker } else { &makers };
    if !makers.is_empty() {
        page.push(readonly("makers", "制作组", makers).note(origin("maker")));
    }
    if !t.details.released.is_empty() {
        page.push(readonly("released", "发行日期", &t.details.released).note(origin("released")));
    }
    if let Some(publisher) = t.nup.as_ref().and_then(|e| e.publisher.as_ref()) {
        page.push(readonly("publisher", "包内发行商", publisher).note("NUP"));
    }
    for (key, id) in &t.details.sources {
        let label = Provider::from_key(key).map_or(key.as_str(), |p| p.label());
        let edition = t.details.releases.get(key).map_or("", String::as_str);
        page.push(readonly(&format!("bound-{key}"), label, id).note(edition));
    }
    for (key, label, path) in art_slots(&t.art) {
        if !path.is_empty() {
            let info = resolution(t, path, (0, 0));
            page.push(readonly(&format!("art-{key}"), label, &info).note(origin(key)));
        }
    }
    page.push(readonly(
        "platform",
        "平台",
        if platform.is_empty() { "PC" } else { platform },
    ));
    page.push(readonly("runtime", "运行器", pages::runner_label(t.runner)));
    if let Some(id) = t.native_id {
        page.push(readonly("native-id", "本体 ID", &format!("{id:016X}")));
    }
    if t.new_import() {
        page.push(readonly("handling", "处理方式", pages::handling(t)));
    }
    if let Some(g) = &t.existing {
        if !g.root.as_os_str().is_empty() {
            page.path("current", "当前位置", &g.root);
        }
        if let Ok(Some(target)) = t.managed_target() {
            page.path("target", "分类变更后移至", &target);
            page.push(action("revert-location", "撤销分类变更"));
        }
    } else if t.mode != ImportMode::Reference {
        if let Ok(path) = pages::destination(t) {
            page.path("target", "安装位置", &t.root.join(path));
        } else {
            page.error = "请填写能用作目录名的游戏名称".into();
        }
    } else if let Some(source) = &t.source {
        page.path("current", "原地登记", source);
    }
    if let Some(entry) = t
        .entry
        .as_ref()
        .or_else(|| t.existing.as_ref().map(|g| &g.entry))
    {
        page.path("entry-path-info", "启动文件", entry);
    }
    if t.new_import()
        && t.entry_options()
            .any(|(path, _)| Some(path) != t.entry.as_deref())
    {
        page.push(action("choose-entry", "更换启动文件").off(t.pending_meta.is_some()));
    }
}
