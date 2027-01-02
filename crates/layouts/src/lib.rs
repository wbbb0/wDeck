mod speed;
mod store;
mod ui;

use std::fmt;
pub use store::{
    apply_saved_calibrations, associate, copy, default_directions, delete, direction_title,
    install_schema, list, name, name_with_gamepad, preset, preset_with_gamepad, rename,
    system_shortcuts, validate_directions, Direction, DirectionBinding, LayoutInfo, LayoutPatch,
    LayoutSource, DESKTOP_ID, GAMEPAD_ID,
};
pub use ui::{LayoutEffect, LayoutSummary, Layouts, RuntimeLayout};

/// Shared selection for the editor and input worker. No hardware detection in either.
pub fn system_keys(device: wdeck_protocol::DeviceKind) -> wdeck_input::SystemKeys {
    use wdeck_input::SystemKeys;
    use wdeck_protocol::DeviceKind;
    match device {
        DeviceKind::PocketDs => SystemKeys::PocketDs,
        DeviceKind::Odin3 => SystemKeys::Odin3,
        DeviceKind::Ally | DeviceKind::Generic => SystemKeys::Generic,
    }
}

/// A session shortcut, independent of the default, per-install and run patches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinLayout {
    Xbox,
    Desktop,
}

impl BuiltinLayout {
    pub fn mode(self) -> wdeck_input::OutputMode {
        match self {
            Self::Xbox => wdeck_input::OutputMode::MappedXbox,
            Self::Desktop => wdeck_input::OutputMode::KeyboardMouse,
        }
    }

    pub fn preset(self, db: &rusqlite::Connection) -> Result<wdeck_input::Preset> {
        let id = match self {
            Self::Xbox => store::XBOX_ID,
            Self::Desktop => DESKTOP_ID,
        };
        Ok(store::resolve(db, id)?.0.value)
    }
}

pub type Result<T> = std::result::Result<T, LayoutError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutError {
    Database,
    InvalidOwner,
    InvalidName,
    DuplicateName,
    InvalidBinding,
    GamepadUnavailable,
    ReadOnly,
    Changed,
    Missing,
    InUse,
    TooMany,
    Calibration,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Database => "无法读取或保存布局",
            Self::InvalidOwner => "安装标识无效",
            Self::InvalidName => "请输入有效的布局名称",
            Self::DuplicateName => "已有同名布局",
            Self::InvalidBinding => "绑定或参数超出了当前布局的可用范围",
            Self::GamepadUnavailable => "当前会话未启用独立虚拟手柄输出",
            Self::ReadOnly => "内置布局可以复制后编辑",
            Self::Changed => "页面或布局已变化，请重新打开",
            Self::Missing => "布局或设备已经移除",
            Self::InUse => "布局已被默认设置、游戏或其他布局引用",
            Self::TooMany => "布局数量或继承层数已达上限",
            Self::Calibration => "还没有采集到完整的轴范围",
        })
    }
}

impl std::error::Error for LayoutError {}

impl From<rusqlite::Error> for LayoutError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Database
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn builtin_shortcuts_follow_mouse_speed_without_changing_the_association() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        install_schema(&db)?;
        let owner = Some("418f9558-7150-49ca-b2f9-a94650fcd2bd");
        associate(&db, owner, Some(GAMEPAD_ID), true)?;
        let saved = name_with_gamepad(&db, owner, true)?;
        speed::Speed {
            left: 1250,
            right: Some(850),
        }
        .save(&db, "")?;
        let mouse = BuiltinLayout::Desktop.preset(&db)?;
        assert_eq!(mouse.mode, BuiltinLayout::Desktop.mode());
        assert_eq!(mouse.left_stick.speed, 1250.);
        assert_eq!(mouse.right_stick.speed, 850.);
        assert_eq!(
            BuiltinLayout::Xbox.preset(&db)?.mode,
            BuiltinLayout::Xbox.mode()
        );
        assert_eq!(name_with_gamepad(&db, owner, true)?, saved);
        Ok(())
    }
}
