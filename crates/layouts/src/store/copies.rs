//! Named copies keep their overrides against an immutable built-in.
//! Legacy chains remain readable until a referenced parent is edited or removed.
use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};

fn root(mode: OutputMode) -> &'static str {
    match mode {
        OutputMode::KeyboardMouse => DESKTOP_ID,
        OutputMode::MappedXbox => XBOX_ID,
        OutputMode::Gamepad => GAMEPAD_ID,
    }
}

fn stored_base(base: &str) -> &str {
    // Older clients must see an unavailable gamepad, never a partial Xbox map.
    if base == XBOX_ID {
        GAMEPAD_ID
    } else {
        base
    }
}

impl LayoutPatch {
    fn overlay(&mut self, next: Self) {
        // Preserve explicit resets and assignments equal to the built-in. A
        // diff of resolved values would silently lose these editing semantics.
        if next.inherited_down() {
            self.fn_bindings.remove(&Button::Down);
            self.legacy_down = true;
        }
        self.bindings.extend(next.bindings);
        self.fn_bindings.extend(next.fn_bindings);
        self.normalize_legacy_down();
        self.left_directions.extend(next.left_directions);
        self.right_directions.extend(next.right_directions);
        for (current, incoming) in [
            (&mut self.fn_left_directions, next.fn_left_directions),
            (&mut self.fn_right_directions, next.fn_right_directions),
        ] {
            match incoming {
                None => {}
                Some(None) => *current = Some(None),
                Some(Some(changes)) => current
                    .get_or_insert(None)
                    .get_or_insert_with(BTreeMap::new)
                    .extend(changes),
            }
        }
        self.left_stick = next.left_stick.or(self.left_stick);
        self.right_stick = next.right_stick.or(self.right_stick);
        self.triggers = next.triggers.or(self.triggers);
        self.fn_button = next.fn_button.or(self.fn_button);
        self.fn_left_stick = next.fn_left_stick.or(self.fn_left_stick);
        self.fn_right_stick = next.fn_right_stick.or(self.fn_right_stick);
        self.xbox_left = next.xbox_left.or(self.xbox_left);
        self.xbox_right = next.xbox_right.or(self.xbox_right);
        self.fn_xbox_left = next.fn_xbox_left.or(self.fn_xbox_left);
        self.fn_xbox_right = next.fn_xbox_right.or(self.fn_xbox_right);
        if next.directions.is_some() {
            self.directions = next.directions;
        }
    }
}

/// Draft and direct copy share one snapshot. Keep speed policy separate from
/// the raw stick records so a global follower remains a follower after saving.
pub(crate) fn copy_base(db: &Connection, source: &str) -> Result<(LayoutPreset, LayoutPatch)> {
    let layout = resolve_layout_unscaled(db, source)?;
    let mode = layout.preset.mode;
    let mut lower = resolve_layout_unscaled(db, root(mode))?.preset;
    let mut patch = LayoutPatch::default();
    for (_, layer) in layout.layers.into_iter().rev() {
        patch.overlay(layer);
    }
    let mut flattened = lower.clone().apply(&patch)?;
    flattened.preset_fn_keys.extend(patch.fn_keys());
    if flattened != layout.preset {
        return Err(LayoutError::Changed);
    }
    if mode.game_mappings() {
        Speed::resolve(db, source)?.apply(&mut lower.value);
    }
    Ok((lower, patch))
}

pub fn copy(
    db: &Connection,
    source: &str,
    name: &str,
    allow_virtual_gamepad: bool,
) -> Result<String> {
    create(db, source, name, allow_virtual_gamepad, None)
}

pub(crate) fn create(
    db: &Connection,
    source: &str,
    name: &str,
    allow_virtual_gamepad: bool,
    edited: Option<&LayoutPatch>,
) -> Result<String> {
    let tx = db.unchecked_transaction()?;
    let (lower, original) = copy_base(&tx, source)?;
    let mode = lower.mode;
    if mode == OutputMode::Gamepad && !allow_virtual_gamepad {
        return Err(LayoutError::GamepadUnavailable);
    }
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM wdeck_layout_presets", [], |row| {
        row.get(0)
    })?;
    if count >= MAX_CUSTOM {
        return Err(LayoutError::TooMany);
    }
    let name = normalize_name(name)?;
    let preset_id = Uuid::new_v4().to_string();
    let mut patch = edited.cloned().unwrap_or(original);
    lower.apply(&patch)?;
    let base = root(mode);
    let empty = LayoutPatch::default();
    let actions = Scope::named(&preset_id, base).project(&mut patch, mode, &empty);
    let xbox = mode == OutputMode::MappedXbox;
    tx.execute(
        "INSERT INTO wdeck_layout_presets(id,name,name_key,base,patch) VALUES(?1,?2,?3,?4,?5)",
        params![
            preset_id,
            name,
            name.to_lowercase(),
            stored_base(base),
            encode(if xbox { &empty } else { &patch })?
        ],
    )
    .map_err(constraint_error)?;
    if xbox {
        xbox::save_profile(&tx, &preset_id, &patch)?;
    }
    actions.save(&tx, 1)?;
    if let Some(speed) = Speed::load(&tx, source)? {
        speed.save(&tx, &preset_id)?;
    }
    if resolve(&tx, &preset_id)?.0.mode != mode {
        return Err(LayoutError::Changed);
    }
    tx.commit()?;
    Ok(preset_id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeleteImpact {
    pub(crate) games: usize,
    pub(crate) is_default: bool,
    snapshot: u64,
}

pub(crate) fn delete_impact(db: &Connection, id: &str) -> Result<DeleteImpact> {
    // A second editor can swap games or replace a dormant override without
    // changing the displayed count. Fingerprint the affected revisions in
    // stable order, retaining only one owner while the dialog is being built.
    let mut snapshot = DefaultHasher::new();
    id.hash(&mut snapshot);
    row(db, id)?.revision.hash(&mut snapshot);
    let default = default_id(db)?;
    default.hash(&mut snapshot);
    let mut query = db.prepare_cached(
        "SELECT o.owner,
             CASE WHEN c.native=1 THEN x.selected ELSE o.preset END IS ?1 AS active,
             p.patch, d.revision,
             (SELECT max(a.revision) FROM wdeck_layout_actions_v1 a
              WHERE a.kind='xbox' AND a.subject=o.owner AND a.base=?1)
         FROM wdeck_layout_owners o
         LEFT JOIN wdeck_layout_choices c USING(owner)
         LEFT JOIN wdeck_layout_xbox_owners_v1 x ON x.owner=o.owner AND x.owner_revision=o.revision
         LEFT JOIN wdeck_layout_xbox_patches_v1 p ON p.owner=o.owner AND p.base=?1
         LEFT JOIN wdeck_layout_directions_v1 d ON d.subject=o.owner AND d.kind='xbox' AND d.base=?1
         WHERE active OR p.owner IS NOT NULL OR d.subject IS NOT NULL
         ORDER BY o.owner",
    )?;
    let mut games = 0;
    let mut rows = query.query([id])?;
    while let Some(row) = rows.next()? {
        // Each join is unique per owner. A dormant patch has no revision of
        // its own, and changes to a different base also bump owner.revision.
        let owner: String = row.get(0)?;
        let active: bool = row.get(1)?;
        let patch: Option<String> = row.get(2)?;
        let directions: Option<i64> = row.get(3)?;
        let actions: Option<i64> = row.get(4)?;
        (owner, active, patch, directions, actions).hash(&mut snapshot);
        games += 1;
    }
    Ok(DeleteImpact {
        games,
        is_default: default == id,
        snapshot: snapshot.finish(),
    })
}

pub fn delete(db: &Connection, id: &str) -> Result<()> {
    delete_checked(db, id, delete_impact(db, id)?)
}

pub(crate) fn delete_checked(db: &Connection, id: &str, expected: DeleteImpact) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if delete_impact(&tx, id)? != expected {
        return Err(LayoutError::Changed);
    }
    detach_children(&tx, id)?;
    tx.execute(
        "UPDATE wdeck_layout_default SET preset=?2 WHERE preset=?1",
        params![id, DESKTOP_ID],
    )?;
    // A pre-choice legacy selection was already explicit. Retain its
    // first-launch answer when clearing the old preset reference.
    tx.execute(
        "INSERT INTO wdeck_layout_choices(owner,native)
            SELECT owner,0 FROM wdeck_layout_owners WHERE preset=?1
            ON CONFLICT(owner) DO NOTHING",
        [id],
    )?;
    // A private Xbox selection shadows the old keyboard selection. Clearing
    // that dormant reference must not invalidate the Xbox revision fence.
    tx.execute(
        "UPDATE wdeck_layout_owners SET preset=NULL,
             revision=revision + (NOT EXISTS (
                SELECT 1 FROM wdeck_layout_choices c
                WHERE c.owner=wdeck_layout_owners.owner AND c.native=1))
         WHERE preset=?1",
        [id],
    )?;
    let mut reset = tx.prepare(
        "UPDATE wdeck_layout_choices SET native=0 WHERE native=1 AND owner IN (
             SELECT x.owner FROM wdeck_layout_xbox_owners_v1 x
             JOIN wdeck_layout_owners o USING(owner)
             WHERE x.selected=?1 AND x.owner_revision=o.revision)
         RETURNING owner",
    )?;
    for owner in reset.query_map([id], |row| row.get::<_, String>(0))? {
        tx.execute(
            "UPDATE wdeck_layout_owners SET preset=NULL,revision=revision+1 WHERE owner=?1",
            [owner?],
        )?;
    }
    drop(reset);
    tx.execute(
        "DELETE FROM wdeck_layout_xbox_owners_v1 WHERE selected=?1",
        [id],
    )?;
    tx.execute(
        "DELETE FROM wdeck_layout_xbox_patches_v1 WHERE base=?1",
        [id],
    )?;
    tx.execute("DELETE FROM wdeck_layout_presets WHERE id=?1", [id])?;
    tx.commit()?;
    Ok(())
}

pub(super) fn detach_children(tx: &Transaction<'_>, id: &str) -> Result<()> {
    // Only direct children move. Their descendants still resolve through
    // the same child with its speed policy and all explicit resets intact.
    let children = tx
        .prepare("SELECT id FROM wdeck_layout_presets WHERE base=?1 LIMIT ?2")?
        .query_map(params![id, MAX_CUSTOM + 1], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if children.len() > MAX_CUSTOM as usize {
        return Err(LayoutError::TooMany);
    }
    for child in children {
        let (lower, patch) = copy_base(tx, &child)?;
        let original = raw_row(tx, &child)?;
        replace_patch(tx, &child, &original, root(lower.mode), lower.mode, patch)?;
    }
    Ok(())
}

pub(super) fn replace_patch(
    tx: &Transaction<'_>,
    id: &str,
    original: &PresetRow,
    base: &str,
    mode: OutputMode,
    mut patch: LayoutPatch,
) -> Result<()> {
    let actions = Scope::named(id, base).project(&mut patch, mode, &original.patch);
    let empty = LayoutPatch::default();
    let xbox = mode == OutputMode::MappedXbox;
    if xbox {
        xbox::save_profile(tx, id, &patch)?;
    }
    let changed = tx.execute(
        "UPDATE wdeck_layout_presets SET base=?2,patch=?3,revision=revision+1
         WHERE id=?1 AND revision=?4",
        params![
            id,
            stored_base(base),
            encode(if xbox { &empty } else { &patch })?,
            original.revision
        ],
    )?;
    if changed != 1 {
        return Err(LayoutError::Changed);
    }
    if base != original.base {
        Scope::named(id, &original.base).clear(tx)?;
    }
    actions.save(
        tx,
        original
            .revision
            .checked_add(1)
            .ok_or(LayoutError::Changed)?,
    )
}
