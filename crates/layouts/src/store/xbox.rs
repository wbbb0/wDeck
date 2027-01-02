use super::*;

pub(crate) const GAME_XBOX_ID: &str = "xbox-game";
pub(crate) const GAME_XBOX_NAME: &str = "Xbox 游戏覆盖";

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS wdeck_layout_xbox_presets_v1 (
        preset TEXT PRIMARY KEY,
        patch TEXT NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS wdeck_layout_remove_xbox
    AFTER DELETE ON wdeck_layout_presets
    BEGIN DELETE FROM wdeck_layout_xbox_presets_v1 WHERE preset=OLD.id; END;
    CREATE TABLE IF NOT EXISTS wdeck_layout_xbox_owners_v1 (
        owner TEXT PRIMARY KEY,
        owner_revision INTEGER NOT NULL,
        selected TEXT
    );
    CREATE TABLE IF NOT EXISTS wdeck_layout_xbox_patches_v1 (
        owner TEXT NOT NULL,
        base TEXT NOT NULL,
        patch TEXT NOT NULL,
        PRIMARY KEY(owner,base)
    );";

pub(super) fn is_xbox(db: &Connection, id: &str) -> Result<bool> {
    Ok(id == XBOX_ID || profile(db, id)?)
}

pub(crate) fn profile(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM wdeck_layout_xbox_presets_v1 WHERE preset=?1)",
        [id],
        |row| row.get(0),
    )?)
}

pub(super) fn profile_patch(db: &Connection, id: &str) -> Result<Option<LayoutPatch>> {
    db.query_row(
        "SELECT patch FROM wdeck_layout_xbox_presets_v1 WHERE preset=?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|patch| decode(&patch))
    .transpose()
}

pub(super) fn save_profile(db: &Connection, id: &str, patch: &LayoutPatch) -> Result<()> {
    db.execute(
        "INSERT INTO wdeck_layout_xbox_presets_v1(preset,patch) VALUES(?1,?2)
         ON CONFLICT(preset) DO UPDATE SET patch=excluded.patch",
        params![id, encode(patch)?],
    )?;
    Ok(())
}

fn patch(db: &Connection, owner: &str, base: &str) -> Result<LayoutPatch> {
    let owner = owner_id(owner)?;
    if owner_revision(db, &owner)? <= 0 || base != XBOX_ID && !profile(db, base)? {
        return Ok(LayoutPatch::default());
    }
    let saved = db
        .query_row(
            "SELECT patch FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1 AND base=?2",
            params![owner, base],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    // Older editors delete an empty JSON carrier. Direction-only overrides
    // belong to the still-live owner and base, independently of that carrier.
    let mut patch = saved
        .map(|saved| decode(&saved))
        .transpose()?
        .unwrap_or_default();
    Scope::xbox(&owner, base).load(db, &mut patch)?;
    Ok(patch)
}

fn save_choice(db: &Connection, owner: &str, revision: i64, selected: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT INTO wdeck_layout_choices(owner,native) VALUES(?1,1)
         ON CONFLICT(owner) DO UPDATE SET native=1",
        [owner],
    )?;
    db.execute(
        "INSERT INTO wdeck_layout_xbox_owners_v1(owner,owner_revision,selected)
         VALUES(?1,?2,?3)
         ON CONFLICT(owner) DO UPDATE SET owner_revision=excluded.owner_revision,
             selected=excluded.selected",
        params![owner, revision, selected],
    )?;
    Ok(())
}

fn owner_revision(db: &Connection, id: &str) -> Result<i64> {
    Ok(db
        .query_row(
            "SELECT revision FROM wdeck_layout_owners WHERE owner=?1",
            [owner_id(id)?],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

pub(crate) fn assigned(db: &Connection, id: &str) -> Result<String> {
    let revision = owner_revision(db, id)?;
    let selected = db
        .query_row(
            "SELECT selected FROM wdeck_layout_xbox_owners_v1 WHERE owner=?1 AND owner_revision=?2",
            params![owner_id(id)?, revision],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(selected.unwrap_or_else(|| XBOX_ID.into()))
}

pub(crate) fn has_game_override(db: &Connection, id: &str) -> Result<bool> {
    Ok(patch(db, id, XBOX_ID)? != LayoutPatch::default())
}

fn base_id(selected: &str) -> &str {
    if selected == GAME_XBOX_ID {
        XBOX_ID
    } else {
        selected
    }
}

pub(crate) fn select(db: &Connection, id: &str, preset: &str) -> Result<()> {
    let id = owner_id(id)?;
    let tx = db.unchecked_transaction()?;
    if preset != XBOX_ID {
        if preset == GAME_XBOX_ID {
            if !has_game_override(&tx, &id)? {
                return Err(LayoutError::Changed);
            }
        } else if !profile(&tx, preset)? {
            return Err(LayoutError::Missing);
        }
        let base = base_id(preset);
        resolve(&tx, base)?.0.apply(&patch(&tx, &id, base)?)?;
    }
    tx.execute(
        "INSERT INTO wdeck_layout_owners(owner) VALUES(?1)
         ON CONFLICT(owner) DO UPDATE SET revision=revision+1",
        [&id],
    )?;
    let revision = owner_revision(&tx, &id)?;
    save_choice(&tx, &id, revision, (preset != XBOX_ID).then_some(preset))?;
    tx.commit()?;
    Ok(())
}

pub(super) fn inherited(db: &Connection, owner: &str) -> Result<Option<String>> {
    if owner_preset(db, owner)?.is_some() {
        return Ok(None);
    }
    let default = default_id(db)?;
    Ok(is_xbox(db, &default)?.then_some(default))
}

fn effective_id(db: &Connection, owner: &str) -> Result<String> {
    if choice(db, owner)? == Some(true) {
        return assigned(db, owner);
    }
    Ok(inherited(db, owner)?.unwrap_or_else(|| XBOX_ID.into()))
}

pub(crate) fn configured(db: &Connection, id: &str) -> Result<ResolvedLayout> {
    let selected = effective_id(db, id)?;
    let mut layout = resolve_layout(db, base_id(&selected))?;
    if layout.preset.mode != OutputMode::MappedXbox {
        return Err(LayoutError::Changed);
    }
    if selected != XBOX_ID {
        layout.owner_patch = patch(db, id, base_id(&selected))?;
        layout.preset = layout.preset.apply_owner(&layout.owner_patch)?;
        if let Some(speed) = layout.speed {
            speed.apply(&mut layout.preset.value);
        }
    }
    if selected == GAME_XBOX_ID {
        layout.name = GAME_XBOX_NAME.into();
    }
    Ok(layout)
}

pub(crate) fn editor_base(db: &Connection, id: &str) -> Result<(LayoutPreset, LayoutPatch, i64)> {
    let selected = effective_id(db, id)?;
    let base = base_id(&selected);
    let patch = patch(db, id, base)?;
    let revision = owner_revision(db, id)?;
    Ok((resolve(db, base)?.0, patch, revision))
}

pub(crate) fn save_game_override(
    db: &Connection,
    id: &str,
    patch: LayoutPatch,
    expected: i64,
) -> Result<()> {
    let id = owner_id(id)?;
    let tx = db.unchecked_transaction()?;
    if !uses_xbox(&tx, &id)? || owner_revision(&tx, &id)? != expected {
        return Err(LayoutError::Changed);
    }
    let selected = effective_id(&tx, &id)?;
    let base = base_id(&selected);
    resolve(&tx, base)?.0.apply(&patch)?;
    let revision = expected.checked_add(1).ok_or(LayoutError::Changed)?;
    let mut patch = patch;
    let actions =
        Scope::xbox(&id, base).project(&mut patch, OutputMode::MappedXbox, &LayoutPatch::default());
    let empty = patch == LayoutPatch::default();
    if empty {
        tx.execute(
            "DELETE FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1 AND base=?2",
            params![&id, base],
        )?;
    } else {
        tx.execute(
            "INSERT INTO wdeck_layout_xbox_patches_v1(owner,base,patch) VALUES(?1,?2,?3)
             ON CONFLICT(owner,base) DO UPDATE SET patch=excluded.patch",
            params![&id, base, encode(&patch)?],
        )?;
    }
    actions.save(&tx, revision)?;
    let selected = match (base == XBOX_ID, empty) {
        (true, true) => None,
        (true, false) => Some(GAME_XBOX_ID),
        (false, _) => Some(base),
    };
    // The first saved Xbox override pins its base, even when the game
    // previously followed a default and had no owner row yet.
    tx.execute(
        "INSERT INTO wdeck_layout_owners(owner,revision) VALUES(?1,?2)
         ON CONFLICT(owner) DO UPDATE SET revision=excluded.revision",
        params![&id, revision],
    )?;
    if !empty || choice(&tx, &id)? == Some(true) {
        save_choice(&tx, &id, revision, selected)?;
    }
    tx.commit()?;
    Ok(())
}
