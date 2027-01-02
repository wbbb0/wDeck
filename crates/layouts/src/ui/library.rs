use super::*;
use crate::speed::Speed;
use wdeck_protocol::{Emphasis, LayoutBinding, LayoutLibrary, LayoutPreview};

impl Layouts {
    pub(super) fn library_page(&self, db: &Connection) -> Result<Model> {
        let mut model = Model::page("layout.library", "按键布局管理");
        let mut layouts = store::library(db, self.allow_virtual_gamepad, true, |info, preset| {
            (
                info,
                views::mode_name(&preset),
                self.preview_bindings(&preset),
            )
        })?;
        // A stable partition retains the existing order within each section.
        layouts.sort_by_key(|(layout, _, _)| layout.base.is_none());
        let default = store::assigned_id(db, None)?.ok_or(LayoutError::Changed)?;
        let mut names = Vec::with_capacity(layouts.len());
        let mut ids = Vec::with_capacity(layouts.len());
        let mut previews = Vec::with_capacity(layouts.len());
        let mut group = None;
        for (layout, mode, bindings) in layouts {
            let id = layout.id;
            let builtin = layout.base.is_none();
            let key = format!("layout.preset.{id}");
            let mut field = Field::new(&key, &layout.name)
                .glyph(if layout.mode == OutputMode::KeyboardMouse {
                    "keyboard"
                } else {
                    "gamepad"
                })
                .note(mode)
                .child();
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
                bindings,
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
                model.add(
                    Field::new(&preview.more, "更多").menu(),
                    Action::Open(View::More(id.clone())),
                );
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
        self.map_parts(preset, self.preview_fn)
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
        m.add(
            Field::new("layout.copy", "复制并编辑").child(),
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
        let count = impact.games;
        let references = if preset.mode == OutputMode::MappedXbox {
            format!(
                "{count} 个游戏直接关联此预设或保存了它的覆盖。此预设的 Xbox 游戏覆盖也将删除。"
            )
        } else {
            format!("{count} 个游戏直接关联此预设。")
        };
        m.page.note = format!(
            "删除「{name}」？{references}直接关联的游戏将跟随默认布局。{}",
            if impact.is_default {
                "默认布局将恢复为桌面键鼠，原本跟随默认布局的游戏也会随之切换。"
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
}
