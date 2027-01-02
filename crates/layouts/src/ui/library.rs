use super::*;
use crate::speed::Speed;
use wdeck_protocol::{Emphasis, LayoutBinding, LayoutLibrary, LayoutPreview};

impl Layouts {
    pub(super) fn library_page(&self, db: &Connection) -> Result<Model> {
        let mut model = Model::page("layout.library", "按键布局管理");
        let mut layouts = store::library(db, self.allow_virtual_gamepad, true)?;
        // A stable partition retains the existing order within each section.
        layouts.sort_by_key(|layout| layout.base.is_none());
        let default = store::assigned_id(db, None)?.ok_or(LayoutError::Changed)?;
        let mut names = Vec::with_capacity(layouts.len());
        let mut ids = Vec::with_capacity(layouts.len());
        let mut previews = Vec::with_capacity(layouts.len());
        let mut group = None;
        for layout in layouts {
            let id = layout.id;
            let preset = store::resolve(db, &id)?.0;
            let builtin = layout.base.is_none();
            let key = format!("layout.preset.{id}");
            let mut field = Field::new(&key, &layout.name)
                .glyph(if layout.mode == OutputMode::KeyboardMouse {
                    "keyboard"
                } else {
                    "gamepad"
                })
                .note(views::mode_name(&preset))
                .action();
            if group != Some(builtin) {
                field = field.section(if builtin { "内置" } else { "我的预设" });
                group = Some(builtin);
            }
            let target = if builtin {
                EditTarget::New(id.clone())
            } else {
                EditTarget::Named(id.clone())
            };
            model.add(field, Action::Edit(target));
            let mut preview = LayoutPreview {
                key,
                bindings: self.preview_bindings(&preset),
                ..LayoutPreview::default()
            };
            if id != default {
                preview.set_default = format!("layout.default.{id}");
                model.button(
                    &preview.set_default,
                    "设为默认",
                    Action::Default(id.clone()),
                );
            }
            if !builtin {
                preview.more = format!("layout.more.{id}");
                model.button(&preview.more, "更多", Action::Open(View::More(id.clone())));
            }
            previews.push(preview);
            names.push(layout.name);
            ids.push(Some(id));
        }
        let index = ids
            .iter()
            .position(|id| id.as_ref() == Some(&default))
            .unwrap_or_else(|| {
                // Keep a temporarily unsupported legacy default until the user chooses a replacement.
                ids.push(None);
                names.push("当前配置不可用".into());
                ids.len() - 1
            });
        let speed = Speed::global(db)?;
        let summary = match speed.right {
            Some(right) => format!("{} · {} / {right} px/s", names[index], speed.left),
            None => format!("{} · {} px/s", names[index], speed.left),
        };
        model.page.push(
            Field::new("layout.defaults", "默认设置")
                .glyph("settings")
                .note(summary)
                .action(),
        );
        model.add(
            Field::new("layout.assign", "默认布局").choice(names, index),
            Action::Association(ids),
        );
        self.add_speed(db, &mut model)?;
        model.button("layout.layer", "切换预览层", Action::ChangeLayer);
        if let Some(created) = &self.selected {
            model.page.cursor = format!("layout.preset.{created}");
        } else if self
            .active
            .as_ref()
            .is_none_or(|model| matches!(model.page.id.as_str(), "layout.main" | "layout.delete"))
        {
            model.page.cursor = previews
                .get(index)
                .map_or_else(|| "layout.defaults".into(), |p| p.key.clone());
        }
        model.page.layout_library = Some(Box::new(LayoutLibrary {
            device: self.device,
            fn_layer: self.preview_fn,
            defaults: "layout.defaults".into(),
            presets: previews,
        }));
        Ok(model)
    }

    fn preview_bindings(&self, preset: &store::LayoutPreset) -> Vec<LayoutBinding> {
        let mut parts: Vec<_> = self.map_parts(preset, self.preview_fn).collect();
        parts.sort_by_key(|part| match part {
            MapPart::Stick(false) => 0,
            MapPart::Stick(true) => 1,
            MapPart::Button(Button::South) => 2,
            MapPart::Button(Button::East) => 3,
            MapPart::Button(Button::West) => 4,
            MapPart::Button(Button::North) => 5,
            _ => 6,
        });
        parts
            .into_iter()
            .map(|part| LayoutBinding {
                key: part.key(),
                value: match part {
                    MapPart::Stick(right)
                        if matches!(
                            StickOutput::current(preset, right, self.preview_fn),
                            StickOutput::Mode(StickMode::Mouse | StickMode::Scroll)
                        ) =>
                    {
                        views::stick_summary(
                            preset.stick_for_layer(usize::from(right), self.preview_fn),
                        )
                    }
                    _ => part.map_value(self, preset, self.preview_fn),
                },
                inherited: self.preview_fn
                    && !part.is_fn_source(preset)
                    && !part.has_fn_override(preset),
            })
            .collect()
    }

    pub(super) fn set_default(&self, db: &Connection, id: &str) -> Result<bool> {
        if store::assigned_id(db, None)?.as_deref() == Some(id) {
            return Ok(false);
        }
        store::select(db, None, Some(id), self.allow_virtual_gamepad, self.native)?;
        Ok(true)
    }

    pub(super) fn more_page(&self, db: &Connection, id: &str) -> Result<Model> {
        let mut m = Model::menu("layout.more", store::row(db, id)?.name);
        m.button(
            "layout.copy",
            "复制并编辑",
            Action::Edit(EditTarget::New(id.into())),
        );
        m.button(
            "layout.rename",
            "重命名",
            Action::Open(View::Rename(id.into())),
        );
        m.add(
            Field::new("layout.delete", "删除").action().danger(),
            Action::Open(View::Delete(id.into())),
        );
        Ok(m)
    }

    pub(super) fn delete_page(&self, db: &Connection, id: &str) -> Result<Model> {
        let (preset, name) = store::resolve(db, id)?;
        let impact = store::delete_impact(db, id)?;
        let mut m = Model::page("layout.delete", "删除预设");
        m.page.style = Style::Confirm;
        m.page.note = format!(
            "删除「{name}」？影响 {} 个游戏，关联此预设的游戏将跟随默认布局。{}{}",
            impact.games,
            if preset.mode == OutputMode::MappedXbox {
                "此预设的 Xbox 游戏覆盖也将删除。"
            } else {
                ""
            },
            if impact.is_default {
                "默认布局将恢复为桌面键鼠。"
            } else {
                "默认布局不变。"
            }
        );
        m.page.cursor = "layout.back".into();
        m.add(
            Field::new("layout.delete", "确认删除").confirm(Emphasis::Danger),
            Action::Delete(id.into(), impact),
        );
        Ok(m)
    }

    pub(super) fn copy_name(
        &self,
        db: &Connection,
        source: &str,
        name: Option<&str>,
    ) -> Result<String> {
        let layouts = store::library(db, true, true)?;
        let names: std::collections::HashSet<_> =
            layouts.iter().map(|p| p.name.to_lowercase()).collect();
        if let Some(name) = name {
            let name = store::normalize_name(name)?;
            return (!names.contains(&name.to_lowercase()))
                .then_some(name)
                .ok_or(LayoutError::DuplicateName);
        }
        let original = &layouts
            .iter()
            .find(|p| p.id == source)
            .ok_or(LayoutError::Missing)?
            .name;
        for n in 1..=names.len() + 1 {
            let suffix = if n == 1 {
                " 副本".into()
            } else {
                format!(" 副本 {n}")
            };
            let mut title: String = original.chars().take(64 - suffix.chars().count()).collect();
            title.push_str(&suffix);
            if !names.contains(&title.to_lowercase()) {
                return Ok(title);
            }
        }
        Err(LayoutError::DuplicateName)
    }
}
