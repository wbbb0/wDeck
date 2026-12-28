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
}

impl HudItem {
    pub const ALL: [Self; 8] = [
        Self::Fps,
        Self::FrameTime,
        Self::Gpu,
        Self::GpuFrame,
        Self::Cpu,
        Self::Queue,
        Self::Temperature,
        Self::Battery,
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
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HudConfig {
    pub enabled: bool,
    pub layout: HudLayout,
    pub dock: HudDock,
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
            horizontal: vec![Fps, Gpu, Cpu],
            compact: vec![Fps, FrameTime, Gpu, Cpu, Temperature, Battery],
            vertical: vec![Fps, FrameTime, Gpu, GpuFrame, Cpu, Queue],
        }
    }
}

impl HudConfig {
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HudView {
    pub layout: HudLayout,
    pub items: Vec<HudItem>,
    pub dock: HudDock,
    pub sample: HudSample,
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
            assert_eq!(HudItem::ALL.iter().filter(|i| i.key() == item.key()).count(), 1);
        }
    }

    #[test]
    fn hud_projection_and_clear_round_trip_without_an_editing_permit() {
        let view = HudView {
            layout: HudLayout::Vertical,
            items: vec![HudItem::Gpu, HudItem::Cpu],
            dock: HudDock::BottomLeft,
            sample: HudSample::default(),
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
