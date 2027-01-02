use super::*;
use wdeck_input::SystemAction;
use wdeck_protocol::{STEAM_APP_ID, SYSTEM_MONITOR_ID};

const SWITCH: &str = "layout.binding.system.SwitchApplication";
const KEYBOARD: Binding = Binding::System {
    action: SystemAction::ToggleKeyboard,
};

struct Editor {
    db: Connection,
    ui: Layouts,
    page: Page,
}

impl Editor {
    fn new() -> Self {
        let db = Connection::open_in_memory().unwrap();
        store::install_schema(&db).unwrap();
        let mut ui = Layouts::new(true)
            .with_native(true)
            .with_device(DeviceKind::PocketDs);
        ui.refresh_applications(
            &db,
            [
                (SYSTEM_MONITOR_ID.to_string(), "系统监视器".into()),
                (STEAM_APP_ID.into(), "Steam".into()),
            ],
        )
        .unwrap();
        let page = ui.open(&db, None).unwrap().page.unwrap();
        Self { db, ui, page }
    }
    fn enter(&mut self, keys: &[&str]) {
        for key in keys {
            let effect = self
                .ui
                .edit(&self.db, self.page.revision, key, "")
                .unwrap_or_else(|err| panic!("{key} on {}: {err}", self.page.id));
            assert!(effect.launch.is_none());
            self.page = effect.page.unwrap();
        }
    }
    fn shortcuts(&self) -> BTreeMap<Button, Binding> {
        store::resolve(&self.db, store::DESKTOP_ID)
            .unwrap()
            .0
            .value
            .fn_bindings
    }
    fn owner(&mut self, id: &str) {
        self.page = self.ui.resume(&self.db, Some(id)).unwrap().page.unwrap();
    }
}

#[test]
fn direction_key_follows_the_device_and_preserves_explicit_bindings() {
    for (device, key) in [(DeviceKind::PocketDs, "RC"), (DeviceKind::Odin3, "右背键")] {
        let mut e = Editor::new();
        e.ui.device = device;
        e.enter(&["layout.effective"]);
        assert_eq!(
            e.page.field("layout.effective.BackRight").unwrap().value,
            "方向指令"
        );
        e.enter(&["layout.back", "layout.temporary_edit"]);
        assert_eq!(
            e.page.field("layout.button.BackRight").unwrap().value,
            "方向指令"
        );
        e.enter(&["layout.button.BackRight"]);
        assert!(e.page.note.contains("当前：方向指令"));
        assert!(e
            .page
            .field("layout.binding.disable")
            .unwrap()
            .value
            .is_empty());
        e.enter(&["layout.binding.disable"]);
        assert_eq!(
            e.page.field("layout.button.BackRight").unwrap().value,
            "禁用"
        );
        assert!(e.page.note.contains(key) && e.page.note.contains("方向指令不可用"));
        e.enter(&["layout.save", "layout.effective"]);
        assert!(e.page.note.contains("方向指令不可用"));
        assert_eq!(
            e.ui.preset(&e.db, None).unwrap().binding(Button::BackRight),
            Binding::Disabled
        );
        e.enter(&[
            "layout.back",
            "layout.temporary_clear",
            "layout.shortcuts",
            "layout.shortcut.Up",
            "layout.shortcut.move",
            "layout.button.BackRight",
        ]);
        assert!(e.page.note.contains("方向指令不可用"));
        e.enter(&["layout.back"]);
        assert_eq!(e.shortcuts()[&Button::Up], KEYBOARD);
    }
    let mut e = Editor::new();
    let mut preset = Preset::desktop();
    preset.fn_button = Some(Button::Left);
    e.ui.note_direction_conflict(&mut e.page, &preset);
    assert!(e.page.note.contains("方向键用作 Fn"));
    for device in [DeviceKind::Ally, DeviceKind::Generic] {
        e.ui.device = device;
        e.page.note.clear();
        e.ui.note_direction_conflict(&mut e.page, &preset);
        assert!(e.page.note.is_empty());
    }
}

#[test]
fn moving_conflicts_and_restore_are_one_cancelable_edit_across_builtins() {
    let mut e = Editor::new();
    let initial = e.shortcuts();
    e.enter(&[
        "layout.shortcuts",
        "layout.shortcut.Up",
        "layout.shortcut.move",
    ]);
    for key in [
        "Home",
        "QuickAccess",
        "BackLeft",
        "LeftTrigger",
        "RightTrigger",
    ] {
        assert!(e.page.field(&format!("layout.button.{key}")).is_none());
    }
    e.enter(&["layout.button.Down"]);
    assert!(e.page.note.contains("主屏键盘") && e.page.note.contains("系统监视器"));
    e.enter(&["layout.shortcut.swap"]);
    assert!(e
        .page
        .field("layout.shortcut.Down")
        .unwrap()
        .value
        .contains("主屏键盘"));
    assert_eq!(e.shortcuts(), initial);
    e.enter(&[
        "layout.back",
        "layout.shortcuts",
        "layout.shortcut.Up",
        "layout.shortcut.move",
        "layout.button.Down",
        "layout.shortcut.replace",
        "layout.save",
    ]);
    for base in [store::DESKTOP_ID, store::GAMEPAD_ID, store::XBOX_ID] {
        let preset = store::resolve(&e.db, base).unwrap().0;
        assert!(!preset.fn_bindings.contains_key(&Button::Up));
        assert_eq!(preset.fn_bindings[&Button::Down], KEYBOARD);
    }
    e.enter(&[
        "layout.shortcuts",
        "layout.shortcut.Up",
        "layout.shortcut.restore",
        "layout.shortcut.Down",
        "layout.shortcut.move",
        "layout.button.South",
        "layout.save",
    ]);
    assert_eq!(e.shortcuts()[&Button::South], KEYBOARD);
    assert!(!e.shortcuts().contains_key(&Button::Down));
    e.enter(&["layout.shortcuts", "layout.shortcut.reset", "layout.save"]);
    assert_eq!(e.shortcuts(), initial);
}

#[test]
fn picker_pages_and_rescans_never_reassign_a_stale_selection() {
    let mut e = Editor::new();
    let rows = (0..12000).map(|n| (format!("{n}.desktop"), format!("App {n}")));
    e.ui.refresh_applications(&e.db, rows.clone()).unwrap();
    e.enter(&["layout.shortcuts", "layout.shortcut.Up", SWITCH]);
    assert!(e.page.fields.len() <= 51);
    let stale = e.page.revision;
    let more = [("new.desktop".into(), "A".into())]
        .into_iter()
        .chain(rows.clone());
    e.page =
        e.ui.refresh_applications(&e.db, more)
            .unwrap()
            .page
            .unwrap();
    assert_eq!(e.page.fields[47].key, "layout.app.47.desktop");
    assert!(e.page.field("layout.app.new.desktop").is_none());
    e.enter(&["layout.apps.next"]);
    assert!(e.ui.edit(&e.db, stale, "layout.app.0.desktop", "").is_err());
    let old = e.page.revision;
    e.page =
        e.ui.refresh_applications(&e.db, rows.rev())
            .unwrap()
            .page
            .unwrap();
    assert_eq!(e.page.cursor, "layout.app.48.desktop");
    assert!(e.ui.edit(&e.db, old, "layout.app.48.desktop", "").is_err());
    e.enter(&["layout.app.48.desktop"]);
    e.page = e.ui.refresh_applications(&e.db, []).unwrap().page.unwrap();
    assert!(e
        .page
        .field("layout.shortcut.Up")
        .unwrap()
        .value
        .contains("暂不可用"));
    assert_eq!(
        e.ui.edit(&e.db, e.page.revision, "layout.save", "")
            .unwrap_err(),
        LayoutError::Missing
    );
    e.page =
        e.ui.refresh_applications(&e.db, [("48.desktop".into(), "Restored".into())])
            .unwrap()
            .page
            .unwrap();
    e.enter(&[
        "layout.save",
        "layout.shortcuts",
        "layout.shortcut.Up",
        SWITCH,
    ]);
    let old = e.page.revision;
    e.page = e.ui.refresh_applications(&e.db, []).unwrap().page.unwrap();
    assert!(e.ui.edit(&e.db, old, "layout.app.48.desktop", "").is_err());
    e.enter(&[
        "layout.back",
        "layout.back",
        "layout.shortcut.Down",
        "layout.binding.disable",
        "layout.save",
    ]);
    assert_eq!(
        e.shortcuts()[&Button::Up],
        Binding::SwitchApplication {
            id: "48.desktop".into()
        }
    );
}

#[test]
fn game_draft_reviews_global_revision_and_retains_explicit_equal_and_null() {
    let mut e = Editor::new();
    let owner = Uuid::new_v4().to_string();
    e.owner(&owner);
    e.enter(&[
        "layout.owner_edit",
        "layout.layer",
        "layout.button.Up",
        "layout.binding.tab.system",
        "layout.binding.system.ToggleKeyboard",
        "layout.button.Down",
        "layout.binding.inherit",
    ]);
    e.page = e.ui.resume(&e.db, None).unwrap().page.unwrap();
    e.enter(&[
        "layout.shortcuts",
        "layout.shortcut.Up",
        "layout.binding.disable",
        "layout.save",
    ]);
    e.owner(&owner);
    assert!(e
        .ui
        .edit(&e.db, e.page.revision, "layout.save", "")
        .is_err());
    e.enter(&["layout.review", "layout.save", "layout.effective"]);
    for key in ["layout.effective.Up", "layout.effective.Down"] {
        assert!(e.page.field(key).unwrap().detail.contains("游戏覆盖"));
    }
    let preset = e.ui.preset(&e.db, Some(&owner)).unwrap();
    assert_eq!(preset.fn_bindings[&Button::Up], KEYBOARD);
    assert!(!preset.fn_bindings.contains_key(&Button::Down));
    e.enter(&[
        "layout.back",
        "layout.owner_edit",
        "layout.layer",
        "layout.button.Up",
        "layout.binding.follow",
        "layout.button.Down",
        "layout.binding.follow",
        "layout.save",
    ]);
    assert_eq!(
        e.ui.preset(&e.db, Some(&owner)).unwrap().fn_bindings,
        e.shortcuts()
    );
}

#[test]
fn global_shortcuts_and_launch_selection_have_disjoint_permits() {
    let mut e = Editor::new();
    e.enter(&["layout.shortcuts", "layout.shortcut.Down", SWITCH]);
    let old = e.page.revision;
    let owner = Uuid::new_v4().to_string();
    let launch = e.ui.open_launch(&e.db, &owner).unwrap().page.unwrap();
    assert!(launch.field("layout.shortcuts").is_none());
    assert!(e
        .ui
        .edit(&e.db, old, &format!("layout.app.{STEAM_APP_ID}"), "")
        .is_err());
    e.page = e.ui.resume(&e.db, None).unwrap().page.unwrap();
    assert_eq!(e.page.id, "layout.applications");
    assert!(e
        .ui
        .edit(&e.db, launch.revision, "layout.launch", "")
        .is_err());
    e.enter(&[&format!("layout.app.{STEAM_APP_ID}"), "layout.save"]);
    assert!(e.ui.needs_choice(&e.db, &owner).unwrap());
    assert_eq!(
        e.shortcuts()[&Button::Down],
        Binding::SwitchApplication {
            id: STEAM_APP_ID.into()
        }
    );
}

#[test]
fn reset_restores_a_shortcut_and_explicit_base_masks_later_global_moves() {
    let mut e = Editor::new();
    let owner = Uuid::new_v4().to_string();
    e.owner(&owner);
    e.enter(&["layout.owner_edit", "layout.layer"]);
    assert!(e.page.field("layout.reset.Up").is_none());
    e.enter(&[
        "layout.button.Up",
        "layout.binding.disable",
        "layout.reset.Up",
    ]);
    assert!(e.page.note.contains("跟随上一级") && e.page.note.contains("主屏键盘"));
    e.enter(&[
        "layout.reset.confirm",
        "layout.button.South",
        "layout.binding.inherit",
        "layout.save",
    ]);
    e.page = e.ui.resume(&e.db, None).unwrap().page.unwrap();
    e.enter(&[
        "layout.shortcuts",
        "layout.shortcut.Up",
        "layout.shortcut.move",
        "layout.button.South",
        "layout.save",
    ]);
    assert_eq!(e.shortcuts()[&Button::South], KEYBOARD);
    let game = e.ui.preset(&e.db, Some(&owner)).unwrap();
    assert!(!game.fn_bindings.contains_key(&Button::South));
    assert!(!game.fn_bindings.contains_key(&Button::Up));
    e.owner(&owner);
    e.enter(&[
        "layout.owner_edit",
        "layout.layer",
        "layout.button.South",
        "layout.binding.follow",
        "layout.save",
    ]);
    assert_eq!(
        e.ui.preset(&e.db, Some(&owner)).unwrap().fn_bindings[&Button::South],
        KEYBOARD
    );
}

#[test]
fn temporary_desktop_draft_expires_on_exit_even_without_a_saved_patch_or_xbox_token() {
    let mut e = Editor::new();
    let owner = Uuid::new_v4().to_string();
    let other = Uuid::new_v4().to_string();
    for suspended in [false, true] {
        e.owner(&owner);
        e.enter(&[
            "layout.temporary_edit",
            "layout.button.South",
            "layout.binding.disable",
        ]);
        let stale = e.page.revision;
        if suspended {
            e.owner(&other);
        }
        assert!(!e.ui.clear_temporary(Some(&owner)).unwrap());
        assert!(e.ui.edit(&e.db, stale, "layout.save", "").is_err());
        e.owner(&owner);
        assert_eq!(e.page.field("layout.button.South").unwrap().value, "禁用");
        assert!(e.page.field("layout.save").unwrap().disabled);
        assert!(e.page.field("layout.review").is_none());
        assert!(e
            .ui
            .edit(&e.db, e.page.revision, "layout.save", "")
            .is_err());
        e.enter(&["layout.back"]);
        assert_ne!(
            e.ui.preset(&e.db, Some(&owner))
                .unwrap()
                .binding(Button::South),
            Binding::Disabled
        );
    }
}

#[test]
fn migrated_base_reset_restores_system_default_unless_fn_fallback_was_explicit() {
    for explicit in [false, true] {
        let mut e = Editor::new();
        let mut old = LayoutPatch::default();
        old.bindings.insert(Button::Down, Binding::Disabled);
        let id = store::create(&e.db, store::DESKTOP_ID, "Migrated", false, Some(&old)).unwrap();
        e.db.execute_batch("DROP TABLE wdeck_layout_shortcuts_v1")
            .unwrap();
        store::install_schema(&e.db).unwrap();
        e.enter(&[
            "layout.library",
            &format!("layout.preset.{id}"),
            "layout.edit",
        ]);
        if explicit {
            e.enter(&[
                "layout.layer",
                "layout.button.Down",
                "layout.binding.inherit",
                "layout.layer",
            ]);
        }
        e.enter(&["layout.reset.Down", "layout.reset.confirm", "layout.layer"]);
        assert_eq!(
            e.page
                .field("layout.button.Down")
                .unwrap()
                .value
                .contains("系统监视器"),
            !explicit
        );
        e.enter(&["layout.save"]);
        assert_eq!(
            store::resolve(&e.db, &id)
                .unwrap()
                .0
                .fn_bindings
                .contains_key(&Button::Down),
            !explicit
        );
    }
}

#[test]
fn legacy_gamepad_only_exposes_supported_fn_keys_and_actions() {
    let mut e = Editor::new();
    let id = store::copy(&e.db, store::GAMEPAD_ID, "Virtual", true).unwrap();
    e.enter(&[
        "layout.library",
        &format!("layout.preset.{id}"),
        "layout.edit",
        "layout.layer",
    ]);
    assert!(e.page.field("layout.button.LeftTrigger").is_none());
    e.enter(&["layout.button.South"]);
    for key in [
        "layout.binding.system.Mute",
        "layout.binding.keys",
        "layout.binding.pad.West",
    ] {
        assert!(e.page.field(key).is_none());
    }
    e.enter(&[SWITCH, &format!("layout.app.{STEAM_APP_ID}"), "layout.save"]);
    assert_eq!(
        store::resolve(&e.db, &id).unwrap().0.fn_bindings[&Button::South],
        Binding::SwitchApplication {
            id: STEAM_APP_ID.into()
        }
    );
}

impl Editor {
    fn directions(&mut self) {
        self.enter(&[
            "layout.temporary_edit",
            "layout.options",
            "layout.directions",
        ]);
    }

    fn enable(&mut self, value: bool) {
        self.page = self
            .ui
            .edit(
                &self.db,
                self.page.revision,
                "layout.directions.enabled",
                if value { "true" } else { "false" },
            )
            .unwrap()
            .page
            .unwrap();
    }

    fn sample(&mut self, event: InputEvent) -> LayoutEffect {
        let effect = self.ui.event(&self.db, &event).unwrap();
        if let Some(page) = effect.page.clone() {
            self.page = page;
        }
        effect
    }

    fn press(&mut self, observation: Observation, button: Button) -> LayoutEffect {
        self.sample(InputEvent::Observed {
            observation,
            sample: DeviceSample::Button {
                button,
                pressed: true,
            },
        })
    }

    fn record(&mut self) -> Observation {
        let effect = self
            .ui
            .edit(
                &self.db,
                self.page.revision,
                "layout.instruction.record",
                "",
            )
            .unwrap();
        self.page = effect.page.unwrap();
        assert!(self.ui.recording_directions());
        effect.start_observation.unwrap()
    }
}

#[test]
fn manual_instruction_edit_checks_both_prefixes_and_bounds_without_a_pad() {
    let mut e = Editor::new();
    e.directions();
    e.enter(&["layout.directions.add", "layout.instruction.target"]);
    assert!(e.page.field("layout.binding.system.Screenshot").is_none());
    assert!(e.page.field("layout.binding.system.Sidebar").is_none());
    e.enter(&[
        "layout.binding.system.Mute",
        "layout.instruction.Up",
        "layout.instruction.Right",
    ]);
    assert!(e.page.note.contains("前缀冲突") && e.page.note.contains("多任务"));
    assert!(e
        .page
        .field("layout.instruction.target")
        .unwrap()
        .value
        .contains("切换静音"));
    assert!(e.page.field("layout.instruction.record").is_none());
    assert!(e.page.field("layout.instruction.apply").unwrap().disabled);
    e.enter(&["layout.instruction.Down"]);
    assert!(e.page.note.contains("重复"));
    e.enter(&["layout.instruction.Right"]);
    assert!(e.page.note.contains("前缀冲突"));
    assert!(e
        .ui
        .edit(&e.db, e.page.revision, "layout.instruction.apply", "")
        .is_err());
    e.enter(&[
        "layout.instruction.undo",
        "layout.instruction.undo",
        "layout.instruction.Right",
        "layout.instruction.Right",
        "layout.instruction.Right",
        "layout.instruction.Right",
    ]);
    assert!(e.page.field("layout.instruction.Right").unwrap().disabled);
    e.enter(&[
        "layout.instruction.apply",
        "layout.directions.add",
        "layout.instruction.Left",
        "layout.instruction.Left",
        "layout.instruction.target",
        "layout.binding.system.Home",
        "layout.instruction.apply",
    ]);
    assert!(e.page.field("layout.directions.add").unwrap().disabled);
    e.enter(&["layout.directions.7", "layout.instruction.delete"]);
    assert!(!e.page.field("layout.directions.add").unwrap().disabled);
    e.enable(false);
    e.enable(true);
    assert!(e.page.field("layout.directions.6").is_some());
    e.enter(&["layout.back", "layout.back", "layout.back"]);
    assert_eq!(
        e.ui.runtime(&e.db, None, None).unwrap().directions,
        crate::default_directions()
    );
}

#[test]
fn closing_an_instruction_table_releases_the_chassis_key_and_preserves_inheritance() {
    let mut e = Editor::new();
    let owner = Uuid::new_v4().to_string();
    e.owner(&owner);
    e.enter(&["layout.owner_edit", "layout.options", "layout.directions"]);
    e.enable(false);
    e.enter(&["layout.back", "layout.back"]);
    assert_ne!(
        e.page.field("layout.button.BackRight").unwrap().value,
        "方向指令"
    );
    e.enter(&["layout.save", "layout.effective"]);
    let field = e.page.field("layout.effective.directions").unwrap();
    assert_eq!(field.value, "已关闭");
    assert_eq!(field.detail, "游戏覆盖");
    assert!(e
        .ui
        .runtime(&e.db, Some(&owner), None)
        .unwrap()
        .directions
        .is_empty());
    assert_eq!(
        e.ui.runtime(&e.db, Some(&owner), Some(BuiltinLayout::Xbox))
            .unwrap()
            .directions,
        crate::default_directions()
    );
    e.enter(&["layout.back"]);
    e.directions();
    e.enable(true);
    e.enter(&["layout.back", "layout.back", "layout.save"]);
    assert_eq!(
        e.ui.runtime(&e.db, Some(&owner), None).unwrap().directions,
        crate::default_directions()
    );
    e.directions();
    e.enter(&[
        "layout.directions.inherit",
        "layout.back",
        "layout.back",
        "layout.save",
    ]);
    assert!(e
        .ui
        .runtime(&e.db, Some(&owner), None)
        .unwrap()
        .directions
        .is_empty());
    e.enter(&[
        "layout.owner_edit",
        "layout.options",
        "layout.directions",
        "layout.directions.inherit",
        "layout.back",
        "layout.back",
        "layout.save",
    ]);
    assert_eq!(
        e.ui.runtime(&e.db, Some(&owner), None).unwrap().directions,
        crate::default_directions()
    );
}

#[test]
fn direction_application_picker_keeps_the_original_target_and_rechecks_new_choices() {
    let mut e = Editor::new();
    let owner = Uuid::new_v4().to_string();
    e.owner(&owner);
    let steam = format!("layout.app.{STEAM_APP_ID}");
    e.enter(&[
        "layout.owner_edit",
        "layout.options",
        "layout.directions",
        "layout.directions.0",
        "layout.instruction.target",
        SWITCH,
        &steam,
        "layout.instruction.apply",
        "layout.back",
        "layout.back",
        "layout.save",
    ]);
    e.directions();
    e.enter(&["layout.directions.0", "layout.instruction.target", SWITCH]);
    assert_eq!(e.page.cursor, steam);
    let old = e.page.revision;
    e.page =
        e.ui.refresh_applications(&e.db, [(SYSTEM_MONITOR_ID.into(), "系统监视器".into())])
            .unwrap()
            .page
            .unwrap();
    assert!(e.page.field(&steam).unwrap().disabled);
    assert!(e.ui.edit(&e.db, old, &steam, "").is_err());
    e.enter(&["layout.back", "layout.back"]);
    assert!(e
        .page
        .field("layout.instruction.target")
        .unwrap()
        .value
        .contains("暂不可用"));
    e.enter(&[
        "layout.back",
        "layout.directions.1",
        "layout.instruction.delete",
        "layout.back",
        "layout.back",
        "layout.save",
    ]);
    let rows = e.ui.runtime(&e.db, Some(&owner), None).unwrap().directions;
    assert_eq!(
        rows[0].binding,
        Binding::SwitchApplication {
            id: STEAM_APP_ID.into()
        }
    );
    e.directions();
    e.enter(&[
        "layout.directions.0",
        "layout.instruction.target",
        SWITCH,
        &format!("layout.app.{SYSTEM_MONITOR_ID}"),
        "layout.instruction.apply",
        "layout.back",
        "layout.back",
    ]);
    e.page = e.ui.refresh_applications(&e.db, []).unwrap().page.unwrap();
    assert!(e
        .ui
        .edit(&e.db, e.page.revision, "layout.save", "")
        .is_err());
    assert_eq!(
        e.ui.runtime(&e.db, Some(&owner), None).unwrap().directions,
        rows
    );
}

#[test]
fn instruction_recording_lives_for_one_observation_and_never_edits_the_saved_table() {
    use Button::*;
    let mut e = Editor::new();
    e.directions();
    e.enter(&["layout.directions.0", "layout.instruction.undo"]);
    let initial = e.page.note.clone();
    let add = |id, path: &str| {
        InputEvent::DeviceAdded(DeviceInfo {
            id,
            path: path.into(),
            name: "pad".into(),
            buttons: Button::ALL.to_vec(),
            axes: vec![],
        })
    };
    e.sample(add(1, "external"));
    assert!(e.page.field("layout.instruction.record").is_none());
    e.sample(add(2, "inputplumber:xb360"));
    assert!(e.page.field("layout.instruction.record").is_none());
    e.sample(add(3, "inputplumber:keyboard"));
    let first = e.record();
    assert_eq!(first.device, 2);
    e.press(first, Right);
    assert!(e.press(first, South).page.is_none());
    assert!(e.ui.recording_directions());
    let cancel = e.press(first, East);
    assert!(
        matches!(cancel.commands.as_slice(),[InputCommand::StopObservation(old)] if *old==first)
    );
    assert_eq!(e.page.note, initial);
    let second = e.record();
    assert!(second.generation > first.generation);
    assert!(e.press(first, Left).page.is_none());
    assert!(e.sample(InputEvent::ObservationLost(first)).page.is_none());
    e.press(second, Down);
    e.press(second, Right);
    e.sample(InputEvent::ObservationLost(second));
    assert_eq!(e.page.note, initial);
    assert!(!e.ui.recording_directions());
    let third = e.record();
    e.press(third, Down);
    e.sample(add(2, "inputplumber:xb360"));
    assert!(!e.ui.recording_directions());
    assert_eq!(e.page.note, initial);
    let fourth = e.record();
    e.press(fourth, Down);
    e.press(fourth, Right);
    let recorded = e.press(fourth, South);
    assert!(
        matches!(recorded.commands.as_slice(),[InputCommand::StopObservation(old)] if *old==fourth)
    );
    assert_eq!(e.page.id, "layout.instruction");
    assert!(e.page.note.contains("↓  →"));
    assert!(e.press(fourth, South).page.is_none());
    e.enter(&["layout.instruction.apply"]);
    assert_eq!(
        e.ui.runtime(&e.db, None, None).unwrap().directions,
        crate::default_directions()
    );
    e.enter(&["layout.directions.0"]);
    let next = e.record();
    e.press(next, Right);
    e.press(next, Left);
    e.enter(&["layout.recording.finish"]);
    assert!(!e.ui.observing_device());
    e.enter(&["layout.back", "layout.back", "layout.back", "layout.save"]);
    assert_eq!(
        e.ui.runtime(&e.db, None, None).unwrap().directions[0].sequence,
        vec![Down, Right]
    );
}
