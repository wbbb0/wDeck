use super::*;
use wdeck_browse::{Snapshot, SteamLocations};
use wdeck_storage::{file_actions::ListedDirectory, fs::Dir};

pub(super) struct Directory {
    pub location: Location,
    pub target: Option<Arc<Checked>>,
    pub hidden: bool,
    pub cursor: usize,
    pub home: PathBuf,
    pub root: PathBuf,
    pub libraries: Arc<Vec<wdeck_launcher::SteamLibrary>>,
}

struct Cached {
    request: u64,
    step: u64,
    path: PathBuf,
    hidden: bool,
    binding: Option<ListedDirectory>,
    snapshot: Snapshot,
}

#[derive(Default)]
pub(super) struct Browser(Option<Cached>);

fn destination(root: &Path, origin: &RootIdentity, path: &Path) -> Result<(PathBuf, Dir)> {
    let relative = path.strip_prefix(root).context("请选择游戏目录内的位置")?;
    let mut dir = origin.open_verified(root)?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("安装位置无效")
        };
        dir = dir.child(name)?;
    }
    Ok((relative.into(), dir))
}

fn verify(check: &Check) -> Result<PathBuf> {
    ensure!(check.directory() && !check.remote, "请选择本地目录");
    Ok(check
        .clone()
        .verify()
        .context("目录已变化，请重新选择")?
        .path)
}

pub(super) fn choose(target: &Checked, check: Check) -> Result<Destination> {
    let path = verify(&check)?;
    let (relative, dir) = destination(target.path(), target.origin(), &path)?;
    let origin = RootIdentity::from_dir(&dir)?;
    ensure!(
        verify(&check)? == path && RootIdentity::capture(&path)? == origin,
        "安装位置已改变"
    );
    Ok((!relative.as_os_str().is_empty()).then_some((relative, origin)))
}

impl Browser {
    pub(super) fn page(
        &mut self,
        ticket: PatchTicket,
        job: Directory,
        live: &dyn Fn() -> bool,
    ) -> Result<Rows> {
        let Directory {
            location,
            target,
            hidden,
            cursor,
            home,
            root,
            libraries,
        } = job;
        let path = location.path;
        let locations = path.as_os_str().is_empty();
        ensure!(!wdeck_browse::uses_remote_lane(&path), "补丁只支持本地目录");
        let entering = location
            .check
            .as_ref()
            .filter(|c| c.listed_directory().is_none());
        if let Some(check) = entering {
            ensure!(verify(check)? == path, "选择的目录已改变");
        }
        // A previously visited directory may have gained or lost entries.
        // Bind the fresh scan to the same directory and mount, never reuse a
        // stale row or carry its authority into the replacement snapshot.
        let binding = if locations {
            None
        } else {
            let dir = match &target {
                Some(game) => destination(game.path(), game.origin(), &path)?.1,
                None => Dir::open(&path)?,
            };
            let now = ListedDirectory::from_dir(&dir)?;
            if let Some(check) = &location.check {
                ensure!(!check.remote && check.path() == path, "选择的目录已改变");
                if let Some(previous) = check.listed_directory() {
                    ensure!(previous.same_directory(now), "选择的目录已改变");
                }
            }
            Some(now)
        };
        let request = BrowseRequest {
            path: path.clone(),
            serial: ticket.revision,
            browser: ticket.request,
            hidden,
            start: cursor,
            ..Default::default()
        };
        // A page turn reuses the same sorted rows. A changed binding is never
        // used to re-interpret an index picked from the previous directory.
        if !self.0.as_ref().is_some_and(|old| {
            old.request == ticket.request
                && old.step == ticket.step
                && old.path == path
                && old.hidden == hidden
                && old.binding == binding
                && entering.is_none()
        }) {
            let steam = if locations {
                SteamLocations::discover_while(
                    libraries.iter().map(|library| library.root.as_path()),
                    live,
                )
            } else {
                SteamLocations::default()
            };
            let mut snapshot = wdeck_browse::scan_with_locations(
                &request,
                &home,
                &root,
                &steam,
                std::env::var("USER").ok().as_deref(),
                live,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            if target.is_some() {
                snapshot.directories_only();
            }
            self.0 = Some(Cached {
                request: ticket.request,
                step: ticket.step,
                path: path.clone(),
                hidden,
                binding,
                snapshot,
            });
        }
        let snapshot = &self.0.as_ref().context("目录快照不可用")?.snapshot;
        let page = snapshot.page(&request);
        ensure!(page.error.is_empty(), "{}", page.error);
        ensure!(!page.truncated, "目录项目过多，请缩小范围后重试");
        let proof = if locations {
            None
        } else {
            let (scanned, _) = snapshot.page_rows(&page).context("无法核实本地目录")?;
            if let Some(before) = binding {
                ensure!(
                    before == scanned && ListedDirectory::from_dir(&Dir::open(&path)?)? == scanned,
                    "目录已变化，请重新选择"
                );
            }
            Some(PickPage::from_snapshot(&page, snapshot).context("请选择本地目录")?)
        };
        if let Some(check) = entering {
            ensure!(verify(check)? == path, "选择的目录已变化");
        }
        let current = proof
            .as_ref()
            .and_then(|proof| proof.choice(FileChoice::Current));
        let entries = page
            .entries
            .into_iter()
            .enumerate()
            .map(|(i, item)| {
                let check = proof
                    .as_ref()
                    .and_then(|proof| proof.choice(FileChoice::Row(i)));
                let selectable = check.as_ref().is_some_and(usable);
                let location = Location {
                    path: path.join(item.path),
                    check,
                };
                let row = PatchRow {
                    name: item.name,
                    detail: item.detail,
                    directory: item.directory,
                    selectable,
                    selected: false,
                };
                Entry { row, location }
            })
            .collect();
        Ok(Rows {
            path,
            start: page.start,
            total: page.total,
            entries,
            current,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn target_cannot_escape_through_a_parent_or_link() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("Game");
        fs::create_dir_all(root.join("Data"))?;
        fs::create_dir(tmp.path().join("Other"))?;
        symlink(tmp.path().join("Other"), root.join("link"))?;
        let origin = RootIdentity::capture(&root)?;
        assert_eq!(
            destination(&root, &origin, &root.join("Data"))?.0,
            Path::new("Data")
        );
        for path in [
            root.join("link"),
            root.join("../Other"),
            tmp.path().join("Other"),
        ] {
            assert!(destination(&root, &origin, &path).is_err());
        }
        fs::rename(&root, tmp.path().join("before"))?;
        fs::create_dir_all(root.join("Data"))?;
        assert!(destination(&root, &origin, &root.join("Data")).is_err());
        Ok(())
    }

    #[test]
    fn listing_preserves_ordinary_proof_and_rejects_changed_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for i in 0..120 {
            fs::create_dir(root.join(format!("Data{i:03}")))?;
        }
        fs::write(root.join("test.zip"), b"zip")?;
        fs::write(root.join("note.txt"), b"note")?;
        let mut browser = Browser::default();
        let job = |cursor| Directory {
            location: Location {
                path: root.into(),
                check: None,
            },
            target: None,
            hidden: false,
            cursor,
            home: root.into(),
            root: root.into(),
            libraries: Arc::default(),
        };
        let page = browser.page(PatchTicket::default(), job(119), &|| true)?;
        assert!(page.start > 0);
        assert_eq!(page.total, 122);
        assert!(page.entries[119 - page.start].row.selectable);
        assert!(!page.entries[120 - page.start].row.selectable);
        assert!(page.entries[121 - page.start].row.selectable);
        let check = page.entries[119 - page.start]
            .location
            .check
            .as_ref()
            .unwrap();
        assert_eq!(verify(check)?, root.join("Data119"));
        fs::rename(root.join("Data119"), root.join("old"))?;
        fs::create_dir(root.join("Data119"))?;
        assert!(verify(check).is_err());
        Ok(())
    }
}
