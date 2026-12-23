use crate::{
    images::{Cache, Size},
    model, strings, Line, SheetData,
};
use wdeck_protocol::{Control, Field, Nav, Page, Style};

#[derive(Default)]
pub struct Panel {
    pub page: Page,
    pub index: usize,
    pub offset: usize,
    pub choice: Option<Choice>,
}
pub struct Choice {
    pub field: String,
    pub revision: u64,
    pub remote: bool,
}

impl Panel {
    /// Keep the input buffer only for the same opted-in, non-sensitive
    /// control and the same original value. A refreshed capability is
    /// still needed for submission.
    pub fn renewed_edit(&self, next: Option<&Page>, key: &str, revision: u64) -> Option<u64> {
        let next = next?;
        if next.id != self.page.id
            || self.page.revision != revision
            || next.style != self.page.style
        {
            return None;
        }
        let original = self.page.fields.iter().find(|f| f.key == key)?;
        if original.disabled
            || !original.keep_edit
            || !matches!(
                original.control,
                Control::Text { secret: false, .. } | Control::Choice { .. }
            )
        {
            return None;
        }
        let mut fields = next.fields.iter().filter(|f| f.key == key);
        (fields.next() == Some(original) && fields.next().is_none()).then_some(next.revision)
    }
    pub fn new(page: Page) -> Self {
        let mut v = Self::default();
        v.replace(page);
        v
    }
    pub fn replace(&mut self, page: Page) {
        let same = page.id == self.page.id;
        let key = if same && page.cursor.is_empty() {
            self.field().map(|f| f.key.as_str()).unwrap_or_default()
        } else {
            &page.cursor
        };
        self.index = page
            .fields
            .iter()
            .position(|f| f.key == key)
            .unwrap_or_else(|| {
                if same {
                    self.index.min(page.fields.len().saturating_sub(1))
                } else {
                    0
                }
            });
        if !same {
            self.offset = 0;
        }
        self.page = page;
    }
    pub fn field(&self) -> Option<&Field> {
        self.page.fields.get(self.index)
    }
    pub fn locate(&mut self, key: &str) -> bool {
        if let Some(i) = self.page.fields.iter().position(|f| f.key == key) {
            self.index = i;
            true
        } else {
            false
        }
    }
    pub fn cols(&self) -> usize {
        match self.page.style {
            Style::Tiles => 2,
            Style::Appearance => 4,
            _ => 1,
        }
    }
    pub fn step(&mut self, nav: Nav) -> bool {
        let end = self.page.fields.len().saturating_sub(1);
        let w = self.cols();
        let i = self.index;
        self.index = match nav {
            Nav::Up => i.saturating_sub(w),
            Nav::Down if i / w < end / w => (i + w).min(end),
            Nav::Left if !i.is_multiple_of(w) => i - 1,
            Nav::Right if i % w + 1 < w => (i + 1).min(end),
            Nav::Lt => 0,
            Nav::Rt => (i + 6 * w).min(end),
            _ => i,
        };
        self.index != i
    }
    pub(crate) fn render(
        &mut self,
        cache: &mut Cache,
        height: f32,
        compact: bool,
        focus: bool,
    ) -> SheetData {
        let p = &self.page;
        let modal = p.dialog();
        let reserved = if compact { 58.0 } else { 84.0 }
            + if !p.steps.is_empty() { 62.0 } else { 0.0 }
            + if !p.note.is_empty() {
                if modal {
                    48.0
                } else {
                    25.0
                }
            } else {
                0.0
            }
            + if !p.error.is_empty() { 36.0 } else { 0.0 };
        let pitch = match p.style {
            Style::Browser => 51.,
            Style::Confirm | Style::Dialog => 56.,
            _ if compact => 57.,
            _ => 66.,
        };
        let rows = (((height - reserved) / pitch).floor() as usize).clamp(1, 15);
        let slots = match p.style {
            Style::Tiles => 6,
            Style::Appearance => 12,
            _ => rows,
        };
        self.reveal(slots, self.cols());
        let p = &self.page;
        let lines = model(
            p.fields
                .iter()
                .skip(self.offset)
                .take(slots)
                .map(|f| line(f, cache))
                .collect(),
        );
        SheetData {
            title: p.title.as_str().into(),
            note: p.note.as_str().into(),
            image: cache.get(&p.art, Size::Detail),
            lines,
            total: p.fields.len() as i32,
            focus: if focus { self.index as i32 } else { -1 },
            offset: self.offset as i32,
            style: format!("{:?}", p.style).to_lowercase().into(),
            footer: p.error.as_str().into(),
            steps: strings(p.steps.iter().map(String::as_str)),
            step: p.step as i32,
            ..Default::default()
        }
    }
    pub fn reveal(&mut self, count: usize, columns: usize) {
        if self.index < self.offset {
            self.offset = self.index / columns * columns;
        }
        if self.index >= self.offset + count {
            self.offset = (self.index + 1 - count).div_ceil(columns) * columns;
        }
        let max = self
            .page
            .fields
            .len()
            .saturating_sub(count)
            .div_ceil(columns)
            * columns;
        self.offset = self.offset.min(max);
    }
}

pub(crate) fn line(f: &Field, cache: &mut Cache) -> Line {
    let mut out = Line {
        id: f.key.as_str().into(),
        title: f.label.as_str().into(),
        note: f.detail.as_str().into(),
        icon: f.icon.as_str().into(),
        value: f.value.as_str().into(),
        primary: f.primary,
        disabled: f.disabled,
        ..Default::default()
    };
    let ty = match &f.control {
        Control::Action => "action",
        Control::Link => "link",
        Control::Read => "read",
        Control::Path => "path",
        Control::Toggle(x) => {
            out.on = *x;
            "toggle"
        }
        Control::Text { secret, .. } => {
            if *secret {
                out.value = "输入密码".into()
            } else if f.value.is_empty() {
                out.value = "编辑".into()
            };
            "text"
        }
        Control::Choice { items, index } => {
            out.value = format!("{}  ›", items.get(*index).map_or("—", String::as_str)).into();
            "choice"
        }
        Control::Range {
            min, max, value, ..
        } => {
            out.fraction =
                ((*value as f32 - *min as f32) / (*max as f32 - *min as f32).max(1.)).clamp(0., 1.);
            if f.value.is_empty() {
                out.value = format!("{value}").into()
            }
            "range"
        }
        Control::Progress { done, total } => {
            out.fraction = (*done as f32 / (*total).max(1) as f32).min(1.);
            "progress"
        }
        Control::Image(file) => {
            out.pix = cache.get(file, Size::Icon);
            "image"
        }
        Control::Color(n) => {
            out.shade = (*n).min(7) as i32;
            out.on = f.value == "selected";
            out.value = "".into();
            "color"
        }
    };
    out.kind = ty.into();
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_refresh_only_preserves_opted_in_unchanged_non_secret_edits() {
        let plain = Field::new("duration", "时间").edit(4).value("60");
        let stable = plain.clone().keep_edit();
        let choice = Field::new("timeout", "熄灯")
            .choice(["30", "60"], 1)
            .keep_edit();
        for f in [stable.clone(), choice] {
            let mut next = Page::new("display", "显示").fields([f.clone()]);
            let p = Panel::new(next.clone());
            next.revision = 4;
            next.push(Field::new("brightness", "亮度").value("0"));
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), Some(4));
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 3), None);
            next.fields[0].value.push('1');
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), None);
            next.fields[0] = f.clone();
            next.id = "other".into();
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), None);
            assert_eq!(p.renewed_edit(None, &f.key, 0), None);
        }
        for f in [
            plain,
            stable.clone().password(),
            stable.clone().off(true),
            stable.action(),
        ] {
            let mut next = Page::new("p", "").fields([f]);
            let p = Panel::new(next.clone());
            next.revision = 1;
            assert_eq!(p.renewed_edit(Some(&next), "duration", 0), None);
        }
    }

    #[test]
    fn stable_cursor_reorder_and_uneven_last_row() {
        let mut p = Panel::new(
            Page::new("t", "")
                .style(Style::Tiles)
                .fields((0..7).map(|i| Field::new(i.to_string(), ""))),
        );
        for key in [Nav::Right, Nav::Down, Nav::Down, Nav::Down] {
            p.step(key);
        }
        assert_eq!(p.index, 6);
        p.reveal(6, 2);
        assert_eq!(p.offset, 2);
        let mut next = p.page.clone();
        next.fields.reverse();
        p.replace(next);
        assert_eq!(p.index, 0);
        p.reveal(6, 2);
        assert_eq!(p.offset, 0);
    }
}
