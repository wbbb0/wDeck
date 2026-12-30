//! A portable or Proton profile is published with one exchange. The emulator
//! also has unrelated files in its private root, so publish only its committed
//! save names. A persistent intent plus reversible renames covers interruption
//! between names. The install lock excludes readers throughout both protocols.
use super::*;
use crate::{
    snapshot::{read_record, write_record},
    RootIdentity,
};
use uuid::Uuid;
use wdeck_storage::fs::{remove_child, Identity};

pub(super) const RESERVATION: &str = "player-reservation";
pub(super) const CLEAN: &str = "player-clean";
const INTENT: &str = "intent";
const DONE: &str = "done";
pub(super) const LOCAL_CLEAR: &str = "player-local-clear";

pub(super) fn mark_clear(room: &Dir, clear: bool) -> Result<()> {
    match (room.has_name(LOCAL_CLEAR.as_ref())?, clear) {
        (false, true) => write_record(room, LOCAL_CLEAR, &true)?,
        (true, false) => {
            room.unlink(LOCAL_CLEAR.as_ref(), false)?;
            room.sync()?;
        }
        _ => {}
    }
    Ok(())
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Reservation {
    key: Uuid,
    stage: RootIdentity,
    parent: RootIdentity,
    #[serde(default)]
    local_clear: Option<bool>,
}

#[derive(Serialize, Deserialize)]
struct Item {
    name: String,
    before: Option<Identity>,
    after: Option<Identity>,
    published: Option<Digest32>,
}

fn content(parent: &Dir, name: &str, cancel: &Cancellation) -> Result<Option<Digest32>> {
    let Some(input) = optional(parent.read(name.as_ref()))? else {
        return Ok(None);
    };
    // Include the extra containing directory and location index. This proof
    // only protects recovery, never grants access to a new save location.
    let mut limits = crate::SaveLimits::default();
    limits.max_files += MAX_ROOTS * 66 + 2;
    limits.max_bytes = limits.max_bytes.saturating_add(64 * 1024 * 1024);
    limits.max_depth = 66;
    let mut tree = Tree::default();
    tree.scan(input, Path::new(name), limits, cancel)?;
    Ok(Some(tree.digest()?))
}

fn identity(parent: &Dir, name: &str) -> Result<Option<Identity>> {
    Ok(optional(parent.read(name.as_ref()))?
        .as_ref()
        .map(Identity::of)
        .transpose()?)
}

fn swap(
    from: &Dir,
    to: &Dir,
    name: &str,
    old: Option<Identity>,
    new: Option<Identity>,
) -> Result<()> {
    let entry = OsStr::new(name);
    match (old.is_some(), new.is_some()) {
        (true, true) => from.rename_exchange(entry, to, entry)?,
        (true, false) => from.rename_noreplace(entry, to, entry)?,
        (false, true) => to.rename_noreplace(entry, from, entry)?,
        (false, false) => return Err(changed()),
    }
    from.sync()?;
    to.sync()?;
    if identity(from, name)? != new || identity(to, name)? != old {
        return Err(changed());
    }
    Ok(())
}

fn valid(name: &str, emulator: bool) -> bool {
    if emulator {
        !name.contains(['/', '\\']) && crate::emulator::valid(&[name])
    } else {
        name == ACTIVE
    }
}

fn stage_name(id: Uuid) -> String {
    format!(".player-{id}")
}

pub(super) fn recover(room: &Dir, host: &Dir, emulator: bool) -> Result<()> {
    let mut cleaning = room.has_name(CLEAN.as_ref())?;
    if !cleaning && !room.has_name(RESERVATION.as_ref())? {
        return Ok(());
    }
    let record: Reservation = read_record(room, if cleaning { CLEAN } else { RESERVATION })?;
    if RootIdentity::from_dir(host)? != record.parent
        || (cleaning && room.has_name(RESERVATION.as_ref())?)
    {
        return Err(changed());
    }
    let stage_name = stage_name(record.key);
    let stage_name = OsStr::new(&stage_name);
    if let Some(stage) = optional(room.child(stage_name))? {
        stage.check_private()?;
        if RootIdentity::from_dir(&stage)? != record.stage {
            return Err(changed());
        }
        if !cleaning {
            if stage.has_name(DONE.as_ref())? {
                if read_record::<Uuid>(&stage, DONE)? != record.key {
                    return Err(changed());
                }
                if let Some(setting) = record.local_clear {
                    mark_clear(room, setting)?;
                }
            } else if stage.has_name(INTENT.as_ref())? {
                let items: Vec<Item> = read_record(&stage, INTENT)?;
                if items.len() > MAX_ROOTS || items.iter().any(|item| !valid(&item.name, emulator))
                {
                    return Err(unsafe_path());
                }
                let mut undo = Vec::new();
                for item in &items {
                    let live = identity(host, &item.name)?;
                    let pending = identity(&stage, &item.name)?;
                    if live == item.before && pending == item.after {
                        continue;
                    }
                    if live != item.after
                        || pending != item.before
                        || content(host, &item.name, &Cancellation::default())? != item.published
                    {
                        return Err(changed());
                    }
                    undo.push(item);
                }
                for item in undo.into_iter().rev() {
                    swap(host, &stage, &item.name, item.after, item.before)?;
                }
            }
            room.rename_noreplace(RESERVATION.as_ref(), room, CLEAN.as_ref())?;
            room.sync()?;
            cleaning = true;
        }
        remove_child(room, stage_name, 72)?;
        room.sync()?;
    }
    if !cleaning {
        return Err(changed());
    }
    room.unlink(CLEAN.as_ref(), false)?;
    room.sync()?;
    Ok(())
}

pub(super) fn publish(
    room: &Dir,
    host: &Dir,
    emulator: bool,
    local_clear: Option<bool>,
    cancel: &Cancellation,
    prepare: impl FnOnce(&Dir) -> Result<Vec<String>>,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let key = Uuid::new_v4();
    let name = stage_name(key);
    let stage = room.mkdir(name.as_ref(), 0o700)?;
    let record = Reservation {
        key,
        stage: RootIdentity::from_dir(&stage)?,
        parent: RootIdentity::from_dir(host)?,
        local_clear,
    };
    write_record(room, RESERVATION, &record)?;
    let result = (|| {
        let names = prepare(&stage)?;
        if names.len() > MAX_ROOTS {
            return Err(fail(SaveIssue::Limit, "too many save locations"));
        }
        let mut items = Vec::new();
        for name in names {
            if !valid(&name, emulator) {
                return Err(unsafe_path());
            }
            let before = identity(host, &name)?;
            let after = identity(&stage, &name)?;
            if before.is_some() || after.is_some() {
                let published = content(&stage, &name, cancel)?;
                items.push(Item {
                    name,
                    before,
                    after,
                    published,
                });
            }
        }
        write_record(&stage, INTENT, &items)?;
        verify()?;
        check_cancel(cancel)?;
        if RootIdentity::from_dir(&room.child(name.as_ref())?)? != record.stage {
            return Err(changed());
        }
        for item in items {
            if identity(host, &item.name)? != item.before {
                return Err(changed());
            }
            swap(host, &stage, &item.name, item.before, item.after)?;
            #[cfg(test)]
            if INTERRUPT.with(|flag| flag.replace(false)) {
                panic!("interrupted after publication");
            }
        }
        write_record(&stage, DONE, &key)?;
        Ok(())
    })();
    recover(room, host, emulator).map_err(|e| {
        e.context(crate::Failure(
            SaveIssue::RecoveryNeeded,
            "player data transaction needs recovery",
        ))
    })?;
    result
}

#[cfg(test)]
thread_local! { pub(super) static INTERRUPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
