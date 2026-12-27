//! Seed a disposable Home with a real copy job poised at the confirmation page.
//! Compiled only by the offline recovery harness as a separate crate.
use anyhow::{anyhow, ensure, Result};
use rusqlite::Connection;
use std::{env, fs, path::PathBuf, time::Duration};
use wdeck_protocol::PickedPath;
use wdeck_workflow::{Installation, Outcome, Workflow};

fn reject_publish(
    _: &rusqlite::Transaction<'_>,
    _: &Installation,
    #[cfg(not(feature = "baseline"))] _: Option<&Installation>,
) -> Result<()> {
    unreachable!("fixture must stop before registration")
}

fn field(
    w: &mut Workflow,
    db: &Connection,
    key: &str,
    name: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let page = w.page(key).ok_or_else(|| anyhow!("no page"))?;
    ensure!(
        page.accepts(page.revision, name, value),
        "unexpected field {name}"
    );
    w.field(db, key, page.revision, name, value.into(), reject_publish)
}
fn main() -> Result<()> {
    let home = PathBuf::from(env::args_os().nth(1).unwrap()).canonicalize()?;
    ensure!(
        home.join(".wdeck-test").is_file() && env::var("WD_ISOLATED")? == "1",
        "use a disposable home"
    );
    let source = home.join("Downloads/SessionFixture");
    let data = home.join(".local/share/wdeck");
    let games = home.join("Games");
    fs::create_dir_all(source.parent().unwrap())?;
    fs::create_dir(&source)?;
    fs::write(source.join("game.exe"), b"not executed")?;
    let db = Connection::open(data.join("library.sqlite"))?;
    let mut w = Workflow::open(&db, games, data.join("art"))?;
    let created = w.add_from(
        &db,
        PickedPath {
            #[cfg(not(feature = "baseline"))]
            entry_hint: None,
            path: source,
            directory: true,
        },
    )?;
    let [Outcome::Show(draft)] = created.as_slice() else { anyhow::bail!("expected source draft") };
    field(&mut w, &db, draft, "mode", "1")?;
    let [Outcome::Show(key)]: [_; 1] = field(&mut w, &db, draft, "start", "")?
        .try_into()
        .map_err(|_| anyhow!("no task"))?
    else {
        anyhow::bail!("no task")
    };
    let review = if cfg!(feature = "baseline") {
        "metadata-next"
    } else {
        "art-next"
    };
    for _ in 0..64 {
        let page = w.page(&key).unwrap();
        if page.accepts(page.revision, review, "") {
            break;
        }
        let event = w.events().recv_timeout(Duration::from_secs(8))?;
        w.handle(&db, event, reject_publish)?;
    }
    if cfg!(feature = "baseline") {
        field(&mut w, &db, &key, "metadata-next", "")?;
    }
    field(&mut w, &db, &key, "art-next", "")?;
    ensure!(
        w.page(&key).unwrap().primary == "confirm",
        "fixture was not ready"
    );
    if cfg!(feature = "baseline") {
        field(&mut w, &db, &key, "destination", "SessionFixture")?;
    }
    Ok(())
}
