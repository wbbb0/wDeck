//! The live queue is independent of the visible management step.
use super::*;
use crate::downloads::{self, work::Finish, Link, Problem, Task};
pub(crate) use crate::patches::amount;
use uuid::Uuid;
use wdeck_storage::downloads::Destination;
pub(crate) mod files;
use files::DownloadAction;
mod actions;
mod exit;
pub(super) use exit::ExitReview;
mod browser;
pub(super) use browser::rule_editor;
mod firefox;
mod runtime;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    List,
    Incoming(Uuid),
    More,
    Add,
    Settings,
    Browser,
    Rules,
    ReviewRule,
    Rule(Uuid),
    Firefox(Uuid, u64, u64, TaskPage),
    Intent(Uuid),
    Discard(Uuid),
    Close,
    Clear,
    Duplicate(Uuid),
    Detail(Uuid),
    Menu(Uuid),
    Restart(Uuid),
    Cancel(Uuid),
    Link(Uuid),
    Forget(Uuid),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskPage {
    Detail,
    Menu,
    Pause,
    Cancel,
    Forget,
}
#[derive(Default, Clone, PartialEq)]
pub(crate) struct Draft {
    pub url: String,
    pub name: String,
    pub directory: Option<Destination>,
    pub once: bool,
    replacement: Option<(Uuid, String)>,
    handoff: Option<Uuid>,
}
impl Draft {
    fn replacement_url(&self, id: Uuid) -> Option<&str> {
        self.replacement
            .as_ref()
            .filter(|(task, url)| *task == id && !url.is_empty())
            .map(|(_, url)| url.as_str())
    }
}
#[derive(Default)]
pub(crate) struct Ui {
    completed: bool,
    pub draft: Draft,
    location: Option<(u64, Screen)>,
    action: Option<(u64, Uuid, DownloadAction, u64, Option<View>)>,
    focus: Option<Uuid>,
    focus_serial: u64,
    changed: bool,
    count: usize,
    last: Option<Instant>,
    completed_hint: bool,
}

pub(crate) fn speed(n: u64) -> String {
    format!("{}/s", amount(n))
}
fn url_field(raw: &str) -> Field {
    let f = Field::new("url", "链接").edit(8192);
    match Link::parse(raw) {
        Ok(l) if l.plain.is_none() => {
            f.note(format!("{} · 已隐藏链接参数，编辑时请重新粘贴", l.site))
        }
        Ok(l) => f.value(l.url),
        Err(_) if raw.is_empty() => f,
        Err(_) => f.note("请输入正确的 HTTP 或 HTTPS 链接"),
    }
}
fn detail(t: &Task) -> String {
    if let Some(p) = t.record.problem {
        return if p == Problem::NoSpace && t.shortage > 0 {
            format!("还需 {}", amount(t.shortage))
        } else {
            p.label().into()
        };
    }
    let mut v = amount(t.bytes());
    if !t.done() {
        if let Some(total) = t.record.total {
            v.push_str(&format!(" / {}", amount(total)));
            if let Some(s) = total.saturating_sub(t.bytes()).checked_div(t.speed()) {
                v.push_str(&if s >= 60 {
                    format!(" · 剩余 {} 分钟", s.div_ceil(60))
                } else {
                    format!(" · 剩余 {s} 秒")
                });
            }
        }
    }
    v
}
#[derive(Clone, Copy)]
enum Quick {
    Locate,
    Pause,
    Link,
    Restart,
    Retry,
    Resume,
}

impl Quick {
    fn presentation(self) -> (&'static str, Option<Navigation>) {
        match self {
            Self::Locate => ("定位", Some(Navigation::Jump)),
            Self::Pause => ("暂停", None),
            Self::Link => ("更换链接", Some(Navigation::Child)),
            Self::Restart => ("重新下载", None),
            Self::Retry => ("重试", None),
            Self::Resume => ("继续", None),
        }
    }
}

fn quick(t: &Task) -> Option<Quick> {
    if t.record.remove || t.finishing() && t.active() {
        None
    } else if t.done() {
        t.record.problem.is_none().then_some(Quick::Locate)
    } else if t.live() {
        Some(Quick::Pause)
    } else if t.active() || matches!(t.record.problem, Some(Problem::Changed | Problem::Review)) {
        None
    } else if t.needs_link() {
        Some(Quick::Link)
    } else if t.needs_reset() {
        Some(Quick::Restart)
    } else if t.record.problem.is_some() {
        Some(Quick::Retry)
    } else {
        Some(Quick::Resume)
    }
}

fn quick_field((label, navigation): (&str, Option<Navigation>)) -> Field {
    let field = Field::new("quick", label).primary();
    match navigation {
        Some(Navigation::Jump) => field.jump(),
        Some(Navigation::Child) => field.child(),
        None => field,
    }
}

fn confirm(name: &str, note: impl Into<String>, label: &str) -> Page {
    Page::new("downloads.confirm", name)
        .note(note)
        .confirmation(
            Field::new("back", "取消"),
            Field::new("ok", label),
            Emphasis::Danger,
        )
}
fn glyph(name: &str) -> &'static str {
    if name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["zip", "7z", "rar"]
            .iter()
            .any(|x| ext.eq_ignore_ascii_case(x))
    }) {
        "package"
    } else {
        "file"
    }
}
impl Ui {
    fn add_row(&self, page: &mut Page, id: Uuid, field: Field) {
        if self.focus == Some(id) {
            page.cursor.clone_from(&field.key);
            page.cursor_request = self.focus_serial;
        }
        page.push(field);
    }
}
pub(super) fn same_list(wire: &Page, next: &Page) -> bool {
    if !next.is_download_list() || wire.fields.len() != next.fields.len() {
        return false;
    }
    let mut old = wire.clone();
    old.revision = next.revision;
    old.note.clone_from(&next.note);
    for (a, b) in old.fields.iter_mut().zip(&next.fields) {
        if let (
            Control::Download { done, total, .. },
            Control::Download {
                done: n, total: m, ..
            },
        ) = (&mut a.control, &b.control)
        {
            *done = *n;
            *total = *m;
            a.detail.clone_from(&b.detail);
            a.value.clone_from(&b.value);
        }
    }
    old == *next
}
impl Core {
    fn download_list(&self) -> Page {
        let d = &self.downloads;
        let u = &self.download_ui;
        let b = &self.browser_downloads;
        let active = b.tasks().iter().filter(|t| !firefox::finished(t)).count();
        let count = d.tasks.iter().filter(|t| !t.done()).count() + active + b.intents().len();
        let completed = d.tasks.len() + b.tasks().len() + b.intents().len() - count;
        let warning = !b.intents().is_empty()
            || b.tasks().iter().any(firefox::attention)
            || d.tasks
                .iter()
                .any(|t| !t.done() && !t.live() && t.record.problem.is_some());
        let labels = [
            format!("下载中 ({count}){}", if warning { " · 需处理" } else { "" }),
            format!("已完成 ({completed})"),
        ];
        let total_speed = b
            .tasks()
            .iter()
            .fold(d.speed(), |total, t| total.saturating_add(firefox::rate(t)));
        let mut p = Page::download_list(
            if b.overflow() {
                "部分任务请在 Firefox 查看".into()
            } else if total_speed == 0 {
                String::new()
            } else {
                speed(total_speed)
            },
            [&labels[0], &labels[1]],
            usize::from(u.completed),
        );
        if self.show_install_hint(&b.status()) {
            browser::install_hint(&mut p);
        }
        if !u.completed && u.completed_hint {
            p.body = "下载已完成，可在「已完成」中查看".into();
        }
        if !u.completed {
            for intent in b.intents() {
                u.add_row(&mut p, intent.id, firefox::intent_row(intent));
            }
        }
        let mut rows: Vec<_> = d.tasks.iter().filter(|t| t.done() == u.completed).collect();
        if u.completed {
            rows.sort_by_key(|t| std::cmp::Reverse(t.record.completed));
        } else {
            rows.sort_by_key(|t| std::cmp::Reverse(t.priority));
        }
        for t in rows {
            let r = &t.record;
            let key = format!("file.{}", r.id);
            let state = if t.speed() > 0 {
                speed(t.speed())
            } else {
                t.status().to_owned()
            };
            let (label, navigation) = quick(t).map_or(("", None), Quick::presentation);
            let mut f = Field::new(&key, &r.name)
                .note(detail(t))
                .value(state)
                .glyph(glyph(&r.name))
                .download_with_navigation(t.bytes(), r.total.unwrap_or(0), label, navigation);
            f.control_generation = r.attempt;
            if r.problem.is_some() && !t.live() {
                f = f.danger();
            }
            u.add_row(&mut p, r.id, f);
        }
        for t in b
            .tasks()
            .iter()
            .filter(|t| firefox::finished(t) == u.completed)
        {
            u.add_row(&mut p, t.id, firefox::row(t));
        }
        p
    }
    pub(super) fn download_page(&self, s: Screen) -> Page {
        let d = &self.downloads;
        match s {
            Screen::List | Screen::Incoming(_) => self.download_list(),
            Screen::More => {
                let mut p = Page::new("downloads.more", "更多").style(Style::Menu);
                if d.count() > 0 {
                    p.push(Field::new("pause", "暂停全部 wDeck 下载"));
                }
                if d.tasks
                    .iter()
                    .any(|t| !t.done() && !t.live() && !t.active() && !t.record.remove)
                {
                    p.push(Field::new("resume", "继续全部 wDeck 下载"));
                }
                if self.download_ui.completed && d.tasks.iter().any(Task::done) {
                    p.push(Field::new("clear", "清除 wDeck 完成记录").danger());
                }
                p.push(Field::new("settings", "下载设置").jump());
                let status = self.browser_downloads.status();
                browser::menu(&mut p, status.state, self.show_install_hint(&status));
                p
            }
            Screen::Close => Page::new("downloads.close", "关闭下载管理？")
                .style(Style::Menu)
                .note(
                    if self
                        .browser_downloads
                        .tasks()
                        .iter()
                        .any(|t| !firefox::finished(t))
                    {
                        format!("{} 项 wDeck 下载将暂停。Firefox 下载不受影响。", d.count())
                    } else {
                        format!("{} 项 wDeck 下载将暂停", d.count())
                    },
                )
                .fields([
                    Field::new("keep", "留在后台").primary(),
                    Field::new("close", "暂停并关闭"),
                ]),
            Screen::Clear => confirm("清除 wDeck 完成记录？", "已下载的文件会保留。", "清除记录"),
            Screen::Duplicate(_) => Page::new("downloads.duplicate", "相同下载已存在")
                .style(Style::Menu)
                .fields([
                    Field::new("show", "查看任务").jump(),
                    Field::new("copy", "另存一份"),
                ]),
            Screen::Settings => {
                let c = &d.config;
                Page::new("downloads.settings", "下载设置").fields([
                    Field::new("directory", "默认目录")
                        .jump()
                        .section("wDeck 下载")
                        .value(c.directory.as_ref().map_or_else(
                            || "下载目录下的 wDeck".to_owned(),
                            |x| x.path().display().to_string(),
                        )),
                    Field::new("count", "同时下载数")
                        .choice(["1", "2", "3", "4"], c.simultaneous - 1),
                    Field::new("rate", "速度上限")
                        .range(0, 1024, 1, c.limit_mib as i32)
                        .value(if c.limit_mib == 0 {
                            "不限".into()
                        } else {
                            format!("{} MiB/s", c.limit_mib)
                        }),
                ])
            }
            Screen::Browser | Screen::Rules | Screen::ReviewRule | Screen::Rule(_) => {
                self.browser_settings_page(s)
            }
            Screen::Firefox(id, generation, revision, page) => {
                self.firefox_page(id, generation, revision, page)
            }
            Screen::Intent(id) | Screen::Discard(id) => self.browser_intent_page(id, s),
            Screen::Add => {
                let a = &self.download_ui.draft;
                let link = Link::parse(&a.url).ok();
                let hint = link.as_ref().map_or("自动命名", |l| l.name.as_str());
                Page::new("downloads.add", "添加下载").fields([
                    if a.handoff.is_some() {
                        url_field(&a.url).readonly()
                    } else {
                        url_field(&a.url)
                    },
                    Field::new("name", "文件名")
                        .value(&a.name)
                        .note(hint)
                        .edit(255),
                    Field::new("directory", "保存到").jump().value(
                        a.directory
                            .as_ref()
                            .map_or_else(|| "选择目录".into(), |x| x.path().display().to_string()),
                    ),
                    Field::new("once", "请求方式")
                        .choice(["自动分段", "仅请求一次"], usize::from(a.once)),
                    Field::new("start", "开始下载")
                        .primary()
                        .off(link.is_none() || a.directory.is_none()),
                ])
            }
            Screen::Link(id) => {
                let url = self
                    .download_ui
                    .draft
                    .replacement_url(id)
                    .unwrap_or_default();
                Page::new("downloads.link", "更换链接")
                    .note("资源发生变化时将从头下载。")
                    .fields([
                        url_field(url),
                        Field::new("apply", "确认链接").off(Link::parse(url).is_err()),
                    ])
            }
            Screen::Detail(id)
            | Screen::Menu(id)
            | Screen::Cancel(id)
            | Screen::Restart(id)
            | Screen::Forget(id) => {
                let Some(t) = d.get(id) else {
                    return Page::new("downloads.expired", "记录已移除")
                        .fields([Field::new("back", "返回")]);
                };
                let r = &t.record;
                match s {
                    Screen::Cancel(_) => confirm(
                        "取消下载？",
                        format!("将删除 {} 未完成的文件数据。", amount(t.bytes())),
                        "取消下载",
                    ),
                    Screen::Restart(_) => confirm(
                        "重新下载？",
                        "将放弃原进度，并授权再次请求这个链接。",
                        "重新下载",
                    ),
                    Screen::Forget(_) => confirm("移除记录？", "已下载的文件会保留。", "移除记录"),
                    _ => {
                        let menu = matches!(s, Screen::Menu(_));
                        let mut p =
                            Page::new(format!("downloads.item.{id}.{}", r.attempt), &r.name);
                        if menu {
                            p.style = Style::Menu;
                        } else {
                            p.note = format!("{} · {}", t.status(), detail(t));
                            let mode = if r.workers > 1 {
                                format!("并行下载 · {} 段", r.workers)
                            } else {
                                "单连接".to_owned()
                            };
                            p.path("name", "文件名", std::path::Path::new(&r.name));
                            p.push(Field::new("origin", "来源").value(&r.site).readonly());
                            p.path("path", "保存到", r.dest.path());
                            p.push(
                                Field::new("mode", mode)
                                    .value(if t.resumable() {
                                        "可续传"
                                    } else if !r.replay {
                                        "仅请求一次"
                                    } else if r.issued {
                                        "需从头下载"
                                    } else {
                                        "续传待确认"
                                    })
                                    .readonly(),
                            );
                        }
                        if let Some(file) = &r.published {
                            if r.problem.is_none() {
                                p.push(Field::new("locate", "打开所在位置").jump().primary());
                                let (import, patch) = files::actions(&file.path());
                                if import {
                                    p.push(Field::new("import", "导入游戏").jump());
                                }
                                if patch {
                                    p.push(Field::new("patch", "安装补丁").jump());
                                }
                            }
                            p.push(Field::new("forget", "移除记录").danger());
                        } else if !r.remove {
                            if let Some(action) = quick(t) {
                                p.push(quick_field(action.presentation()));
                            }
                            match r.problem {
                                Some(Problem::NoSpace) => {
                                    p.push(Field::new("storage", "前往存储管理").jump())
                                }
                                Some(Problem::Proxy) => {
                                    p.push(Field::new("proxy", "前往代理设置").jump())
                                }
                                _ => {}
                            }
                            if t.live() && !t.active() {
                                p.push(Field::new("first", "优先下载"));
                            }
                            if !t.active() && !t.finishing() {
                                p.push(Field::new("link", "更换链接").child());
                            }
                            if !t.finishing() {
                                p.push(Field::new("cancel", "取消下载").danger());
                            }
                        }
                        if p.fields.iter().all(|f| f.disabled) {
                            p.push(Field::new("back", "返回"));
                        }
                        p
                    }
                }
            }
        }
    }
}
