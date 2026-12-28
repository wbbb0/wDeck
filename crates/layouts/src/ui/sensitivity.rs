use super::*;
use crate::speed::{Speed, DEFAULT};

impl Layouts {
    pub fn open_sensitivity(&mut self, db: &Connection) -> Result<LayoutEffect> {
        let mut effect = self.suspend();
        self.owner = None;
        self.view = View::SystemSpeed;
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }
    fn speed_target(&self) -> Result<&str> {
        match &self.view {
            View::Sensitivity(Some(id)) => Ok(id),
            View::SystemSpeed | View::Sensitivity(None) => Ok(""),
            _ => Err(LayoutError::Changed),
        }
    }
    pub(super) fn speed_page(&self, db: &Connection) -> Result<Model> {
        let id = self.speed_target()?;
        let global = Speed::global(db)?;
        let custom = Speed::load(db, id)?;
        let speed = custom.unwrap_or(global);
        let mut m = Model::page(
            "layout.speed",
            if id.is_empty() {
                "全局摇杆鼠标灵敏度"
            } else {
                "预设摇杆鼠标灵敏度"
            },
        );
        if !id.is_empty() {
            m.add(
                Field::new("mouse.inherit", "跟随全局")
                    .toggle(custom.is_none())
                    .default_value(true),
                Action::Speed,
            );
        }
        let inherited = !id.is_empty() && custom.is_none();
        let mut linked = Field::new("mouse.link", "左右摇杆联动")
            .toggle(speed.right.is_none())
            .off(inherited);
        if speed.right.is_some() {
            linked = linked.note(format!("联动后均为 {} px/s", speed.left));
        }
        m.add(linked, Action::Speed);
        let range = |key: &str, title: &str, v: i32, reset: i32| {
            // Legacy layouts allow arbitrary integer speeds, including 1–49.
            let fine = self
                .active
                .as_ref()
                .filter(|m| m.page.id == "layout.speed")
                .and_then(|m| m.page.field(key))
                .is_some_and(|f| {
                    matches!(f.control, wdeck_protocol::Control::Range { step: 1, .. })
                });
            let step = if !fine && v % 50 == 0 && reset % 50 == 0 {
                50
            } else {
                1
            };
            Field::new(key, title)
                .range(step, 4000, step, v)
                .default_value(reset)
                .off(inherited)
        };
        let reset = if id.is_empty() { DEFAULT } else { global.left };
        m.add(
            range(
                "mouse.left",
                if speed.right.is_some() {
                    "左摇杆 · px/s"
                } else {
                    "移动速度 · px/s"
                },
                speed.left,
                reset,
            ),
            Action::Speed,
        );
        if let Some(right) = speed.right {
            m.add(
                range(
                    "mouse.right",
                    "右摇杆 · px/s",
                    right,
                    if id.is_empty() {
                        DEFAULT
                    } else {
                        global.right.unwrap_or(global.left)
                    },
                ),
                Action::Speed,
            );
        }
        Ok(m)
    }
    pub(super) fn change_speed(&self, db: &Connection, key: &str, value: &str) -> Result<()> {
        let id = self.speed_target()?;
        let mut speed = Speed::resolve(db, id)?;
        let number = || {
            value
                .parse::<i32>()
                .map_err(|_| LayoutError::InvalidBinding)
        };
        match key {
            "mouse.inherit" if value == "true" => return Speed::inherit(db, id),
            "mouse.inherit" => speed = Speed::global(db)?,
            "mouse.link" => speed.right = (value == "false").then_some(speed.left),
            "mouse.left" => speed.left = number()?,
            "mouse.right" if speed.right.is_some() => speed.right = Some(number()?),
            _ => return Err(LayoutError::Changed),
        }
        speed.save(db, id)
    }
}
