//! Spatial selection is local to the UI. The session supplies the actions that
//! exist on this device and remains the sole owner of both layers of the draft.
use super::*;

mod geometry;
mod library;
use geometry::{parts, Face, Part};
use library::LayoutRail;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct MapFocus {
    face: Face,
    remembered: [String; 3],
    device: DeviceKind,
    library: Option<Box<LayoutRail>>,
}

impl MapFocus {
    fn current(&self, page: &Page) -> Option<Part> {
        let wanted = &self.remembered[self.face as usize];
        let mut candidates = self.selectable(page, self.face);
        candidates
            .clone()
            .find(|p| p.id == wanted)
            .or_else(|| candidates.next())
    }

    fn selectable<'a>(
        &self,
        page: &'a Page,
        face: Face,
    ) -> impl Iterator<Item = Part> + Clone + 'a {
        parts(self.device, face).filter(move |p| p.item(page).is_some())
    }

    fn select(&mut self, part: Part) {
        self.remembered[self.face as usize] = part.id.to_owned();
    }

    fn cycle(&mut self, page: &Page) {
        for _ in 0..3 {
            self.face = self.face.next();
            if self.current(page).is_some() {
                return;
            }
        }
    }

    fn move_cursor(&mut self, page: &Page, nav: Nav) {
        let Some(origin) = self.current(page) else {
            return;
        };
        let next = self
            .selectable(page, self.face)
            .filter_map(|p| {
                origin
                    .score(p, nav, self.face.aspect(self.device))
                    .map(|s| (p, s))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((part, _)) = next {
            self.select(part)
        }
    }

    fn action(&mut self, page: &Page, input: &Action) -> Option<String> {
        let current = self.current(page)?;
        let item = current.item(page)?;
        let key = match input {
            Action::Nav(n @ (Nav::Left | Nav::Right | Nav::Up | Nav::Down)) => {
                self.move_cursor(page, *n);
                return None;
            }
            Action::Nav(Nav::Lb) => {
                self.cycle(page);
                return None;
            }
            Action::Nav(Nav::Rb) => "layout.layer",
            Action::Nav(Nav::Lt) => "layout.options",
            Action::Nav(Nav::A) => current.id,
            Action::Nav(Nav::X) => &item.reset,
            Action::Click(action) => {
                let (op, id) = action.split_once(':')?;
                match op {
                    "map-face" if id == "next" => {
                        self.cycle(page);
                        return None;
                    }
                    "map-layer" if id == "next" => "layout.layer",
                    "map-face" => {
                        if let Some(face) = Face::ALL.into_iter().find(|face| {
                            face.id() == id && self.selectable(page, *face).next().is_some()
                        }) {
                            self.face = face;
                        }
                        return None;
                    }
                    "map-layer"
                        if matches!(
                            (id, page.device_map.as_ref()?.fn_layer),
                            ("fn", false) | ("base", true)
                        ) =>
                    {
                        "layout.layer"
                    }
                    "map" => {
                        let part = self.selectable(page, self.face).find(|p| p.id == id)?;
                        self.select(part);
                        part.id
                    }
                    "map-edit" if id == current.id => current.id,
                    "map-reset" if id == current.id => &item.reset,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (!key.is_empty() && page.field(key)?.checked("")).then(|| key.to_owned())
    }
}

impl Context {
    pub(super) fn map_input(&mut self, event: &Action) -> bool {
        let Some(panel) = self
            .remote
            .as_mut()
            .filter(|p| p.page.device_map.is_some() && self.local.is_none())
        else {
            return false;
        };
        // Save and back use standard guarded footer / session navigation.
        if matches!(event, Action::Nav(Nav::B | Nav::Y)) {
            return false;
        }
        let key = self.map_focus.action(&panel.page, event);
        if let Some(part) = self.map_focus.current(&panel.page) {
            panel.locate(part.id);
        }
        if let Some(key) = key {
            let revision = panel.page.revision;
            self.send(Command::Field {
                revision,
                key,
                value: String::new(),
            });
        }
        true
    }

    pub(super) fn map_hints(&self) -> Vec<Hint> {
        let Some(panel) = self.remote.as_ref() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if let Some(field) = panel.page.field("layout.options") {
            rows.push(hint(
                Nav::Lt,
                &field.label,
                Emphasis::Normal,
                field.disabled,
            ));
        }
        if let Some((field, tone)) = panel.footer(Nav::B) {
            rows.push(hint(Nav::B, &field.label, tone, field.disabled));
        }
        if let Some((f, tone)) = panel.footer(Nav::Y) {
            rows.push(hint(Nav::Y, &f.label, tone, f.disabled));
        }
        rows
    }

    pub(super) fn render_device_map(&mut self) -> bool {
        let Some(panel) = self.underlay.as_mut().or(self.remote.as_mut()) else {
            self.w.set_map_linked(false);
            self.w.set_map_visible(false);
            self.w.set_map_library(false);
            return false;
        };
        let page = &panel.page;
        let preview = page.layout_library.as_ref().and_then(|library| {
            let rail = self.map_focus.library.as_ref()?;
            Some((
                library,
                rail.selected(library)?,
                SharedString::from(rail.rows.field()?.label.as_str()),
                rail.permitted.contains("layout.layer"),
            ))
        });
        if preview.is_none() && page.device_map.is_none() {
            self.w.set_map_linked(false);
            self.w.set_map_visible(false);
            self.w.set_map_library(page.layout_library.is_some());
            return false;
        }
        // Sample the lazy Slint binding even on a static library frame, so
        // an immediate input after a page change sees the in-flight stage.
        let _ = self.w.get_map_stage();
        let previous = self.w.get_map_data();
        if !self.w.get_map_visible() {
            self.w.set_map_linked(false);
        } else if self.w.get_map_library() != preview.is_some() {
            self.w.set_map_linked(true);
        }
        self.w.set_map_library(page.layout_library.is_some());
        self.w.set_map_visible(true);
        let (device, fn_layer, can_layer) = if let Some((library, _, _, can_layer)) = &preview {
            (library.device, library.fn_layer, *can_layer)
        } else {
            let map = page.device_map.as_ref().unwrap();
            (
                map.device,
                map.fn_layer,
                page.field("layout.layer").is_some_and(|f| f.checked("")),
            )
        };
        if self.map_focus.device != device {
            self.map_focus = MapFocus {
                device,
                ..Default::default()
            };
        }
        if preview.is_none() && self.map_focus.current(page).is_none() {
            self.map_focus.cycle(page)
        }
        let face = self.map_focus.face;
        let current = if preview.is_none() {
            self.map_focus.current(page)
        } else {
            None
        };
        let mut data = MapData {
            body: match device {
                DeviceKind::PocketDs => "pocket",
                DeviceKind::Odin3 => "odin",
                DeviceKind::Ally => "ally",
                DeviceKind::Generic => "controller",
            }
            .into(),
            device: match device {
                DeviceKind::PocketDs => "Pocket DS",
                DeviceKind::Odin3 => "Odin 3",
                DeviceKind::Ally => "ROG Ally 系列",
                DeviceKind::Generic => "通用手柄",
            }
            .into(),
            view: face.id().into(),
            aspect: face.aspect(device),
            picking: preview.is_none() && page.field("layout.options").is_none(),
            can_layer,
            fn_layer,
            layer: if fn_layer { "Fn 层" } else { "基础层" }.into(),
            other_layer: if fn_layer { "基础层" } else { "Fn 层" }.into(),
            context: self.w.get_footer_context(),
            note: page.note.as_str().into(),
            ..previous
        };
        if let Some((_, preset, name, _)) = preview {
            data.preset = name;
            sync_rows(
                data.summary.clone(),
                library::summary(device, preset),
                |rows| data.summary = rows,
            );
        } else {
            let faces = Face::ALL
                .into_iter()
                .filter(|&f| self.map_focus.selectable(page, f).next().is_some())
                .map(|f| MapFace {
                    id: f.id().into(),
                    label: f.name().into(),
                })
                .collect();
            sync_rows(data.faces.clone(), faces, |rows| data.faces = rows);
        }
        let keys = parts(device, face)
            .map(|p| {
                let selected = current.is_some_and(|c| c.id == p.id);
                if selected {
                    let item = p.item(page).unwrap();
                    let field = page.field(p.id).unwrap();
                    data.current = p.id.into();
                    data.action_kind =
                        crate::panel::destination_kind(field.control.navigation()).into();
                    data.title = p.title.unwrap_or(&field.label).into();
                    data.badge = p.label.into();
                    data.value = field.value.as_str().into();
                    data.other = if !fn_layer && item.inherited {
                        "继承"
                    } else {
                        &item.other
                    }
                    .into();
                    data.inherited = fn_layer && item.inherited;
                    data.reset = !item.reset.is_empty()
                        && page.field(&item.reset).is_some_and(|f| f.checked(""));
                }
                let (cx, cy, cw) = p.callout.unwrap_or_default();
                MapKey {
                    cx,
                    cy,
                    cw,
                    id: p.id.into(),
                    tag: p.tag().into(),
                    label: p.label.into(),
                    shape: p.shape.into(),
                    x: p.x,
                    y: p.y,
                    w: p.w,
                    h: p.h,
                    locked: p.id.is_empty() || page.device_map.is_some() && p.item(page).is_none(),
                    selected,
                }
            })
            .collect();
        sync_rows(data.keys.clone(), keys, |rows| data.keys = rows);
        self.w.set_map_data(data);
        self.w.set_page(true);
        self.w.set_data(SheetData {
            title: page.title.as_str().into(),
            back_label: panel.header_back().into(),
            ..Default::default()
        });
        if let Some(part) = current {
            panel.locate(part.id);
        }
        true
    }
}
