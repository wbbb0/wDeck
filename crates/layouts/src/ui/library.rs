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
            defaults: "layout.defaults".into(),
            presets: previews,
        }));
        Ok(model)
    }

    fn preview_bindings(&self, preset: &store::LayoutPreset) -> Vec<LayoutBinding> {
        self.map_parts(preset, false)
            .map(|part| {
                let (value, fn_value) = match part {
                    MapPart::Button(button) => {
                        if let Some(name) = views::button_role(self.system_keys(), preset, button) {
                            (name.into(), None)
                        } else {
                            let base = self.button_binding(preset, button, false);
                            let other = preset.fn_bindings.get(&button).filter(|b| **b != base);
                            (
                                self.preview_name(&base),
                                other.map(|b| self.preview_name(b)),
                            )
                        }
                    }
                    MapPart::Stick(right) => self.preview_stick(preset, right),
                };
                LayoutBinding {
                    key: part.key(),
                    value,
                    fn_value,
                }
            })
            .collect()
    }

    fn preview_name(&self, binding: &Binding) -> String {
        match binding {
            Binding::SwitchApplication { id } => self.applications.title(id),
            _ => views::binding_name(binding),
        }
    }

    fn preview_stick(&self, preset: &Preset, right: bool) -> (String, Option<String>) {
        let index = usize::from(right);
        let base = preset.stick_for_layer(index, false);
        let other = preset.stick_for_layer(index, true);
        let different = base.mode != other.mode
            || match base.mode {
                StickMode::Directions => {
                    preset.directions_for_layer(index, false)
                        != preset.directions_for_layer(index, true)
                }
                StickMode::Mouse | StickMode::Scroll => base.speed != other.speed,
                StickMode::Gamepad if preset.mode == OutputMode::MappedXbox => {
                    let side = StickSide::from_right(right);
                    preset.xbox_stick_for_layer(side, false)
                        != preset.xbox_stick_for_layer(side, true)
                }
                _ => false,
            };
        let output = |layer| match StickOutput::current(preset, right, layer) {
            StickOutput::Mode(StickMode::Mouse | StickMode::Scroll) => {
                views::stick_summary(preset.stick_for_layer(index, layer))
            }
            StickOutput::Custom => {
                groups::direction_values(preset.directions_for_layer(index, layer), |b| {
                    self.preview_name(b)
                })
            }
            _ => groups::stick_layer_value(preset, right, layer),
        };
        (output(false), different.then(|| output(true)))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(names: [&str; 2]) -> (Layouts, store::LayoutPreset) {
        let db = Connection::open_in_memory().unwrap();
        store::install_schema(&db).unwrap();
        let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
        ui.refresh_applications(
            &db,
            [
                ("one.desktop".into(), names[0].into()),
                ("two.desktop".into(), names[1].into()),
            ],
        )
        .unwrap();
        (ui, store::resolve(&db, store::DESKTOP_ID).unwrap().0)
    }

    fn switch(id: &str) -> Binding {
        Binding::SwitchApplication { id: id.into() }
    }

    #[test]
    fn same_title_different_targets_remain_distinct_in_the_preview() {
        let (ui, mut preset) = fixture(["工具", "工具"]);
        let button = Button::South;
        preset.value.bindings.insert(button, switch("one.desktop"));
        let preview = |preset: &store::LayoutPreset| {
            ui.preview_bindings(preset)
                .into_iter()
                .find(|b| b.key == "layout.button.South")
                .unwrap()
        };
        preset
            .value
            .fn_bindings
            .insert(button, switch("one.desktop"));
        assert!(preview(&preset).fn_value.is_none());
        preset
            .value
            .fn_bindings
            .insert(button, switch("two.desktop"));
        let row = preview(&preset);
        assert_eq!(row.value, "one.desktop · 工具");
        assert_eq!(row.fn_value.as_deref(), Some("two.desktop · 工具"));
    }

    #[test]
    fn custom_stick_preview_compares_resolved_directions_and_bounds_titles() {
        let (ui, mut preset) = fixture(["画图", &"音乐".repeat(1000)]);
        preset.value.left_stick.mode = StickMode::Directions;
        let up = Direction::Up.index();
        preset.value.stick_directions[0][up] = switch("one.desktop");
        let mut other = preset.stick_directions[0].clone();
        preset.value.fn_stick_directions[0] = Some(other.clone());
        assert!(ui.preview_stick(&preset, false).1.is_none());
        other[up] = switch("two.desktop");
        preset.value.fn_stick_directions[0] = Some(other);
        let (base, other) = ui.preview_stick(&preset, false);
        assert!(base.contains("上 画图"));
        let other = other.unwrap();
        assert!(other.contains("上 音乐") && other.contains('…'));
        assert!(other.chars().count() < 160);
    }
}
