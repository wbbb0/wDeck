//! Shared library editor. Only the resulting installation is a durable record.
//! Views are projections of a draft, never separate owners of the field values.
use super::*;
use crate::local_worker::DraftCache;
use std::borrow::Cow;
use wdeck_metadata::{ArtworkList, ImageCandidate, Provider, WorkCandidate};
use wdeck_protocol::{
    category_name, match_makers, Emphasis, Field, Maker, Nav, Style, GAME_CATEGORIES,
};

pub(crate) fn default_category() -> String {
    "OTHER".into()
}

const TABS: [&str; 4] = ["获取资料", "基本资料", "游戏外观", "安装位置"];
const MAX_CHOICES: usize = 16;
#[derive(Clone)]
pub(crate) struct ArtworkUndo {
    art: wdeck_protocol::Artwork,
    origins: BTreeMap<String, String>,
}
const ART_KEYS: [&str; 4] = ["cover", "hero", "logo", "icon"];
fn restore_art_origins(to: &mut BTreeMap<String, String>, from: &BTreeMap<String, String>) {
    for k in ART_KEYS {
        if let Some(value) = from.get(k) {
            to.insert(k.into(), value.clone());
        } else {
            to.remove(k);
        }
    }
}
#[derive(Clone, Default)]
pub(crate) struct Editor {
    pub tab: usize,
    // Remember the actual user input across retries, including literal "(2024)".
    pub numbered_from: Option<String>,
    pub suggested_folder: Option<String>,
    pub vndb_artwork: Option<Arc<ArtworkList>>,
    pub overlay: Overlay,
    pub provider: Option<Provider>,
    pub other: Vec<WorkCandidate>,
    pub native_steam: Option<u32>,
    pub typed_app_id: Option<u32>,
    pub gallery_paused: bool,
    // An artwork-only source cannot bind a catalogue entry or supply field picks.
    pub supplemental: Option<WorkCandidate>,
    pub detail: Option<String>,
    pub cache: Option<Arc<DraftCache>>,
    // A bounded gallery of only the images actually requested by this draft.
    pub images: BTreeMap<String, String>,
    pub originals: BTreeMap<String, String>,
    pub loading: Option<(String, bool)>,
    pub failed: BTreeSet<String>,
    pub gallery_page: BTreeMap<String, usize>,
    pub selected_origin: String,
    pub known: Vec<Maker>,
    pub proposed: Option<(Maker, String)>,
    pub append: bool,
    pub selected: usize,
    pub catalog_query: String,
    pub undo: Option<(String, String, wdeck_protocol::GameDetails, bool)>,
    pub art_undo: Option<ArtworkUndo>,
    pub auto_title: bool,
    pub frozen: bool,
}
#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub(crate) enum Overlay {
    #[default]
    None,
    Entry,
    Field(String),
    Maker,
    Library,
    ChooseMaker,
    Exit,
    Discard,
    Preview,
}
fn action(key: &str, title: &str) -> Field {
    Field::new(key, title).action()
}
fn readonly(key: &str, title: &str, value: &str) -> Field {
    Field::new(key, title).value(value).readonly()
}
fn display(s: &str) -> &str {
    if s.is_empty() {
        "未填写"
    } else {
        s
    }
}
fn source_label(w: &WorkCandidate) -> String {
    let mut label = format!("{} · {}", w.provider().label(), w.id);
    if let Some(r) = &w.selected_release {
        label.push_str(&format!(" · {}", r.id));
    }
    label
}
fn field_name(k: &str) -> &'static str {
    match k {
        "name" => "游戏名称",
        "maker" => "制作组",
        "released" => "发行日期",
        "aliases" => "游戏别名",
        _ => "资料",
    }
}
fn slot_key(slot: Slot) -> &'static str {
    match slot {
        Slot::Cover => "cover",
        Slot::Hero => "hero",
        Slot::Icon => "icon",
        Slot::Logo => "logo",
    }
}
fn chosen(t: &Task, k: &str) -> String {
    match k {
        "name" => t.name.clone(),
        "maker" => t.maker.clone(),
        "released" => t.details.released.clone(),
        "aliases" => t.details.aliases.join(" / "),
        _ => String::new(),
    }
}
fn provider_works(t: &Task) -> impl Iterator<Item = &WorkCandidate> {
    t.work.iter().chain(t.editor.other.iter())
}
fn gallery_sources(t: &Task) -> impl Iterator<Item = &WorkCandidate> {
    t.editor.supplemental.iter().chain(provider_works(t))
}

// Present the exact ID before issuing the optional third-party request. In
// particular, a Steam name search alone never sends a title to SteamCMD.net.
fn steam_art_query(t: &Task) -> Option<ApprovedQuery> {
    let query = |s: &str| ApprovedQuery::for_provider(Provider::SteamCmd, s).ok();
    let typed = query(&t.query);
    // A numeric game title (e.g. 2048) must not override a confirmed match.
    let explicit = t
        .editor
        .typed_app_id
        .is_some_and(|id| t.query.trim() == id.to_string());
    if (explicit || !t.query.trim().bytes().all(|b| b.is_ascii_digit())) && typed.is_some() {
        return typed;
    }
    provider_works(t)
        .find(|w| w.provider() == Provider::Steam)
        .and_then(|w| query(&w.id))
        .or_else(|| t.editor.native_steam.and_then(|id| query(&id.to_string())))
        .or_else(|| t.details.sources.get("steam").and_then(|s| query(s)))
        .or(typed)
}

fn steam_art_button(page: &mut Page, t: &Task, busy: bool) {
    let query = steam_art_query(t);
    let id = query
        .as_ref()
        .map(|q| q.text().trim_start_matches("steamcmd:"));
    let label = match id {
        Some(number) => format!("获取库素材 · AppID {number}"),
        None => "输入 AppID 或选择 Steam 条目".into(),
    };
    let mut controls = vec![action("library-assets", &label)
        .section(Provider::SteamCmd.label())
        .off(busy || id.is_none())];
    if let Some(w) = &t.editor.supplemental {
        controls.push(
            action("remove-library-assets", "移除素材候选")
                .note(&w.title)
                .off(busy),
        );
    }
    page.row(controls);
}

fn title_choices(w: &WorkCandidate) -> Vec<String> {
    let mut result = Vec::new();
    for s in w
        .selected_release
        .iter()
        .map(|r| r.display_title())
        .chain(std::iter::once(w.title.as_str()))
        .chain(
            w.titles
                .iter()
                .flat_map(|t| std::iter::once(t.title.as_str()).chain(t.latin.as_deref())),
        )
        .chain(w.aliases.iter().map(String::as_str))
    {
        if !s.trim().is_empty() && !result.iter().any(|e| e == s) {
            result.push(s.to_owned());
        }
        if result.len() == MAX_CHOICES {
            break;
        }
    }
    result
}
fn choices(w: &WorkCandidate, k: &str) -> Vec<String> {
    match k {
        "name" | "aliases" => title_choices(w),
        "maker" => w
            .archive_developers(w.selected_release.as_ref())
            .iter()
            .take(MAX_CHOICES)
            .map(|m| m.display_name().into())
            .collect(),
        "released" => {
            let mut out: Vec<_> = w
                .selected_release
                .iter()
                .map(|r| r.released.clone())
                .chain(w.released.clone())
                .filter(|s| !s.is_empty() && valid_date(s))
                .collect();
            out.dedup();
            out
        }
        _ => Vec::new(),
    }
}
// Preserve partial source dates. Manual input below requires at least a month.
fn valid_date(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if !s.is_ascii() || !matches!(s.len(), 4 | 7 | 10) {
        return false;
    }
    let mut parts = s.split('-');
    let Some(year) = parts
        .next()
        .filter(|v| v.len() == 4)
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|y| *y >= 1)
    else {
        return false;
    };
    let Some(m) = parts.next() else { return true };
    let Ok(month @ 1..=12) = m.parse::<usize>() else {
        return false;
    };
    if m.len() != 2 {
        return false;
    }
    let Some(d) = parts.next() else { return true };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let end = [
        31,
        28 + usize::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][month - 1];
    d.len() == 2
        && d.parse::<usize>().is_ok_and(|day| (1..=end).contains(&day))
        && parts.next().is_none()
}

impl Task {
    pub(crate) fn cache_path(&mut self) -> Result<PathBuf> {
        if self.editor.cache.is_none() {
            self.editor.cache = Some(Arc::new(DraftCache::new()?));
        }
        Ok(self.editor.cache.as_ref().unwrap().path().to_owned())
    }
    pub(crate) fn init_folder(&mut self) {
        if self.existing.is_none() && self.destination_name.is_empty() {
            self.destination_name = storage::game_folder(&self.name).unwrap_or_default();
        }
    }
    pub(crate) fn switch(&mut self, tab: usize) {
        if let Some(req) = &mut self.pending_meta {
            req.open_preview = false;
        }
        if self.issue == Some(Issue::Conflict) {
            self.clear_issue();
            self.editor.suggested_folder = None;
        }
        self.editor.tab = tab;
        if !self.editing_during_prepare() {
            self.step = if tab == 2 {
                Step::Artwork
            } else {
                Step::Metadata
            };
        }
        self.editor.overlay = Overlay::None;
        self.message.clear();
    }
    pub(crate) fn finish_editor(&mut self) {
        self.copied.clear();
        self.editor = Editor::default();
        self.query.clear();
        self.work = None;
        self.release = None;
        self.clear_lookup();
        self.clear_release_results();
        self.recent_queries.clear();
        self.pe = None;
        self.preview = None;
        self.reveal = None;
    }
    fn remember_fields(&mut self) {
        self.editor.undo = Some((
            self.name.clone(),
            self.maker.clone(),
            self.details.clone(),
            self.editor.auto_title,
        ));
    }
    fn adopt_maker(&mut self, maker: Maker, source: String) {
        if self.details.makers.is_empty() && !self.maker.is_empty() {
            self.details.makers.push(Maker {
                name: self.maker.clone(),
                ..Default::default()
            });
        }
        if !self.editor.append && !self.details.makers.is_empty() {
            self.details.makers.remove(0);
        }
        if !maker.name.is_empty() {
            self.details.makers.retain(|m| {
                !((!m.id.is_empty() && m.id == maker.id)
                    || (m.id.is_empty() && maker.id.is_empty() && m.name == maker.name))
            });
            if self.editor.append {
                self.details.makers.push(maker)
            } else {
                self.details.makers.insert(0, maker)
            }
        }
        self.maker = self
            .details
            .makers
            .first()
            .map_or_else(String::new, |m| m.name.clone());
        self.details.provenance.insert("maker".into(), source);
        self.editor.proposed = None;
        self.editor.append = false;
        self.editor.overlay = Overlay::None;
    }
    fn propose(&mut self, db: &Connection, m: Maker, origin: String) -> Result<()> {
        if m.name.is_empty() {
            self.details.makers.clear();
            self.maker.clear();
            self.adopt_maker(m, origin);
            return Ok(());
        }
        let all = makers::list(db)?;
        let matches = match_makers(&m, &all);
        if let Some((same, 100)) = matches.first() {
            self.adopt_maker((*same).clone(), origin)
        } else if matches.is_empty() {
            self.adopt_maker(m, origin)
        } else {
            self.editor.known = matches
                .into_iter()
                .take(MAX_CHOICES)
                .map(|(m, _)| m.clone())
                .collect();
            self.editor.proposed = Some((m, origin));
            self.editor.overlay = Overlay::Maker;
        }
        Ok(())
    }
    fn adopt_candidate(
        &mut self,
        db: &Connection,
        k: &str,
        group: usize,
        index: usize,
    ) -> Result<()> {
        let (value, source, maker) = {
            let w = provider_works(self)
                .nth(group)
                .ok_or_else(|| anyhow!("source expired"))?;
            let value = choices(w, k)
                .get(index)
                .cloned()
                .ok_or_else(|| anyhow!("candidate expired"))?;
            let mut m = Maker {
                name: value.clone(),
                ..Default::default()
            };
            if k == "maker" {
                let d = &w.archive_developers(w.selected_release.as_ref())[index];
                m.add_alias(&d.name);
                if !d.id.is_empty() {
                    m.sources.insert(w.provider().key().into(), d.id.clone());
                }
            }
            (value, source_label(w), m)
        };
        if k == "maker" {
            return self.propose(db, maker, source);
        }
        match k {
            "name" => {
                self.name = value;
                self.editor.auto_title = false;
            }
            "released" => self.details.released = value,
            "aliases"
                if self.details.aliases.len() < 32 && !self.details.aliases.contains(&value) =>
            {
                self.details.aliases.push(value)
            }
            _ => {}
        }
        self.details.provenance.insert(k.into(), source);
        self.editor.overlay = Overlay::None;
        Ok(())
    }
    pub(crate) fn match_work(&mut self, w: WorkCandidate) {
        let provider = w.provider();
        if provider == Provider::Steam {
            self.editor.typed_app_id = None;
        }
        self.editor.gallery_page.remove(provider.key());
        if provider == Provider::SteamCmd {
            self.message = if w.images.is_empty() {
                "此条目没有可用的库素材".into()
            } else if self.in_gallery() {
                String::new()
            } else {
                "已获取库素材，请在游戏外观中选择".into()
            };
            self.editor.supplemental = Some(w);
            return;
        }
        if provider == Provider::Vndb {
            self.clear_release_results();
            self.editor.vndb_artwork = None;
            self.release = w.selected_release.clone();
            self.work = Some(w);
        } else if let Some(old) = self
            .editor
            .other
            .iter_mut()
            .find(|old| old.provider() == provider)
        {
            *old = w;
        } else {
            self.editor.other.push(w);
        }
        self.message = if self.in_gallery() {
            String::new()
        } else {
            "候选已更新，在基本资料和游戏外观中选择要采用的内容".into()
        };
    }
    fn remember_art(&mut self) {
        let mut origins = BTreeMap::new();
        restore_art_origins(&mut origins, &self.details.provenance);
        self.editor.art_undo = Some(ArtworkUndo {
            art: self.art.clone(),
            origins,
        });
    }
    fn write_art(&mut self, slot: Slot, value: String, origin: String) {
        self.details
            .provenance
            .insert(slot_key(slot).into(), origin);
        *self.art_mut(slot) = value;
    }
}

pub(crate) fn blocked(t: &Task) -> bool {
    !valid_date(&t.details.released)
        || t.managed_target().is_err()
        || t.pending_meta.is_some()
        || t.editor.proposed.is_some()
        || t.existing.is_none() && t.mode != ImportMode::Reference && pages::destination(t).is_err()
}

#[derive(Clone)]
struct Picture {
    provider: Provider,
    image: ImageCandidate,
    key: String,
    label: String,
}

fn catalogue_artwork<'a>(t: &'a Task, work: &'a WorkCandidate) -> Cow<'a, ArtworkList> {
    if work.provider() == Provider::Vndb {
        if let Some(artwork) = t.editor.vndb_artwork.as_deref() {
            return Cow::Borrowed(artwork);
        }
    }
    Cow::Owned(work.artwork(work.selected_release.as_ref()))
}

fn pictures(t: &Task) -> Vec<Picture> {
    let mut result = Vec::new();
    for w in gallery_sources(t) {
        let a = catalogue_artwork(t, w);
        let page = *t.editor.gallery_page.get(w.provider().key()).unwrap_or(&0);
        for image in a
            .logos
            .iter()
            .chain(&a.portrait)
            .chain(&a.landscape)
            .skip(page * IMAGE_PAGE_SIZE)
            .take(IMAGE_PAGE_SIZE)
        {
            let key = format!(
                "{}|{}|{}|{}|{}",
                w.provider().key(),
                w.id,
                image.id,
                image.url,
                image.visibility().requires_consent(),
            );
            let edition = image.release_id.as_deref().unwrap_or_default();
            result.push(Picture {
                provider: w.provider(),
                label: format!(
                    "{} · {} {} {}",
                    w.provider().label(),
                    w.id,
                    edition,
                    image.id
                ),
                key,
                image: image.clone(),
            });
        }
    }
    result
}

pub(crate) fn render(mut page: Page, t: &Task, busy: bool) -> Page {
    let tab = t.editor.tab;
    page.id = format!("editor/{}/{tab}", t.id);
    if render_overlay(&mut page, t, busy) {
        return page;
    }
    page.tabs = true;
    page.steps = TABS.into_iter().map(String::from).collect();
    page.step = tab;
    page.primary = if t.needs_entry() {
        "choose-entry"
    } else {
        "art-next"
    }
    .into();
    match tab {
        0 => sources(&mut page, t, busy),
        1 => basic(&mut page, t),
        2 => gallery(&mut page, t, busy),
        _ => location(&mut page, t),
    }
    page.push(
        action("tab-prev", "上一页")
            .footer(Nav::Lb, Emphasis::Normal)
            .show_hint(false),
    );
    page.push(
        action("tab-next", "下一页")
            .footer(Nav::Rb, Emphasis::Normal)
            .show_hint(false),
    );
    page.push(action("back", "返回").cancel());
    let next = if t.needs_entry() {
        action("choose-entry", "选择启动入口").off(t.pending_meta.is_some())
    } else {
        action("art-next", "核对修改")
            .off(t.editing_during_prepare() || t.name.trim().is_empty() || blocked(t))
    };
    page.push(next.footer(Nav::Y, Emphasis::Primary));
    page
}

fn sources(page: &mut Page, t: &Task, busy: bool) {
    pages::search(page, t, busy);
    for p in Provider::CATALOGUES {
        let current = provider_works(t).find(|w| w.provider() == p);
        let key = p.key();
        let mut lookup = action(&format!("search-{key}"), &format!("搜索 {}", p.label()))
            .section(p.label())
            .off(busy || t.query.trim().is_empty());
        if !p.configured() {
            lookup = lookup.unavailable("尚未配置此来源的访问凭据");
        }
        let mut controls = vec![lookup];
        if let Some(id) = t.details.sources.get(key) {
            let bound = t.details.releases.get(key).unwrap_or(id);
            controls.push(
                action(&format!("reload-{key}"), "按关联重新获取")
                    .note(bound)
                    .off(busy || !p.configured()),
            );
            controls.push(action(&format!("unlink-{key}"), "解除关联").off(busy));
        }
        page.row(controls);
        if let Some(w) = current {
            page.row([
                readonly(&format!("chosen-{key}"), &w.title, &source_label(w)),
                action(&format!("bind-{key}"), "关联此条目").off(busy),
                action(&format!("remove-{key}"), "移除候选").off(busy),
            ]);
            if p == Provider::Vndb {
                page.push(action("releases", "获取发行版本与封面").off(busy));
                pages::rows(
                    page,
                    t.releases.iter().enumerate().map(|(i, r)| {
                        action(&format!("release-{i}"), r.display_title())
                            .note(format!("{} · {}", r.id, r.released))
                            .off(busy)
                    }),
                    2,
                    None,
                );
                if t.releases_more {
                    page.push(action("more-releases", "更多发行版本").off(busy));
                }
            }
        }
        if t.editor.provider == Some(p) {
            pages::rows(
                page,
                t.works.iter().enumerate().map(|(i, w)| {
                    action(&format!("work-{i}"), &w.title)
                        .note(format!(
                            "{} · {}",
                            w.id,
                            w.released.as_deref().unwrap_or("发行日未知")
                        ))
                        .off(busy)
                }),
                2,
                None,
            );
            let mut more = Vec::new();
            if t.works_page > 1 {
                more.push(action("works-prev", "上一页作品").off(busy))
            }
            if t.works_more {
                more.push(action("works-next", "更多作品").off(busy))
            }
            if !more.is_empty() {
                page.row(more);
            }
        }
        if p == Provider::Steam {
            steam_art_button(page, t, busy);
        }
    }
    if t.can_inspect_pe() {
        page.push(
            action("inspect-pe", "读取 EXE 资料")
                .section("本地")
                .off(busy),
        );
    }
}

// Index zero displays the current value. Resolve picks against the same
// projection used to render the page, preserving the original provider indices.
enum FieldPick {
    Edit,
    Candidate(usize, usize),
}

fn field_picks(t: &Task, key: &str) -> Vec<(String, FieldPick)> {
    let mut picks = Vec::new();
    for (group, work) in provider_works(t).enumerate() {
        for (index, value) in choices(work, key).into_iter().enumerate() {
            if key == "aliases"
                && (t.details.aliases.len() >= 32 || t.details.aliases.contains(&value))
            {
                continue;
            }
            let prefix = if key == "aliases" { "添加 " } else { "" };
            picks.push((
                format!("{prefix}{value} · {}", work.provider().label()),
                FieldPick::Candidate(group, index),
            ));
        }
    }
    if !picks.is_empty() && t.editor.overlay == Overlay::None {
        let label = match key {
            "aliases" => "手动添加或管理别名…",
            "maker" => "编辑或管理制作组…",
            _ => "手动编辑…",
        };
        picks.push((label.into(), FieldPick::Edit));
    }
    picks
}

fn metadata_field(t: &Task, key: &str) -> Field {
    let current = chosen(t, key);
    let field = Field::new(format!("field-{key}"), field_name(key)).value(display(&current));
    let picks = field_picks(t, key);
    if picks.is_empty() {
        return field.action();
    }
    field
        .choice(
            std::iter::once(display(&current).to_owned())
                .chain(picks.into_iter().map(|(label, _)| label)),
            0,
        )
        .keep_edit()
}

fn basic(page: &mut Page, t: &Task) {
    let index = GAME_CATEGORIES
        .iter()
        .position(|(c, _)| *c == t.category)
        .unwrap_or(GAME_CATEGORIES.len() - 1);
    page.row([
        metadata_field(t, "name"),
        Field::new("category", "游戏分类")
            .choice(
                GAME_CATEGORIES.iter().map(|(id, s)| format!("{id} · {s}")),
                index,
            )
            .keep_edit(),
    ]);
    page.row([
        metadata_field(t, "maker").note(if t.details.makers.len() > 1 {
            format!("共 {} 个制作组", t.details.makers.len())
        } else {
            "可选".into()
        }),
        metadata_field(t, "released"),
    ]);
    page.push(metadata_field(t, "aliases"));
    if t.managed_target().is_ok_and(|p| p.is_some()) {
        page.note = "应用时需要核对游戏的安装位置".into();
    }
    if t.editor.undo.is_some() {
        page.push(action("undo-fields", "撤销上次资料修改"));
    }
    page.push(action("fill", "补充缺失").footer(Nav::X, Emphasis::Normal));
}

fn location(page: &mut Page, t: &Task) {
    let editable = t
        .existing
        .as_ref()
        .map_or(t.mode != ImportMode::Reference, |g| g.managed.is_some());
    if editable {
        page.path("library", "所属游戏库", &t.root);
        page.row([
            Field::new("destination", "文件夹名称")
                .edit(240)
                .value(&t.destination_name)
                .keep_edit(),
            action("use-title", "使用游戏名称").off(t.name.trim().is_empty()),
        ]);
    } else {
        page.note = if t.runner == Runner::Steam {
            "由 Steam 管理安装位置"
        } else {
            "原位置保留，分类只影响游戏库显示"
        }
        .into();
    }
    page.push(readonly("type", "游戏分类", category_name(&t.category)));
    if let Some(game) = &t.existing {
        if !game.root.as_os_str().is_empty() {
            page.path("current", "当前位置", &game.root);
        }
    } else if !editable {
        if let Some(source) = &t.source {
            page.path("current", "原地登记", source);
        }
    }
    if editable {
        match pages::destination(t) {
            Ok(path) => {
                let target = t.root.join(path);
                if t.existing.as_ref().is_none_or(|g| g.root != target) {
                    page.path("target", "新位置", &target);
                    if t.existing.is_some() {
                        page.push(action("revert-location", "撤销分类和目录修改"));
                    }
                }
            }
            Err(_) => page.error = "请输入单个有效目录名，不能包含路径或保留字符".into(),
        }
    }
    if let Some(entry) = t
        .entry
        .as_ref()
        .or_else(|| t.existing.as_ref().map(|g| &g.entry))
        .filter(|p| !p.as_os_str().is_empty())
    {
        page.path("entry-path-info", "启动入口", entry);
    }
    if t.existing.is_none()
        && (!t.editing_during_prepare() || !t.copied.is_empty())
        && !t.needs_entry()
    {
        page.push(
            action(
                "choose-entry",
                if t.entry.is_some() {
                    "重新选择启动入口"
                } else {
                    "选择启动入口"
                },
            )
            .off(t.pending_meta.is_some()),
        );
    }
}

fn art_slots(a: &wdeck_protocol::Artwork) -> [(&'static str, &'static str, &str); 4] {
    [
        ("cover", "卡片图片", &a.cover),
        ("hero", "背景图片", &a.hero),
        ("logo", "标题图", &a.logo),
        ("icon", "启动图标", &a.icon),
    ]
}

fn gallery(page: &mut Page, t: &Task, busy: bool) {
    let a = &t.art;
    if steam_art_query(t).is_some() || t.editor.supplemental.is_some() {
        steam_art_button(page, t, busy);
    }
    for (key, label, path) in art_slots(a) {
        let mut buttons =
            vec![action(&format!("local-{key}"), &format!("选择本地{label}")).off(busy)];
        if !path.is_empty() {
            buttons.insert(0, Field::new(format!("show-{key}"), label).image(path));
            buttons.push(action(&format!("clear-chosen-{key}"), "移除"));
        } else {
            buttons.insert(
                0,
                readonly(
                    &format!("empty-{key}"),
                    label,
                    if key == "hero" {
                        "自动配色"
                    } else {
                        "未选择"
                    },
                ),
            );
        }
        if key == "icon" && t.can_inspect_pe() {
            buttons.insert(2, action("inspect-pe", "从 EXE 选择").off(busy));
        }
        page.row(buttons);
    }
    if t.can_inspect_pe() && t.pe.is_some() {
        pages::rows(
            page,
            t.icon_choices().into_iter().enumerate().map(|(i, (g, f))| {
                action(
                    &format!("pe-icon-{i}"),
                    &format!("{} × {}", f.width, f.height),
                )
                .note(if f.id == g.preferred_frame {
                    format!("{} · 推荐", g.id)
                } else {
                    g.id.clone()
                })
                .off(busy)
            }),
            3,
            Some("EXE 图标"),
        );
    }
    if t.editor.art_undo.is_some() {
        page.push(action("undo-art", "撤销上次图片修改"));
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
    let pics = pictures(t);
    for w in gallery_sources(t) {
        let p = w.provider();
        let current = *t.editor.gallery_page.get(p.key()).unwrap_or(&0);
        let list = catalogue_artwork(t, w);
        let count = list.portrait.len() + list.landscape.len() + list.logos.len();
        if count == 0 {
            continue;
        }
        pages::rows(
            page,
            pics.iter()
                .enumerate()
                .filter(|(_, pic)| pic.provider == p)
                .map(|(i, pic)| {
                    let image = &pic.image;
                    let key = format!("picture-{i}");
                    let label = if image.kind == wdeck_metadata::ImageKind::Logo {
                        "标题图".to_owned()
                    } else if image.width == 0 || image.height == 0 {
                        "封面".to_owned()
                    } else {
                        format!("{} × {}", image.width, image.height)
                    };
                    if let Some(path) = t.editor.images.get(&pic.key) {
                        let badge = (image.visibility() == Visibility::Unknown)
                            .then_some("未评级")
                            .into_iter()
                            .chain(
                                art_slots(a)
                                    .into_iter()
                                    .filter_map(|(_, label, used)| (used == path).then_some(label)),
                            )
                            .collect::<Vec<_>>()
                            .join(" · ");
                        Field::new(key, label).image(path).note(badge)
                    } else {
                        let note = match image.visibility() {
                            _ if t.editor.failed.contains(&pic.key) => "重试",
                            Visibility::Visible => "预览",
                            Visibility::Unknown => "未评级 · 预览",
                            Visibility::Sensitive => "敏感内容",
                            Visibility::Spoiler => "剧透",
                        };
                        action(&key, &label).note(note).off(busy)
                    }
                }),
            3,
            Some(p.label()),
        );
        if count > IMAGE_PAGE_SIZE {
            page.row([
                action(&format!("prev-{}", p.key()), "上一页图片").off(current == 0 || busy),
                action(&format!("next-{}", p.key()), "下一页图片")
                    .off((current + 1) * IMAGE_PAGE_SIZE >= count || busy),
            ]);
        }
    }
    page.push(action("preview-all", "外观预览").footer(Nav::X, Emphasis::Normal));
}
fn render_overlay(page: &mut Page, t: &Task, busy: bool) -> bool {
    let editor = &t.editor;
    if t.reveal.is_some() || t.preview.is_some() || editor.overlay != Overlay::None {
        page.id.push_str(&format!(
            "/{:?}-{}-{}",
            editor.overlay,
            t.reveal.is_some(),
            t.preview.is_some()
        ));
    } else {
        return false;
    }
    page.style = Style::Menu;
    if let Some((_, image)) = &t.reveal {
        page.style = Style::Confirm;
        page.title = match image.visibility() {
            Visibility::Sensitive => "显示可能含敏感内容的图片？",
            Visibility::Spoiler => "显示可能剧透的图片？",
            _ => "显示未经分级的图片？",
        }
        .into();
        page.note = format!("{} × {} · 仅获取这一张", image.width, image.height);
        page.push(action("reveal-cancel", "保持隐藏").cancel());
        page.push(
            action("reveal-preview", "预览图片")
                .confirm(Emphasis::Warning)
                .off(busy),
        );
        page.cursor = "reveal-cancel".into();
        return true;
    }
    if let Some((slot, path)) = &t.preview {
        page.style = Style::Wizard;
        page.art = path.clone();
        page.title = "选择图片用途".into();
        let mut count = 0;
        for (key, label, used) in art_slots(&t.art) {
            if used == path {
                count += 1;
                page.push(
                    action(&format!("unset-{key}"), &format!("取消用作{label}")).note("已选中"),
                );
            } else {
                let action_key = format!("as-{key}");
                if slot_key(*slot) == key {
                    page.cursor = action_key.clone();
                }
                page.push(action(&action_key, &format!("选为{label}")));
            }
        }
        if count > 1 {
            page.push(action("unset-all", "取消这张图的所有用途"));
        }
    } else {
        match &editor.overlay {
            Overlay::Field(k) => {
                page.style = Style::Wizard;
                page.title = field_name(k).into();
                let mut edit = Field::new(
                    k,
                    if k == "aliases" {
                        "添加别名"
                    } else {
                        "手动填写"
                    },
                )
                .edit(if k == "released" { 10 } else { 240 })
                .keep_edit();
                if k != "aliases" {
                    edit = edit.value(chosen(t, k))
                }
                if k == "released" {
                    edit = edit.note("YYYY-MM 或 YYYY-MM-DD")
                }
                page.push(edit.section("手动"));
                if k == "maker" {
                    page.push(action("known-makers", "选择已有制作组"));
                    if !t.maker.is_empty() && t.details.makers.len() < 12 {
                        page.push(
                            action(
                                "add-maker",
                                if editor.append {
                                    "正在添加其他制作组"
                                } else {
                                    "添加其他制作组"
                                },
                            )
                            .off(editor.append),
                        );
                    }
                    if editor.append && !field_picks(t, "maker").is_empty() {
                        page.push(metadata_field(t, "maker"));
                    }
                    for (i, m) in t.details.makers.iter().enumerate() {
                        page.push(action(
                            &format!("drop-maker-{i}"),
                            &format!("移除 {}", m.name),
                        ));
                    }
                }
                if k == "aliases" {
                    for (i, a) in t.details.aliases.iter().enumerate() {
                        page.push(action(&format!("drop-alias-{i}"), &format!("移除 {a}")));
                    }
                }
                if k != "name" {
                    page.push(action("clear-field", "清空此项"))
                }
                if let Some(pe) = &t.pe {
                    let v = if k == "maker" {
                        pe.evidence.company_name.as_ref()
                    } else if k == "name" {
                        pe.evidence.product_name.as_ref()
                    } else {
                        None
                    };
                    if let Some(v) = v {
                        page.push(action("adopt-pe", v).section("EXE"));
                    }
                }
            }
            Overlay::Maker | Overlay::Library => {
                page.style = Style::Wizard;
                page.title = if let Some((m, _)) = &editor.proposed {
                    format!("与「{}」相似的制作组", m.name)
                } else {
                    "选择已有制作组".into()
                };
                if editor.proposed.is_none() {
                    page.push(
                        Field::new("maker-query", "搜索制作组")
                            .edit(120)
                            .keep_edit()
                            .value(&editor.catalog_query),
                    );
                }
                for (i, m) in editor.known.iter().enumerate() {
                    page.push(action(&format!("known-{i}"), &m.name).note(m.aliases.join(" / ")));
                }
                if editor.proposed.is_some() {
                    page.push(action("new-maker", "仍然创建新制作组"));
                } else if editor.known.is_empty() {
                    page.note = "没有匹配的制作组".into();
                }
            }
            Overlay::ChooseMaker => {
                let m = &editor.known[editor.selected];
                page.title = m.name.clone();
                page.push(action("use-existing", "使用已有制作组"));
                page.push(action("use-alias", "使用已有制作组并添加别名"));
                page.push(action("new-maker", "创建新制作组"));
                page.push(action("back", "取消"));
                return true;
            }
            Overlay::Exit => {
                page.title = "退出游戏编辑？".into();
                page.push(action("back", "继续编辑"));
                page.push(action("park", "保留草稿并返回").note("仅限本次会话"));
                page.push(action("discard", "丢弃草稿"));
                return true;
            }
            Overlay::Discard => {
                page.style = Style::Confirm;
                page.title = "丢弃本次修改？".into();
                page.note = if t.existing.is_some() {
                    "已保存的游戏和文件保持不变"
                } else {
                    "同时取消本次导入并清理本任务的暂存"
                }
                .into();
                page.push(action("back", "返回").cancel());
                page.push(action("close", "确认丢弃").confirm(Emphasis::Warning));
                return true;
            }
            Overlay::Entry => {
                page.style = Style::Wizard;
                page.title = "启动入口".into();
                pages::entry_fields(page, t);
                page.push(pages::entry_next(t));
            }
            Overlay::Preview => {
                page.title = "外观预览".into();
                page.style = Style::Wizard;
                page.art = t.art.hero.clone();
                if t.art.hero.is_empty() {
                    page.note = "背景将使用自动配色".into();
                }
                for (k, v, label) in [
                    ("card", &t.art.cover, "卡片"),
                    ("logo", &t.art.logo, "标题图"),
                    ("icon", &t.art.icon, "启动图标"),
                ] {
                    if !v.is_empty() {
                        page.push(Field::new(k, label).image(v).off(true));
                    }
                }
            }
            _ => {}
        }
    }
    page.push(action("back", "返回").cancel());
    true
}

pub(crate) fn review(page: &mut Page, t: &Task) {
    page.title = "核对游戏信息".into();
    page.steps.clear();
    page.step = 0;
    let old = t.existing.as_ref();
    for (k, label, previous, next) in [
        (
            "title-change",
            "原名称",
            old.map(|o| o.name.as_str()),
            t.name.as_str(),
        ),
        (
            "category",
            "游戏分类",
            old.map(|o| o.category.as_str()),
            &t.category,
        ),
        (
            "maker",
            "制作组",
            old.map(|o| o.developer.as_str()),
            &t.maker,
        ),
        (
            "date",
            "发行日期",
            old.map(|o| o.details.released.as_str()),
            &t.details.released,
        ),
    ] {
        if k == "title-change" && previous.is_none_or(|p| p == next) {
            continue;
        }
        let shown = if let Some(p) = previous.filter(|p| *p != next) {
            format!("{} → {}", display(p), display(next))
        } else {
            display(next).into()
        };
        page.push(readonly(k, label, &shown));
    }
    if old.map(|o| &o.details.aliases) != Some(&t.details.aliases)
        && (!t.details.aliases.is_empty() || old.is_some())
    {
        page.push(readonly(
            "alias-list",
            "游戏别名",
            display(&t.details.aliases.join(" / ")),
        ));
    }
    if t.details.makers.len() > 1 || old.is_some_and(|o| o.details.makers.len() > 1) {
        page.push(readonly(
            "makers",
            "全部制作组",
            display(
                &t.details
                    .makers
                    .iter()
                    .map(|m| m.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" / "),
            ),
        ));
    }
    for p in Provider::CATALOGUES {
        let id = |d: &wdeck_protocol::GameDetails| {
            d.sources
                .get(p.key())
                .map(|s| {
                    format!(
                        "{} {}",
                        s,
                        d.releases.get(p.key()).cloned().unwrap_or_default()
                    )
                })
                .unwrap_or_default()
        };
        let prev = old.map(|o| id(&o.details)).unwrap_or_default();
        let next = id(&t.details);
        if prev != next {
            page.push(readonly(
                &format!("source-{}", p.key()),
                p.label(),
                &format!("{} → {}", display(&prev), display(&next)),
            ));
        }
    }
    for (i, m) in t.details.makers.iter().enumerate() {
        let previous = old.and_then(|o| o.details.makers.get(i));
        if previous == Some(m) {
            continue;
        }
        let mut summary = Vec::new();
        if !m.id.is_empty()
            && previous.is_some_and(|before| before.id != m.id && before.name == m.name)
        {
            summary.push(format!(
                "更换同名制作组 · {}",
                m.id.chars().take(8).collect::<String>()
            ));
        }
        for alias in &m.aliases {
            if previous.is_none_or(|old| !old.aliases.contains(alias)) {
                summary.push(format!("别名 {alias}"));
            }
        }
        for (source, id) in &m.sources {
            if previous.is_none_or(|old| old.sources.get(source) != Some(id)) {
                summary.push(format!("{source} · {id}"));
            }
        }
        if !summary.is_empty() {
            page.push(readonly(
                &format!("maker-details-{i}"),
                &format!("制作组名录 · {}", m.name),
                &summary.join(" / "),
            ));
        }
    }
    let empty = wdeck_protocol::Artwork::default();
    let a = old.map(|o| &o.art).unwrap_or(&empty);
    for (k, label, prev, next) in [
        ("cover", "卡片", &a.cover, &t.art.cover),
        ("hero", "背景", &a.hero, &t.art.hero),
        ("logo", "标题图", &a.logo, &t.art.logo),
        ("icon", "图标", &a.icon, &t.art.icon),
    ] {
        if prev == next {
            continue;
        }
        let item = |suffix: &str, v: &str| {
            let key = format!("{k}-{suffix}");
            if v.is_empty() {
                readonly(
                    &key,
                    label,
                    if k == "hero" {
                        "自动配色"
                    } else {
                        "未选择"
                    },
                )
            } else {
                Field::new(key, format!("{label} · {suffix}"))
                    .image(v)
                    .off(true)
            }
        };
        page.row([item("原图", prev), item("新图", next)]);
    }
    if let Ok(Some(target)) = t.managed_target() {
        page.path("old", "原位置", &old.unwrap().root);
        page.path("target", "移动至", &target);
    } else if old.is_none() && t.mode != ImportMode::Reference {
        if let Ok(path) = pages::destination(t) {
            page.path("target", "安装位置", &t.root.join(path));
        }
    }
}

fn split_id(s: &str, prefix: &str) -> Option<Provider> {
    Provider::from_key(s.strip_prefix(prefix)?)
}
fn art_slot(s: &str) -> Option<Slot> {
    match s {
        "cover" => Some(Slot::Cover),
        "hero" => Some(Slot::Hero),
        "logo" => Some(Slot::Logo),
        "icon" => Some(Slot::Icon),
        _ => None,
    }
}
impl Workflow {
    pub(crate) fn editor_back(&mut self, db: &Connection, key: &str) -> Result<Vec<Outcome>> {
        let t = self.task(key)?;
        if let Some(req) = &mut t.pending_meta {
            req.open_preview = false;
        }
        if t.reveal.take().is_some() {
            t.editor.loading = None;
            return self.changed(db, key);
        }
        if t.preview.take().is_none() {
            t.editor.overlay = match &t.editor.overlay {
                Overlay::None => Overlay::Exit,
                Overlay::Maker | Overlay::Library => {
                    t.editor.proposed = None;
                    Overlay::Field("maker".into())
                }
                Overlay::ChooseMaker => Overlay::Maker,
                Overlay::Discard => Overlay::Exit,
                _ => {
                    t.editor.append = false;
                    Overlay::None
                }
            };
        }
        self.changed(db, key)
    }
    pub(crate) fn editor_action(
        &mut self,
        db: &Connection,
        key: &str,
        field: &str,
        value: &str,
    ) -> Result<Option<Vec<Outcome>>> {
        let t = self.task(key)?;
        t.message.clear();
        match field {
            "library-assets" => {
                let query = steam_art_query(t).ok_or_else(|| anyhow!("invalid Steam AppID"))?;
                t.editor.detail = Some(query.text().to_owned());
                return self.metadata(key, Action::Lookup(query, 1)).map(Some);
            }
            "remove-library-assets" => {
                t.editor.supplemental = None;
                t.editor.gallery_page.remove(Provider::SteamCmd.key());
            }
            "tab-prev" | "tab-next" => {
                t.switch((t.editor.tab + if field == "tab-prev" { 3 } else { 1 }) % 4)
            }
            "park" => {
                t.editor.gallery_paused = true;
                t.editor.overlay = Overlay::None;
                t.bump();
                return Ok(Some(vec![Outcome::Dismiss(key.into())]));
            }
            "discard" => t.editor.overlay = Overlay::Discard,
            "preview-all" => t.editor.overlay = Overlay::Preview,
            "choose-entry" => t.editor.overlay = Overlay::Entry,
            "entry-next" if t.editor.overlay == Overlay::Entry => t.editor.overlay = Overlay::None,
            "revert-location" => {
                if let Some(g) = &t.existing {
                    t.category = g.category.clone();
                    t.destination_name = g
                        .root
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                }
            }
            "category" => t.category = GAME_CATEGORIES[value.parse::<usize>()?].0.into(),
            "use-title" => {
                t.destination_name = storage::game_folder(&t.name)?;
                t.editor.numbered_from = None;
            }
            "undo-fields" => {
                if let Some((name, maker, mut details, auto)) = t.editor.undo.take() {
                    t.editor.auto_title = auto;
                    restore_art_origins(&mut details.provenance, &t.details.provenance);
                    t.name = name;
                    t.maker = maker;
                    t.details = details;
                }
            }
            "fill" => {
                t.remember_fields();
                for k in ["name", "released", "maker"] {
                    if !(chosen(t, k).is_empty() || k == "name" && t.editor.auto_title)
                        || t.details.provenance.contains_key(k)
                    {
                        continue;
                    }
                    let group = provider_works(t).position(|w| {
                        let c = choices(w, k);
                        !c.is_empty() && (k != "maker" || c.len() == 1)
                    });
                    if let Some(g) = group {
                        t.adopt_candidate(db, k, g, 0)?;
                    }
                }
            }
            "known-makers" | "maker-query" => {
                t.editor.catalog_query = value.into();
                t.editor.known = makers::search(db, value)?.into_iter().take(48).collect();
                t.editor.overlay = Overlay::Library;
            }
            "add-maker" => t.editor.append = true,
            "new-maker" | "use-existing" | "use-alias" => {
                if let Some((mut proposed, source)) = t.editor.proposed.take() {
                    let maker = if field == "new-maker" {
                        proposed.id = Uuid::new_v4().to_string();
                        proposed
                    } else {
                        let mut old = t.editor.known[t.editor.selected].clone();
                        if field == "use-alias" {
                            old.add_alias(&proposed.name);
                            for a in proposed.aliases {
                                old.add_alias(&a);
                            }
                            for (p, id) in proposed.sources {
                                old.sources.entry(p).or_insert(id);
                            }
                        }
                        old
                    };
                    t.adopt_maker(maker, source);
                }
            }
            "name" | "released" | "maker" | "aliases" | "clear-field" | "adopt-pe" => {
                let Overlay::Field(k) = t.editor.overlay.clone() else {
                    return Ok(None);
                };
                let (v, origin) = if field == "adopt-pe" {
                    let pe = &t.pe.as_ref().unwrap().evidence;
                    (
                        if k == "name" {
                            pe.product_name.clone()
                        } else {
                            pe.company_name.clone()
                        }
                        .unwrap_or_default(),
                        "EXE",
                    )
                } else {
                    (value.trim().to_owned(), "手动")
                };
                t.remember_fields();
                match k.as_str() {
                    "maker" => {
                        t.propose(
                            db,
                            Maker {
                                name: v,
                                ..Default::default()
                            },
                            origin.into(),
                        )?;
                        return self.changed(db, key).map(Some);
                    }
                    "name" if v.is_empty() => {
                        t.message = "游戏名称不能为空".into();
                        return self.changed(db, key).map(Some);
                    }
                    "name" => {
                        t.name = v;
                        t.editor.auto_title = false
                    }
                    "released" if !valid_date(&v) || v.len() == 4 => {
                        t.message = "请填写有效年月，可选填日期，例如 2024-02-29".into();
                        return self.changed(db, key).map(Some);
                    }
                    "released" => t.details.released = v,
                    "aliases" if field == "clear-field" => t.details.aliases.clear(),
                    "aliases"
                        if !v.is_empty()
                            && t.details.aliases.len() < 32
                            && !t.details.aliases.contains(&v) =>
                    {
                        t.details.aliases.push(v)
                    }
                    _ => {}
                }
                t.details.provenance.insert(k, origin.into());
                t.editor.overlay = Overlay::None;
            }
            "unset-all" => {
                let (_, path) = t.preview.take().unwrap();
                t.remember_art();
                for key in ART_KEYS {
                    let slot = art_slot(key).unwrap();
                    if *t.art_mut(slot) == path {
                        t.write_art(slot, String::new(), "手动".into());
                    }
                }
            }
            "undo-art" => {
                if let Some(previous) = t.editor.art_undo.take() {
                    t.art = previous.art;
                    restore_art_origins(&mut t.details.provenance, &previous.origins);
                }
            }
            _ => {
                if let Some(index) = index_of(field, "step-") {
                    t.switch(index);
                } else if let Some(k) = field.strip_prefix("field-") {
                    let pick = if value.is_empty() {
                        FieldPick::Edit
                    } else {
                        let Some(index) = value.parse::<usize>()?.checked_sub(1) else {
                            return Ok(Some(vec![]));
                        };
                        field_picks(t, k)
                            .into_iter()
                            .nth(index)
                            .ok_or_else(|| anyhow!("candidate expired"))?
                            .1
                    };
                    match pick {
                        FieldPick::Edit => t.editor.overlay = Overlay::Field(k.into()),
                        FieldPick::Candidate(group, index) => {
                            t.remember_fields();
                            t.adopt_candidate(db, k, group, index)?;
                        }
                    }
                } else if let Some(i) = index_of(field, "known-") {
                    if t.editor.proposed.is_some() {
                        t.editor.selected = i;
                        t.editor.overlay = Overlay::ChooseMaker
                    } else {
                        t.remember_fields();
                        t.adopt_maker(t.editor.known[i].clone(), "本地".into());
                    }
                } else if let Some(i) = index_of(field, "drop-maker-") {
                    t.remember_fields();
                    t.details.makers.remove(i);
                    t.maker = t
                        .details
                        .makers
                        .first()
                        .map_or_else(String::new, |m| m.name.clone());
                    t.details.provenance.insert("maker".into(), "手动".into());
                } else if let Some(i) = index_of(field, "drop-alias-") {
                    t.remember_fields();
                    t.details.aliases.remove(i);
                    t.details.provenance.insert("aliases".into(), "手动".into());
                } else if let Some(p) = split_id(field, "search-") {
                    t.clear_lookup();
                    t.editor.provider = Some(p);
                    t.editor.detail = None;
                    return self.lookup(db, key, None).map(Some);
                } else if let Some(p) = split_id(field, "reload-") {
                    let id = t
                        .details
                        .releases
                        .get(p.key())
                        .or_else(|| t.details.sources.get(p.key()))
                        .unwrap()
                        .clone();
                    let q = ApprovedQuery::for_provider(p, &id)?;
                    t.editor.detail = t.details.sources.get(p.key()).cloned();
                    t.editor.provider = Some(p);
                    t.clear_lookup();
                    return self.metadata(key, Action::Lookup(q, 1)).map(Some);
                } else if let Some(p) = split_id(field, "unlink-") {
                    t.remember_fields();
                    t.details.sources.remove(p.key());
                    t.details.releases.remove(p.key());
                } else if let Some(p) = split_id(field, "bind-") {
                    let w = provider_works(t)
                        .find(|w| w.provider() == p)
                        .unwrap()
                        .clone();
                    t.remember_fields();
                    if t.details.sources.get(p.key()) != Some(&w.id) {
                        t.details.releases.remove(p.key());
                    }
                    t.details.sources.insert(p.key().into(), w.id);
                    if let Some(r) = w.selected_release {
                        t.details.releases.insert(p.key().into(), r.id);
                    }
                } else if let Some(p) = split_id(field, "remove-") {
                    if p == Provider::Vndb {
                        t.work = None;
                        t.release = None;
                        t.editor.vndb_artwork = None;
                        t.clear_release_results();
                    }
                    t.editor.other.retain(|w| w.provider() != p);
                    if t.editor.provider == Some(p) {
                        t.clear_lookup();
                    }
                } else if let Some(i) = index_of(field, "work-") {
                    let w = t.works[i].clone();
                    if w.needs_details() {
                        let q = ApprovedQuery::for_provider(w.provider(), &w.id)?;
                        t.editor.detail = Some(w.id);
                        return self.metadata(key, Action::Lookup(q, 1)).map(Some);
                    }
                    t.match_work(w)
                } else if let Some(i) = index_of(field, "release-") {
                    let r = t.releases[i].clone();
                    if let Some(w) = t.work.as_mut().filter(|w| r.contains_work(&w.id)) {
                        w.selected_release = Some(r.clone());
                        t.release = Some(r);
                        t.editor.vndb_artwork =
                            Some(Arc::new(w.artwork_with_releases(&t.releases)));
                        t.editor.gallery_page.remove("vndb");
                    }
                } else if let Some(slot) = field.strip_prefix("as-").and_then(art_slot) {
                    let (_, path) = t.preview.take().unwrap();
                    t.remember_art();
                    t.write_art(slot, path, t.editor.selected_origin.clone());
                } else if let Some(slot) = field.strip_prefix("show-").and_then(art_slot) {
                    t.editor.selected_origin = t
                        .details
                        .provenance
                        .get(slot_key(slot))
                        .cloned()
                        .unwrap_or_else(|| "本地".into());
                    t.preview = Some((slot, t.art_mut(slot).clone()));
                } else if let Some(slot) = field
                    .strip_prefix("clear-chosen-")
                    .or_else(|| field.strip_prefix("unset-"))
                    .and_then(art_slot)
                {
                    t.preview = None;
                    t.remember_art();
                    t.write_art(slot, String::new(), "手动".into())
                } else if let Some(p) =
                    split_id(field, "next-").or_else(|| split_id(field, "prev-"))
                {
                    let n = t.editor.gallery_page.entry(p.key().into()).or_default();
                    if field.starts_with("next-") {
                        *n += 1
                    } else {
                        *n = n.saturating_sub(1)
                    }
                } else if let Some(i) = index_of(field, "picture-") {
                    let pic = pictures(t).swap_remove(i);
                    let slot = if pic.image.kind == wdeck_metadata::ImageKind::Logo {
                        Slot::Logo
                    } else {
                        Slot::Cover
                    };
                    t.editor.selected_origin = pic.label;
                    if let Some(path) = t.editor.images.get(&pic.key) {
                        t.preview = Some((slot, path.clone()))
                    } else {
                        t.editor.loading = Some((pic.key, false));
                        if pic.image.visibility().requires_consent() {
                            t.reveal = Some((slot, pic.image))
                        } else {
                            let path = t.cache_path()?;
                            return self
                                .metadata(key, Action::Vndb(slot, pic.image, false, path))
                                .map(Some);
                        }
                    }
                } else {
                    return Ok(None);
                }
            }
        }
        self.changed(db, key)?;
        self.load_gallery(key)?;
        Ok(Some(vec![]))
    }
    /// Resume queued previews only when the saved draft actually regains focus.
    pub fn resume_gallery(&mut self, key: &str) -> Result<()> {
        if let Some(t) = self.tasks.get_mut(key).filter(|t| t.editor.gallery_paused) {
            t.editor.gallery_paused = false;
            self.load_gallery(key)?;
        }
        Ok(())
    }
    pub(crate) fn load_gallery(&mut self, key: &str) -> Result<()> {
        if self.metadata_workers.contains_key(key)
            || self.metadata_workers.len() >= MAX_METADATA_WORKERS
        {
            return Ok(());
        }
        let t = self.task(key)?;
        if !t.in_gallery()
            || t.editor.gallery_paused
            || t.editor.overlay != Overlay::None
            || t.preview.is_some()
            || t.reveal.is_some()
            || t.editor.images.len() >= 32
        {
            return Ok(());
        }
        let pics = pictures(t);
        if let Some(pic) = pics.into_iter().find(|pic| {
            !pic.image.visibility().requires_consent()
                && !t.editor.images.contains_key(&pic.key)
                && !t.editor.failed.contains(&pic.key)
        }) {
            let path = t.cache_path()?;
            t.editor.loading = Some((pic.key, true));
            self.metadata(key, Action::Vndb(Slot::Cover, pic.image, false, path))?;
        }
        Ok(())
    }

    // Freeze before copying the four selected resources. The event loop remains
    // responsive. Only the matching completion may resume the confirmed action.
    pub(crate) fn apply_editor<F>(
        &mut self,
        db: &Connection,
        key: &str,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let task = &self.tasks[key];
        if task.editor.frozen {
            return Ok(vec![]);
        }
        if !self.check_makers(db, key)? {
            return Ok(vec![Outcome::Inform(
                "制作组关联已变化或正在保存，请重新核对",
            )]);
        }
        if task.step != Step::MoveConfirm && task.managed_target()?.is_some() {
            return self.confirm(db, key, register);
        }
        let original = |s: &String| task.editor.originals.get(s).unwrap_or(s).clone();
        let selected = [
            original(&task.art.cover),
            original(&task.art.hero),
            original(&task.art.logo),
            task.art.icon.clone(),
        ];
        if let Some(cache) = task
            .editor
            .cache
            .clone()
            .filter(|c| selected.iter().any(|s| Path::new(s).starts_with(c.path())))
        {
            let send = self.send.clone();
            let dst = self.art_dir.clone();
            self.token += 1;
            let token = self.token;
            let k = key.to_owned();
            std::thread::Builder::new()
                .name("selected-art".into())
                .spawn(move || {
                    let result = cache.publish(&dst, &selected);
                    let _ = send.send(WorkerEvent {
                        key: k,
                        completion: Completion::Metadata(token, result.map(Metadata::Committed)),
                    });
                })?;
            self.metadata_workers.insert(key.into(), token);
            let t = self.task(key)?;
            if t.new_import() {
                t.clear_issue();
            }
            t.editor.frozen = true;
            t.bump();
            return Ok(Vec::new());
        }
        self.finish_apply(db, key, register)
    }
    pub(crate) fn finish_apply<F>(
        &mut self,
        db: &Connection,
        key: &str,
        register: F,
    ) -> Result<Vec<Outcome>>
    where
        F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
    {
        let result = self.confirm(db, key, register);
        if let Some(t) = self.tasks.get_mut(key) {
            t.editor.frozen = false;
            if t.step == Step::Done {
                t.finish_editor()
            }
        }
        result
    }
}
