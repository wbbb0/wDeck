//! Read-only overlay presentation. Settings edits a template, never a sample.
use crate::HudSample;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudLayout {
    #[default]
    Horizontal,
    Compact,
    Vertical,
}

impl HudLayout {
    pub const ALL: [Self; 3] = [Self::Horizontal, Self::Compact, Self::Vertical];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "单行",
            Self::Compact => "紧凑多行",
            Self::Vertical => "帧时曲线",
        }
    }

    pub fn capacity(self) -> usize {
        match self {
            Self::Horizontal => 4,
            Self::Compact | Self::Vertical => HudItem::ALL.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudDock {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteBadgeState {
    Waiting,
    Connected,
    Active,
    Paused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteBadge {
    pub service: u64,
    pub state: RemoteBadgeState,
    pub dock: HudDock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BadgeView {
    pub badge: RemoteBadge,
    pub ticket: u64,
    pub keyboard: Option<KeyboardEdge>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudItem {
    Fps,
    FrameTime,
    Gpu,
    GpuFrame,
    Cpu,
    Queue,
    Temperature,
    Battery,
    CpuTemperature,
    GpuTemperature,
}

impl HudItem {
    pub const ALL: [Self; 10] = [
        Self::Fps,
        Self::FrameTime,
        Self::Gpu,
        Self::GpuFrame,
        Self::Cpu,
        Self::Queue,
        Self::Temperature,
        Self::Battery,
        Self::CpuTemperature,
        Self::GpuTemperature,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Fps => "hud.fps",
            Self::FrameTime => "hud.frame_time",
            Self::Gpu => "hud.gpu",
            Self::GpuFrame => "hud.gpu_frame",
            Self::Cpu => "hud.cpu",
            Self::Queue => "hud.queue",
            Self::Temperature => "hud.temperature",
            Self::Battery => "hud.battery",
            Self::CpuTemperature => "hud.cpu_temperature",
            Self::GpuTemperature => "hud.gpu_temperature",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fps => "帧率",
            Self::FrameTime => "呈现间隔",
            Self::Gpu => "GPU 忙碌",
            Self::GpuFrame => "GPU 平均每帧",
            Self::Cpu => "最忙 CPU 线程",
            Self::Queue => "线程排队",
            Self::Temperature => "电池温度",
            Self::Battery => "电量",
            Self::CpuTemperature => "CPU 温度",
            Self::GpuTemperature => "GPU 温度",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HudConfig {
    pub enabled: bool,
    pub layout: HudLayout,
    pub dock: HudDock,
    /// Percentage of the background that shows through the HUD.
    pub transparency: u8,
    pub horizontal: Vec<HudItem>,
    pub compact: Vec<HudItem>,
    pub vertical: Vec<HudItem>,
}

impl Default for HudConfig {
    fn default() -> Self {
        use HudItem::*;
        Self {
            enabled: false,
            layout: HudLayout::default(),
            dock: HudDock::default(),
            transparency: Self::default_transparency(),
            horizontal: vec![Fps, Gpu, Cpu],
            compact: vec![Fps, FrameTime, Gpu, Cpu, Temperature, Battery],
            vertical: vec![Fps, FrameTime, Gpu, GpuFrame, Cpu, Queue],
        }
    }
}

impl HudConfig {
    pub const fn default_transparency() -> u8 {
        10
    }

    pub fn items(&self, layout: HudLayout) -> &[HudItem] {
        match layout {
            HudLayout::Horizontal => &self.horizontal,
            HudLayout::Compact => &self.compact,
            HudLayout::Vertical => &self.vertical,
        }
    }

    pub fn items_mut(&mut self, layout: HudLayout) -> &mut Vec<HudItem> {
        match layout {
            HudLayout::Horizontal => &mut self.horizontal,
            HudLayout::Compact => &mut self.compact,
            HudLayout::Vertical => &mut self.vertical,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HudEditor {
    pub layout: HudLayout,
    pub items: Vec<HudItem>,
    #[serde(default = "HudConfig::default_transparency")]
    pub transparency: u8,
}

impl HudEditor {
    pub fn tab(&self, action: &str) -> Option<HudLayout> {
        let [digit] = action.strip_prefix("hud.tab.")?.as_bytes() else {
            return None;
        };
        let target = *HudLayout::ALL.get(usize::from(digit.checked_sub(b'0')?))?;
        (target != self.layout).then_some(target)
    }
}

/// The only information about an underlying editor that a passive HUD needs.
/// This describes a painted area and cannot authorize keyboard input.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardEdge {
    Top,
    Bottom,
}

impl KeyboardEdge {
    pub fn shown(visible: bool, top: bool) -> Option<Self> {
        visible.then_some(if top { Self::Top } else { Self::Bottom })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HudView {
    pub layout: HudLayout,
    pub items: Vec<HudItem>,
    pub dock: HudDock,
    #[serde(default = "HudConfig::default_transparency")]
    pub transparency: u8,
    pub sample: HudSample,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<KeyboardEdge>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{receive, send, Event, EVENT_LIMIT};

    #[test]
    fn every_template_has_a_stable_unique_catalog_and_bounded_defaults() {
        let config = HudConfig::default();
        for (index, layout) in HudLayout::ALL.into_iter().enumerate() {
            assert_eq!(index, layout.index());
            let items = config.items(layout);
            assert!((1..=layout.capacity()).contains(&items.len()));
            for (pos, item) in items.iter().enumerate() {
                assert!(!items[..pos].contains(item));
                assert!(HudItem::ALL.contains(item));
            }
        }
        for item in HudItem::ALL {
            assert_eq!(
                HudItem::ALL
                    .iter()
                    .filter(|i| i.key() == item.key())
                    .count(),
                1
            );
        }
    }

    #[test]
    fn old_editor_messages_default_to_the_bottom_and_hidden_has_no_edge() {
        use crate::Command;
        let old = r#"{"Editor":{"token":9,"visible":true}}"#;
        let Command::Editor { visible, top, .. } = serde_json::from_str(old).unwrap() else {
            panic!("expected editor");
        };
        assert_eq!(
            KeyboardEdge::shown(visible, top),
            Some(KeyboardEdge::Bottom)
        );
        assert_eq!(KeyboardEdge::shown(true, true), Some(KeyboardEdge::Top));
        assert_eq!(KeyboardEdge::shown(false, true), None);
        let close = Command::Editor {
            token: 0,
            visible: false,
            top: false,
        };
        assert_eq!(
            serde_json::to_value(close).unwrap(),
            serde_json::json!({"Editor":{"token":0,"visible":false}})
        );
    }

    #[test]
    fn hud_projection_and_clear_round_trip_without_an_editing_permit() {
        let old: HudSample = serde_json::from_str(r#"{"temperature_tenths_c":351}"#).unwrap();
        assert_eq!(old.temperature_tenths_c, Some(351));
        assert_eq!(old.cpu_temperature_tenths_c, None);
        assert_eq!(old.gpu_temperature_tenths_c, None);
        let view = HudView {
            layout: HudLayout::Vertical,
            items: vec![
                HudItem::GpuTemperature,
                HudItem::CpuTemperature,
                HudItem::Temperature,
            ],
            dock: HudDock::BottomLeft,
            transparency: 35,
            keyboard: Some(KeyboardEdge::Top),
            sample: HudSample {
                cpu_temperature_tenths_c: Some(600),
                gpu_temperature_tenths_c: Some(560),
                ..old
            },
        };
        for expected in [Some(Box::new(view)), None] {
            let mut bytes = Vec::new();
            send(&mut bytes, &Event::Hud(expected.clone()), EVENT_LIMIT).unwrap();
            let Event::Hud(actual) = receive(&bytes[..], EVENT_LIMIT).unwrap() else {
                panic!("wrong HUD event");
            };
            assert_eq!(actual, expected);
        }
    }
}
