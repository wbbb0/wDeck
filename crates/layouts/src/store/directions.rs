use super::*;
use wdeck_input::{DirectionEntry, DirectionTable, SystemAction};

/// One instruction in an ordered, whole-table override.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionBinding {
    pub sequence: Vec<Button>,
    pub binding: Binding,
}

pub fn direction_title(action: SystemAction) -> Option<&'static str> {
    Some(match action {
        SystemAction::Switcher => "多任务",
        SystemAction::Previous => "上一个应用",
        SystemAction::ToggleKeyboard => TOUCH_KEYBOARD_LABEL,
        SystemAction::RemoteInput => REMOTE_INPUT_LABEL,
        SystemAction::Mute => "切换静音",
        SystemAction::DoNotDisturb => "免打扰",
        SystemAction::Home => "返回主页",
        SystemAction::SwitchApplication { .. } => "切换应用",
        _ => return None,
    })
}

pub fn default_directions() -> Vec<DirectionBinding> {
    use Button::{Down, Left, Right, Up};
    use SystemAction::{DoNotDisturb, Home, Mute, Previous, Switcher, ToggleKeyboard};
    [
        ([Up, Right, Down], Switcher),
        ([Up, Right, Left], Previous),
        ([Up, Left, Up], ToggleKeyboard),
        ([Down, Left, Down], Mute),
        ([Down, Left, Up], DoNotDisturb),
        ([Left, Up, Left], Home),
    ]
    .into_iter()
    .map(|(sequence, action)| DirectionBinding {
        sequence: sequence.to_vec(),
        binding: Binding::System { action },
    })
    .collect()
}

pub fn validate_directions(table: &[DirectionBinding]) -> Result<()> {
    // Bound before cloning any caller-provided sequences.
    if table.len() > DirectionTable::LIMIT
        || table
            .iter()
            .any(|row| !DirectionTable::STEPS.contains(&row.sequence.len()))
    {
        return Err(LayoutError::InvalidBinding);
    }
    for row in table {
        let valid = match &row.binding {
            Binding::System { action } => {
                direction_title(*action).is_some()
                    && !matches!(action, SystemAction::SwitchApplication { .. })
            }
            Binding::SwitchApplication { id } => wdeck_input::valid_application_id(id),
            _ => false,
        };
        if !valid {
            return Err(LayoutError::InvalidBinding);
        }
    }
    DirectionTable {
        entries: table
            .iter()
            .map(|row| DirectionEntry {
                sequence: row.sequence.clone(),
                keyboard: matches!(
                    row.binding,
                    Binding::System {
                        action: SystemAction::ToggleKeyboard
                    }
                ),
            })
            .collect(),
    }
    .validate()
    .map_err(|_| LayoutError::InvalidBinding)
}
