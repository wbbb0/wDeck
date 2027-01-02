//! Preferences and projections only. HUD observation has no performance-write authority.
use super::*;
use rusqlite::Connection;

const PREFERENCE: &str = "hud";
const APPLY: &str = "hud.apply";
const TRANSPARENCY_STEP: u8 = 5;
const DOCKS: [(HudDock, &str); 4] = [
    (HudDock::TopLeft, "左上"),
    (HudDock::TopRight, "右上"),
    (HudDock::BottomLeft, "左下"),
    (HudDock::BottomRight, "右下"),
];

pub(crate) fn load(db: &Connection) -> Result<HudConfig> {
    let mut config = match db::preference::<HudConfig>(db, PREFERENCE) {
        Ok(Some(saved)) => saved,
        Ok(None) => return Ok(HudConfig::default()),
        Err(error) if error.is::<serde_json::Error>() => {
            eprintln!("wDeck could not read the performance display configuration: {error}");
            return Ok(HudConfig::default());
        }
        Err(error) => return Err(error),
    };
    let step = TRANSPARENCY_STEP;
    config.transparency = (config.transparency.min(100) + step / 2) / step * step;
    for layout in HudLayout::ALL {
        let items = config.items_mut(layout);
        let mut seen = HashSet::new();
        items.retain(|item| seen.insert(*item));
        items.truncate(layout.capacity());
        if items.is_empty() {
            items.extend_from_slice(HudConfig::default().items(layout));
        }
    }
    Ok(config)
}

fn save(db: &Connection, confirmed: &mut HudConfig, next: HudConfig) -> Result<()> {
    // Publish only after the single preference write commits, including when
    // the request came from the control center while Settings was parked.
    db::set(db, PREFERENCE, &next)?;
    *confirmed = next;
    Ok(())
}

pub(crate) fn dock_field(key: &str, label: &str, dock: HudDock) -> Field {
    let index = DOCKS.iter().position(|(d, _)| *d == dock).unwrap();
    Field::new(key, label).choice(DOCKS.map(|(_, label)| label), index)
}

pub(crate) fn parse_dock(value: &str) -> Result<Option<HudDock>> {
    Ok(DOCKS.get(value.parse::<usize>()?).map(|(dock, _)| *dock))
}

pub(super) fn appearance_fields(config: &HudConfig) -> [Field; 3] {
    [
        Field::new("hud.layout", "类型")
            .choice(HudLayout::ALL.map(HudLayout::label), config.layout.index()),
        dock_field("hud.dock", "停靠位置", config.dock),
        Field::new("hud.transparency", "背景透明度")
            .range(0, 100, TRANSPARENCY_STEP.into(), config.transparency.into())
            .range_format(wdeck_protocol::RangeFormat::Percent)
            .default_value(HudConfig::default_transparency()),
    ]
}

pub(super) fn settings_page(config: &HudConfig) -> Page {
    let mut page = Page::new("hud", "性能浮层");
    page.push(Field::new("hud.enabled", "显示性能浮层").toggle(config.enabled));
    page.fields.extend(appearance_fields(config));
    page.push(Field::new("hud.editor", "布局与项目").child());
    page
}

pub(super) fn editor_page(config: &HudConfig, layout: HudLayout) -> Page {
    let items = config.items(layout);
    let mut page = Page::new(format!("hud.editor.{}", layout.index()), "性能浮层").catalog_list(
        items.len(),
        HudItem::ALL
            .into_iter()
            .map(|item| item.key().to_owned())
            .collect(),
    );
    page.hud_editor = Some(HudEditor {
        layout,
        items: items.to_vec(),
        transparency: config.transparency,
    });
    for (item, enabled) in quick_layout::catalog(items, &HudItem::ALL) {
        let mut field = Field::new(item.key(), item.label()).action();
        if enabled && items.len() == 1 {
            field = field.note("至少保留一项").off(true);
        } else if !enabled && items.len() == layout.capacity() {
            field = field.note("请先停用一项").off(true);
        }
        page.push(field);
    }
    let current = layout == config.layout;
    page.push(
        Field::new(
            APPLY,
            if current {
                "当前布局"
            } else {
                "设为当前布局"
            },
        )
        .action()
        .off(current)
        .footer(Nav::Y, Emphasis::Normal),
    );
    page
}

fn parse_item(key: &str) -> Option<HudItem> {
    HudItem::ALL.into_iter().find(|item| item.key() == key)
}

fn edit_items(config: &mut HudConfig, layout: HudLayout, key: &str, value: &str) {
    let Some(item) = parse_item(key) else { return };
    let items = config.items_mut(layout);
    let mut next = items.clone();
    quick_layout::edit_catalog(&mut next, item, value, parse_item);
    if (1..=layout.capacity()).contains(&next.len()) {
        *items = next;
    }
}

impl Pages {
    // The current page permit owns the editing target. Changing tabs replaces
    // that permit, not the Settings history entry or the active HUD layout.
    pub(super) fn hud_editor(&self) -> Option<&HudEditor> {
        self.permits.get(&SETTINGS)?.wire.hud_editor.as_ref()
    }
}

impl Core {
    pub(crate) fn hud_enabled(&self) -> bool {
        self.control.hud.enabled
    }

    pub(crate) fn hud_layout(&self) -> HudLayout {
        self.control.hud.layout
    }

    pub(crate) fn hud_view(&self) -> Option<HudView> {
        let config = &self.control.hud;
        config.enabled.then(|| HudView {
            layout: config.layout,
            items: config.items(config.layout).to_vec(),
            dock: config.dock,
            transparency: config.transparency,
            sample: self.hud_sample(),
            keyboard: self.hud_keyboard(),
        })
    }

    pub(crate) fn set_hud_enabled(&mut self, enabled: bool) -> Result<()> {
        self.commit_hud(HudConfig {
            enabled,
            ..self.control.hud.clone()
        })
    }

    fn set_hud_layout(&mut self, layout: HudLayout) -> Result<()> {
        self.commit_hud(HudConfig {
            layout,
            ..self.control.hud.clone()
        })
    }

    fn commit_hud(&mut self, next: HudConfig) -> Result<()> {
        let old = &self.control.hud;
        let settings = matches!(
            self.pages.view(SETTINGS),
            Some(View::Hud | View::HudEditor | View::Floating)
        );
        if old == &next {
            if settings {
                self.replay(SETTINGS);
            }
            return Ok(());
        }
        let visibility_changed = old.enabled != next.enabled;
        let refresh_host = visibility_changed
            || next.enabled
                && (old.layout != next.layout
                    || old.dock != next.dock
                    || old.transparency != next.transparency
                    || old.items(old.layout) != next.items(next.layout));
        if let Err(error) = save(&self.db, &mut self.control.hud, next) {
            eprintln!("wDeck could not save the performance display configuration: {error}");
            self.inform("无法保存性能浮层设置");
            if settings {
                self.replay(SETTINGS);
            }
            return Ok(());
        }
        if visibility_changed {
            self.status();
        }
        if settings {
            self.render_page(SETTINGS)?;
        }
        if refresh_host {
            self.sync_hud_host()?;
        }
        Ok(())
    }

    // Both hosts authorize against their own revision of appearance_fields.
    pub(super) fn hud_appearance(&mut self, key: &str, value: &str) -> Result<()> {
        let mut next = self.control.hud.clone();
        match key {
            "hud.layout" => {
                let Some(&layout) = HudLayout::ALL.get(value.parse::<usize>()?) else {
                    return Ok(());
                };
                next.layout = layout;
            }
            "hud.dock" => {
                let Some(dock) = parse_dock(value)? else {
                    return Ok(());
                };
                next.dock = dock;
            }
            "hud.transparency" => next.transparency = value.parse()?,
            _ => return Ok(()),
        }
        self.commit_hud(next)
    }

    pub(super) fn hud_field(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "hud.enabled" => self.set_hud_enabled(value.parse()?),
            "hud.editor" => self.push(SETTINGS, View::HudEditor),
            _ if self.pages.view(SETTINGS) == Some(View::Hud) => self.hud_appearance(key, value),
            _ => {
                let Some(editor) = self.pages.hud_editor() else {
                    return Ok(());
                };
                if let Some(target) = editor.tab(key) {
                    let page = editor_page(&self.control.hud, target);
                    self.present(SETTINGS, View::HudEditor, page);
                    return Ok(());
                }
                if key == APPLY {
                    return self.set_hud_layout(editor.layout);
                }
                let mut next = self.control.hud.clone();
                edit_items(&mut next, editor.layout, key, value);
                self.commit_hud(next)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HudItem::*;
    use HudLayout::*;

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn sidebar_actor_hud_settings_and_quick_selection_share_only_confirmed_preferences(
    ) -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        core.navigate_settings(
            View::System(SettingsCategory::Appearance),
            SettingsMove::Open,
        )?;
        let revision = |core: &Core| core.pages.permits[&SETTINGS].wire.revision;
        let apply = |core: &mut Core, key: &str, value: &str| {
            core.field(SETTINGS, revision(core), key, value.into())
        };
        // The former location cannot open the HUD. Its actual entry remains
        // usable even when the display hardware could not be read.
        assert!(core.pages.permits[&SETTINGS].wire.field("hud").is_none());
        core.settings_category(SETTINGS, SettingsCategory::Display)?;
        let ticket = core.pages.device[&SETTINGS];
        core.device_page(SETTINGS, ticket, Err("读取失败".into()), None, false)?;
        apply(&mut core, "hud", "")?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::Hud));
        let previous = revision(&core);
        core.request_settings_back()?;
        core.settings_return(previous, SettingsRoute::Hud.parent())?;
        let ticket = core.pages.device[&SETTINGS];
        core.device_page(
            SETTINGS,
            ticket,
            Ok(Page::new("device.display", "显示")),
            None,
            false,
        )?;
        apply(&mut core, "hud", "")?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::Hud));
        apply(&mut core, "hud.dock", "3")?;
        apply(&mut core, "hud.transparency", "40")?;
        apply(&mut core, "hud.layout", "1")?;
        assert_eq!(core.hud_layout(), Compact);
        apply(&mut core, "hud.layout", "0")?;
        apply(&mut core, "hud.editor", "")?;
        assert_eq!(core.pages.hud_editor().unwrap().transparency, 40);
        // Replay actual Settings projections in the X11 client. Never export
        // the enclosing category, device fields, or anything from the library.
        if let Some(path) = std::env::var_os("WD_HUD_SETTINGS_FIXTURE") {
            let before = core.control.hud.clone();
            let projection = |core: &Core, movement| {
                let permit = &core.pages.permits[&SETTINGS];
                assert_eq!(permit.view, View::HudEditor);
                let mut page = permit.wire.clone();
                core.pages.settings_wire(&mut page, movement);
                page
            };
            let mut pages = vec![projection(&core, SettingsMove::Open)];
            for (key, value) in [
                (Gpu.key(), "before:hud.fps"),
                ("hud.tab.1", ""),
                (GpuFrame.key(), "before:hud.frame_time"),
                ("hud.tab.2", ""),
                (GpuTemperature.key(), ""),
                (CpuTemperature.key(), ""),
                (Battery.key(), ""),
                (Temperature.key(), ""),
                (Temperature.key(), ""),
                (Battery.key(), ""),
                (CpuTemperature.key(), ""),
                (GpuTemperature.key(), ""),
                ("hud.tab.1", ""),
                (GpuFrame.key(), ""),
                ("hud.tab.0", ""),
                (Fps.key(), "before:hud.gpu"),
            ] {
                let prior = revision(&core);
                apply(&mut core, key, value)?;
                ensure!(
                    revision(&core) > prior,
                    "HUD fixture action rejected: {key}"
                );
                pages.push(projection(&core, SettingsMove::Replay));
            }
            assert_eq!(core.control.hud, before);
            let output = std::fs::File::create_new(path)?;
            serde_json::to_writer(output, &pages)?;
        }
        let first = revision(&core);
        apply(&mut core, "hud.tab.1", "")?;
        let edited = core.pages.hud_editor().unwrap().clone();
        assert_eq!(edited.layout, Compact);
        assert_eq!(core.hud_layout(), Horizontal);
        assert!(core.hud_view().is_none());
        core.field(SETTINGS, first, Fps.key(), "disable".into())?;
        assert_eq!(core.pages.hud_editor(), Some(&edited));
        apply(&mut core, Fps.key(), "end")?;
        assert_eq!(core.pages.hud_editor().unwrap().items.last(), Some(&Fps));
        apply(&mut core, APPLY, "")?;
        assert_eq!(core.hud_layout(), Compact);
        assert!(!core.hud_enabled());
        let before_quick = revision(&core);
        core.set_hud_layout(Vertical)?;
        assert_ne!(revision(&core), before_quick);
        assert_eq!(core.pages.hud_editor().unwrap().layout, Compact);
        core.field(SETTINGS, before_quick, APPLY, String::new())?;
        assert_eq!(core.hud_layout(), Vertical);
        let confirmed = core.control.hud.clone();
        assert_eq!(confirmed.dock, HudDock::BottomRight);
        assert_eq!(load(&core.db)?, confirmed);
        core.db.execute_batch("PRAGMA query_only=ON")?;
        apply(&mut core, Fps.key(), "disable")?;
        assert_eq!(core.control.hud, confirmed);
        assert_eq!(core.pages.hud_editor().unwrap().items, confirmed.compact);
        core.db.execute_batch("PRAGMA query_only=OFF")?;
        core.request_settings_back()?;
        core.settings_return(revision(&core), Some(SettingsRoute::Hud))?;
        assert_eq!(core.pages.view(SETTINGS), Some(View::Hud));
        apply(&mut core, "hud.enabled", "true")?;
        let view = core.hud_view().unwrap();
        assert_eq!(view.layout, Vertical);
        assert_eq!(view.items, confirmed.vertical);
        assert_eq!(view.dock, confirmed.dock);
        assert_eq!(view.transparency, 40);
        apply(&mut core, "hud.transparency", "100")?;
        assert_eq!(core.hud_view().unwrap().transparency, 100);
        apply(&mut core, "hud.enabled", "false")?;
        assert!(core.hud_view().is_none());
        Ok(())
    }

    #[test]
    fn old_preferences_keep_their_layout_and_repair_only_transparency() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut old = serde_json::json!({"layout":"vertical","enabled":true});
        db::set(&db, PREFERENCE, &old)?;
        let loaded = load(&db)?;
        assert_eq!(loaded.transparency, 10);
        assert_eq!(loaded.layout, Vertical);
        assert!(loaded.enabled);
        old["transparency"] = 38.into();
        db::set(&db, PREFERENCE, &old)?;
        assert_eq!(load(&db)?.transparency, 40);
        old["transparency"] = 142.into();
        db::set(&db, PREFERENCE, &old)?;
        let repaired = load(&db)?;
        assert_eq!(repaired.transparency, 100);
        assert_eq!(repaired.layout, Vertical);
        assert!(repaired.enabled);
        let fields = settings_page(&repaired);
        let field = fields.field("hud.transparency").unwrap();
        assert_eq!(field.reset_value(), Some(("10", false)));
        assert!(field.checked("0") && field.checked("5") && field.checked("100"));
        assert!(!field.checked("6"));
        Ok(())
    }

    #[test]
    fn saved_battery_temperature_and_chip_temperatures_remain_independent() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        db::set(
            &db,
            PREFERENCE,
            &serde_json::json!({
                "compact": ["temperature", "battery", "gpu", "cpu", "queue", "fps", "frame_time", "gpu_frame"]
            }),
        )?;
        let mut config = load(&db)?;
        assert_eq!(
            config.compact,
            [
                Temperature,
                Battery,
                Gpu,
                Cpu,
                Queue,
                Fps,
                FrameTime,
                GpuFrame
            ]
        );
        let mut edited = config.clone();
        for item in [CpuTemperature, GpuTemperature] {
            let page = editor_page(&edited, Compact);
            assert!(page.accepts(0, item.key(), "before:hud.temperature"));
            edit_items(&mut edited, Compact, item.key(), "before:hud.temperature");
        }
        assert_eq!(edited.compact.len(), HudItem::ALL.len());
        assert_eq!(
            &edited.compact[..3],
            &[CpuTemperature, GpuTemperature, Temperature]
        );
        assert_eq!(edited.horizontal, config.horizontal);
        assert_eq!(edited.vertical, config.vertical);
        save(&db, &mut config, edited)?;
        assert_eq!(load(&db)?, config);
        edit_items(&mut config, Compact, CpuTemperature.key(), "disable");
        assert_eq!(&config.compact[..2], &[GpuTemperature, Temperature]);
        Ok(())
    }

    #[test]
    fn templates_restart_independently_and_failed_saves_keep_the_last_commit() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut config = load(&db)?;
        let mut next = config.clone();
        next.layout = Compact;
        next.dock = HudDock::BottomRight;
        edit_items(&mut next, Horizontal, Battery.key(), "");
        edit_items(&mut next, Horizontal, Battery.key(), "before:hud.fps");
        edit_items(&mut next, Vertical, Cpu.key(), "end");
        assert_eq!(next.horizontal, [Battery, Fps, Gpu, Cpu]);
        assert_eq!(next.compact, config.compact);
        assert_eq!(next.vertical.last(), Some(&Cpu));
        assert!(!next.enabled);
        save(&db, &mut config, next.clone())?;
        assert_eq!(load(&db)?, next);

        db.execute_batch("PRAGMA query_only=ON")?;
        let mut failed = config.clone();
        failed.enabled = true;
        failed.layout = Vertical;
        failed.compact.reverse();
        assert!(save(&db, &mut config, failed).is_err());
        assert_eq!(config, next);
        assert_eq!(load(&db)?, next);
        Ok(())
    }

    #[test]
    fn templates_cannot_be_empty_overfull_ambiguous_or_reordered_by_a_hidden_anchor() {
        let mut config = HudConfig {
            horizontal: vec![Fps],
            ..HudConfig::default()
        };
        let one = editor_page(&config, Horizontal);
        assert!(one.accepts(0, Battery.key(), "before:hud.fps"));
        for value in ["", "disable"] {
            assert!(!one.accepts(0, Fps.key(), value));
            edit_items(&mut config, Horizontal, Fps.key(), value);
            assert_eq!(config.horizontal, [Fps]);
        }
        edit_items(&mut config, Horizontal, Battery.key(), "before:hud.gpu");
        assert_eq!(config.horizontal, [Fps]);
        config.horizontal = HudItem::ALL[..Horizontal.capacity()].to_vec();
        let full = editor_page(&config, Horizontal);
        for value in ["", "end", "before:hud.fps"] {
            assert!(!full.accepts(0, Battery.key(), value));
            edit_items(&mut config, Horizontal, Battery.key(), value);
            assert_eq!(config.horizontal, HudItem::ALL[..Horizontal.capacity()]);
        }
        assert!(full.accepts(0, Fps.key(), "end"));
        assert_eq!(full.hud_editor.unwrap().items, config.horizontal);
    }

    #[test]
    fn saved_catalog_repairs_only_the_broken_layout() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db::configure(&db)?;
        let config = HudConfig {
            horizontal: vec![Battery, Battery, Fps, FrameTime, Cpu, Queue],
            compact: vec![Gpu, Fps],
            vertical: Vec::new(),
            ..HudConfig::default()
        };
        db::set(&db, PREFERENCE, &config)?;
        let loaded = load(&db)?;
        assert_eq!(loaded.horizontal, [Battery, Fps, FrameTime, Cpu]);
        assert_eq!(loaded.compact, config.compact);
        assert_eq!(loaded.vertical, HudConfig::default().vertical);
        db::set(&db, PREFERENCE, &"invalid")?;
        assert_eq!(load(&db)?, HudConfig::default());
        Ok(())
    }

    #[test]
    fn tab_reissues_the_catalog_permit_without_enabling_or_activating_the_template() {
        let config = HudConfig::default();
        let mut pages = Pages::default();
        pages.stacks.insert(SETTINGS, vec![View::HudEditor]);
        let old = pages.grant(SETTINGS, View::HudEditor, editor_page(&config, Horizontal));
        assert!(!old.tabs);
        assert!(!old.accepts(old.revision, "step-1", ""));
        assert!(!old.accepts(old.revision, APPLY, ""));
        assert!(old.accepts(old.revision, "hud.tab.1", ""));
        assert!(!old.accepts(old.revision, "hud.tab.0", ""));
        assert!(!old.accepts(old.revision, "hud.tab.3", ""));
        assert!(!old.accepts(old.revision, "hud.tab.1", "end"));
        let next = pages.grant(SETTINGS, View::HudEditor, editor_page(&config, Compact));
        assert_ne!(old.revision, next.revision);
        assert!(pages
            .authorize(SETTINGS, old.revision, Fps.key(), "end")
            .is_none());
        assert!(pages.authorize(SETTINGS, old.revision, APPLY, "").is_none());
        assert!(pages
            .authorize(SETTINGS, next.revision, APPLY, "")
            .is_some());
        assert_eq!(pages.hud_editor().unwrap().layout, Compact);
        assert_eq!(config.layout, Horizontal);
        assert!(!config.enabled);
    }
}
