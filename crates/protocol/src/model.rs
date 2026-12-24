use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Home,
    Files,
    Import,
    Shell,
    Switcher,
    Bottom,
}
impl Role {
    pub fn program(self) -> &'static str {
        match self {
            Self::Home => "wdeck-home",
            Self::Files => "wdeck-files",
            Self::Import => "wdeck-import",
            Self::Shell | Self::Bottom => "wdeck-shell",
            Self::Switcher => "wdeck-switcher",
        }
    }
    pub fn app_id(self) -> u32 {
        match self {
            Self::Home => 902611,
            Self::Files => 902612,
            Self::Import => 902613,
            Self::Shell => 902614,
            Self::Switcher => 902615,
            Self::Bottom => 902616,
        }
    }
    pub fn is_layer(self) -> bool {
        matches!(self, Self::Shell | Self::Switcher)
    }
    pub fn task(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Files => "files",
            Self::Import => "import:draft",
            Self::Shell => "shell",
            Self::Switcher => "switcher",
            Self::Bottom => "bottom",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Nav {
    A,
    B,
    X,
    Y,
    Up,
    Down,
    Left,
    Right,
    Lb,
    Rb,
    Lt,
    Rt,
    Search,
    Home,
    Power,
    New,
    Close,
}
impl Nav {
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::X => "X",
            Self::Y => "Y",
            Self::Up => "↑",
            Self::Down => "↓",
            Self::Left => "←",
            Self::Right => "→",
            Self::Lb => "LB",
            Self::Rb => "RB",
            Self::Lt => "LT",
            Self::Rt => "RT",
            Self::Search => "Ctrl F",
            Self::Home => "Home",
            Self::Power => "⏻",
            Self::New => "Ctrl T",
            Self::Close => "Ctrl W",
        }
    }
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub light: bool,
    pub accent: u8,
    pub reduced: bool,
    pub quiet: bool,
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub clock: String,
    pub battery: String,
    pub plugged: bool,
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
    pub unread: usize,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Artwork {
    pub cover: String,
    pub hero: String,
    pub icon: String,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runner {
    #[default]
    Proton,
    Native,
    Java,
    Steam,
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Game {
    pub outside_library: bool,
    pub id: String,
    pub name: String,
    pub developer: String,
    pub runner: Runner,
    pub art: Artwork,
    pub favorite: bool,
    pub hidden: bool,
    pub available: bool,
    pub last_played: i64,
    pub added: i64,
    pub running: bool,
    pub profile: String,
}
impl Game {
    pub fn action(&self) -> &'static str {
        if self.running {
            "切回"
        } else if !self.available && self.runner == Runner::Steam {
            "在 Steam 中查看"
        } else {
            "启动游戏"
        }
    }
    pub fn origin(&self) -> &'static str {
        match self.runner {
            Runner::Steam => "Steam",
            Runner::Java => "Java",
            Runner::Native => "Linux",
            Runner::Proton => "本地游戏",
        }
    }
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Application {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub summary: String,
    pub pinned: bool,
    pub running: bool,
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    #[serde(default)]
    pub terminate_run: Option<String>,
    pub title: String,
    pub subtitle: String,
    pub art: String,
    pub close_label: String,
    pub foreground: bool,
    pub attention: bool,
}
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Toast {
    pub id: String,
    pub title: String,
    pub body: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Style {
    #[default]
    List,
    Dialog,
    Menu,
    Confirm,
    Tiles,
    Appearance,
    Wizard,
    Browser,
    Quick,
    Preview,
    Detail,
    /// Time-stamped previews; only the entries participate in directional focus.
    Feed,
    /// A continuous text document with an optional list of actions.
    Reader,
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Control {
    #[default]
    Link,
    Menu,
    Action,
    Read,
    Path,
    Toggle(bool),
    Choice {
        items: Vec<String>,
        index: usize,
    },
    Text {
        secret: bool,
        limit: usize,
    },
    Range {
        min: i32,
        max: i32,
        step: i32,
        value: i32,
    },
    Progress {
        done: u64,
        total: u64,
    },
    Image(String),
    Color(u8),
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Emphasis {
    #[default]
    Normal,
    Primary,
    Warning,
    Danger,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FooterAction {
    pub nav: Nav,
    pub emphasis: Emphasis,
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    pub detail: String,
    pub value: String,
    pub icon: String,
    pub control: Control,
    pub disabled: bool,
    pub primary: bool,
    /// The value has a stable meaning across live refreshes of this page.
    /// Leave off for accounts, indexed resources and destructive actions.
    #[serde(default)]
    pub keep_edit: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Presentation only. A section starts a row and never becomes a focus target.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    /// Bind an action to the footer without changing its server-side authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<FooterAction>,
}
impl Field {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            ..Self::default()
        }
    }
    pub fn note(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
    pub fn section(mut self, title: impl Into<String>) -> Self {
        self.section = title.into();
        self
    }
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = value.into();
        self
    }
    pub fn glyph(mut self, icon: impl Into<String>) -> Self {
        self.icon = icon.into();
        self
    }
    pub fn off(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }
    pub fn keep_edit(mut self) -> Self {
        self.keep_edit = true;
        self
    }
    pub fn action(mut self) -> Self {
        self.control = Control::Action;
        self
    }
    /// B cancels, X goes back a step and Y submits. A activates focus.
    /// An explicit shortcut has one presentation: dialog buttons or page footer.
    pub fn footer(mut self, nav: Nav, emphasis: Emphasis) -> Self {
        debug_assert!(matches!(nav, Nav::B | Nav::X | Nav::Y | Nav::Lb));
        debug_assert!(matches!(self.control, Control::Action));
        self.footer = Some(FooterAction { nav, emphasis });
        self
    }
    pub fn confirm(self, tone: Emphasis) -> Self {
        self.action().footer(Nav::Y, tone)
    }
    pub fn cancel(self) -> Self {
        self.action().footer(Nav::B, Emphasis::Normal)
    }
    pub fn readonly(mut self) -> Self {
        self.control = Control::Read;
        self.disabled = true;
        self
    }
    pub fn edit(mut self, limit: usize) -> Self {
        self.control = Control::Text {
            secret: false,
            limit,
        };
        self
    }
    pub fn password(mut self) -> Self {
        self.control = Control::Text {
            secret: true,
            limit: 1024,
        };
        self.value.clear();
        self
    }
    pub fn toggle(mut self, v: bool) -> Self {
        self.control = Control::Toggle(v);
        self
    }
    pub fn choice(
        mut self,
        items: impl IntoIterator<Item = impl Into<String>>,
        index: usize,
    ) -> Self {
        self.control = Control::Choice {
            items: items.into_iter().map(Into::into).collect(),
            index,
        };
        self
    }
    pub fn range(mut self, min: i32, max: i32, step: i32, value: i32) -> Self {
        self.control = Control::Range {
            min,
            max,
            step,
            value,
        };
        self
    }
    pub fn image(mut self, path: impl Into<String>) -> Self {
        self.control = Control::Image(path.into());
        self
    }
    pub fn checked(&self, value: &str) -> bool {
        if self.disabled {
            return false;
        }
        match &self.control {
            Control::Read | Control::Path | Control::Progress { .. } => false,
            Control::Choice { items, .. } => value.parse::<usize>().is_ok_and(|x| x < items.len()),
            Control::Range { min, max, step, .. } => value.parse::<i32>().is_ok_and(|x| {
                *step > 0
                    && (*min..=*max).contains(&x)
                    && (x == *max || (i64::from(x) - i64::from(*min)) % i64::from(*step) == 0)
            }),
            Control::Toggle(_) => matches!(value, "true" | "false"),
            Control::Text { limit, .. } => {
                value.chars().count() <= *limit && !value.chars().any(char::is_control)
            }
            _ => value.is_empty(),
        }
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Page {
    /// Stable across updates. Revision changes on every new authorization.
    pub id: String,
    pub revision: u64,
    pub title: String,
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub art: String,
    pub style: Style,
    pub fields: Vec<Field>,
    pub cursor: String,
    pub primary: String,
    pub secondary: String,
    pub steps: Vec<String>,
    pub step: usize,
    pub error: String,
}
impl Page {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            ..Self::default()
        }
    }
    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
    pub fn note(mut self, text: impl Into<String>) -> Self {
        self.note = text.into();
        self
    }
    pub fn fields(mut self, fields: impl IntoIterator<Item = Field>) -> Self {
        self.fields = fields.into_iter().collect();
        self
    }
    pub fn push(&mut self, field: Field) {
        self.fields.push(field);
    }
    /// Place related controls together. Clients may wrap them at narrow widths.
    pub fn row(&mut self, fields: impl IntoIterator<Item = Field>) {
        self.fields
            .extend(fields.into_iter().enumerate().map(|(i, mut f)| {
                f.inline = i != 0 && f.section.is_empty();
                f
            }));
    }
    /// Two monospace lines per dialog row. Preserve every separator and
    /// prefer wrapping at directory boundaries to splitting a filename.
    pub fn path(&mut self, key: &str, label: &str, path: &std::path::Path) {
        let path = path.to_string_lossy();
        let mut rest = path.as_ref();
        let mut index = 0;
        while !rest.is_empty() {
            let mut field = Field::new(
                format!("{key}-{index}"),
                if index == 0 { label } else { "续" },
            )
            .readonly();
            field.control = Control::Path;
            for line in [&mut field.detail, &mut field.value] {
                let (mut end, mut boundary, mut width) = (0, 0, 0);
                for (at, ch) in rest.char_indices() {
                    width += if ch.is_ascii() { 1 } else { 2 };
                    if width > 40 {
                        break;
                    }
                    end = at + ch.len_utf8();
                    if ch == '/' {
                        boundary = end;
                    }
                }
                if end < rest.len() && boundary > 1 {
                    end = boundary;
                }
                line.push_str(&rest[..end]);
                rest = &rest[end..];
            }
            self.push(field);
            index += 1;
        }
    }
    pub fn dialog(&self) -> bool {
        matches!(self.style, Style::Dialog | Style::Menu | Style::Confirm)
    }
    pub fn accepts(&self, revision: u64, key: &str, value: &str) -> bool {
        self.revision == revision && self.fields.iter().any(|f| f.key == key && f.checked(value))
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub path: PathBuf,
    pub directory: bool,
    pub size: Option<u64>,
    pub detail: String,
    pub icon: String,
}
/// Directory listings supply a presentation hint. Workers still inspect the opened source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PickedPath {
    pub path: PathBuf,
    #[serde(default)]
    pub directory: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub serial: u64,
    pub path: PathBuf,
    pub entries: Vec<Item>,
    pub error: String,
    pub truncated: bool,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Pick {
    #[default]
    Source,
    Hero,
    Cover,
    Icon,
    Root,
    Entry,
    Save,
    Directory,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_path_rows_keep_every_character_in_order() {
        let path = format!("/home/player/Games/制作組/{}test.exe", "名".repeat(78));
        let mut page = Page::default();
        page.path("game", "入口", path.as_ref());
        assert!(page.fields.len() > 2);
        assert_eq!(page.fields[0].detail, "/home/player/Games/制作組/");
        assert!(page.fields.iter().all(|f| f.disabled && !f.checked("")));
        let mut displayed = String::new();
        for f in &page.fields {
            for line in [&f.detail, &f.value] {
                let cells: usize = line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
                assert!(cells <= 40);
                displayed.push_str(line);
            }
        }
        assert_eq!(displayed, path);
    }
}
