//! Only confirmed library writes update this directory. Lookups never create a
//! maker, and an unconfirmed suggestion cannot rename another game's developer.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;
use wdeck_protocol::{name_key, search_key, source_key, GameDetails, Maker, SearchIndex};

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS library_makers (
            id TEXT PRIMARY KEY NOT NULL, name_key TEXT NOT NULL, data TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS library_maker_names ON library_makers(name_key);
        CREATE TABLE IF NOT EXISTS library_maker_sources (
            source TEXT NOT NULL, external_id TEXT NOT NULL,
            maker TEXT NOT NULL REFERENCES library_makers(id),
            PRIMARY KEY (source, external_id), UNIQUE (maker, source)
        );",
    )?;
    wdeck_protocol::prepare_search();
    Ok(())
}

pub fn list(db: &Connection) -> Result<Vec<Maker>> {
    let mut st = db.prepare("SELECT data FROM library_makers ORDER BY name_key,id")?;
    let rows = st.query_map([], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

/// The home projection sees newly adopted aliases on *all* credits for the
/// same maker, including installations whose immutable snapshot predates them.
pub fn aliases(db: &Connection) -> Result<HashMap<String, Vec<String>>> {
    Ok(list(db)?
        .into_iter()
        .filter(|m| !m.aliases.is_empty())
        .map(|m| (m.id, m.aliases))
        .collect())
}

/// The directory picker accepts partial names and readings. Unlike the
/// duplicate warning it has no similarity threshold, and cannot merge records.
pub fn search(db: &Connection, value: &str) -> Result<Vec<Maker>> {
    let query = search_key(value);
    let mut result = list(db)?;
    if !query.is_empty() {
        result.retain(|m| SearchIndex::new(m.names()).contains(&query));
    }
    Ok(result)
}

fn canonicalize(db: &Connection, mut incoming: Maker) -> Result<Maker> {
    incoming.name = incoming.name.trim().to_owned();
    ensure!(!incoming.name.is_empty(), "empty developer");
    let mut providers = BTreeMap::new();
    let mut id = incoming.id;
    if !id.is_empty() {
        Uuid::parse_str(&id).context("invalid developer ID")?;
    }
    for (provider, external) in incoming.sources {
        let source = source_key(&provider);
        let external = external.trim();
        if external.is_empty() || !matches!(source.as_str(), "vndb" | "steam" | "bangumi" | "igdb")
        {
            continue;
        }
        ensure!(
            providers
                .insert(source.clone(), external.to_owned())
                .is_none_or(|value| value == external),
            "conflicting provider identities"
        );
        let previous: Option<String> = db
            .query_row(
                "SELECT maker FROM library_maker_sources WHERE source=?1 AND external_id=?2",
                params![source, external],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing) = previous {
            ensure!(
                id.is_empty() || id == existing,
                "provider already belongs to another maker"
            );
            id = existing;
        }
    }

    // Legacy records carry a name only. Reuse an unambiguous exact spelling,
    // never a fuzzy match or homonym from a different provider. A deliberate
    // "create separately" is represented by the editor supplying a fresh UUID.
    let key = name_key(&incoming.name);
    if id.is_empty() && providers.is_empty() {
        let exact: Option<String> = db
            .query_row(
                "SELECT min(id) FROM library_makers WHERE name_key=?1 HAVING count(*)=1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(previous) = exact {
            id = previous;
        }
    }
    let data: Option<String> = db
        .query_row(
            "SELECT data FROM library_makers WHERE id=?1",
            [&id],
            |row| row.get(0),
        )
        .optional()?;
    let mut canonical = match data {
        Some(text) => serde_json::from_str::<Maker>(&text)?,
        None => Maker {
            id,
            name: incoming.name.clone(),
            ..Default::default()
        },
    };

    // The standard name is stable. Importing another localized credit must not
    // replace it; the UI explicitly selects which aliases to keep.
    for alias in incoming.aliases {
        canonical.add_alias(&alias);
    }
    for (source, external) in providers {
        ensure!(
            canonical
                .sources
                .get(&source)
                .is_none_or(|existing| *existing == external),
            "cannot change an existing provider ID"
        );
        canonical.sources.insert(source, external);
    }
    Ok(canonical)
}

// A local producer can have one ID per source and a source ID can point to
// only one local producer. Two uncommitted, anonymous makers have no stable
// identity yet, so serialize them when they propose the same external ID.
fn conflicts(a: &Maker, b: &Maker) -> bool {
    let same_local = !a.id.is_empty() && a.id == b.id;
    a.sources.iter().any(|(key, id)| {
        b.sources.iter().any(|(key_b, other)| {
            key.eq_ignore_ascii_case(key_b)
                && !id.is_empty()
                && !other.is_empty()
                && (id == other) != same_local
        })
    })
}

impl super::Workflow {
    /// The actor checks the same identities before dispatching work and
    /// reserving the task. No draft writes, even in a rolled-back transaction.
    pub(super) fn check_makers(&self, db: &Connection, key: &str) -> Result<bool> {
        use super::Step;
        let pending = self
            .tasks
            .iter()
            .filter(|(k, t)| {
                *k != key
                    && !matches!(
                        t.step,
                        Step::Done | Step::Cancelling | Step::TrashConfirm | Step::Trashing
                    )
                    && (t.editor.frozen
                        || t.step == Step::Publishing
                        || self.operations.contains_key(*k)
                        || t.relocation.as_ref().is_some_and(|g| g.managed.is_some()))
            })
            .flat_map(|(_, t)| credits(&t.maker, &t.details))
            .collect::<Vec<_>>();
        let mut checked = Vec::new();
        let task = &self.tasks[key];
        for entry in credits(&task.maker, &task.details) {
            if entry.name.trim().is_empty() {
                continue;
            }
            let current = match canonicalize(db, entry) {
                Ok(maker) => maker,
                Err(error) if error.is::<rusqlite::Error>() || error.is::<serde_json::Error>() => {
                    return Err(error)
                }
                Err(_) => return Ok(false),
            };
            // save() also resolves a plain developer string by exact name.
            // While that spelling is reserved, another write could add the
            // first match or make an existing single match ambiguous.
            if pending.iter().any(|other| {
                conflicts(&current, other)
                    || (other.id.is_empty()
                        && other.sources.is_empty()
                        && name_key(&current.name) == name_key(&other.name))
            }) || checked.iter().any(|other| conflicts(&current, other))
            {
                return Ok(false);
            }
            checked.push(current);
        }
        Ok(true)
    }
}

/// Bind delayed publication to the same directory decisions the editor saw.
/// An anonymous credit that acquired an identity meanwhile needs review too.
pub(super) fn bindings(
    db: &Connection,
    developer: &str,
    details: &GameDetails,
) -> Result<Vec<String>> {
    Ok(resolved_credits(db, developer, details)?
        .into_iter()
        .map(|maker| maker.id)
        .collect())
}

pub(super) fn resolved_credits(
    db: &Connection,
    developer: &str,
    details: &GameDetails,
) -> Result<Vec<Maker>> {
    credits(developer, details)
        .into_iter()
        .filter(|m| !m.name.trim().is_empty())
        .map(|m| canonicalize(db, m))
        .collect()
}

fn credits(developer: &str, details: &GameDetails) -> Vec<Maker> {
    let name = developer.trim();
    if name.is_empty() {
        return Vec::new();
    }
    if details
        .makers
        .first()
        .is_none_or(|m| name_key(&m.name) != name_key(name))
    {
        return vec![Maker {
            name: name.to_owned(),
            ..Default::default()
        }];
    }
    details.makers.clone()
}

fn resolve(db: &Connection, incoming: Maker) -> Result<Maker> {
    let mut canonical = canonicalize(db, incoming)?;
    if canonical.id.is_empty() {
        canonical.id = Uuid::new_v4().to_string();
    }
    db.execute(
        "INSERT INTO library_makers (id,name_key,data) VALUES (?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET data=excluded.data WHERE data<>excluded.data",
        params![
            canonical.id,
            name_key(&canonical.name),
            serde_json::to_string(&canonical)?
        ],
    )?;
    for (provider, external) in &canonical.sources {
        db.execute(
            "INSERT INTO library_maker_sources (source,external_id,maker) VALUES (?1,?2,?3)
                    ON CONFLICT (source,external_id) DO NOTHING",
            params![provider, external, canonical.id],
        )?;
    }
    Ok(canonical)
}

/// Called inside the same transaction that commits the installation. Do not
/// mutate historical records as a side effect of adopting a new alias.
pub fn save(db: &Connection, developer: &str, details: &mut GameDetails) -> Result<()> {
    let incoming = credits(developer, details);
    let mut resolved: Vec<Maker> = Vec::new();
    for maker in incoming {
        if maker.name.trim().is_empty() {
            continue;
        }
        let current = resolve(db, maker)?;
        if let Some(previous) = resolved.iter_mut().find(|p| p.id == current.id) {
            *previous = current;
        } else {
            resolved.push(current);
        }
    }
    details.makers = resolved;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maker(name: &str, source: &str, id: &str) -> Maker {
        Maker {
            name: name.to_owned(),
            sources: [(source.into(), id.into())].into(),
            ..Default::default()
        }
    }

    #[test]
    fn aliases_are_global_but_draft_and_rollback_leave_no_entry() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let mut draft = GameDetails {
            makers: vec![maker("朝凪社", "VNDB", "p231")],
            ..Default::default()
        };
        assert!(list(&db)?.is_empty());
        let tx = db.unchecked_transaction()?;
        save(&tx, "朝凪社", &mut draft)?;
        tx.rollback()?;
        assert!(list(&db)?.is_empty());
        save(&db, "朝凪社", &mut draft)?;
        let id = draft.makers[0].id.clone();
        draft.makers[0].add_alias("Asanagi");
        draft.makers[0].sources.insert("igdb".into(), "31".into());
        save(&db, "朝凪社", &mut draft)?;
        let found = resolve(&db, maker("Asanagi", "IGDB", "31"))?;
        assert_eq!(found.id, id);
        assert_eq!(found.aliases, ["Asanagi"]);
        assert_eq!(found.sources.len(), 2);
        assert_eq!(list(&db)?.len(), 1);
        assert_eq!(search(&db, "nagi")?[0].id, id);
        assert_eq!(search(&db, "朝")?[0].id, id);
        assert_eq!(search(&db, "　")?.len(), 1);
        assert!(search(&db, "unrelated")?.is_empty());
        save(&db, "", &mut draft)?;
        assert!(draft.makers.is_empty());
        assert_eq!(list(&db)?.len(), 1);
        Ok(())
    }

    #[test]
    fn exact_legacy_names_can_repeat_but_fuzzy_names_never_merge() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let mut old = GameDetails::default();
        save(&db, "Ｋｅｙ", &mut old)?;
        let mut next = GameDetails::default();
        save(&db, "Key", &mut next)?;
        assert_eq!(old.makers[0].id, next.makers[0].id);
        let mut a = maker("Key", "vndb", "p91");
        let b = maker("Key", "vndb", "p92");
        let d = resolve(&db, a.clone())?;
        let e = resolve(&db, b.clone())?;
        assert_ne!(e.id, d.id);
        a.id = e.id;
        assert!(resolve(&db, a).is_err());
        assert_eq!(list(&db)?.len(), 3);
        Ok(())
    }

    #[test]
    fn pending_publication_holds_external_ids_until_a_confirmed_result() -> Result<()> {
        use crate::{Step, Task, Workflow};
        let db = Connection::open_in_memory()?;
        let temp = tempfile::tempdir()?;
        let mut workflow =
            Workflow::open(&db, temp.path().join("games"), temp.path().join("images"))?;
        let mut a = Task::new(temp.path().into());
        let mut b = a.clone();
        let mut x = maker("A", "vndb", "p10");
        let mut y = maker("B", "VNDB", "p10");
        x.id = Uuid::new_v4().to_string();
        y.id = Uuid::new_v4().to_string();
        a.maker = x.name.clone();
        b.maker = y.name.clone();
        a.details.makers = vec![x.clone()];
        b.details.makers = vec![y.clone()];
        a.step = Step::Publishing;
        workflow.tasks.insert("a".into(), a);
        workflow.tasks.insert("b".into(), b);
        assert!(!workflow.check_makers(&db, "b")?);
        assert!(list(&db)?.is_empty());
        workflow.tasks.get_mut("a").unwrap().step = Step::Done;
        assert!(workflow.check_makers(&db, "b")?);
        resolve(&db, x.clone())?;
        assert!(!workflow.check_makers(&db, "b")?);
        assert_eq!(list(&db)?, vec![x.clone()]);
        assert!(!conflicts(&x, &x));
        y.id = x.id.clone();
        y.sources.insert("VNDB".to_owned(), "p20".to_owned());
        assert!(conflicts(&x, &y));
        Ok(())
    }
}
