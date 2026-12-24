//! Each UI gets a stack of typed views. A page revision is a short-lived
//! capability scoped to its UI, route, owner and the module's own revision.
mod game;
mod system;
use super::*;
use wdeck_layouts::LayoutEffect;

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
        Field::new("bottom.timeout", "副屏熄灯时间")
            .keep_edit()
            .choice(names, index.unwrap_or(BOTTOM_PRESETS.len())),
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

fn bottom_seconds(key: &str, value: &str, current: u32) -> Option<u32> {
    match key {
        "bottom.timeout" => {
            let index = value.parse::<usize>().ok()?;
            BOTTOM_PRESETS.get(index).copied().or_else(|| {
                (index == BOTTOM_PRESETS.len() && !BOTTOM_PRESETS.contains(&current))
                    .then_some(current)
            })
        }
        "bottom.seconds" => value.parse::<u32>().ok().filter(|v| (5..=3600).contains(v)),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum View {
    System,
    Theme,
    Device(String),
    Storage,
    Hidden,
    Power,
    Confirm(String),
    Game(String),
    Details(String),
    Remove(String),
    Saves(String),
    Layout(Option<String>),
    Import(String),
    Shelf(u8),
    Notice(String),
}
#[derive(Clone)]
struct Permit {
    view: View,
    wire: Page,
    original: u64,
}
impl Permit {
    /// Only the current value of this absolute slider may change without
    /// invalidating a second input already in transit from the same surface.
    fn same_quick_controls(&self, next: &Page) -> bool {
        if self.view != View::Shelf(0) || self.original != next.revision {
            return false;
        }
        let mut old = self.wire.clone();
        old.revision = self.original;
        let Some((a, b)) = old
            .fields
            .iter_mut()
            .zip(&next.fields)
            .find(|(f, _)| f.key == "brightness")
        else {
            return false;
        };
        let (Control::Range { value: current, .. }, Control::Range { value, .. }) =
            (&mut a.control, &b.control)
        else {
            return false;
        };
        *current = *value;
        old == *next
    }
}
#[derive(Default)]
pub(super) struct Pages {
    stacks: HashMap<Role, Vec<View>>,
    permits: HashMap<Role, Permit>,
    serial: u64,
    device: HashMap<Role, u64>,
    reread_display: HashSet<Role>,
    layout: Option<Role>,
    pub(super) shelf: u8,
    pub(super) detail: Option<String>,
    pub(super) root_picker: bool,
    pub(super) changed_launch: HashSet<String>,
}
impl Pages {
    pub(super) fn view(&self, r: Role) -> Option<View> {
        self.stacks.get(&r)?.last().cloned()
    }
    fn next(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    fn grant(&mut self, r: Role, view: View, mut p: Page) -> Page {
        let original = p.revision;
        p.revision = if r == Role::Shell && view == View::Shelf(0) {
            self.permits
                .get(&r)
                .filter(|old| old.same_quick_controls(&p))
                .map(|old| old.wire.revision)
                .unwrap_or_else(|| self.next())
        } else {
            self.next()
        };
        self.permits.insert(
            r,
            Permit {
                view,
                original,
                wire: p.clone(),
            },
        );
        p
    }
    fn authorize(&self, r: Role, revision: u64, key: &str, value: &str) -> Option<(View, u64)> {
        let p = self.permits.get(&r)?;
        if !p.wire.accepts(revision, key, value) || self.view(r).as_ref() != Some(&p.view) {
            return None;
        }
        Some((p.view.clone(), p.original))
    }
}
fn wireless_progress(key: &str) -> Option<&'static str> {
    Some(match key {
        "device.wifi.scan" => "正在扫描网络…",
        k if k.starts_with("device.bt.scan.") => "正在搜索蓝牙设备…",
        "device.wifi.connect" | "device.wifi.password" | "device.bt.connect" => "正在连接…",
        k if k.starts_with("device.wifi.saved.") => "正在连接…",
        "device.confirm.apply" => "正在应用…",
        _ => return None,
    })
}

impl Core {
    pub(super) fn present(&mut self, r: Role, view: View, mut page: Page) {
        if r == Role::Import {
            self.pages.stacks.insert(r, vec![view.clone()]);
        }
        if self.pages.view(r).as_ref() != Some(&view) {
            return;
        }
        if r == Role::Shell && matches!(view, View::Shelf(_)) {
            page.id = format!("rail.{}", page.id);
        }
        if let Some(old) = self.pages.permits.get(&r) {
            let original = page.revision;
            page.revision = old.wire.revision;
            let same = old.view == view && old.original == original && old.wire == page;
            page.revision = original;
            if same {
                return;
            }
        }
        let p = self.pages.grant(r, view, page);
        self.ui.emit(r, Event::Page(Some(Box::new(p))));
    }
    pub(super) fn replay(&self, r: Role) {
        let p = self.pages.permits.get(&r).map(|p| p.wire.clone());
        self.ui.emit(r, Event::Page(p.map(Box::new)));
    }
    fn clear(&mut self, r: Role) {
        self.pages.device.remove(&r);
        self.pages.reread_display.remove(&r);
        self.pages.permits.remove(&r);
        self.pages.stacks.remove(&r);
        self.ui.emit(r, Event::Page(None));
    }
    pub(super) fn push(&mut self, role: Role, view: View) -> Result<()> {
        let stack = self.pages.stacks.entry(role).or_default();
        let added = stack.last() != Some(&view);
        if added {
            ensure!(stack.len() < 12, "too many views");
            stack.push(view);
        }
        let prior = self.pages.layout;
        if let Err(error) = self.render_page(role) {
            self.pages.layout = prior;
            if added {
                self.pages.stacks.entry(role).or_default().pop();
            }
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn pop(&mut self, role: Role) -> Result<()> {
        self.pages.device.remove(&role);
        self.pages.reread_display.remove(&role);
        let stack = self.pages.stacks.entry(role).or_default();
        stack.pop();
        if stack.is_empty() {
            self.clear(role);
            if role == Role::Shell {
                self.resume()?;
            }
        } else {
            self.render_page(role)?;
        }
        Ok(())
    }
    pub(super) fn back(&mut self, role: Role) -> Result<()> {
        match self.pages.view(role) {
            Some(View::Layout(_)) => {
                let effect = self.layouts.back(&self.db)?;
                self.layout_result(effect)
            }
            Some(View::Saves(_)) => {
                let out = self.archives.back();
                self.save_result(out)
            }
            Some(View::Import(ref id)) => {
                let out = self.workflow.back(&self.db, id)?;
                self.import_result(out, true)
            }
            Some(View::Notice(_)) => {
                self.pages.detail = None;
                self.pop(role)
            }
            Some(_) => self.pop(role),
            None => match role {
                Role::Shell | Role::Switcher => self.resume(),
                Role::Files | Role::Import => {
                    self.pages.root_picker = false;
                    self.go("home")
                }
                _ => Ok(()),
            },
        }
    }
    pub(super) fn open(&mut self, r: Role, route: Route) -> Result<()> {
        match route {
            Route::Power => self.push(r, View::Power),
            Route::Add => {
                let out = self.workflow.add(&self.db)?;
                self.import_result(out, true)
            }
            Route::Layouts => self.push(r, View::Layout(None)),
            Route::Files(path) => {
                self.pending_files = path.map(|p| (None, p));
                self.go("files")
            }
            Route::Updates => self.push(r, View::Device("updates".into())),
            Route::System => self.push(r, View::System),
            Route::Storage => self.push(r, View::Storage),
            Route::Hidden => self.push(r, View::Hidden),
            Route::Library => self.go("home"),
            Route::Appearance => self.push(r, View::Theme),
            Route::Steam => self.steam(),
        }
    }
    pub(super) fn open_shelf(&mut self) -> Result<()> {
        let role = Role::Shell;
        if self.pages.layout == Some(role) {
            self.leave_layouts()?;
        }
        self.clear(role);
        let tab = self.pages.shelf.min(3);
        if tab == 0 {
            self.workers.queue(Work::ReadMain);
        }
        self.push(role, View::Shelf(tab))?;
        if let Some(id) = self.pages.detail.clone() {
            self.ui.emit(role, Event::Tabs { tab: 2 });
            self.push(role, View::Notice(id))?;
        }
        Ok(())
    }
    fn render_page(&mut self, r: Role) -> Result<()> {
        let Some(view) = self.pages.view(r) else {
            self.clear(r);
            return Ok(());
        };
        let p = match &view {
            View::System => self.system_page()?,
            View::Theme => self.theme_page(),
            View::Storage => self.storage_page()?,
            View::Hidden => self.hidden_page(),
            View::Power => self.power_page(),
            View::Confirm(key) => self.confirm_page(key),
            View::Game(id) => self.game_page(&self.game(id)?)?,
            View::Details(id) => self.details(&self.game(id)?),
            View::Remove(id) => self.remove_page(&self.game(id)?),
            View::Device(section) => {
                let ticket = self.pages.next();
                if self.workers.queue(Work::Devices {
                    role: r,
                    ticket,
                    section: section.clone(),
                }) {
                    if section == "display" {
                        self.control.brightness.seal();
                    }
                    self.pages.device.insert(r, ticket);
                    Page::new("loading", "正在读取设备…")
                } else {
                    Page::new("busy", "系统忙，请稍后重试")
                }
            }
            View::Saves(id) => {
                let g = self.game(id)?;
                ensure!(
                    g.install.origin.is_some(),
                    "旧版条目缺少目录标识，请确认文件并重新添加"
                );
                self.archives.view_with_origin(
                    &self.db,
                    g.install.id,
                    g.roots(&self.paths),
                    g.install.origin.clone(),
                )?
            }
            View::Layout(owner) => {
                self.pages.layout = Some(r);
                let effect = self.layouts.open(&self.db, owner.as_deref())?;
                return self.layout_result(effect);
            }
            View::Import(id) => self.workflow.page(id).context("missing import")?,
            View::Shelf(tab) => match tab {
                0 => self.quick_page(),
                1 => self.playing_page(),
                2 => self.notices.page(None, false),
                _ => Page::new("power", "电源")
                    .fields([Field::new("power", "电源选项").glyph("power")]),
            },
            View::Notice(id) => {
                let live = self
                    .notices
                    .task(id)
                    .is_some_and(|task| self.known_task(&task));
                self.notices.page(Some(id), live)
            }
        };
        self.present(r, view, p);
        self.status();
        Ok(())
    }
    pub(super) fn update_notices(&mut self) -> Result<()> {
        self.status();
        if self
            .focus
            .active()
            .is_some_and(|t| t.role == Some(Role::Shell))
            && matches!(
                self.pages.view(Role::Shell),
                Some(View::Shelf(2) | View::Notice(_))
            )
        {
            if matches!(self.pages.view(Role::Shell), Some(View::Notice(id)) if !self.notices.contains(&id))
            {
                self.pages.detail = None;
                self.pop(Role::Shell)?;
            } else {
                self.render_page(Role::Shell)?;
            }
        }
        Ok(())
    }
    pub(super) fn update_quick(&mut self) -> Result<()> {
        if matches!(self.pages.view(Role::Shell), Some(View::Shelf(0 | 1)))
            && self
                .focus
                .active()
                .is_some_and(|t| t.role == Some(Role::Shell))
        {
            self.render_page(Role::Shell)?;
        }
        Ok(())
    }
    pub(super) fn refresh_backlights(&mut self) {
        for role in [Role::Home, Role::Shell] {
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
        let ticket = self.pages.next();
        if self.workers.queue(Work::Devices {
            role,
            ticket,
            section: "display".into(),
        }) {
            self.control.brightness.seal();
            self.pages.device.insert(role, ticket);
        }
    }
    pub(super) fn device_page(&mut self, r: Role, ticket: u64, result: Result<Page, String>) {
        if self.pages.device.get(&r) != Some(&ticket) {
            return;
        }
        self.pages.device.remove(&r);
        let again = self.pages.reread_display.remove(&r);
        if let Some(view @ View::Device(_)) = self.pages.view(r) {
            let display = matches!(&view, View::Device(section) if section == "display");
            match result {
                Ok(mut page) => {
                    if page.id == "device.display"
                        && self.ui.alive(Role::Bottom)
                        && page
                            .fields
                            .iter()
                            .any(|f| f.key == "device.display.bottom" && !f.disabled)
                    {
                        bottom_time_fields(&mut page, self.control.bottom_timeout);
                    }
                    if page.id == "device.update" {
                        let version = self
                            .paths
                            .bin
                            .parent()
                            .filter(|p| p.parent().is_some_and(|d| d.ends_with("releases")))
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or(env!("CARGO_PKG_VERSION"));
                        page.fields.insert(
                            0,
                            Field::new("version.wdeck", "wDeck")
                                .value(version)
                                .readonly(),
                        );
                    }
                    self.present(r, view, page);
                }
                Err(message) => {
                    if let Some(mut prior) = self.pages.permits.get(&r).cloned() {
                        prior.wire.revision = prior.original;
                        prior.wire.error = message;
                        self.present(r, view, prior.wire);
                    }
                }
            }
            if again && display {
                self.refresh_display(r);
            } else if !display && !self.pages.permits.get(&r).is_some_and(|p| p.wire.dialog()) {
                self.workers.queue(Work::Status);
            }
        }
    }
    pub(super) fn field(&mut self, r: Role, revision: u64, key: &str, value: String) -> Result<()> {
        let Some((view, inner)) = self.pages.authorize(r, revision, key, &value) else {
            return Ok(());
        };
        match &view {
            View::Import(id) => {
                if self.owner_task().as_ref() != Some(id) {
                    return Ok(());
                }
                let out = self
                    .workflow
                    .field(&self.db, id, inner, key, value, db::register)?;
                self.import_result(out, true)
            }
            View::Layout(_) => {
                let effect = self.layouts.edit(&self.db, inner, key, &value)?;
                self.layout_result(effect)
            }
            View::Saves(id) => {
                if self.workflow.relocating(&self.game(id)?.install.id) {
                    self.inform("请先完成或取消移动");
                    return Ok(());
                }
                let outcome = self.archives.edit(&self.db, inner, key, value)?;
                self.save_result(outcome)
            }
            View::Device(section) => {
                if self.pages.device.contains_key(&r) {
                    if section == "display" && key == "device.display.main" {
                        self.inform("正在同步亮度，请稍后重试");
                    }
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
                    updated
                        .fields
                        .retain(|f| !matches!(f.key.as_str(), "bottom.timeout" | "bottom.seconds"));
                    bottom_time_fields(&mut updated, timeout);
                    self.present(r, view, updated);
                    return Ok(());
                }
                let ticket = self.pages.next();
                ensure!(
                    self.workers.queue(Work::Apply {
                        role: r,
                        ticket,
                        revision: inner,
                        key: key.into(),
                        value
                    }),
                    "device queue full"
                );
                self.pages.device.insert(r, ticket);
                if key == "device.display.main" {
                    self.control.brightness.seal();
                } else if let Some(message) = wireless_progress(key) {
                    let mut pending = self.pages.permits[&r].wire.clone();
                    pending.revision = inner;
                    pending.error = message.into();
                    self.present(r, view, pending);
                }
                Ok(())
            }
            View::Shelf(2) | View::Notice(_) => {
                let detail = if let View::Notice(ref id) = view {
                    Some(id.as_str())
                } else {
                    None
                };
                match self.notices.action(detail, key)? {
                    notices::Effect::List => {
                        self.pages.detail = None;
                        if detail.is_some() {
                            self.pop(r)?;
                        } else {
                            self.render_page(r)?;
                        }
                    }
                    notices::Effect::Detail(id) => {
                        self.pages.detail = Some(id.clone());
                        self.push(r, View::Notice(id))?;
                    }
                    notices::Effect::Task(id) => {
                        if self.known_task(&id) {
                            self.go(&id)?;
                        } else {
                            self.update_notices()?;
                            self.inform("该任务已经结束");
                        }
                    }
                }
                Ok(())
            }
            View::Game(id) | View::Details(id) | View::Remove(id) => {
                self.game_field(r, id, key, value)
            }
            _ => self.system_field(r, view, key, value),
        }
    }
    pub(super) fn layout_result(&mut self, effect: LayoutEffect) -> Result<()> {
        for cmd in effect.commands {
            self.send_input(cmd)?;
        }
        if effect.changed {
            self.library();
            if let Some(t) = self.focus.active() {
                let owner = self.tasks.install(&t.task);
                self.send_input(Input::SetPreset(self.layouts.preset(&self.db, owner)?))?;
            }
        }
        if let Some(role) = self.pages.layout {
            if effect.back {
                self.pages.layout = None;
                self.pop(role)?;
            } else if let Some(p) = effect.page {
                if let Some(view @ View::Layout(_)) = self.pages.view(role) {
                    self.present(role, view, p);
                }
            }
        }
        Ok(())
    }
    pub(super) fn leave_layouts(&mut self) -> Result<()> {
        if let Some(role) = self.pages.layout.take() {
            let state = self.layouts.close();
            for command in state.commands {
                self.send_input(command)?;
            }
            if role == Role::Home {
                self.pop(role)?;
            }
        }
        Ok(())
    }
    pub(super) fn choose_root(&mut self, path: PathBuf) -> Result<()> {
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
        self.workflow.set_root(path.clone())?;
        db::set(&self.db, "games", &path)?;
        self.library();
        self.pages.root_picker = false;
        self.render_page(Role::Home)?;
        self.go("home")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_timeout_accepts_only_the_shown_values() {
        let mut page = Page::new("device.display", "显示");
        bottom_time_fields(&mut page, 45);
        for (i, t) in [0, 30, 60, 120, 45].into_iter().enumerate() {
            let v = i.to_string();
            assert!(page.accepts(0, "bottom.timeout", &v));
            assert_eq!(bottom_seconds("bottom.timeout", &v, 45), Some(t));
        }
        assert_eq!(bottom_seconds("bottom.timeout", "4", 60), None);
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
        let view = View::Shelf(0);
        let slider = |level: i32| {
            Page::new("rail.quick", "快速控制")
                .style(Style::Quick)
                .fields([
                    Field::new("brightness", "主屏亮度").range(1, 100, 1, level),
                    Field::new("quiet", "免打扰").toggle(false),
                ])
        };
        pages.stacks.insert(Role::Shell, vec![view.clone()]);
        let initial = pages.grant(Role::Shell, view.clone(), slider(20));
        let renewed = pages.grant(Role::Shell, view.clone(), slider(63));
        assert_eq!(renewed.revision, initial.revision);
        assert_eq!(pages.permits[&Role::Shell].wire, renewed);
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "64")
            .is_some());
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "0")
            .is_none());
        let mut disabled = slider(65);
        disabled.fields[0].disabled = true;
        let revoked = pages.grant(Role::Shell, view.clone(), disabled);
        assert_ne!(revoked.revision, initial.revision);
        assert!(pages
            .authorize(Role::Shell, initial.revision, "brightness", "65")
            .is_none());
        let fresh = pages.grant(Role::Shell, view.clone(), slider(65));
        let mut changed = slider(66);
        changed.fields[1].control = Control::Toggle(true);
        assert_ne!(
            fresh.revision,
            pages.grant(Role::Shell, view, changed).revision
        );
    }
    #[test]
    fn cannot_replay_other_views_or_stale_revisions() {
        let mut p = Pages::default();
        let v = View::System;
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
