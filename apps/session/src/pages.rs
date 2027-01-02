//! Each UI gets a stack of typed views. A page revision is a short-lived
//! capability scoped to its UI, route, owner and the module's own revision.
mod control_center;
#[cfg(test)]
mod disk_tests;
mod remote_panel;
#[cfg(test)]
pub(super) fn shared_save_fixture(core: &mut Core) -> Result<db::Record> {
    disk_tests::publish(core)
}
#[cfg(test)]
pub(super) fn shared_save_press(core: &mut Core, key: &str) -> Result<()> {
    let page = &core.pages.permits[&SAVES].wire;
    ensure!(
        page.accepts(page.revision, key, ""),
        "missing {key} on {}",
        page.title
    );
    core.field(SAVES, page.revision, key, String::new())
}
pub(crate) mod download;
pub(crate) mod fan;
pub(crate) mod gallery;
pub(crate) const DOWNLOADS: Role = Role::App(ManagementKind::Downloads);
mod game;
pub(super) use game::GameTab;
pub(super) mod hud;
mod layouts;
mod management_editor;
mod notice_feed;
#[cfg(test)]
mod observation_tests;
#[cfg(test)]
mod patch_tests;
pub(crate) mod power;
#[cfg(test)]
mod power_tests;
pub(crate) mod proxy;
mod quick_layout;
mod save_sync;
mod settings_navigation;
mod sidebar_settings;
#[cfg(test)]
mod sidebar_tests;
mod steam_list;
#[cfg(test)]
mod steam_list_tests;
#[cfg(test)]
mod stop_tests;
pub(crate) mod switch;
mod system;
mod tool_navigation;
mod update_center;
pub(crate) use update_center::when as local_time;
#[cfg(test)]
mod update_tests;
mod updates;
#[cfg(test)]
mod warning_tests;
mod wifi;
use super::*;
use crate::steam_list::ROLE as STEAM_LIST;
pub(super) use quick_layout::QuickLayout;
pub(super) const UPDATES: Role = Role::App(ManagementKind::Updates);
pub(super) const SETTINGS: Role = Role::App(ManagementKind::Settings);
pub(super) const STORAGE: Role = Role::App(ManagementKind::Storage);
pub(super) const SAVES: Role = Role::App(ManagementKind::Saves);
pub(super) const LAYOUTS: Role = Role::App(ManagementKind::Layouts);
pub(super) const GAME: Role = Role::App(ManagementKind::Game);
pub(super) const GALLERY: Role = Role::App(ManagementKind::Gallery);
use wdeck_device::{AudioStatus, PairingScope};
use wdeck_layouts::LayoutEffect;

#[cfg(test)]
pub(super) fn fixture_paths(home: &std::path::Path) -> Result<Paths> {
    use std::os::unix::fs::PermissionsExt;
    let data = home.join("data");
    let paths = Paths {
        prefixes: data.join("prefixes"),
        saves: data.join("saves"),
        art: data.join("art"),
        bin: std::env::var("WD_STORAGE_BIN")?.into(),
        runtime: home.join("runtime"),
        platform: home.join("platform"),
        home: home.to_path_buf(),
        data,
    };
    for path in [
        &paths.data,
        &paths.prefixes,
        &paths.saves,
        &paths.art,
        &paths.runtime,
    ] {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(paths)
}

// Actor fixtures stop short of running a compositor. Use the actual pending
// task, present it as a candidate and commit its return chain only on success.
// The Xvfb session smoke test covers the separate client and frame receipt.
#[cfg(test)]
pub(super) fn present_actor(core: &mut Core, role: Role) -> Result<String> {
    let (requested, task, passive, _) = core.waiting.take().context("missing application entry")?;
    assert_eq!(requested, role);
    assert!(!passive && (role.is_management() || role == Role::Home));
    let previous = core.focus.current.as_ref().map(|s| s.base.task.clone());
    core.focus.target = Some(focus::Scene {
        base: focus::Target::ui(role, role.app_id(), task.clone()),
        layer: None,
    });
    core.focus.phase = focus::Phase::Present;
    core.last_scene.insert(role, (true, task.clone()));
    if role == Role::Home {
        core.present_home_page()?;
    } else {
        core.present_management(role, &task)?;
    }
    core.focus.phase = focus::Phase::Verify;
    core.focus
        .commit(core.focus.compositor)
        .context("application activation failed")?;
    let offer = core.management.browser_offer(&task);
    core.management
        .commit(&task, previous.as_deref(), &core.pages);
    core.finish_home_sheet_frame(core.focus.epoch, true);
    core.finish_app_return(&task)?;
    if let Some(id) = offer {
        core.commit_browser_offer(id)?;
    }
    Ok(task)
}

const BOTTOM_PRESETS: &[u32] = &[0, 30, 60, 120];
fn bottom_time_fields(page: &mut Page, timeout: u32) {
    let index = BOTTOM_PRESETS.iter().position(|&t| t == timeout);
    let mut names = vec![
        "常亮".to_owned(),
        "30 秒".into(),
        "60 秒".into(),
        "120 秒".into(),
    ];
    if index.is_none() {
        names.push(format!("{timeout} 秒"));
    }
    page.push(
        Field::new("bottom.timeout", "副屏熄屏时间")
            .keep_edit()
            .choice_with_values(
                BOTTOM_PRESETS.iter().copied().chain([timeout]).zip(names),
                index.unwrap_or(BOTTOM_PRESETS.len()),
            ),
    );
    page.push(
        Field::new("bottom.seconds", "自定义秒数")
            .keep_edit()
            .edit(4)
            .note("5 – 3600 秒")
            .value(if timeout == 0 {
                String::new()
            } else {
                timeout.to_string()
            }),
    );
}

fn keyboard_fields(fields: &mut Vec<Field>, keyboard: &osk::Keyboard, bottom: bool) {
    fields.push(
        system::Setting::AutoKeyboard
            .field()
            .section("触摸键盘")
            .toggle(keyboard.auto)
            .note("点按输入框时在主屏显示，Fn ＋ ↑ 可随时切换"),
    );
    if bottom && !keyboard.auto {
        fields.push(
            Field::new("keyboard.bottom", "输入时使用副屏键盘")
                .toggle(keyboard.bottom)
                .note("结束输入时恢复副屏，手动切页后保留当前页"),
        );
    }
    fields.push(
        Field::new("keyboard.shortcuts", "键盘操作")
            .readonly()
            .note("LT 大写 · X 退格 · LB / RB 移动光标 · RT 功能键 · 按住 Select 查看提示"),
    );
}

fn bottom_seconds(key: &str, value: &str, current: u32) -> Option<u32> {
    match key {
        "bottom.timeout" => value
            .parse::<u32>()
            .ok()
            .filter(|t| BOTTOM_PRESETS.contains(t) || *t == current),
        "bottom.seconds" => value.parse::<u32>().ok().filter(|v| (5..=3600).contains(v)),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum View {
    System(SettingsCategory),
    Idle,
    Proxy,
    SaveSync,
    FanCurve,
    Theme,
    QuickLayout,
    Hud,
    HudEditor,
    QuickHud,
    RemoteInput,
    Floating,
    Device(String),
    // Trusted deep link, resolved before installing a page permit.
    SettingsTarget {
        device: SettingsDevice,
        cursor: Option<String>,
        menu_cursor: Option<String>,
    },
    WiredTarget,
    CategoryTarget(SettingsCategory, &'static str),
    Storage,
    PatchReview(uuid::Uuid),
    Disk(disk::Screen),
    Hidden,
    Legacy,
    Power,
    Confirm(String),
    QuickDisconnect {
        control: system::QuickControl,
        adapter: Option<String>,
    },
    GameMenu(String),
    Game(String, GameTab),
    MoveGame(String),
    Patch(uuid::Uuid, u64),
    Repair(uuid::Uuid),
    LibraryTransfer(uuid::Uuid),
    Remove(String),
    SteamInstall {
        id: String,
        app: String,
        position: u64,
        root: Option<wdeck_launcher::SteamRoot>,
    },
    SteamList,
    Gallery,
    Download(download::Screen),
    Saves(String),
    LaunchSync(uuid::Uuid),
    Layout(Option<String>),
    LaunchLayout {
        install: uuid::Uuid,
        intent: uuid::Uuid,
    },
    Import(String),
    Shelf(ShelfTab),
    Warnings,
    Activity(String),
    BackgroundExit(String, tasks::BackgroundExit),
    Runtime(Box<updates::Review>),
    Runtimes(usize),
    Diagnostics,
    Updates(updater::Screen),
    // Only Session may request a component or a game-specific preparation.
    UpdateTarget(updater::Destination),
}

impl View {
    pub(super) fn home_sheet(&self) -> bool {
        matches!(self, Self::Hidden | Self::Power | Self::Activity(_))
    }

    fn update_view(&self) -> bool {
        matches!(
            self,
            View::Updates(_) | View::Runtimes(_) | View::Diagnostics
        )
    }

    fn accepts_data_host(&self, role: Role) -> bool {
        match self {
            View::Hidden | View::LaunchSync(_) | View::GameMenu(_) => role == Role::Home,
            View::Game(..) | View::MoveGame(_) => role == GAME,
            View::Patch(..) => role == GAME,
            View::Saves(_) => role == SAVES,
            View::SaveSync | View::FanCurve | View::Floating => role == SETTINGS,
            View::RemoteInput => matches!(role, Role::Shell | SETTINGS),
            View::SteamList => role == STEAM_LIST,
            View::Download(screen) => {
                role == DOWNLOADS || role == SETTINGS && *screen == download::Screen::Settings
            }
            View::Gallery => role == GALLERY,
            View::Storage
            | View::Disk(_)
            | View::Legacy
            | View::LibraryTransfer(_)
            | View::PatchReview(_) => role == STORAGE,
            View::UpdateTarget(_) => false,
            view if view.update_view() => role == UPDATES,
            _ => !matches!(
                role,
                SAVES | STEAM_LIST | STORAGE | UPDATES | GALLERY | DOWNLOADS
            ),
        }
    }
}
#[derive(Clone)]
struct Permit {
    power: Option<Box<power::Review>>,
    view: View,
    wire: Page,
    original: u64,
    scope: Option<audio::Scope>,
    audio: AudioStatus,
    volume_revisions: HashMap<&'static str, VecDeque<u64>>,
    edit_revisions: HashMap<String, VecDeque<u64>>,
}
impl Permit {
    /// Keep the selected controls authorized during changes to their values only.
    fn same_adjustments(
        &self,
        next: &Page,
        scope: &Option<audio::Scope>,
        audio: &AudioStatus,
    ) -> bool {
        if self.view == View::Download(download::Screen::List) {
            return download::same_list(&self.wire, next);
        }
        let progress = match self.view {
            View::Updates(updater::Screen::Frontend) => Some("frontend.progress"),
            View::Updates(updater::Screen::Banana(..)) => Some("banana.progress"),
            _ => None,
        };
        if let Some(key) = progress.filter(|_| next.revision != 0 && next.revision == self.original)
        {
            // Only keep cancel enabled across progress of this exact job.
            let mut old = self.wire.clone();
            old.revision = self.original;
            if let (Some(a), Some(b)) = (
                old.fields.iter_mut().find(|f| f.key == key),
                next.field(key),
            ) {
                if matches!(a.control, Control::Progress { .. })
                    && matches!(b.control, Control::Progress { .. })
                {
                    a.clone_from(b);
                }
                return old == *next;
            }
            return false;
        }
        let quick = self.view == View::Shelf(ShelfTab::Controls);
        if !(quick || self.view == View::Device("audio".into()))
            || self.original != next.revision
            || &self.scope != scope
            || !same_audio_targets(&self.audio, audio)
        {
            return false;
        }
        let mut old = self.wire.clone();
        old.revision = self.original;
        for (a, b) in old.fields.iter_mut().zip(&next.fields) {
            if (quick && matches!(a.key.as_str(), "brightness" | "volume"))
                || (!quick && volume_direction(&a.key).is_some())
            {
                if let (Control::Range { value: current, .. }, Control::Range { value, .. }) =
                    (&mut a.control, &b.control)
                {
                    *current = *value;
                    a.value.clone_from(&b.value);
                }
            }
        }
        old == *next
    }

    // A progress event can be in flight when the user presses Confirm.
    // Retain only recent text capabilities with unchanged original values.
    fn retained_edits(&self, next: &Page) -> HashMap<String, VecDeque<u64>> {
        next.fields
            .iter()
            .filter(|field| {
                field.keep_edit
                    && matches!(field.control, Control::Text { secret: false, .. })
                    && self.wire.preserves_edit(next, &field.key)
            })
            .map(|field| {
                let mut issued = self
                    .edit_revisions
                    .get(&field.key)
                    .cloned()
                    .unwrap_or_default();
                issued.push_front(self.wire.revision);
                issued.truncate(8);
                (field.key.clone(), issued)
            })
            .collect()
    }
    fn retained_volume_revisions(
        &self,
        next: &Page,
        scope: &audio::Scope,
        audio: &AudioStatus,
    ) -> HashMap<&'static str, VecDeque<u64>> {
        if self.scope.as_ref() != Some(scope)
            || self.wire.id != next.id
            || self.wire.style != next.style
        {
            return HashMap::new();
        }
        let controls: &[(&str, bool)] = match &self.view {
            View::Shelf(ShelfTab::Controls) => &[("volume", false)],
            View::Device(section) if section == "audio" => &[
                ("device.audio.output.volume", false),
                ("device.audio.input.volume", true),
            ],
            _ => &[],
        };
        controls
            .iter()
            .filter_map(|&(key, input)| {
                let target = audio.reading(input).map(|v| &v.target)?;
                if self.audio.reading(input).map(|v| &v.target) != Some(target) {
                    return None;
                }
                let old = volume_contract(&self.wire, key)?;
                if volume_contract(next, key).as_ref() != Some(&old) {
                    return None;
                }
                let mut revisions = self.volume_revisions.get(key).cloned().unwrap_or_default();
                if revisions.back() != Some(&self.wire.revision) {
                    if revisions.len() == 8 {
                        revisions.pop_front();
                    }
                    revisions.push_back(self.wire.revision);
                }
                Some((key, revisions))
            })
            .collect()
    }
}

fn volume_contract(page: &Page, key: &str) -> Option<Field> {
    range_contract(page.field(key)?)
}

fn range_contract(field: &Field) -> Option<Field> {
    if field.disabled || !matches!(&field.control, Control::Range { .. }) {
        return None;
    }
    let mut field = field.clone();
    if let Control::Range { value, .. } = &mut field.control {
        *value = 0;
    }
    field.control_generation = 0;
    // A reading such as "背光关闭" can change with the level. It does not
    // replace the device, its numeric domain or its write permission.
    field.value.clear();
    field.default_value = None;
    field.default_label.clear();
    Some(field)
}

fn same_audio_targets(a: &AudioStatus, b: &AudioStatus) -> bool {
    [false, true]
        .into_iter()
        .all(|input| a.reading(input).map(|v| &v.target) == b.reading(input).map(|v| &v.target))
}

fn volume_direction(key: &str) -> Option<bool> {
    match key {
        "device.audio.output.volume" => Some(false),
        "device.audio.input.volume" => Some(true),
        _ => None,
    }
}

fn device_waiting(page: Page, action: PendingAction) -> Page {
    let mut pending = page.clone().waiting(action.label());
    if action == PendingAction::MuteAudio {
        for (next, previous) in pending.fields.iter_mut().zip(page.fields) {
            if volume_direction(&next.key).is_some() {
                *next = previous;
            }
        }
    }
    pending
}

/// An entry intent bound to a single focus transaction. Banners open the regular feed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Reader {
    Banner { id: String, generation: u64 },
    Warnings,
    RemoteInput,
}

#[derive(Default)]
pub(super) struct Pages {
    remote_waiting: Option<(u64, u64)>,
    fan: Option<fan::Editor>,
    stacks: HashMap<Role, Vec<View>>,
    tools: tool_navigation::Projections,
    permits: HashMap<Role, Permit>,
    serial: u64,
    device: HashMap<Role, u64>,
    scopes: HashMap<Role, DeviceViewScope>,
    audio: HashMap<Role, AudioStatus>,
    busy: HashMap<Role, (PendingAction, Page)>,
    quick_toggles: HashMap<system::Setting, (u64, bool, audio::Scope)>,
    pairing: HashMap<Role, PairingView>,
    wifi_scans: HashMap<Role, wifi::Scan>,
    wifi_jobs: HashMap<u64, DeviceViewScope>,
    reread_display: HashSet<Role>,
    proxy: proxy::State,
    save_picker: save_sync::Picker,
    pub(super) shelf: ShelfTab,
    pub(super) pending_reader: Option<(u64, Reader)>,
    notice_paint: Option<(u64, u64, String)>,
    retained_home_device: bool,
    // Only the newly pushed Home sheet is provisional. Never undo an
    // existing local visit when a second entry is canceled.
    home_sheet_candidate: Option<u64>,
    retained_settings_device: bool,
    pending_settings: Option<settings_navigation::Pending>,
    settings_candidate: Option<settings_navigation::Candidate>,
    settings_back: Option<u64>,
    settings_download_location: Option<u64>,
    browser_rule_draft: Option<String>,
    management_editor: Option<management_editor::Grant>,
    // Only the projection currently granted to the shared Saves window.
    // Other instances keep their own draft and generation in Archives.
    pub(super) archive: Option<wdeck_archive_ui::ViewRef>,
}

#[derive(Default)]
struct DeviceViewScope(audio::Scope);

impl Drop for DeviceViewScope {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

struct PairingView {
    ticket: u64,
    scope: PairingScope,
    update: Option<Page>,
}

impl Drop for PairingView {
    fn drop(&mut self) {
        self.scope.revoke();
    }
}

/// Identity of one explicit sleep confirmation, even if the same dialog
/// is closed and reopened while logind is still scheduling the request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SleepDialog {
    pub(super) role: Role,
    revision: u64,
}
impl Pages {
    pub(super) fn sleep_dialog(&self, role: Role) -> Option<SleepDialog> {
        let permit = self.permits.get(&role)?;
        (matches!(&permit.view, View::Confirm(key) if key == "sleep")
            && self.view(role).as_ref() == Some(&permit.view))
        .then_some(SleepDialog {
            role,
            revision: permit.wire.revision,
        })
    }

    pub(super) fn showing_game_input(&self) -> bool {
        matches!(
            self.stacks.get(&Role::Shell).and_then(|s| s.last()),
            Some(View::Shelf(ShelfTab::System))
        )
    }

    pub(crate) fn storage_editor_allowed(&self, revision: u64, key: &str) -> bool {
        self.permits.get(&STORAGE).is_some_and(|permit| {
            key == "transfer-name"
                && permit.wire.revision == revision
                && matches!(permit.view, View::LibraryTransfer(_))
                && self.view(STORAGE).as_ref() == Some(&permit.view)
                && permit.wire.field(key).is_some_and(|field| {
                    !field.disabled
                        && matches!(
                            field.control,
                            Control::Text {
                                secret: false,
                                limit: library_transfer::NAME_LIMIT
                            }
                        )
                })
        })
    }

    pub(super) fn contains_view(&self, role: Role, view: &View) -> bool {
        if let Some(task) = self.management_task(role) {
            return self.tool_contains(role, task, view);
        }
        self.stacks
            .get(&role)
            .is_some_and(|stack| stack.contains(view))
    }

    pub(super) fn shortcut_page(&self, role: Role, task: &str) -> Option<u64> {
        if role.is_layer()
            || self.pairing.contains_key(&role)
            || matches!(role, Role::App(_)) && self.management_task(role) != Some(task)
        {
            return None;
        }
        let Some(view) = self.view_ref(role) else {
            return (matches!(role, Role::Home | Role::Files) && !self.permits.contains_key(&role))
                .then_some(0);
        };
        let permit = self.permits.get(&role)?;
        (&permit.view == view
            && !matches!(
                view,
                View::LaunchLayout { .. } | View::LaunchSync(_) | View::Power
            )
            && !permit.wire.dialog())
        .then_some(permit.wire.revision)
    }

    pub(super) fn view(&self, r: Role) -> Option<View> {
        self.view_ref(r).cloned()
    }
    pub(super) fn reader_root(&self) -> bool {
        matches!(
            self.stacks.get(&Role::Shell).map(Vec::as_slice),
            Some([View::Warnings | View::RemoteInput])
        )
    }
    pub(super) fn take_reader(&mut self, epoch: u64) -> Option<Reader> {
        self.pending_reader
            .take()
            .filter(|(generation, _)| *generation == epoch)
            .map(|(_, id)| id)
    }
    fn next(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    pub(super) fn scope(&self, role: Role) -> Option<&audio::Scope> {
        self.scopes.get(&role).map(|scope| &scope.0)
    }

    /// Retain presentation only. Pending reads, pairing scopes and all
    /// device write authority expire as soon as this host loses ownership.
    fn suspend_device(&mut self, role: Role) -> Option<u64> {
        let revision = self
            .permits
            .get(&role)
            .filter(|p| {
                matches!(p.view, View::Device(_)) && self.view(role).as_ref() == Some(&p.view)
            })
            .map(|p| p.wire.revision);
        if revision.is_some() || self.scope(role).is_some() {
            self.retire_device(role);
            self.permits.remove(&role);
            if role == SETTINGS {
                self.retained_settings_device |= revision.is_some();
                self.abandon_settings_navigation();
            } else {
                self.retained_home_device |= revision.is_some();
            }
        }
        revision
    }

    pub(super) fn forget_client(&mut self, role: Role) {
        if role == DOWNLOADS {
            self.browser_rule_draft = None;
        }
        self.retire_device(role);
        self.permits.remove(&role);
        self.stacks.remove(&role);
        self.forget_management_editor(role);
        if role == SETTINGS {
            self.settings_back = None;
            self.settings_download_location = None;
            self.pending_settings = None;
            self.settings_candidate = None;
            self.retained_settings_device = false;
            self.proxy.release();
            self.fan = None;
            self.save_picker = Default::default();
        }
    }

    fn retire_device(&mut self, role: Role) {
        self.scopes.remove(&role);
        self.pairing.remove(&role);
        self.wifi_scans.remove(&role);
        self.device.remove(&role);
        self.audio.remove(&role);
        self.busy.remove(&role);
        self.reread_display.remove(&role);
    }

    fn grant(&mut self, r: Role, view: View, mut p: Page) -> Page {
        if r == SETTINGS && view == View::FanCurve {
            if let Some(editor) = self.fan.as_mut() {
                editor.serial = 0;
            }
        }
        self.range_generations(r, &view, &mut p);
        let original = p.revision;
        let scope = self.scope(r).cloned();
        let audio = self.audio.get(&r).cloned().unwrap_or_default();
        let edit_revisions = self
            .permits
            .get(&r)
            .filter(|old| {
                old.view == view
                    && (r == Role::Import
                        || (r == GAME && matches!(view, View::Game(_, GameTab::Run)))
                        || (r == SETTINGS && matches!(view, View::SaveSync | View::Proxy)))
            })
            .map(|old| old.retained_edits(&p))
            .unwrap_or_default();
        let volume_revisions = self
            .permits
            .get(&r)
            .filter(|old| old.view == view)
            .zip(scope.as_ref())
            .map(|(old, scope)| old.retained_volume_revisions(&p, scope, &audio))
            .unwrap_or_default();
        p.revision = self
            .permits
            .get(&r)
            .filter(|old| old.view == view && old.same_adjustments(&p, &scope, &audio))
            .map(|old| old.wire.revision)
            .unwrap_or_else(|| self.next());
        self.permits.insert(
            r,
            Permit {
                power: None,
                view,
                original,
                wire: p.clone(),
                scope,
                audio,
                volume_revisions,
                edit_revisions,
            },
        );
        p
    }
    fn range_generations(&self, role: Role, view: &View, page: &mut Page) {
        let prior = self.permits.get(&role).filter(|p| {
            &p.view == view
                && p.scope.as_ref() == self.scope(role)
                && p.wire.id == page.id
                && p.wire.style == page.style
        });
        for field in &mut page.fields {
            field.live_range = !field.disabled
                && matches!(field.control, Control::Range { .. })
                && match view {
                    View::Shelf(ShelfTab::Controls) => {
                        matches!(field.key.as_str(), "brightness" | "volume")
                    }
                    View::Device(section) if section == "audio" => {
                        volume_direction(&field.key).is_some()
                    }
                    _ => false,
                };
            let Some(contract) = range_contract(field) else {
                if !matches!(field.control, Control::Download { .. }) {
                    field.control_generation = 0;
                }
                continue;
            };
            let retained = prior.and_then(|p| {
                let input = (matches!(view, View::Shelf(ShelfTab::Controls))
                    && field.key == "volume")
                    .then_some(false)
                    .or_else(|| volume_direction(&field.key));
                if let Some(input) = input {
                    let before = p.audio.reading(input).map(|v| &v.target)?;
                    let current = self.audio.get(&role)?.reading(input).map(|v| &v.target)?;
                    if before != current {
                        return None;
                    }
                } else if p.original != page.revision {
                    return None;
                }
                let previous = p.wire.field(&field.key)?;
                (range_contract(previous).as_ref() == Some(&contract))
                    .then_some(previous.control_generation)
            });
            field.control_generation = retained.unwrap_or(self.serial.saturating_add(1));
        }
    }

    fn preserves_volume_while_busy(&self, role: Role) -> bool {
        self.busy
            .get(&role)
            .is_some_and(|(action, _)| *action == PendingAction::MuteAudio)
    }

    fn volume_action(&self, role: Role, key: &str) -> Option<bool> {
        if self.device.contains_key(&role) && !self.preserves_volume_while_busy(role) {
            return None;
        }
        volume_direction(key)
    }
    fn authorize(&self, r: Role, revision: u64, key: &str, value: &str) -> Option<(View, u64)> {
        let p = self.permits.get(&r)?;
        if !p.view.accepts_data_host(r)
            || (r == Role::Home && self.home_sheet_candidate.is_some())
            || p.scope.as_ref().is_some_and(|scope| !scope.live())
            || self.view(r).as_ref() != Some(&p.view)
        {
            return None;
        }
        let issued = p.wire.revision == revision
            || p.edit_revisions
                .get(key)
                .is_some_and(|old| old.contains(&revision))
            || p.volume_revisions
                .get(key)
                .is_some_and(|revisions| revisions.contains(&revision));
        if !issued || !p.wire.accepts(p.wire.revision, key, value) {
            return None;
        }
        Some((p.view.clone(), p.original))
    }
}
impl Core {
    pub(crate) fn cover_storage(&mut self) -> Result<()> {
        match self.pages.view(STORAGE) {
            Some(View::Disk(disk::Screen::Confirm(_))) => self.pop(STORAGE),
            Some(View::LibraryTransfer(id)) if self.transfers.covered(id) => {
                self.render_page(STORAGE)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn replace_disk_screen(&mut self, screen: disk::Screen) -> Result<()> {
        if let Some(view @ View::Disk(_)) = self.pages.view_mut(STORAGE) {
            *view = View::Disk(screen);
            self.render_page(STORAGE)?;
        }
        Ok(())
    }

    fn registered_import(&self, key: &str) -> Option<&db::Record> {
        let path = self.workflow.local_draft_source(key)?;
        self.games.iter().find(|game| game.matches_import(path))
    }

    pub(super) fn present(&mut self, r: Role, view: View, mut page: Page) {
        if let View::Saves(ref id) = view {
            if let Ok(install) = self.saves_install(r, id) {
                self.sync_fields(install, &mut page)
            }
        }
        if r == Role::Import {
            self.pages.stacks.insert(r, vec![view.clone()]);
            if let View::Import(key) = &view {
                if let Some(start) = page.fields.iter_mut().find(|f| f.key == "start") {
                    if let Some(game) = self.registered_import(key) {
                        start.key = format!("existing-{}", game.install.id);
                        start.label = "查看已入库游戏".into();
                        start.control = Control::Jump;
                        start.disabled = false;
                        start.unavailable.clear();
                        page.primary.clone_from(&start.key);
                        page.note = format!("此位置已登记为「{}」。", game.install.name);
                    }
                }
                if let Some((platform, id)) = self.workflow.pending_identity(key) {
                    let duplicate = self.games.iter().any(|game| {
                        !game.hidden
                            && game.install.runner.platform() == Some(platform)
                            && game.install.native_id == Some(id)
                    });
                    if duplicate && page.field("platform-confirm").is_some() {
                        page.note.push_str(
                            "。库中已有相同平台和本体 ID 的游戏，继续将保留独立安装和存档。",
                        );
                    }
                }
            }
        }
        if self.pages.view(r).as_ref() != Some(&view) {
            return;
        }
        if r == Role::Home {
            self.pages.retained_home_device = false;
        }
        if r == SETTINGS {
            self.pages.retained_settings_device = false;
            self.project_device_category(&view, &mut page);
            if let View::System(_) = view {
                if let Some(key) = self
                    .pages
                    .pending_settings
                    .as_ref()
                    .and_then(|p| p.cursor.clone())
                {
                    if page.field(&key).is_none() {
                        self.inform("目标已更新，请重新选择");
                        self.cancel_settings_target();
                        return;
                    }
                    page.cursor = key;
                    page.cursor_request = self.pages.next();
                }
            }
        }
        if r == Role::Shell {
            if matches!(view, View::Shelf(_)) {
                page.id = format!("rail.{}", page.id);
            } else if self.pages.reader_root() {
                page.id = format!("popup.{}", page.id);
            }
            sidebar_settings::project(&view, &mut page);
            self.project_control(&mut page);
        }
        if let Some(main) = page
            .fields
            .iter_mut()
            .find(|f| f.key == "device.display.main")
        {
            if crate::idle::developer_dark(&self.paths.runtime) {
                main.disabled = true;
                main.unavailable = "开发暗屏已启用".into();
            }
        }
        if view == View::Shelf(ShelfTab::Controls) {
            self.pages.audio.insert(r, self.audio_snapshot());
        }
        let power = self.power_review(&view, &mut page);
        self.pages.scan_status(r, &mut page);
        self.pages.range_generations(r, &view, &mut page);
        if let Some(old) = self.pages.permits.get(&r) {
            let original = page.revision;
            page.revision = old.wire.revision;
            let same = old.view == view
                && old.power == power
                && old.original == original
                && old.wire == page
                && old.scope.as_ref() == self.pages.scope(r)
                && self
                    .pages
                    .audio
                    .get(&r)
                    .is_none_or(|audio| same_audio_targets(&old.audio, audio));
            page.revision = original;
            if same
                && (view != View::Shelf(ShelfTab::Notices)
                    || self
                        .notices
                        .issued_here(self.focus.epoch, old.wire.revision))
            {
                return;
            }
        }
        let feed = view == View::Shelf(ShelfTab::Notices);
        let mut p = self.pages.grant(r, view, page);
        if p.dialog() && self.focus.valid(self.focus.epoch, r) {
            self.cancel_shortcut_launch();
        }
        if let Some(power) = power {
            self.pages.permits.get_mut(&r).unwrap().power = Some(power);
        }
        if r == Role::Shell {
            if feed {
                self.notices.issued(self.focus.epoch, p.revision);
            } else {
                self.revoke_notice_feed();
            }
        }
        if r == SETTINGS {
            let movement = self
                .pages
                .pending_settings
                .take()
                .map_or(SettingsMove::Replay, |intent| intent.movement);
            self.pages.settings_wire(&mut p, movement);
        } else if r.is_management() {
            let movement = self.pages.take_movement(r);
            self.pages.tool_wire(r, &mut p, movement);
        }
        self.emit_page(r, Event::Page(Some(Box::new(p))));
    }
    pub(super) fn replay(&self, r: Role) {
        if (r == Role::Home && self.pages.retained_home_device)
            || (r == SETTINGS
                && (self.pages.retained_settings_device
                    || self.pages.pending_settings.is_some()
                    || self.pages.device.contains_key(&r)))
        {
            return;
        }
        let mut p = self.pages.permits.get(&r).map(|p| p.wire.clone());
        if let Some(page) = p.as_mut().filter(|_| r == SETTINGS) {
            self.pages.settings_wire(page, SettingsMove::Replay);
        }
        if let Some(page) = p.as_mut().filter(|_| r.is_management() && r != SETTINGS) {
            self.pages.tool_wire(r, page, SettingsMove::Replay);
        }
        self.emit_page(r, Event::Page(p.map(Box::new)));
        if r == SETTINGS {
            self.send_fan_feedback(false);
        }
    }
    fn saves_install(&self, role: Role, id: &str) -> Result<uuid::Uuid> {
        let install = uuid::Uuid::parse_str(id)?;
        ensure!(
            role == SAVES && self.management_install(role) == Some(install),
            "wrong Saves instance"
        );
        Ok(install)
    }

    fn release_tool_view(&mut self, view: View) {
        match view {
            View::Repair(id) => self.release_repair(id),
            View::LibraryTransfer(id) => self.release_transfer(id),
            View::Saves(id) => {
                if let Ok(install) = uuid::Uuid::parse_str(&id) {
                    self.sync_dismiss_confirmation(&install.to_string());
                    self.archives.close_view(install);
                    if self
                        .pages
                        .archive
                        .is_some_and(|owner| owner.install == install)
                    {
                        self.pages.archive = None;
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn forget_page_client(&mut self, role: Role) -> Result<()> {
        if role == SETTINGS {
            self.cancel_fan_preview();
        }
        self.withdraw_file_client(role);
        if role == Role::Shell {
            self.revoke_notice_feed();
        }
        if role == STEAM_LIST {
            self.steam_list.close();
        }
        if role == GALLERY {
            self.gallery.close();
        }
        if matches!(role, Role::Home | Role::App(ManagementKind::Game)) {
            self.transfers.revoke_route();
        }
        if role == Role::Home {
            for view in self.pages.stacks.remove(&role).unwrap_or_default() {
                self.release_tool_view(view);
            }
        }
        self.pages.forget_client(role);
        if role == STORAGE {
            self.disk.leave();
            self.monitor.legacy.leave();
        }
        if role == Role::Home {
            self.pages.retained_home_device = false;
            self.pages.home_sheet_candidate = None;
            self.management.forget_home_sheet_origin();
        }
        if role == LAYOUTS {
            self.cancel_launch_host(role);
            for command in self.layouts.close().commands {
                self.send_input(command)?;
            }
        }
        Ok(())
    }

    fn clear(&mut self, r: Role) -> Result<()> {
        self.forget_page_client(r)?;
        self.emit_page(r, Event::Page(None));
        Ok(())
    }
    pub(super) fn push(&mut self, role: Role, view: View) -> Result<()> {
        self.push_with_movement(role, view, SettingsMove::Push, None)
    }

    fn push_with_movement(
        &mut self,
        role: Role,
        view: View,
        movement: SettingsMove,
        cursor: Option<&str>,
    ) -> Result<()> {
        ensure!(
            view != View::Hidden || role == Role::Home,
            "wrong hidden games host"
        );
        ensure!(view.update_view() == (role == UPDATES), "wrong update host");
        ensure!(
            (view == View::Gallery) == (role == GALLERY),
            "wrong gallery host"
        );
        // A rejected Saves handoff must not revoke the current installation's
        // grant. Validate before changing the step, and again on live refresh.
        if let View::Saves(id) = &view {
            self.saves_install(role, id)?;
        }
        if role == DOWNLOADS {
            ensure!(matches!(view, View::Download(_)));
        }
        if view == View::SteamList {
            ensure!(role == STEAM_LIST, "wrong Steam list host");
            if self.pages.view(role).is_none() {
                self.steam_list.open();
            }
        }
        if role == LAYOUTS {
            return self.enter_layout(view);
        }
        if let View::Layout(owner) = view {
            return self.open_layout(owner);
        }
        ensure!(
            !matches!(view, View::LaunchLayout { .. }),
            "layout host required"
        );
        if role == SETTINGS {
            return self.push_settings(view);
        }
        ensure!(
            matches!(
                view,
                View::Storage
                    | View::Disk(_)
                    | View::Legacy
                    | View::LibraryTransfer(_)
                    | View::PatchReview(_)
            ) == (role == STORAGE),
            "wrong storage host"
        );
        let added = self.pages.view_ref(role) != Some(&view);
        let mut previous = None;
        let mut reuse = None;
        let retire_legacy = view == View::Storage
            && self.pages.contains_view(role, &View::Storage)
            && self.pages.contains_view(role, &View::Legacy);
        if added {
            if let Some(tool) = self.pages.tool(role) {
                previous = Some(tool.clone());
                self.pages
                    .change_tool(role, tool_navigation::Change::Enter(view.clone(), movement))?;
            } else {
                let stack = self.pages.stacks.entry(role).or_default();
                if matches!(
                    view,
                    View::Repair(_) | View::LibraryTransfer(_) | View::Saves(_) | View::SteamList
                ) {
                    reuse = stack.iter().position(|entry| entry == &view);
                }
                ensure!(stack.len() < 12 || reuse.is_some(), "too many views");
                stack.push(view.clone());
            }
            self.pages.retire_device(role);
        }
        if let View::Updates(screen) = &view {
            if added || movement == SettingsMove::Open {
                self.probe_updates(screen);
            }
        }
        let start_scan = view == View::Disk(disk::Screen::Overview) && !self.disk.active;
        let result = if start_scan {
            self.scan_disk(false).and_then(|()| self.render_page(role))
        } else {
            self.render_page_at(role, cursor)
        };
        if let Err(error) = result {
            if start_scan {
                self.disk.leave();
            }
            if let Some(original) = previous {
                self.pages.undo_tool_push(role, original);
            } else if added {
                self.pages.stacks.entry(role).or_default().pop();
            }
            return Err(error);
        }
        if added {
            if matches!(role, Role::Home | Role::App(ManagementKind::Game)) {
                self.transfers.revoke_route();
            }
            if let Some(index) = reuse {
                self.pages
                    .stacks
                    .get_mut(&role)
                    .expect("pushed view")
                    .remove(index);
            }
            if retire_legacy {
                self.monitor.legacy.leave();
            }
            match self.pages.covered_view(role) {
                Some(View::Runtime(review)) => review.covered(),
                Some(View::SteamList) => self.steam_list.covered(),
                Some(View::Repair(id)) => self.repair.covered(*id),
                Some(View::LibraryTransfer(id)) => {
                    self.transfers.covered(*id);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn pop_back(&mut self, role: Role) -> Result<()> {
        if role == Role::Home && self.pages.view_ref(role).is_some_and(View::home_sheet) {
            self.leave_home_sheet()
        } else if self.pages.at_tool_root(role) {
            self.back_from_app(role)
        } else if role != SETTINGS && self.at_management_landing(role) {
            self.return_from_management(role)
        } else {
            self.pop(role)
        }
    }

    pub(super) fn pop(&mut self, role: Role) -> Result<()> {
        if role == SETTINGS {
            return self.request_settings_back();
        }
        if self.pages.at_tool_root(role) {
            return self.return_from_management(role);
        }
        self.pages.retire_device(role);
        let (removed, empty) = if self.pages.management_task(role).is_some() {
            (
                self.pages.change_tool(role, tool_navigation::Change::Pop)?,
                false,
            )
        } else {
            let stack = self.pages.stacks.entry(role).or_default();
            // Leave the root painted while sliding out. A reversal can reuse it.
            if role == Role::Shell && stack.len() <= 1 {
                return self.return_from_layer();
            }
            (stack.pop(), stack.is_empty())
        };
        if removed == Some(View::Disk(disk::Screen::Overview)) {
            self.disk.leave();
        }
        if removed == Some(View::Legacy) {
            self.monitor.legacy.leave();
        }
        if removed == Some(View::Proxy) && self.pages.proxy.idle() {
            self.pages.proxy = proxy::State::default();
        }
        if let Some(view) = removed {
            if role == Role::Home && view.home_sheet() {
                self.management.forget_home_sheet_origin();
            }
            self.withdraw_file_view(role, &view);
            if matches!(role, Role::Home | Role::App(ManagementKind::Game)) {
                self.transfers.revoke_route();
            }
            self.release_tool_view(view);
        }
        if empty {
            self.clear(role)?;
        } else {
            self.render_page(role)?;
        }
        Ok(())
    }
    pub(super) fn back(&mut self, role: Role) -> Result<()> {
        if self.cancel_power(role) {
            return self.pop_back(role);
        }
        match self.pages.view(role) {
            Some(View::LaunchSync(id)) if role == Role::Home => self.sync_back(role, id),
            Some(View::Updates(updater::Screen::SwitchCore)) if role == UPDATES => {
                self.dismiss_core_switch()
            }
            Some(View::Updates(updater::Screen::Hub)) if role == UPDATES => self.pop_back(role),
            Some(View::Proxy) if self.pages.proxy.back() => self.resume_proxy(),
            Some(View::SaveSync) if self.save_picker_back() => self.render_page(role),
            Some(View::Layout(_) | View::LaunchLayout { .. }) => {
                ensure!(role == LAYOUTS, "layout host required");
                if self
                    .pages
                    .permits
                    .get(&role)
                    .is_some_and(|p| p.wire.id == "layout.unavailable")
                {
                    return self.back_from_app(role);
                }
                let effect = self.layouts.back(&self.db)?;
                self.layout_result(effect)
            }
            Some(View::Saves(id)) => {
                if self.sync_dismiss_confirmation(&id) {
                    return self.render_page(role);
                }
                if self.saves_install(role, &id).is_err() {
                    return Ok(());
                }
                let Some(owner) = self.pages.archive else {
                    return self.back_from_app(role);
                };
                if !self.archive_visible(owner) {
                    return Ok(());
                }
                let out = self.archives.back(owner);
                self.save_result(out)
            }
            Some(View::Repair(id)) if self.repair_install(role, id).is_some() => {
                self.repair_back(id)
            }
            Some(View::Runtime(review)) => {
                self.cancel_runtime_review(&review);
                self.pop_back(role)
            }
            Some(View::LibraryTransfer(_)) => self.transfer_back(),
            // Explicit Storage entries can prune disk/legacy drill-downs.
            // Only the service knows which of those steps still exist.
            Some(View::Storage | View::Disk(_) | View::Legacy | View::PatchReview(_))
                if role == STORAGE =>
            {
                self.pop_back(role)
            }
            Some(View::SteamList) => self.steam_list_back(),
            Some(View::Download(screen)) => self.download_back(role, screen),
            Some(View::Gallery) => self.gallery_back(),
            Some(View::Patch(install, request)) => self.patch_back(install, request),
            Some(view) if role == Role::Home && view.home_sheet() => self.pop_back(role),
            Some(View::Import(ref id)) => {
                let out = self.workflow.back(&self.db, id)?;
                self.import_reply(id, "back", out)
            }
            Some(_) if self.pages.management_task(role).is_some() => self.request_tool_back(role),
            Some(_) => self.pop(role),
            None => match role {
                Role::Shell | Role::Switcher => self.return_from_layer(),
                Role::Files | Role::Import => self.back_from_app(role),
                _ => Ok(()),
            },
        }
    }
    pub(super) fn open(&mut self, r: Role, route: Route) -> Result<()> {
        match route {
            Route::Warnings => {
                if !self.monitor.warnings.visible()
                    || !warnings::opener(r)
                    || !self.accepts_page_reply(r, self.focus.epoch)
                {
                    return Ok(());
                }
                if self.pages.pending_reader.is_some()
                    || (r == Role::Shell && self.pages.view(r) == Some(View::Warnings))
                {
                    return Ok(());
                }
                match r {
                    role if role.is_builtin_app() => self.open_reader(Reader::Warnings),
                    Role::Shell => self.push(r, View::Warnings),
                    _ => Ok(()),
                }
            }
            Route::Power => self.push(r, View::Power),
            Route::Add => {
                let out = self.workflow.add(&self.db)?;
                self.import_result(out, true)
            }
            Route::Layouts => self.open_layout(None),
            Route::Files(path) => self.open_files(path),
            Route::Updates => self.open_updates(updater::Destination::Resume),
            Route::System => self.open_management(ManagementKind::Settings, None, None),
            Route::Storage => {
                self.open_management(ManagementKind::Storage, None, Some(View::Storage))
            }
            Route::SteamList if r == Role::Home => {
                let first = self
                    .pages
                    .view(STEAM_LIST)
                    .is_none()
                    .then_some(View::SteamList);
                self.open_management(ManagementKind::SteamList, None, first)
            }
            Route::SteamList => Ok(()),
            Route::Gallery if r == Role::Home && self.pages.view(r).is_none() => {
                self.open_gallery(None)
            }
            Route::Gallery => Ok(()),
            Route::Downloads if r == Role::Home && self.pages.view(r).is_none() => {
                self.show_download(None)
            }
            Route::Downloads => Ok(()),
            Route::Disk if r == Role::Home && self.pages.view(r).is_none() => self.open_management(
                ManagementKind::Storage,
                None,
                Some(View::Disk(disk::Screen::Overview)),
            ),
            Route::Disk => Ok(()),
            Route::Hidden if r == Role::Home && self.pages.view(r).is_none() => {
                self.push(r, View::Hidden)
            }
            Route::Hidden if matches!(r, SETTINGS | STORAGE | STEAM_LIST) => {
                self.open_hidden_games(r)
            }
            Route::Hidden => Ok(()),
            Route::Library if r == Role::Files => self.back_from_app(r),
            Route::Library => self.go("home"),
            Route::Appearance => {
                self.open_management(ManagementKind::Settings, None, Some(View::Theme))
            }
            Route::Steam => self.steam(),
        }
    }
    pub(super) fn open_shelf(&mut self, reader: Option<Reader>) -> Result<()> {
        let role = Role::Shell;
        if let Some(Reader::Banner { id, generation }) = reader {
            return self.open_notice_feed(&id, generation);
        }
        self.clear(role)?;
        if reader == Some(Reader::RemoteInput) {
            return self.push(role, View::RemoteInput);
        }
        if reader == Some(Reader::Warnings) {
            return self.push(role, View::Warnings);
        }
        let tab = self.pages.shelf;
        if tab == ShelfTab::Controls {
            self.workers.queue(Work::ReadMain);
            self.workers
                .queue(Work::Refresh(workers::DeviceLane::Audio));
        }
        self.push(role, View::Shelf(tab))
    }
    pub(super) fn render_page(&mut self, r: Role) -> Result<()> {
        self.render_page_at(r, None)
    }

    fn render_page_at(&mut self, r: Role, cursor: Option<&str>) -> Result<()> {
        if r == DOWNLOADS {
            self.refresh_firefox_detail();
        }
        if r == GAME && self.focus.valid(self.focus.epoch, GAME) {
            if let Some(View::Runtime(review)) = self.pages.view_mut(r) {
                review.retire_stale_check(self.focus.epoch);
            }
        }
        let Some(view) = self.pages.view(r) else {
            return self.clear(r);
        };
        if !self.game_view_live(r, &view) {
            let expired = Page::new("game.expired", "此游戏已不可用")
                .fields([Field::new("back", "返回").cancel()]);
            self.present(r, view, expired);
            return Ok(());
        }
        if let Some(page) = self.power_progress(r, &view) {
            self.present(r, view, page);
            return Ok(());
        }
        let mut p = match &view {
            View::LaunchSync(id) => self.sync_dialog(*id),
            View::SettingsTarget { .. } | View::WiredTarget | View::CategoryTarget(..) => {
                anyhow::bail!("unresolved settings destination")
            }
            View::UpdateTarget(_) => anyhow::bail!("unresolved update destination"),
            View::System(category) => self.system_page(*category)?,
            View::Idle => self.idle_page(),
            View::Proxy => self.health.decorate(self.pages.proxy.page()),
            View::SaveSync => self.save_settings_page(),
            View::FanCurve => self.fan_page(),
            View::Runtime(review) => self.review_page(review),
            View::Runtimes(n) => self.runtime_list(*n),
            View::Diagnostics => self.diagnostics(),
            View::Updates(s) => self.update_page(s),
            View::Activity(id) => self.activity_page(id),
            View::BackgroundExit(id, exit) => self.background_page(id, exit),
            View::Theme => system::theme_page(&self.theme),
            View::RemoteInput => {
                if r == Role::Shell {
                    self.pages.scopes.entry(r).or_default();
                }
                self.remote_page(r)
            }
            View::Floating => self.floating_page(),
            View::Hud => hud::settings_page(&self.control.hud),
            View::HudEditor => hud::editor_page(
                &self.control.hud,
                self.pages
                    .hud_editor()
                    .map_or(self.hud_layout(), |e| e.layout),
            ),
            View::QuickLayout => self
                .control
                .quick_layout
                .page(self.control.debug_dark.supported()),
            View::Storage => self.storage_page()?,
            View::PatchReview(job) => self.patch_review_page(*job),
            View::Disk(screen) => self.disk_page(screen)?,
            View::Hidden => self.hidden_page(),
            View::Legacy => self.legacy_page(),
            View::Power => self.power_page(),
            View::Confirm(key) => self.confirm_page(key),
            View::QuickDisconnect { control, .. } => self.quick_disconnect_page(*control),
            View::QuickHud => {
                self.pages.scopes.entry(r).or_default();
                self.hud_control_page()
            }
            View::GameMenu(id) => self.game_menu(&self.game(id)?),
            View::Game(id, tab) => self.game_page(&self.game(id)?, *tab),
            View::Patch(install, request) => self.patch_page(*install, *request),
            View::MoveGame(id) => self.move_game_page(&self.game(id)?),
            View::Repair(id) => self.repair_page(*id),
            View::LibraryTransfer(id) => self.transfer_page(*id),
            View::Remove(id) => self.remove_page(&self.game(id)?),
            View::SteamInstall { id, .. } => self.steam_install_page(&self.game(id)?),
            View::SteamList => self.steam_list_page(),
            View::Download(screen) => self.download_page(*screen),
            View::Gallery => self.gallery_page(),
            View::Device(section) => {
                let ticket = self.pages.next();
                self.pages.retire_device(r);
                let view_scope = DeviceViewScope::default();
                let pairing = (section == "bluetooth").then(PairingScope::default);
                if self.workers.queue(Work::Devices {
                    role: r,
                    ticket,
                    section: section.clone(),
                    profile_uuid: if r == SETTINGS && section == "wifi" {
                        self.pages
                            .pending_settings
                            .as_ref()
                            .and_then(settings_navigation::Pending::profile_uuid)
                    } else {
                        None
                    },
                    pairing: pairing.clone(),
                    scope: view_scope.0.clone(),
                }) {
                    self.pages.scopes.insert(r, view_scope);
                    if let Some(scope) = pairing {
                        self.pages.pairing.insert(
                            r,
                            PairingView {
                                ticket,
                                scope,
                                update: None,
                            },
                        );
                    }
                    if section == "display" {
                        self.control.brightness.seal();
                    }
                    self.pages.device.insert(r, ticket);
                    if r == SETTINGS || (r == Role::Home && self.pages.retained_home_device) {
                        return Ok(());
                    }
                    Page::new("loading", "正在读取设备…")
                } else {
                    if r == Role::Home {
                        self.pages.retained_home_device = false;
                    }
                    if r == SETTINGS
                        && self
                            .pages
                            .pending_settings
                            .as_ref()
                            .is_some_and(|p| p.movement == SettingsMove::Open)
                    {
                        self.inform("系统忙，请稍后重试");
                        self.cancel_settings_target();
                        return Ok(());
                    }
                    if r == SETTINGS && self.pages.settings_candidate.is_some() {
                        // No scoped request was queued. Leave the old controls
                        // untouched and let the frame owner recover its source.
                        return Ok(());
                    }
                    Page::new("busy", "系统忙，请稍后重试")
                }
            }
            View::Saves(id) => {
                let install = self.saves_install(r, id)?;
                if self.archive_available(id)? {
                    let page = self.archive_page(id)?;
                    self.pages.archive = self.archives.view_ref(install);
                    page
                } else {
                    self.pages.archive = None;
                    Page::new("saves.unavailable", "存档暂不可用")
                        .note("请先完成此游戏的文件操作，或返回游戏管理重新核对。")
                        .fields([Field::new("back", "返回").cancel()])
                }
            }
            View::Layout(_) | View::LaunchLayout { .. } => {
                ensure!(r == LAYOUTS, "layout host required");
                return self.repaint_layout(view);
            }
            View::Import(id) => self.workflow.page(id).context("missing import")?,
            View::Shelf(tab) => match tab {
                ShelfTab::Controls => {
                    self.pages.scopes.entry(r).or_default();
                    self.quick_page()
                }
                ShelfTab::System => self.sidebar_system_page(),
                ShelfTab::Notices => {
                    let live = self
                        .notices
                        .expanded_task()
                        .is_some_and(|task| self.openable_task(task));
                    let mut feed = self.notices.page(live);
                    self.monitor.warnings.append_to_feed(&mut feed);
                    feed
                }
            },
            View::Warnings => self.monitor.warnings.page(&self.games),
        };
        if let Some(key) = cursor.filter(|key| p.field(key).is_some()) {
            p.cursor = key.into();
            p.cursor_request = self.pages.next();
        }
        self.present(r, view, p);
        self.status();
        Ok(())
    }
    pub(super) fn system_notice(&mut self, event: notices::Wire) -> Result<()> {
        if let Some(toast) = self.notices.handle(event) {
            self.toast(toast);
        }
        self.update_notices()
    }
    pub(super) fn warning_proxy_settings(&mut self, revision: u64) -> Result<()> {
        self.open_sidebar_settings(
            revision,
            &View::Warnings,
            sidebar_settings::SidebarAction::Proxy,
            "",
        )
    }
    pub(super) fn update_notices(&mut self) -> Result<()> {
        self.restore_unlinked_imports();
        self.status();
        if !self.monitor.motion.closing(self.focus.epoch)
            && self
                .focus
                .displayed_page()
                .is_some_and(|t| t.role == Some(Role::Shell))
            && self.pages.view(Role::Shell) == Some(View::Shelf(ShelfTab::Notices))
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
    pub(super) fn settings_category(
        &mut self,
        role: Role,
        category: SettingsCategory,
    ) -> Result<()> {
        if role == SETTINGS && self.pages.can_select_category(category) {
            return self.navigate_settings(View::System(category), SettingsMove::Category);
        }
        Ok(())
    }

    pub(super) fn quick_details(&mut self, role: Role, revision: u64, key: &str) -> Result<()> {
        let Some(permit) = self.pages.permits.get(&role) else {
            return Ok(());
        };
        if permit.view != View::Shelf(ShelfTab::Controls)
            || self.pages.view(role).as_ref() != Some(&permit.view)
            || permit.wire.revision != revision
            || permit.scope.as_ref().is_none_or(|scope| !scope.live())
        {
            return Ok(());
        }
        let Some(control) = system::QuickControl::for_key(key) else {
            return Ok(());
        };
        if role != Role::Shell
            || !permit.wire.field(key).is_some_and(|field| {
                !field.disabled && !field.details.is_empty() && field.details == control.details()
            })
        {
            return Ok(());
        }
        if let Some(view) = control.detail_view() {
            self.push(role, view)?;
        }
        Ok(())
    }

    // Device readbacks can change the cards or the header of their detail
    // page. They never change the system tab's layout or performance policy.
    pub(super) fn update_device_controls(&mut self) -> Result<()> {
        if matches!(
            self.pages.view_ref(Role::Shell),
            Some(View::Shelf(ShelfTab::Controls) | View::Device(_))
        ) {
            self.update_quick()?;
        }
        Ok(())
    }

    pub(super) fn update_quick(&mut self) -> Result<()> {
        if self
            .focus
            .displayed_page()
            .is_some_and(|t| t.role == Some(Role::Shell))
        {
            match self.pages.view_ref(Role::Shell) {
                Some(View::Shelf(ShelfTab::Controls | ShelfTab::System) | View::QuickHud) => {
                    self.render_page(Role::Shell)?;
                }
                Some(View::Device(_)) => self.refresh_control_header(),
                _ => {}
            }
        }
        Ok(())
    }
    pub(super) fn refresh_backlights(&mut self) {
        for role in [Role::Home, Role::Shell, SETTINGS] {
            self.refresh_display(role);
        }
    }
    pub(super) fn refresh_display(&mut self, role: Role) {
        if !matches!(self.pages.view(role), Some(View::Device(ref section)) if section == "display")
        {
            return;
        }
        // The other surface may have changed the level while this one was
        // hidden. Renew its compare-before-write value without losing an
        // in-flight device action or blanking the current page.
        if self.pages.device.contains_key(&role) {
            self.pages.reread_display.insert(role);
            return;
        }
        let Some(scope) = self.pages.scope(role).cloned() else {
            return;
        };
        let ticket = self.pages.next();
        if self.workers.queue(Work::Devices {
            role,
            ticket,
            section: "display".into(),
            profile_uuid: None,
            pairing: None,
            scope,
        }) {
            self.control.brightness.seal();
            self.pages.device.insert(role, ticket);
        }
    }
    pub(super) fn device_page(
        &mut self,
        r: Role,
        ticket: u64,
        result: Result<Page, String>,
        audio: Option<AudioStatus>,
        wifi_scan_due: bool,
    ) -> Result<()> {
        if self.pages.device.get(&r) != Some(&ticket) {
            if audio.is_some() {
                // A submitted profile change can outlive its window. Obtain
                // fresh hardware state without replaying an obsolete page.
                self.workers
                    .queue(Work::Refresh(workers::DeviceLane::Audio));
            }
            return Ok(());
        }
        self.pages.device.remove(&r);
        let refresh_audio = audio.is_some();
        let cursor = if r == SETTINGS {
            self.pages
                .pending_settings
                .as_ref()
                .and_then(|p| p.cursor.clone())
        } else {
            None
        };
        if r == SETTINGS
            && result.is_err()
            && self
                .pages
                .pending_settings
                .as_ref()
                .is_some_and(|p| p.movement == SettingsMove::Open)
        {
            self.inform("目标已更新，请重新选择");
            self.cancel_settings_target();
            return Ok(());
        }
        let retained = r == Role::Home && std::mem::take(&mut self.pages.retained_home_device);
        let previous = self.pages.busy.remove(&r);
        let again = self.pages.reread_display.remove(&r);
        if let Some(view @ View::Device(_)) = self.pages.view(r) {
            let display = matches!(&view, View::Device(section) if section == "display");
            match result {
                Ok(mut page) => {
                    if let Some(audio) = audio {
                        self.control.snapshot.merge_audio(audio.clone());
                        self.pages.audio.insert(r, audio);
                        self.apply_audio_values(r, &mut page);
                    }
                    if page.id == "device.display"
                        && self.ui.alive(Role::Bottom)
                        && page
                            .fields
                            .iter()
                            .any(|f| f.key == "device.display.bottom" && !f.disabled)
                    {
                        bottom_time_fields(&mut page, self.control.bottom_timeout);
                    }
                    if let Some(key) = cursor {
                        if page.field(&key).is_some_and(|field| !field.disabled) {
                            if page.id == "device.network"
                                && self
                                    .pages
                                    .pending_settings
                                    .as_ref()
                                    .is_some_and(|p| p.menu_cursor.is_some())
                                && self.pages.scope(r).cloned().is_some_and(|scope| {
                                    self.workers.queue(Work::Apply {
                                        role: r,
                                        ticket,
                                        revision: page.revision,
                                        key: key.clone(),
                                        value: String::new(),
                                        lane: workers::DeviceLane::Wireless,
                                        scope,
                                    })
                                })
                            {
                                let pending = self.pages.pending_settings.as_mut().unwrap();
                                pending.cursor = pending.menu_cursor.take();
                                self.pages.device.insert(r, ticket);
                                return Ok(());
                            }
                            page.cursor = key;
                            page.cursor_request = ticket;
                        } else if page.id == "device.network" {
                            page.error = "网络已变化，请重新选择".into();
                        } else if key.starts_with("device.wifi.proxy.")
                            || key.starts_with("device.wifi.update.")
                        {
                            self.inform("网络已变化，请重新选择");
                            self.pages.pending_settings.as_mut().unwrap().cursor = None;
                            if self.pages.scope(r).cloned().is_some_and(|scope| {
                                self.workers.queue(Work::Devices {
                                    role: r,
                                    ticket,
                                    section: "wifi".into(),
                                    pairing: None,
                                    profile_uuid: None,
                                    scope,
                                })
                            }) {
                                self.pages.device.insert(r, ticket);
                                return Ok(());
                            }
                            page.error = "请返回网络列表重新选择".into();
                        } else {
                            self.inform("目标已更新，请重新选择");
                            self.cancel_settings_target();
                            return Ok(());
                        }
                    }
                    if wifi_scan_due {
                        self.start_wifi_scan(r, true);
                    }
                    self.present(r, view, page);
                }
                Err(message) => {
                    if let Some(mut prior) = self.pages.permits.get(&r).cloned() {
                        prior.wire = previous.map_or(prior.wire, |(_, page)| page);
                        prior.wire.revision = prior.original;
                        prior.wire.error = message;
                        self.present(r, view, prior.wire);
                    } else if retained || r == SETTINGS {
                        self.present(
                            r,
                            view,
                            Page::new("device.error", "无法读取设备设置").note(message),
                        );
                    }
                }
            }
            self.refresh_scanned_wifi(r);
            if again && display {
                self.refresh_display(r);
            } else if matches!(&self.pages.view(r), Some(View::Device(section))
                if workers::DeviceLane::for_section(section) == workers::DeviceLane::Wireless)
                && !self.pages.permits.get(&r).is_some_and(|p| p.wire.dialog())
            {
                self.workers
                    .queue(Work::Refresh(workers::DeviceLane::RadioStatus));
            }
            if let Some(view) = self.pages.pairing.get_mut(&r) {
                if let Some(page) = view.update.take() {
                    let ticket = view.ticket;
                    self.pairing_page(r, ticket, page);
                }
            }
        }
        if refresh_audio {
            self.update_audio_views()?;
        }
        Ok(())
    }

    pub(super) fn pairing_page(&mut self, role: Role, ticket: u64, page: Page) {
        let Some(view) = self
            .pages
            .pairing
            .get_mut(&role)
            .filter(|view| view.ticket == ticket)
        else {
            return;
        };
        if self.pages.device.contains_key(&role) {
            view.update = Some(page);
            return;
        }
        if self
            .pages
            .permits
            .get(&role)
            .is_some_and(|permit| permit.original >= page.revision)
        {
            return;
        }
        if page.id != "device.bt.pairing" {
            self.workers
                .queue(Work::Refresh(workers::DeviceLane::RadioStatus));
        }
        self.present(role, View::Device("bluetooth".into()), page);
    }

    pub(super) fn revoke_device_view(&mut self, role: Role) {
        let retained = match role {
            Role::Home => std::mem::take(&mut self.pages.retained_home_device),
            SETTINGS => std::mem::take(&mut self.pages.retained_settings_device),
            _ => false,
        };
        if retained || self.pages.scope(role).is_some() {
            self.pages.retire_device(role);
            self.pages.permits.remove(&role);
            self.emit_page(role, Event::Page(None));
        }
    }

    /// Home and Settings can keep presentation state when covered. The
    /// transient sidebar acquires fresh controls each time it becomes owner.
    pub(super) fn device_surface(&mut self, owner: Option<Role>) -> Result<()> {
        for role in [Role::Home, SETTINGS] {
            if owner != Some(role) {
                if let Some(revision) = self.pages.suspend_device(role) {
                    self.emit_page(role, Event::SuspendPage { revision });
                }
                if role == SETTINGS {
                    self.pages.settings_back = None;
                    self.pages.forget_management_editor(role);
                }
            }
        }
        if owner != Some(Role::Shell) {
            self.revoke_device_view(Role::Shell);
        } else if self.needs_device_page(Role::Shell) {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }

    fn needs_device_page(&self, role: Role) -> bool {
        matches!(
            self.pages.view(role),
            Some(
                View::Device(_)
                    | View::Shelf(ShelfTab::Controls)
                    | View::QuickHud
                    | View::RemoteInput
            )
        ) && !self.pages.permits.contains_key(&role)
            && !self.pages.device.contains_key(&role)
    }

    pub(super) fn present_home_page(&mut self) -> Result<()> {
        let home = Role::Home;
        if let Some(view) = self
            .management
            .home_destination()
            .filter(|v| self.pages.view_ref(home) != Some(v))
        {
            self.push(home, view)?;
            self.pages.home_sheet_candidate = Some(self.focus.epoch);
            return Ok(());
        }
        // Rollback drops the provisional grant. Rebuild the old sheet from
        // live domain state instead of reviving its old permission.
        if self.pages.view(home).is_some()
            && !self.pages.permits.contains_key(&home)
            && !self.pages.device.contains_key(&home)
        {
            self.render_page(home)?;
        } else {
            self.refresh_display(home);
            self.replay(home);
        }
        Ok(())
    }

    pub(super) fn finish_home_sheet_frame(&mut self, generation: u64, committed: bool) {
        if self.pages.home_sheet_candidate != Some(generation) {
            return;
        }
        self.pages.home_sheet_candidate = None;
        if !committed
            && self
                .pages
                .view_ref(Role::Home)
                .is_some_and(View::home_sheet)
        {
            self.pages.permits.remove(&Role::Home);
            self.pages.stacks.get_mut(&Role::Home).unwrap().pop();
        }
    }

    pub(super) fn field(&mut self, r: Role, revision: u64, key: &str, value: String) -> Result<()> {
        if r == Role::Shell && key == "notices.clear" {
            return self.clear_notice_snapshot(notices::Clear::Ui(revision), &value);
        }
        let Some((view, inner)) = self.pages.authorize(r, revision, key, &value) else {
            return Ok(());
        };
        if self.control.power_exit.is_some() {
            return match key {
                "cancel" if self.cancel_power(r) => self.pop_back(r),
                "power.force" if self.control.leaving.is_none() => self.force_power(r),
                _ => Ok(()),
            };
        }
        if r == GAME && (!self.focus.confirmed || !self.accepts_page_reply(r, self.focus.epoch)) {
            return Ok(());
        }
        if !self.game_view_live(r, &view) {
            return if key == "back" {
                self.pop_back(r)
            } else {
                self.render_page(r)
            };
        }
        if matches!(view, View::Import(_) | View::Saves(_)) && !self.admit_task() {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        if r == Role::Shell {
            if view == View::Shelf(ShelfTab::Notices)
                && !self.notices.issued_here(self.focus.epoch, revision)
            {
                return Ok(());
            }
            if view == View::Shelf(ShelfTab::System) && inner != self.focus.epoch {
                return self.update_quick();
            }
            if let Some(card) = self.pages.expanded_control() {
                if key == card.key {
                    if self.pages.device.contains_key(&r) {
                        return Ok(());
                    }
                    return self.quick_action(r, card, &value);
                }
                if view == View::QuickHud {
                    self.hud_appearance(key, &value)?;
                    return self.update_quick();
                }
            }
            if let Some(action) = sidebar_settings::SidebarAction::from_key(key) {
                return self.open_sidebar_settings(revision, &view, action, &value);
            }
        }
        match &view {
            View::RemoteInput | View::Floating => self.remote_field(inner, key, &value),
            View::FanCurve => self.fan_field(key, &value),
            View::LaunchSync(id) => self.sync_field(r, *id, key, &value),
            View::Disk(screen) => self.disk_field(screen, key, &value),
            View::Runtime(review) => self.review_action(r, review, key),
            View::Runtimes(n) => self.runtime_list_action(r, *n, key),
            View::Diagnostics => match key {
                "storage" => {
                    self.open_management(ManagementKind::Storage, None, Some(View::Storage))
                }
                "display" => self.open_management(
                    ManagementKind::Settings,
                    None,
                    Some(View::Device("display".into())),
                ),
                _ => Ok(()),
            },
            View::Updates(screen) => self.update_field(r, screen, key, &value),
            View::Activity(id) => self.activity_action(id, key),
            View::BackgroundExit(id, exit) => self.background_action(r, id, exit, key),
            View::Import(id) => {
                if self.owner_task().as_ref() != Some(id) {
                    return Ok(());
                }
                if let Some(existing) = key.strip_prefix("existing-") {
                    if self
                        .registered_import(id)
                        .is_some_and(|g| g.id() == existing)
                    {
                        return self.game_action(existing, GameAction::Details);
                    }
                    return self.refresh_import();
                }
                if !self.workflow.source_protection_allows(id, key) {
                    self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
                    return Ok(());
                }
                if self.disk.busy() {
                    self.inform("请等待存储管理操作完成");
                    return Ok(());
                }
                if let Some(publication) = self.workflow.cleanup_target(id, key)? {
                    let row = self
                        .games
                        .iter()
                        .find(|r| r.install.id == publication.job_id);
                    // A recovery may have lost both its job and registration.
                    // Restoring only the original files is still safe when the
                    // complete path reservation and protection pass succeeds.
                    let blocked = match row {
                        Some(game) => {
                            let game_id = game.id();
                            !super::library::same_published_root(game, publication)
                                || self.tasks.present(&game_id)
                                || self.pending_launch.contains_key(&game_id)
                                || self.pending_player.contains_key(&game_id)
                                || self.archives.busy_for_repair(game.install.id)
                                || self.transfers.blocks(game.install.id)
                                || self.workflow.editing(&game.install.id)
                                || self.repairing(game.install.id)
                        }
                        None => key != "operation-restore",
                    };
                    if blocked {
                        self.inform("游戏目录已变化或正在使用，请先完成游戏、存档和编辑操作");
                        return Ok(());
                    }
                }
                if let Some(original) = self.workflow.move_confirmation(id, key) {
                    let install_id = original.id;
                    let game_id = install_id.to_string();
                    let current = db::get(&self.db, &game_id)?;
                    if !current
                        .as_ref()
                        .is_some_and(|r| !r.hidden && r.steam.is_none() && r.install == *original)
                        || self.tasks.present(&game_id)
                        || self.pending_launch.contains_key(&game_id)
                        || self.pending_player.contains_key(&game_id)
                        || self.archives.busy_for_repair(install_id)
                        || self.repairing(install_id)
                        || self.transfers.blocks(install_id)
                    {
                        self.inform("游戏位置已变化或正在使用，请先结束游戏、存档和修复操作");
                        return Ok(());
                    }
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.move_guards.entry(install_id)
                    {
                        let Ok(guard) = self.archives.removal_guard(install_id) else {
                            self.inform("无法确认存档状态，请先处理未完成的存档操作");
                            return Ok(());
                        };
                        slot.insert(guard);
                    }
                }
                let saving = self.workflow.submitting(id);
                let result =
                    self.workflow
                        .field(&self.db, id, inner, key, value, db::register_workflow);
                if !saving && self.workflow.submitting(id) {
                    self.imports.mark_submission(id);
                }
                self.move_guards
                    .retain(|id, _| self.workflow.relocating(id));
                let out = result?;
                self.import_reply(id, key, out)
            }
            View::Layout(_) | View::LaunchLayout { .. } => {
                if r != LAYOUTS
                    || !self.focus.confirmed
                    || !self.accepts_page_reply(r, self.focus.epoch)
                {
                    return Ok(());
                }
                if !self.layout_target_live(&view) {
                    return self.retire_missing_layout();
                }
                if key == "layout.launch" && !self.layout_launch_allowed(&view)? {
                    return Ok(());
                }
                if matches!(key, "layout.name" | "layout.binding.keys")
                    && !self.pages.layout_editor_allowed(revision, key)
                {
                    return Ok(());
                }
                if self.layouts.observing_device() && !self.layout_observation_allowed() {
                    return self.stop_layout_observation();
                }
                match self.layouts.edit(&self.db, inner, key, &value) {
                    Ok(effect) => self.layout_result(effect),
                    Err(error) => {
                        if ListDrop::parse(&value).is_some() {
                            self.replay(r);
                        }
                        self.inform(error.to_string());
                        Ok(())
                    }
                }
            }
            View::Saves(id) => {
                if key == "back" {
                    return self.back(r);
                }
                if self
                    .games
                    .iter()
                    .any(|game| game.id() == *id && self.patch_reserves(game))
                {
                    self.inform("请等待游戏补丁安装完成");
                    return Ok(());
                }
                let Some(owner) = self.pages.archive.filter(|&owner| {
                    self.archive_visible(owner) && self.archives.current_revision(owner, inner)
                }) else {
                    return Ok(());
                };
                if key.starts_with("shared-") {
                    let outcome = self.archives.edit(owner, inner, key, value)?;
                    return self.save_result(outcome);
                }
                if key.starts_with("sync.")
                    && self.archive_available(id)?
                    && self.archive_binding_matches(id)?
                {
                    return self.sync_field(r, owner.install, key, &value);
                }
                if !self.archive_available(id)? || !self.archive_binding_matches(id)? {
                    self.inform("游戏或存档配置已变化，请重新核对");
                    return self.render_page(r);
                }
                if !matches!(key, "cancel" | "back")
                    && (!self.archive_write_ready(id) || !self.admit_task())
                {
                    self.inform("请先退出此游戏并完成相关文件操作");
                    return Ok(());
                }
                let outcome = self.archives.edit(owner, inner, key, value)?;
                self.save_result(outcome)
            }
            View::Device(section) => {
                if r == SETTINGS && section == "display" && key == "floating" {
                    return self.push(r, View::Floating);
                }
                if r == SETTINGS && section == "display" && key == "hud" {
                    return self.push(r, View::Hud);
                }
                let Some(action) = self.pages.permits.get(&r).and_then(|p| p.wire.field(key))
                else {
                    return Ok(());
                };
                let progress = action.pending;
                if section == "wifi" && key == wifi::CANCEL {
                    self.cancel_wifi(r);
                    return Ok(());
                }
                let changes_wifi = key == "device.wifi.power"
                    || (section == "wifi" && key == "device.confirm.apply");
                if changes_wifi && (self.share.hotspot.busy() || !self.pages.can_switch_wifi()) {
                    self.inform("请等待当前网络操作完成");
                    return Ok(());
                }
                if let Some(input) = self.pages.volume_action(r, key) {
                    return self.set_volume(r, input, value.parse()?);
                }
                // The timeout is a session preference. An unrelated hardware
                // read must not drop a verified edit after the UI submitted it.
                let local_preference =
                    section == "display" && matches!(key, "bottom.timeout" | "bottom.seconds");
                if self.pages.device.contains_key(&r) && !local_preference {
                    if self.pages.busy.contains_key(&r)
                        && action.footer.is_some_and(|f| f.nav == Nav::B)
                    {
                        return self.pop(r);
                    }
                    if section == "display" && key == "device.display.main" {
                        self.inform("正在同步亮度，请稍后重试");
                    }
                    return Ok(());
                }
                let Some(scope) = self.pages.scope(r).cloned() else {
                    return Ok(());
                };
                if key == wifi::SCAN {
                    self.start_wifi_scan(r, false);
                    let mut page = self.pages.permits[&r].wire.clone();
                    page.revision = inner;
                    self.present(r, view, page);
                    return Ok(());
                }
                if section == "wifi" && wdeck_device::WifiJob::submission(key) {
                    self.submit_wifi(r, inner, key, value, scope);
                    return Ok(());
                }
                if matches!(key, "bottom.timeout" | "bottom.seconds") {
                    let Some(timeout) = bottom_seconds(key, &value, self.control.bottom_timeout)
                    else {
                        self.inform("请输入 5 到 3600 之间的整数");
                        return Ok(());
                    };
                    db::set(&self.db, "bottom_timeout", &timeout)?;
                    self.control.bottom_timeout = timeout;
                    self.send_input(Input::SetBottomTimeout(timeout))?;
                    if timeout == 0 && !self.control.bottom_lit && !self.control.bottom_requested {
                        ensure!(
                            self.workers.queue(Work::WakeBottom { request: 0 }),
                            "bottom worker unavailable"
                        );
                        self.control.bottom_requested = true;
                    }
                    let mut updated = self
                        .pages
                        .permits
                        .get(&r)
                        .context("missing page")?
                        .wire
                        .clone();
                    updated.revision = inner;
                    updated.fields.retain(|f| {
                        !matches!(
                            f.key.as_str(),
                            "bottom.timeout" | "bottom.seconds" | sidebar_settings::BOTTOM_TIMEOUT
                        )
                    });
                    bottom_time_fields(&mut updated, timeout);
                    self.present(r, view, updated);
                    return Ok(());
                }
                let ticket = self.pages.next();
                let lane = workers::DeviceLane::for_section(section);
                if !self.workers.queue(Work::Apply {
                    role: r,
                    ticket,
                    revision: inner,
                    key: key.into(),
                    value,
                    lane,
                    scope,
                }) {
                    self.inform("设备正忙，请稍后重试");
                    return Ok(());
                }
                if changes_wifi {
                    self.supersede_hotspot();
                }
                if matches!(key, "device.wifi.power" | "device.wifi.more") {
                    self.pages.wifi_scans.remove(&r);
                }
                self.pages.device.insert(r, ticket);
                if lane == workers::DeviceLane::Audio {
                    self.control.audio.stop_hold();
                    self.control.audio.seal();
                }
                if key == "device.display.main" {
                    self.control.brightness.seal();
                } else if let Some(operation) = progress {
                    let mut pending = self.pages.permits[&r].wire.clone();
                    self.pages.busy.insert(r, (operation, pending.clone()));
                    pending.revision = inner;
                    pending = device_waiting(pending, operation);
                    self.present(r, view, pending);
                }
                Ok(())
            }
            View::Shelf(ShelfTab::Notices) if key == warnings::OPEN => {
                self.open(r, Route::Warnings)
            }
            View::Shelf(ShelfTab::Notices) if key == "notices.dismiss" => {
                if self
                    .notices
                    .dismiss_selected(self.focus.epoch, revision, &value)?
                {
                    self.update_notices()?;
                }
                Ok(())
            }
            View::Warnings => {
                if r != Role::Shell || !self.accepts_page_reply(r, self.focus.epoch) {
                    return Ok(());
                }
                match self.monitor.warnings.action(key) {
                    Some(warnings::Action::Switcher) => self.toggle(Role::Switcher),
                    Some(warnings::Action::Components) => {
                        self.open_updates(updater::Destination::Shortcut)
                    }
                    Some(warnings::Action::Proxy(generation, action)) => {
                        self.proxy_warning_action(generation, action, revision)
                    }
                    None => Ok(()),
                }
            }
            View::Shelf(ShelfTab::Notices) => match self.notices.action(inner, key)? {
                notices::Effect::Task(id) if self.openable_task(&id) => self.visit_task(&id),
                notices::Effect::Download(action) => self.download_notice_action(action),
                notices::Effect::Gallery(id) => self.open_gallery(Some(id)),
                notices::Effect::Task(_) | notices::Effect::List => self.update_notices(),
            },
            View::GameMenu(id) => self.game_menu_field(id, key),
            View::Game(id, _)
            | View::MoveGame(id)
            | View::Remove(id)
            | View::SteamInstall { id, .. } => self.game_field(r, id, key, value),
            View::Repair(id) => self.repair_field(*id, key),
            View::Patch(install, request) => self.patch_field(*install, *request, key, value),
            View::LibraryTransfer(id) => self.transfer_field(*id, key, value),
            View::SteamList => self.steam_list_field(key, &value),
            View::Download(screen) => self.download_field(r, *screen, key, &value),
            View::Gallery => self.gallery_field(key),
            _ => self.system_field(r, view, key, value),
        }
    }
    pub(super) fn adjust_range(
        &mut self,
        role: Role,
        revision: u64,
        generation: u64,
        key: &str,
        value: String,
    ) -> Result<()> {
        let valid = self
            .pages
            .permits
            .get(&role)
            .filter(|permit| permit.view != View::FanCurve)
            .and_then(|permit| permit.wire.field(key))
            .is_some_and(|field| {
                generation != 0
                    && field.control_generation == generation
                    && matches!(field.control, Control::Range { .. })
            });
        if valid {
            self.field(role, revision, key, value)?;
        }
        Ok(())
    }
    pub(super) fn audio_snapshot(&self) -> AudioStatus {
        AudioStatus {
            output: self.control.snapshot.output_volume.clone(),
            input: self.control.snapshot.input_volume.clone(),
        }
    }

    pub(super) fn set_volume(&mut self, role: Role, input: bool, level: u8) -> Result<()> {
        let Some(permit) = self.pages.permits.get(&role) else {
            return Ok(());
        };
        let (Some(scope), Some(reading)) = (&permit.scope, permit.audio.reading(input)) else {
            return Ok(());
        };
        let target = audio::Target {
            device: reading.target.clone(),
            scope: scope.clone(),
        };
        let ticket = self.pages.next();
        if self.control.audio.request(ticket, target, level, |write| {
            self.workers.queue(Work::Volume(write))
        }) {
            self.update_audio_views()
        } else {
            self.inform("音量调节暂不可用");
            Ok(())
        }
    }

    fn apply_audio_values(&self, r: Role, page: &mut Page) {
        let Some(scope) = self.pages.scope(r) else {
            return;
        };
        for field in &mut page.fields {
            let reading = match field.key.as_str() {
                "device.audio.output.volume" | "device.audio.output.mute" => {
                    self.control.snapshot.output_volume.as_ref()
                }
                "device.audio.input.volume" | "device.audio.input.mute" => {
                    self.control.snapshot.input_volume.as_ref()
                }
                _ => continue,
            };
            if let Some(reading) = reading {
                match &mut field.control {
                    Control::Range { value, .. } => {
                        *value = i32::from(self.control.audio.displayed(reading, scope));
                        field.default_value =
                            reading.default_percent().map(|level| level.to_string());
                    }
                    Control::Toggle(muted) => *muted = reading.level.muted,
                    _ => {}
                }
            }
        }
    }

    pub(super) fn update_audio_views(&mut self) -> Result<()> {
        let current = self.audio_snapshot();
        self.control
            .audio
            .observe_output(current.output.as_ref().map(|reading| &reading.target));
        for role in [Role::Home, Role::Shell, SETTINGS] {
            let Some(view) = self.pages.view(role) else {
                continue;
            };
            if view == View::Shelf(ShelfTab::Controls)
                && self.pages.permits.get(&role).is_some_and(|p| {
                    p.audio.output.as_ref().map(|v| &v.target)
                        != current.output.as_ref().map(|v| &v.target)
                })
            {
                self.pages.retire_device(role);
            }
            if !matches!(&view, View::Device(section) if section == "audio")
                || self.pages.device.contains_key(&role)
                    && !self.pages.preserves_volume_while_busy(role)
                || self.pages.scope(role).is_none()
            {
                continue;
            }
            let Some(permit) = self.pages.permits.get(&role) else {
                continue;
            };
            if !same_audio_targets(&permit.audio, &current) {
                if self.pages.device.contains_key(&role) {
                    continue;
                }
                self.render_page(role)?;
                continue;
            }
            let mut page = permit.wire.clone();
            page.revision = permit.original;
            self.apply_audio_values(role, &mut page);
            self.present(role, view, page);
        }
        self.update_device_controls()
    }
    pub(super) fn choose_root(&mut self, path: PathBuf) -> Result<()> {
        ensure!(!self.share.overlaps(&path), "游戏库与导入区不能重叠");
        ensure!(
            path.is_absolute() && path.parent().is_some() && !path.starts_with(&self.paths.data),
            "invalid root"
        );
        ensure!(
            path.components().all(|p| matches!(
                p,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )),
            "nonlocal root"
        );
        self.workflow
            .save_root(path, |root| db::set(&self.db, "games", &root))?;
        self.transfers.revoke_route();
        for role in [Role::Import, Role::Files] {
            self.ui.emit(role, Event::LocationsChanged);
        }
        self.library();
        if self.pages.view(STORAGE) == Some(View::Storage) {
            self.render_page(STORAGE)?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_replies_match_only_the_original_confirmation_on_its_original_host() {
        let mut pages = Pages::default();
        let show = |pages: &mut Pages, role, view: View, id: &str| {
            pages.stacks.insert(role, vec![view.clone()]);
            pages.grant(role, view, Page::new(id, "电源"));
        };
        for role in [Role::Home, Role::Shell] {
            let confirm = View::Confirm("sleep".into());
            show(&mut pages, role, confirm.clone(), "confirm.sleep");
            let initial = pages.sleep_dialog(role).unwrap();
            show(&mut pages, role, View::Power, "power");
            assert!(pages.sleep_dialog(role).is_none());
            show(&mut pages, role, confirm, "confirm.sleep");
            assert_ne!(pages.sleep_dialog(role).unwrap(), initial);
            assert!(pages.sleep_dialog(role).is_some());
            show(
                &mut pages,
                role,
                View::Confirm("restart".into()),
                "confirm.restart",
            );
            assert!(pages.sleep_dialog(role).is_none());
        }
    }

    #[test]
    fn focus_loss_suspends_each_device_page_once_and_retires_repeated_reads() {
        for section in ["audio", "display", "wifi", "bluetooth"] {
            let mut pages = Pages::default();
            let home = Role::Home;
            let view = View::Device(section.into());
            pages.stacks.insert(home, vec![view.clone()]);
            let mut page = Page::new("device.test", "设备");
            page.push(Field::new("test", "test"));
            let first = pages.scopes.entry(home).or_default().0.clone();
            let old = pages.grant(home, view.clone(), page.clone());
            assert!(pages.authorize(home, old.revision, "test", "").is_some());
            assert_eq!(pages.suspend_device(Role::Home), Some(old.revision));
            assert!(!first.live());
            assert!(pages.authorize(home, old.revision, "test", "").is_none());
            assert_eq!(pages.view(home), Some(view.clone()));
            let retry = pages.scopes.entry(home).or_default().0.clone();
            pages.device.insert(home, 42);
            assert_eq!(pages.suspend_device(Role::Home), None);
            assert!(!retry.live() && !pages.device.contains_key(&home));
            let fresh = pages.grant(home, view, page);
            assert_ne!(fresh.revision, old.revision);
            assert!(pages.authorize(home, old.revision, "test", "").is_none());
        }
        assert_eq!(Pages::default().suspend_device(Role::Home), None);
    }

    #[test]
    fn only_warnings_have_a_floating_reader_and_entry_intents_are_one_shot() {
        let mut pages = Pages {
            pending_reader: Some((42, Reader::Warnings)),
            ..Pages::default()
        };
        assert!(pages.take_reader(43).is_none());
        assert!(pages.take_reader(42).is_none());
        pages.pending_reader = Some((44, Reader::Warnings));
        assert_eq!(pages.take_reader(44), Some(Reader::Warnings));
        assert!(pages.take_reader(44).is_none());
        pages.stacks.insert(Role::Shell, vec![View::Warnings]);
        assert!(pages.reader_root());
        pages.stacks.insert(
            Role::Shell,
            vec![View::Shelf(ShelfTab::Notices), View::Warnings],
        );
        assert!(!pages.reader_root());
    }

    #[test]
    fn speed_readback_keeps_adjustment_but_revokes_the_prior_write() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        wdeck_layouts::install_schema(&db).unwrap();
        let mut layouts = wdeck_layouts::Layouts::default();
        let mut pages = Pages::default();
        let role = LAYOUTS;
        let view = View::Layout(None);
        pages.stacks.insert(role, vec![view.clone()]);
        let mut wire = pages.grant(
            role,
            view.clone(),
            layouts.open(&db, None).unwrap().page.unwrap(),
        );
        let key = "mouse.left";
        let generation = wire.field(key).unwrap().control_generation;
        assert_ne!(generation, 0);
        assert!(!wire.field(key).unwrap().live_range);
        for value in ["1050", "1100", "1000", "950"] {
            let old = wire.revision;
            let (_, rev) = pages.authorize(role, old, key, value).unwrap();
            let effect = layouts.edit(&db, rev, key, value).unwrap();
            assert!(effect.speed_changed && !effect.changed);
            wire = pages.grant(role, view.clone(), effect.page.unwrap());
            assert_eq!(wire.field(key).unwrap().control_generation, generation);
            assert!(pages.authorize(role, old, key, value).is_none());
        }
        let new = pages.grant(role, view, layouts.open(&db, None).unwrap().page.unwrap());
        assert_ne!(new.field(key).unwrap().control_generation, generation);
    }
    #[test]
    fn returning_to_a_picker_never_reissues_the_previous_field_permit() {
        let mut pages = Pages::default();
        let role = Role::Import;
        let mut old = Vec::new();
        for task in ["import:a", "import:b"].into_iter().cycle().take(11) {
            pages.forget_client(role);
            let view = View::Import(task.into());
            pages.stacks.insert(role, vec![view.clone()]);
            let page = Page::new("editor", "资料")
                .fields([Field::new("name", "游戏名").keep_edit().edit(64)]);
            let fresh = pages.grant(role, view, page);
            for revision in &old {
                assert!(pages.authorize(role, *revision, "name", "old").is_none());
            }
            assert!(pages
                .authorize(role, fresh.revision, "name", "new")
                .is_some());
            old.push(fresh.revision);
        }
    }

    #[test]
    fn import_text_can_cross_a_progress_event_but_never_an_edit_or_a_new_draft() {
        let mut pages = Pages::default();
        let role = Role::Import;
        let view = View::Import("import:fixture".into());
        pages.stacks.insert(role, vec![view.clone()]);
        let screen = |id: &str, rev: u64, original: &str| {
            let mut p = Page::new(id, "任务").fields([
                Field::new("name", "游戏名")
                    .keep_edit()
                    .edit(64)
                    .value(original),
                Field::new("secret", "密码").keep_edit().password(),
                Field::new("submit", "入库").action(),
            ]);
            p.revision = rev;
            p.progress = format!("{rev} %");
            p
        };
        let before = pages.grant(role, view.clone(), screen("a", 1, ""));
        let next = pages.grant(role, view.clone(), screen("a", 2, ""));
        assert_eq!(
            pages.authorize(role, before.revision, "name", "新名字"),
            Some((view.clone(), 2))
        );
        assert!(pages
            .authorize(role, before.revision, "submit", "")
            .is_none());
        assert!(pages
            .authorize(role, before.revision, "secret", "口令")
            .is_none());
        let changed = pages.grant(role, view.clone(), screen("a", 3, "new"));
        assert!(pages
            .authorize(role, next.revision, "name", "过时")
            .is_none());
        pages.grant(role, view.clone(), screen("b", 4, "new"));
        assert!(pages
            .authorize(role, changed.revision, "name", "其他草稿")
            .is_none());
        let oldest = pages.grant(role, view.clone(), screen("b", 5, "new"));
        for i in 6..=14 {
            pages.grant(role, view.clone(), screen("b", i, "new"));
        }
        assert!(pages
            .authorize(role, oldest.revision, "name", "超时")
            .is_none());
    }

    #[test]
    fn display_timeout_accepts_only_the_shown_values() {
        let mut page = Page::new("device.display", "显示");
        bottom_time_fields(&mut page, 45);
        for t in [0, 30, 60, 120, 45] {
            let v = t.to_string();
            assert!(page.accepts(0, "bottom.timeout", &v));
            assert_eq!(bottom_seconds("bottom.timeout", &v, 45), Some(t));
        }
        assert!(!page.accepts(0, "bottom.timeout", "1"));
        assert_eq!(bottom_seconds("bottom.timeout", "4", 60), None);
        assert_eq!(bottom_seconds("bottom.timeout", "45", 60), None);
        for invalid in ["", "0", "4", "3601", "-500", "5.0"] {
            assert_eq!(bottom_seconds("bottom.seconds", invalid, 0), None);
        }
        for valid in [5, 45, 3600] {
            assert_eq!(
                bottom_seconds("bottom.seconds", &valid.to_string(), 0),
                Some(valid)
            );
        }
    }
    #[test]
    fn only_a_live_quick_slider_retains_its_capability_across_value_changes() {
        let mut pages = Pages::default();
        let view = View::Shelf(ShelfTab::Controls);
        let slider = |level: i32| {
            Page::new("rail.quick", "快速控制")
                .style(Style::Quick)
                .fields([
                    Field::new("brightness", "主屏亮度").range(1, 100, 1, level),
                    Field::new("quiet", "免打扰").toggle(false),
                ])
        };
        pages.stacks.insert(Role::Shell, vec![view.clone()]);
        let mut off = slider(0);
        off.fields[0].value = "背光关闭".into();
        let initial = pages.grant(Role::Shell, view.clone(), off);
        let leading = pages.grant(Role::Shell, view.clone(), slider(30));
        assert_eq!(leading.revision, initial.revision);
        assert_eq!(
            leading.fields[0].control_generation,
            initial.fields[0].control_generation
        );
        // The release may be in flight before the client sees the first reading.
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "70")
            .is_some());
        let renewed = pages.grant(Role::Shell, view.clone(), slider(63));
        assert_eq!(renewed.revision, initial.revision);
        assert_eq!(pages.permits[&Role::Shell].wire, renewed);
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "64")
            .is_some());
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "0")
            .is_none());
        let mut fresh = renewed;
        for disabled in [false, true] {
            let previous = fresh.fields[0].control_generation;
            assert!(fresh.fields[0].live_range && previous != 0);
            // A reused row can still carry both markers from the old slider.
            let mut next = slider(65);
            next.fields[0].clone_from(&fresh.fields[0]);
            if disabled {
                next.fields[0].disabled = true;
            } else {
                next.fields[0].control = Control::Action;
            }
            let revoked = pages.grant(Role::Shell, view.clone(), next);
            assert!(!revoked.fields[0].live_range);
            assert_eq!(revoked.fields[0].control_generation, 0);
            assert_ne!(revoked.revision, fresh.revision);
            assert!(pages
                .authorize(Role::Shell, fresh.revision, "brightness", "65")
                .is_none());
            fresh = pages.grant(Role::Shell, view.clone(), slider(65));
            assert!(fresh.fields[0].live_range);
            assert_ne!(fresh.fields[0].control_generation, 0);
            assert_ne!(fresh.fields[0].control_generation, previous);
        }
        let mut changed = slider(66);
        changed.fields[1].control = Control::Toggle(true);
        assert_ne!(
            fresh.revision,
            pages.grant(Role::Shell, view, changed).revision
        );
    }

    #[test]
    fn older_volume_input_requires_its_own_unchanged_control_and_device_scope() {
        use wdeck_device::{AudioLevel, AudioReading};
        let role = Role::Shell;
        let view = View::Device("audio".into());
        let mut pages = Pages::default();
        pages.stacks.insert(role, vec![view.clone()]);
        pages.scopes.entry(role).or_default();
        let reading = |index| AudioReading {
            target: audio::tests::target(index),
            level: AudioLevel {
                percent: 40,
                muted: false,
            },
        };
        let audio = AudioStatus {
            output: Some(reading(47)),
            input: Some(reading(48)),
        };
        pages.audio.insert(role, audio.clone());
        let page = |min, muted| {
            Page::new("device.audio", "音频").fields([
                Field::new("device.audio.output.volume", "输出").range(0, 100, 1, 40),
                Field::new("device.audio.input.volume", "输入").range(min, 100, 1, 40),
                Field::new("device.audio.output.mute", "静音").toggle(muted),
            ])
        };
        let output = "device.audio.output.volume";
        let input = "device.audio.input.volume";
        let mute = "device.audio.output.mute";
        let first = pages.grant(role, view.clone(), page(0, false));
        let second = pages.grant(role, view.clone(), page(0, true));
        assert_ne!(first.revision, second.revision);
        assert!(pages
            .authorize(role, first.revision, output, "93")
            .is_some());
        assert!(pages.authorize(role, first.revision, input, "16").is_some());
        assert!(pages
            .authorize(role, first.revision, mute, "false")
            .is_none());
        let third = pages.grant(role, view.clone(), page(10, true));
        assert!(pages
            .authorize(role, second.revision, input, "16")
            .is_none());
        assert!(pages
            .authorize(role, second.revision, output, "16")
            .is_some());
        pages.audio.insert(
            role,
            AudioStatus {
                output: Some(reading(49)),
                ..audio
            },
        );
        let current = pages.grant(role, view, page(10, true));
        assert_ne!(
            third.field(output).unwrap().control_generation,
            current.field(output).unwrap().control_generation
        );
        assert_eq!(
            third.field(input).unwrap().control_generation,
            current.field(input).unwrap().control_generation
        );
        assert!(pages
            .authorize(role, third.revision, output, "16")
            .is_none());
        assert!(pages
            .authorize(role, current.revision, output, "0")
            .is_some());
        pages.retire_device(role);
        assert!(pages
            .authorize(role, current.revision, output, "0")
            .is_none());
    }

    #[test]
    fn mute_wait_keeps_the_existing_volume_target_while_output_switch_revokes_it() {
        use wdeck_device::{AudioLevel, AudioReading};
        let role = Role::Home;
        let view = View::Device("audio".into());
        let volume = "device.audio.output.volume";
        let mute = "device.audio.output.mute";
        let node = "device.audio.output.device";
        let mut pages = Pages::default();
        pages.stacks.insert(role, vec![view.clone()]);
        pages.scopes.entry(role).or_default();
        let scope = pages.scope(role).unwrap().clone();
        let reading = AudioReading {
            target: audio::tests::target(47),
            level: AudioLevel {
                percent: 40,
                muted: false,
            },
        };
        pages.audio.insert(
            role,
            AudioStatus {
                output: Some(reading.clone()),
                input: None,
            },
        );
        let original = Page::new("device.audio", "声音").fields([
            Field::new(volume, "音量").range(0, 100, 1, 40),
            Field::new(mute, "静音").toggle(false),
            Field::new(node, "输出").choice(["扬声器", "耳机"], 0),
        ]);
        let before = pages.grant(role, view.clone(), original.clone());
        let generation = before.field(volume).unwrap().control_generation;
        let mut audio = audio::Controls::default();
        let target = audio::Target {
            device: reading.target,
            scope,
        };
        let mut jobs = Vec::new();
        assert!(audio.request(1, target.clone(), 45, |write| {
            jobs.push(Some(write));
            true
        }));
        jobs.push(None); // Pending mute owns this position in the same audio FIFO.
        audio.seal();
        pages.device.insert(role, 1);
        pages
            .busy
            .insert(role, (PendingAction::MuteAudio, original.clone()));
        let pending = pages.grant(
            role,
            view.clone(),
            device_waiting(original.clone(), PendingAction::MuteAudio),
        );
        assert_eq!(
            pending.field(volume).unwrap().control_generation,
            generation
        );
        assert!(pages
            .authorize(role, before.revision, volume, "50")
            .is_some());
        assert_eq!(pages.volume_action(role, volume), Some(false));
        assert!(pages
            .authorize(role, pending.revision, mute, "true")
            .is_none());
        assert!(audio.request(2, target, 50, |write| {
            jobs.push(Some(write));
            true
        }));
        let order: Vec<_> = jobs
            .into_iter()
            .map(|write| write.map(|write| write.take().2))
            .collect();
        assert_eq!(order, [Some(45), None, Some(50)]);

        pages
            .busy
            .insert(role, (PendingAction::SwitchAudio, original.clone()));
        let switching = pages.grant(
            role,
            view.clone(),
            device_waiting(original.clone(), PendingAction::SwitchAudio),
        );
        assert!(switching.field(volume).unwrap().disabled);
        assert!(pages.volume_action(role, volume).is_none());
        assert!(pages
            .authorize(role, pending.revision, volume, "50")
            .is_none());
        pages.device.remove(&role);
        pages.busy.remove(&role);
        let settled = pages.grant(role, view, original);
        assert_ne!(
            settled.field(volume).unwrap().control_generation,
            generation
        );
    }

    #[test]
    fn cached_settings_fields_have_no_action_capability() {
        use SettingsCategory::{Input, Network};
        let mut pages = Pages::default();
        let role = Role::Home;
        let network = Field::new("wifi", "Wi-Fi");
        let input = Field::new("double", "双击 Home").toggle(true);
        let mut page = Page::new("settings.network", "系统设置").fields([network.clone()]);
        page.settings = Some(SettingsPage {
            active: Network,
            categories: vec![(Network, vec![network]), (Input, vec![input.clone()])],
        });
        pages.stacks.insert(role, vec![View::System(Network)]);
        let first = pages.grant(role, View::System(Network), page.clone());
        assert!(pages.authorize(role, first.revision, "wifi", "").is_some());
        assert!(pages
            .authorize(role, first.revision, "double", "false")
            .is_none());

        pages.stacks.insert(role, vec![View::System(Input)]);
        page.id = "settings.input".into();
        page.settings.as_mut().unwrap().active = Input;
        page.fields = vec![input];
        let second = pages.grant(role, View::System(Input), page);
        assert!(pages.authorize(role, first.revision, "wifi", "").is_none());
        assert!(pages
            .authorize(role, first.revision, "double", "false")
            .is_none());
        assert!(pages
            .authorize(role, second.revision, "double", "false")
            .is_some());
    }

    #[test]
    fn cannot_replay_other_views_or_stale_revisions() {
        let mut p = Pages::default();
        let v = View::System(SettingsCategory::Network);
        p.stacks.insert(Role::Home, vec![v.clone()]);
        let first = p.grant(
            Role::Home,
            v.clone(),
            Page::new("sys", "System").fields([Field::new("open", "Open")]),
        );
        assert!(p
            .authorize(Role::Home, first.revision, "open", "")
            .is_some());
        assert!(p
            .authorize(Role::Shell, first.revision, "open", "")
            .is_none());
        let second = p.grant(Role::Home, v.clone(), first.clone());
        assert!(p
            .authorize(Role::Home, first.revision, "open", "")
            .is_none());
        p.stacks.get_mut(&Role::Home).unwrap().push(View::Storage);
        assert!(p
            .authorize(Role::Home, second.revision, "open", "")
            .is_none());
    }
}
