//! Shared library editor. Only the resulting installation is a durable record.
//! Views are projections of a draft, never separate owners of the field values.
use super::*;
pub(super) mod art;
mod search;
use art::{gallery, preview};
mod fields;
use crate::local_worker::DraftCache;
use fields::basic;
use search::{sources, Results};
use std::borrow::Cow;
use wdeck_metadata::{ArtworkList, ImageCandidate, Provider, WorkCandidate};
use wdeck_protocol::{
    category_name, match_makers, Emphasis, Field, Maker, Nav, Style, GAME_CATEGORIES,
};

pub(crate) fn default_category() -> String {
    "OTHER".into()
}

const TABS: [&str; 4] = ["资料搜索", "文字资料", "图片素材", "入库预览"];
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
#[derive(Clone)]
pub(super) enum TextUndo {
    Edit(String, String, Box<wdeck_protocol::GameDetails>, bool),
    // Only fields with no prior provenance are eligible. The old title may
    // be derived from the filename. All other eligible values were empty.
    Fill {
        source: String,
        fields: Vec<(&'static str, String)>,
        title: String,
        auto: bool,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Editor {
    pub tab: usize,
    pub entry_offset: usize,
    pub dimensions: BTreeMap<String, (u32, u32)>,
    pub local_images: Vec<(String, String)>,
    // Remember the actual user input across retries, including literal "(2024)".
    pub numbered_from: Option<String>,
    pub suggested_folder: Option<String>,
    pub vndb_artwork: Option<Arc<ArtworkList>>,
    pub overlay: Overlay,
    pub provider: Option<Provider>,
    pub searches: BTreeMap<Provider, Results>,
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
    pub(super) undo: Option<TextUndo>,
    pub art_undo: Option<ArtworkUndo>,
    pub auto_title: bool,
    pub frozen: bool,
    // NUP evidence can arrive before the rest of the payload. The review
    // dialog is transient while the durable file phase stays Preparing.
    pub platform_review: bool,
}
#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub(crate) enum Overlay {
    #[default]
    None,
    Entry,
    Field(String),
    Work(Provider),
    Fill(Provider),
    Maker,
    Library,
    ChooseMaker,
    Exit,
    Discard,
}
fn action(key: &str, title: &str) -> Field {
    Field::new(key, title).action()
}
fn readonly(key: &str, title: &str, value: &str) -> Field {
    Field::new(key, title).value(value).readonly()
}
fn display(s: &str) -> &str {
    if s.is_empty() {
        "—"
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
// Keep the original precision for both manually entered and sourced dates.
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

impl Editor {
    pub(super) fn step(&self) -> Step {
        if self.tab == 2 {
            Step::Artwork
        } else {
            Step::Metadata
        }
    }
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
        let step = self.editor.step();
        if step == Step::Artwork {
            self.icons.notice = 0;
        }
        if !self.editing_during_prepare() {
            self.step = step;
        }
        self.editor.overlay = Overlay::None;
        self.message.clear();
    }
    pub(crate) fn finish_editor(&mut self) {
        self.copied.clear();
        self.icons.retire();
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
        // A manual change following a bulk fill must survive undoing that fill.
        if matches!(self.editor.undo, Some(TextUndo::Fill { .. })) {
            return;
        }
        self.editor.undo = Some(TextUndo::Edit(
            self.name.clone(),
            self.maker.clone(),
            Box::new(self.details.clone()),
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
                "已获取库素材，请在图片素材中选择".into()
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
            "候选已更新，在文字资料和图片素材中选择要采用的内容".into()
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
    t.new_import()
        && t.runner.platform().is_some()
        && (t.probe != entry::Probe::Ready || t.native_id.is_none())
        || !valid_date(&t.details.released)
        || t.managed_target().is_err()
        || t.pending_meta.as_ref().is_some_and(|request| {
            !t.new_import() || request.open_preview && request.artwork.is_some()
        })
        || t.editor.proposed.is_some()
        || t.existing.is_none() && pages::destination(t).is_err()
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
    page.metadata_editor = true;
    if !t.editor.frozen {
        page.exe_feedback = t.exe_feedback().map(Box::new);
    }
    let direct =
        t.new_import() && t.runner.platform().is_none() && t.mode != Some(ImportMode::Move);
    page.primary = if t.needs_entry() {
        "choose-entry"
    } else if direct {
        "confirm"
    } else {
        "art-next"
    }
    .into();
    match tab {
        0 => sources(&mut page, t, busy),
        1 => basic(&mut page, t),
        2 => gallery(&mut page, t, busy),
        _ => preview(&mut page, t),
    }
    page.tab_bar(&TABS, tab);
    page.push(action("back", "返回").cancel());
    let next = if t.needs_entry() {
        action("choose-entry", "选择启动入口")
            .child()
            .off(t.pending_meta.is_some())
    } else if direct {
        action("confirm", "确认导入").off(
            t.name.trim().is_empty()
                || t.entry.is_none()
                || t.prepared.is_none()
                || t.step == Step::Creating
                || blocked(t),
        )
    } else {
        action(
            "art-next",
            if t.new_import() {
                "核对入库"
            } else {
                "核对修改"
            },
        )
        .off(t.step == Step::Creating || t.name.trim().is_empty() || blocked(t))
    };
    page.push(next.footer(Nav::Y, Emphasis::Primary));
    page
}

fn art_slots(a: &wdeck_protocol::Artwork) -> [(&'static str, &'static str, &str); 4] {
    [
        ("cover", "卡片图片", &a.cover),
        ("hero", "背景图片", &a.hero),
        ("logo", "标题图", &a.logo),
        ("icon", "启动图标", &a.icon),
    ]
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
            Overlay::Work(p) | Overlay::Fill(p) => {
                search::work_menu(page, t, *p, busy);
            }
            Overlay::Field(k) => fields::menu(page, t, k),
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
    if t.new_import() {
        page.title = "核对入库".into();
        if let Ok(path) = pages::destination(t) {
            page.path("target", "安装位置", &t.root.join(path));
        }
        if let Some(id) = t.native_id {
            page.push(readonly("native-id", "本体 ID", &format!("{id:016X}")));
        }
        return;
    }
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
        if k == "title-change" && previous.is_none_or(|p| p == next)
            || next.is_empty() && previous.is_none_or(str::is_empty)
        {
            continue;
        }
        let shown = if let Some(p) = previous.filter(|p| *p != next) {
            format!("{} → {}", display(p), display(next))
        } else {
            display(next).into()
        };
        page.push(readonly(k, label, &shown));
    }
    if old.map_or(&[][..], |o| o.details.aliases.as_slice()) != t.details.aliases.as_slice() {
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
        let image = |suffix: &str, path: &str| {
            Field::new(format!("{k}-{suffix}"), format!("{label} · {suffix}"))
                .image(path)
                .off(true)
        };
        let next = if next.is_empty() {
            readonly(&format!("{k}-新图"), label, "移除")
        } else {
            image("新图", next)
        };
        if prev.is_empty() {
            page.push(next);
        } else {
            page.row([image("原图", prev), next]);
        }
    }
    if let Ok(Some(target)) = t.managed_target() {
        page.path("old", "原位置", &old.unwrap().root);
        page.path("target", "移动至", &target);
    } else if old.is_none() {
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
                Overlay::None if t.new_import() => {
                    t.editor.gallery_paused = true;
                    t.bump();
                    return Ok(vec![Outcome::Dismiss(key.into())]);
                }
                Overlay::None => Overlay::Exit,
                Overlay::Fill(p) => Overlay::Work(*p),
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
            "exe-limit" => {
                t.icons.request = t.revision.saturating_add(1);
                t.bump();
                return Ok(Some(Vec::new()));
            }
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
            "choose-entry" => t.editor.overlay = Overlay::Entry,
            "nup-icon" => {
                if let Some(icon) = t.nup.as_ref().and_then(|e| e.icon.as_ref()) {
                    t.editor.selected_origin = "本体资料".into();
                    t.preview = Some((Slot::Icon, icon.thumbnail.to_string_lossy().into_owned()));
                }
            }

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
            "undo-fields" => {
                t.editor.overlay = Overlay::None;
                match t.editor.undo.take() {
                    Some(TextUndo::Edit(name, maker, mut details, auto)) => {
                        t.editor.auto_title = auto;
                        restore_art_origins(&mut details.provenance, &t.details.provenance);
                        t.name = name;
                        t.maker = maker;
                        t.details = *details;
                    }
                    Some(TextUndo::Fill {
                        source,
                        fields,
                        title,
                        auto,
                    }) => {
                        for (field, applied) in fields {
                            if t.details.provenance.get(field) != Some(&source)
                                || chosen(t, field) != applied
                            {
                                continue;
                            }
                            match field {
                                "name" => {
                                    t.name.clone_from(&title);
                                    t.editor.auto_title = auto;
                                }
                                "maker" if t.details.makers.len() == 1 => {
                                    t.maker.clear();
                                    t.details.makers.clear();
                                }
                                "released" => t.details.released.clear(),
                                _ => continue,
                            }
                            t.details.provenance.remove(field);
                        }
                    }
                    None => {}
                }
            }
            "fill-preview" => {
                if let Overlay::Work(p) = t.editor.overlay {
                    t.editor.overlay = Overlay::Fill(p);
                }
            }
            "fill" => {
                if let Overlay::Fill(p) = t.editor.overlay {
                    t.fill_from(db, p)?;
                }
            }
            "source-local" => t.editor.provider = None,
            "package-title" => {
                if let Some(title) = t.nup.as_ref().and_then(|n| n.title.as_ref()) {
                    t.query.clone_from(title);
                    t.editor.typed_app_id = None;
                    t.pending_meta = None;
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
            "name" | "released" | "maker" | "aliases" | "extra-maker" => {
                t.write_text(db, field, value, "手动")?;
            }
            "clear-field" => {
                if let Overlay::Field(k) = t.editor.overlay.clone() {
                    t.write_text(db, &k, "", "手动")?;
                }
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
                } else if let Some(k) = field.strip_prefix("pick-") {
                    t.editor.overlay = Overlay::Field(k.into());
                } else if let Some(i) = index_of(field, "value-") {
                    t.apply_pick(db, i)?;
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
                } else if let Some(p) = split_id(field, "source-") {
                    t.editor.provider = Some(p);
                } else if let Some(p) = split_id(field, "chosen-") {
                    t.editor.overlay = Overlay::Work(p);
                } else if let Some(p) = split_id(field, "search-") {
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
                    t.editor.overlay = Overlay::None;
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
                    t.editor.overlay = Overlay::None;
                } else if let Some(i) = index_of(field, "work-") {
                    let w = t
                        .current_results()
                        .and_then(|r| r.works.get(i))
                        .ok_or_else(|| anyhow!("已过期的搜索结果"))?
                        .clone();
                    if provider_works(t)
                        .any(|selected| selected.provider() == w.provider() && selected.id == w.id)
                    {
                        t.editor.overlay = Overlay::Work(w.provider());
                    } else if w.needs_details() {
                        let q = ApprovedQuery::for_provider(w.provider(), &w.id)?;
                        t.editor.detail = Some(w.id);
                        return self.metadata(key, Action::Lookup(q, 1)).map(Some);
                    } else {
                        t.match_work(w)
                    }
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
                } else if let Some(i) = index_of(field, "local-picture-") {
                    t.editor.selected_origin = "本地".into();
                    t.preview = Some((Slot::Cover, t.editor.local_images[i].0.clone()));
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
        // The first gridful is bounded and decoded serially, preferred frames
        // first. Other sizes stay available on demand without blocking input.
        if let (Some(source), Some(pe)) = (EntrySource::for_task(t), &t.pe) {
            if let Some((g, f)) =
                t.icon_choices()
                    .into_iter()
                    .take(IMAGE_PAGE_SIZE)
                    .find(|(g, f)| {
                        let id = art::pe_key(g, f);
                        !t.editor.images.contains_key(&id) && !t.editor.failed.contains(&id)
                    })
            {
                let id = art::pe_key(g, f);
                let (stamp, group, language, frame) = (pe.stamp, g.id.clone(), g.language, f.id);
                let path = t.cache_path()?;
                t.editor.loading = Some((id, true));
                self.metadata(
                    key,
                    Action::Icon(
                        source,
                        stamp,
                        group,
                        language,
                        frame,
                        path,
                        Cancellation::default(),
                    ),
                )?;
                return Ok(());
            }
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
        if task.new_import() {
            return self.submit(db, key, selected);
        }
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
                        completion: Completion::Metadata(
                            token,
                            result.map(Metadata::Committed),
                            None,
                        ),
                    });
                })?;
            self.metadata_workers.insert(key.into(), token);
            let t = self.task(key)?;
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
