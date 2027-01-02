//! Data that cannot round-trip through the older LayoutPatch JSON lives here.
//! Keep the field address and its actual old representation, independently of
//! unrelated edits to the owner, preset name or another binding.
//! Direction tables have no legacy field; their stable scope and base survive
//! old patch edits and revision changes, until that scope is deleted.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    kind: &'static str,
    subject: &'a str,
    base: &'a str,
}

impl<'a> Scope<'a> {
    pub(super) fn named(id: &'a str, base: &'a str) -> Self {
        Self {
            kind: "preset",
            subject: id,
            base,
        }
    }

    pub(super) fn owner(id: &'a str, mode: OutputMode) -> Self {
        let base = match mode {
            OutputMode::KeyboardMouse => "keyboard",
            OutputMode::Gamepad => "gamepad",
            OutputMode::MappedXbox => unreachable!("Xbox overrides have their own base"),
        };
        Self {
            kind: "owner",
            subject: id,
            base,
        }
    }

    pub(super) fn xbox(id: &'a str, base: &'a str) -> Self {
        Self {
            kind: "xbox",
            subject: id,
            base,
        }
    }

    fn path(self, entry: &Entry) -> Result<String> {
        let slot = entry.slot().path()?;
        Ok(if self.kind == "owner" {
            format!("$.{}.{slot}", self.base)
        } else {
            format!("$.{slot}")
        })
    }

    fn entries(self, db: &Connection) -> Result<Vec<Entry>> {
        let mut query = db.prepare_cached(
            "SELECT entry,path FROM wdeck_layout_actions_v1 WHERE kind=?1 AND subject=?2 AND base=?3",
        )?;
        let mut rows = query.query(params![self.kind, self.subject, self.base])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            if entries.len() >= Button::ALL.len() * 2 + 16 {
                return Err(LayoutError::Database);
            }
            let entry = decode(&row.get::<_, String>(0)?)?;
            if self.path(&entry)? != row.get::<_, String>(1)? {
                return Err(LayoutError::Database);
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    pub(super) fn load(self, db: &Connection, patch: &mut LayoutPatch) -> Result<()> {
        for entry in self.entries(db)? {
            entry.restore(patch);
        }
        patch.directions = self.load_directions(db)?;
        Ok(())
    }

    fn load_directions(self, db: &Connection) -> Result<Option<Vec<DirectionBinding>>> {
        let saved = db
            .query_row(
                "SELECT version,length(entries),entries FROM wdeck_layout_directions_v1
             WHERE kind=?1 AND subject=?2 AND base=?3",
                params![self.kind, self.subject, self.base],
                |row| {
                    let version: i64 = row.get(0)?;
                    let length: i64 = row.get(1)?;
                    if version != 1 || !(0..=32768).contains(&length) {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    row.get::<_, String>(2)
                },
            )
            .optional()?;
        saved
            .map(|json| {
                let table: Vec<DirectionBinding> = decode(&json)?;
                validate_directions(&table).map_err(|_| LayoutError::Database)?;
                Ok(table)
            })
            .transpose()
    }

    pub(super) fn clear(self, db: &Connection) -> Result<()> {
        let Self {
            kind,
            subject,
            base,
        } = self;
        db.execute(
            "DELETE FROM wdeck_layout_actions_v1 WHERE kind=?1 AND subject=?2 AND base=?3",
            params![kind, subject, base],
        )?;
        db.execute(
            "DELETE FROM wdeck_layout_directions_v1 WHERE kind=?1 AND subject=?2 AND base=?3",
            params![kind, subject, base],
        )?;
        Ok(())
    }

    pub(super) fn project(
        self,
        patch: &mut LayoutPatch,
        mode: OutputMode,
        prior: &LayoutPatch,
    ) -> Changes<'a> {
        let mut entries = Vec::new();
        if patch.inherited_down() {
            entries.push(Entry::LegacyDown);
        }
        patch.legacy_down = false;
        if mode == OutputMode::Gamepad {
            // The old Gamepad validator only allowed Fn+Up. Preserve even the
            // difference between an absent field and a pre-existing null.
            for key in Button::ALL.iter().copied().filter(|k| *k != Button::Up) {
                if let Some(value) = patch.fn_bindings.remove(&key) {
                    let was_null = prior.fn_bindings.get(&key) == Some(&None);
                    if was_null {
                        patch.fn_bindings.insert(key, None);
                    }
                    if value.is_some() || !was_null {
                        entries.push(Entry::GamepadFn(key, value, was_null));
                    }
                }
            }
        }
        visit_bindings(patch, |slot, binding| {
            if let Binding::SwitchApplication { id } = binding {
                entries.push(Entry::Application(slot, std::mem::take(id)));
                *binding = Binding::Disabled;
            }
        });
        Changes {
            scope: self,
            entries,
            directions: patch.directions.clone(),
        }
    }
}

pub(super) struct Changes<'a> {
    scope: Scope<'a>,
    entries: Vec<Entry>,
    directions: Option<Vec<DirectionBinding>>,
}

impl Changes<'_> {
    pub(super) fn save(self, db: &Transaction<'_>, revision: i64) -> Result<()> {
        let Scope {
            kind,
            subject,
            base,
        } = self.scope;
        self.scope.clear(db)?;
        for entry in self.entries {
            let path = self.scope.path(&entry)?;
            db.execute(
                "INSERT INTO wdeck_layout_actions_v1(kind,subject,base,path,revision,entry)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![kind, subject, base, path, revision, encode(&entry)?],
            )?;
        }
        if let Some(table) = self.directions {
            validate_directions(&table)?;
            db.execute(
                "INSERT INTO wdeck_layout_directions_v1(kind,subject,base,revision,version,entries)
                 VALUES(?1,?2,?3,?4,1,?5)",
                params![kind, subject, base, revision, encode(&table)?],
            )?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
enum Entry {
    Application(Slot, String),
    GamepadFn(Button, Option<Binding>, bool),
    LegacyDown,
}

impl Entry {
    fn slot(&self) -> Slot {
        match self {
            Self::Application(slot, _) => *slot,
            Self::GamepadFn(key, ..) => Slot::Fn(*key),
            Self::LegacyDown => Slot::Fn(Button::Down),
        }
    }

    fn restore(self, patch: &mut LayoutPatch) {
        match self {
            Self::Application(slot, id) => {
                if let Some(binding) = slot.binding(patch) {
                    if *binding == Binding::Disabled {
                        *binding = Binding::SwitchApplication { id };
                    }
                }
            }
            Self::GamepadFn(key, binding, was_null) => {
                if patch.fn_bindings.get(&key) == was_null.then_some(&None) {
                    patch.fn_bindings.insert(key, binding);
                }
            }
            Self::LegacyDown => {
                patch.legacy_down = true;
                patch.normalize_legacy_down();
            }
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Slot {
    Button(Button),
    Fn(Button),
    Stick {
        right: bool,
        layer: bool,
        direction: Direction,
    },
}

impl Slot {
    fn path(self) -> Result<String> {
        let (field, key) = match self {
            Self::Button(key) => ("bindings", encode(&key)?),
            Self::Fn(key) => ("fn_bindings", encode(&key)?),
            Self::Stick {
                right,
                layer,
                direction,
            } => (
                match (right, layer) {
                    (false, false) => "left_directions",
                    (true, false) => "right_directions",
                    (false, true) => "fn_left_directions",
                    (true, true) => "fn_right_directions",
                },
                encode(&direction)?,
            ),
        };
        Ok(format!("{field}.{key}"))
    }

    fn binding(self, patch: &mut LayoutPatch) -> Option<&mut Binding> {
        match self {
            Self::Button(key) => patch.bindings.get_mut(&key),
            Self::Fn(key) => patch.fn_bindings.get_mut(&key)?.as_mut(),
            Self::Stick {
                right,
                layer: false,
                direction,
            } => {
                let map = if right {
                    &mut patch.right_directions
                } else {
                    &mut patch.left_directions
                };
                map.get_mut(&direction)
            }
            Self::Stick {
                right,
                layer: true,
                direction,
            } => {
                let map = if right {
                    &mut patch.fn_right_directions
                } else {
                    &mut patch.fn_left_directions
                };
                map.as_mut()?.as_mut()?.get_mut(&direction)?.as_mut()
            }
        }
    }
}

impl LayoutPatch {
    /// A missing application can be retained at its original position, but not
    /// assigned to another binding. This check only runs on editor submission.
    pub(crate) fn new_applications_available(
        &self,
        old: &Self,
        available: impl Fn(&str) -> bool,
    ) -> bool {
        let mut previous = old.clone();
        let mut valid = true;
        visit_bindings(&mut self.clone(), |slot, binding| {
            if let Binding::SwitchApplication { id } = binding {
                valid &= matches!(slot.binding(&mut previous), Some(Binding::SwitchApplication { id: original }) if original == id)
                    || available(id);
            }
        });
        if let Some(table) = &self.directions {
            for row in table {
                if let Binding::SwitchApplication { id } = &row.binding {
                    valid &= old.directions.iter().flatten().any(|previous| {
                        matches!(&previous.binding, Binding::SwitchApplication { id: original } if original == id)
                    }) || available(id);
                }
            }
        }
        valid
    }
}

fn visit_bindings(patch: &mut LayoutPatch, mut visit: impl FnMut(Slot, &mut Binding)) {
    for key in Button::ALL.iter().copied() {
        for slot in [Slot::Button(key), Slot::Fn(key)] {
            if let Some(binding) = slot.binding(patch) {
                visit(slot, binding);
            }
        }
    }
    for right in [false, true] {
        for layer in [false, true] {
            for direction in Direction::ALL {
                let slot = Slot::Stick {
                    right,
                    layer,
                    direction,
                };
                if let Some(binding) = slot.binding(patch) {
                    visit(slot, binding);
                }
            }
        }
    }
}

pub(super) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS wdeck_layout_actions_v1 (
            kind TEXT NOT NULL,
            subject TEXT NOT NULL,
            base TEXT NOT NULL,
            path TEXT NOT NULL,
            revision INTEGER NOT NULL,
            entry TEXT NOT NULL,
            PRIMARY KEY(kind,subject,base,path)
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_directions_v1 (
            kind TEXT NOT NULL,
            subject TEXT NOT NULL,
            base TEXT NOT NULL,
            revision INTEGER NOT NULL,
            version INTEGER NOT NULL,
            entries TEXT NOT NULL,
            PRIMARY KEY(kind,subject,base)
        );",
    )?;
    // Old executables don't know about companion rows. Invalidate a changed
    // field at the original write, even if the user later recreates the same
    // placeholder before upgrading again. Never infer changes from a rename.
    for (table, column, scope) in [
        ("presets", "patch", "kind='preset' AND subject=OLD.id"),
        (
            "xbox_presets_v1",
            "patch",
            "kind='preset' AND subject=OLD.preset",
        ),
        ("owners", "patches", "kind='owner' AND subject=OLD.owner"),
        (
            "xbox_patches_v1",
            "patch",
            "kind='xbox' AND subject=OLD.owner AND base=OLD.base",
        ),
    ] {
        let direction_scope = match table {
            "owners" => "subject=OLD.owner AND kind IN ('owner','xbox')",
            "presets" => "(kind='preset' AND subject=OLD.id) OR (kind='xbox' AND base=OLD.id)",
            _ => scope,
        };
        let direction_delete = if table == "xbox_patches_v1" {
            // An old editor can delete an empty carrier while its owner and
            // base still exist. Direction tables have an independent lifetime.
            String::new()
        } else {
            format!(
                "CREATE TRIGGER IF NOT EXISTS wdeck_directions_delete_{table}_v1
                 AFTER DELETE ON wdeck_layout_{table}
                 BEGIN DELETE FROM wdeck_layout_directions_v1 WHERE {direction_scope}; END;"
            )
        };
        db.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS wdeck_actions_delete_{table}_v1
             AFTER DELETE ON wdeck_layout_{table}
             BEGIN DELETE FROM wdeck_layout_actions_v1 WHERE {scope}; END;
             {direction_delete}
             CREATE TRIGGER IF NOT EXISTS wdeck_actions_edit_{table}_v1
             AFTER UPDATE OF {column} ON wdeck_layout_{table}
             WHEN OLD.{column} IS NOT NEW.{column}
             BEGIN DELETE FROM wdeck_layout_actions_v1 WHERE {scope} AND (
                json_type(OLD.{column},path) IS NOT json_type(NEW.{column},path)
                OR json_extract(OLD.{column},path) IS NOT json_extract(NEW.{column},path)
                OR (json_extract(entry,'$')='LegacyDown' AND
                    json_type(NEW.{column},replace(path,'fn_bindings','bindings')) IS NULL));
             END;"
        ))?;
    }
    Ok(())
}

fn migrate_down(
    db: &Transaction<'_>,
    scope: Scope<'_>,
    patch: &LayoutPatch,
    base: &str,
    revision: i64,
) -> Result<()> {
    if !patch.bindings.contains_key(&Button::Down) || patch.fn_bindings.contains_key(&Button::Down)
    {
        return Ok(());
    }
    // Only an inherited *base* action needs protection. A parent's existing
    // Fn override must still win over the child's base binding.
    // Walk the unmodified rows so migration order cannot affect descendants.
    let mut current = base.to_owned();
    for _ in 0..=MAX_ANCESTORS {
        if matches!(current.as_str(), DESKTOP_ID | GAMEPAD_ID | XBOX_ID) {
            return Changes {
                scope,
                entries: vec![Entry::LegacyDown],
                directions: None,
            }
            .save(db, revision);
        }
        let parent = raw_row(db, &current)?;
        if parent.patch.fn_bindings.contains_key(&Button::Down) {
            return Ok(());
        }
        current = parent.base;
    }
    Err(LayoutError::TooMany)
}

pub(super) fn migrate(db: &Transaction<'_>) -> Result<()> {
    let mut presets = db.prepare("SELECT id FROM wdeck_layout_presets")?;
    for id in presets.query_map([], |row| row.get::<_, String>(0))? {
        let id = id?;
        let row = raw_row(db, &id)?;
        migrate_down(
            db,
            Scope::named(&id, &row.base),
            &row.patch,
            &row.base,
            row.revision,
        )?;
    }
    let mut owners = db.prepare("SELECT owner,preset,patches,revision FROM wdeck_layout_owners")?;
    let mut rows = owners.query([])?;
    let default = default_id(db)?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let selected: Option<String> = row.get(1)?;
        let patches: ModePatches = decode(&row.get::<_, String>(2)?)?;
        for mode in [OutputMode::KeyboardMouse, OutputMode::Gamepad] {
            let patch = patches.for_mode(mode);
            if !patch.bindings.contains_key(&Button::Down) {
                continue;
            }
            let selected = selected.as_deref().unwrap_or(&default);
            let base = if resolve_layout_unscaled(db, selected)?.preset.mode == mode {
                selected
            } else if mode == OutputMode::Gamepad {
                GAMEPAD_ID
            } else {
                DESKTOP_ID
            };
            migrate_down(db, Scope::owner(&id, mode), patch, base, row.get(3)?)?;
        }
    }
    let mut xbox = db.prepare(
        "SELECT x.owner,x.base,x.patch,o.revision FROM wdeck_layout_xbox_patches_v1 x
         JOIN wdeck_layout_owners o ON o.owner=x.owner",
    )?;
    let mut rows = xbox.query([])?;
    while let Some(row) = rows.next()? {
        let owner: String = row.get(0)?;
        let base: String = row.get(1)?;
        let patch: LayoutPatch = decode(&row.get::<_, String>(2)?)?;
        migrate_down(db, Scope::xbox(&owner, &base), &patch, &base, row.get(3)?)?;
    }
    Ok(())
}
