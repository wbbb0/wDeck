//! Network selection is separate from the local picker. The storage job
//! always refers to its own local artifact, including during recovery.
use super::*;
use wdeck_protocol::{ConnectionInfo, NetworkError, RemoteSource};
use wdeck_remote::{Client, DirectoryListing, Pool, Reader};

/// The preview and both download checks must agree about the selected family,
/// including a blocked final volume that would otherwise look like a shorter set.
pub fn remote_volume_family<'a>(
    listing: &'a DirectoryListing,
    name: &str,
) -> wdeck_remote::Result<Vec<&'a wdeck_protocol::RemoteItem>> {
    let group = storage::source_volume_group(Path::new(name)).ok_or(NetworkError::Invalid)?;
    let belongs = |candidate: &str| {
        storage::source_volume_group(Path::new(candidate)).as_ref() == Some(&group)
    };
    if listing.omitted.iter().any(|entry| belongs(&entry.name)) {
        return Err(NetworkError::UnsupportedEntry);
    }
    Ok(listing
        .items
        .iter()
        .filter(|entry| !entry.directory && belongs(&entry.name))
        .collect())
}

#[derive(Default)]
pub(super) struct Network {
    pub pool: Pool,
    pub connections: Vec<ConnectionInfo>,
    pub credentials: HashMap<String, String>,
    pub replacement: Option<(Uuid, RemoteSource, Option<String>)>,
    pub active: Option<(String, Cancellation, u64)>,
}
pub(super) struct Download {
    pub source: RemoteSource,
    client: Option<Client>,
    password: Option<String>,
}
impl Workflow {
    pub fn set_connections(&mut self, pool: Pool, connections: Vec<ConnectionInfo>) {
        self.network.pool = pool;
        self.network.connections = connections;
    }
    /// Invalidate typed retries which have not acquired their transfer slot yet.
    /// Running work already holds a revocable Client owned by the shared pool.
    pub fn revoke_network_login(&mut self, connection: &str) {
        self.network.credentials.retain(|id, _| {
            self.tasks
                .get(id)
                .and_then(|task| task.remote.as_ref())
                .is_some_and(|source| source.location.key != connection)
        });
    }
    pub fn transferring(&self, key: &str) -> bool {
        self.tasks.values().any(|t| {
            t.remote.as_ref().is_some_and(|r| r.location.key == key)
                && matches!(t.step, Step::Creating | Step::Preparing)
                && t.issue.is_none()
        })
    }
    pub fn picking_network_source(&self, key: &str) -> bool {
        key == DRAFT_TASK && self.pickers.get(key) == Some(&Pick::Source)
    }
    pub fn network_source(
        &mut self,
        db: &Connection,
        picker: Option<&str>,
        source: RemoteSource,
        summary: Option<String>,
    ) -> Result<Vec<Outcome>> {
        self.select_network(db, picker, source, summary, false)
    }
    pub(super) fn select_network(
        &mut self,
        db: &Connection,
        picker: Option<&str>,
        source: RemoteSource,
        summary: Option<String>,
        replace: bool,
    ) -> Result<Vec<Outcome>> {
        wdeck_remote::check_parts(&source.location.parts)?;
        let valid = self
            .network
            .connections
            .iter()
            .any(|i| i.can_import(&source.location));
        ensure!(valid, "连接已更改");
        if let Some(key) = picker {
            ensure!(self.picking_network_source(key), "来源选择已结束");
        } else if !replace {
            if let Some(draft) = self.tasks.get_mut(DRAFT_TASK) {
                if draft.existing.is_some() {
                    return Ok(vec![self.notice(DRAFT_TASK, "请先完成当前游戏编辑")]);
                }
                if draft.source.is_some() {
                    draft.bump();
                    self.network.replacement = Some((draft.id, source, summary));
                    return Ok(vec![Outcome::Show(DRAFT_TASK.into())]);
                }
            }
        }
        let mut draft = self
            .tasks
            .get(DRAFT_TASK)
            .cloned()
            .unwrap_or_else(|| Task::new(self.root.clone()));
        ensure!(draft.existing.is_none(), "正在编辑游戏");
        let path = source.location.parts.iter().collect::<PathBuf>();
        let rar = !source.directory && storage::source_volume_group(&path).is_some();
        choose_source(
            &mut draft,
            PickedPath {
                path,
                directory: source.directory,
            },
        );
        draft.mode = if rar {
            ImportMode::ExtractRar
        } else {
            ImportMode::Copy
        };
        draft.mode_explicit = false;
        draft.remote = Some(source);
        draft.remote_summary = summary;
        draft.bump();
        initial_plan(&draft)?;
        save(db, DRAFT_TASK, &draft)?;
        self.pickers.remove(DRAFT_TASK);
        self.network.replacement = None;
        self.previews.invalidate();
        self.tasks.insert(DRAFT_TASK.into(), draft);
        Ok(vec![Outcome::Show(DRAFT_TASK.into())])
    }
    pub(super) fn download(&mut self, key: &str) -> Option<Download> {
        let source = self.tasks.get(key)?.remote.clone()?;
        let client = self
            .network
            .connections
            .iter()
            .find(|i| i.can_import(&source.location))
            .map(|i| self.network.pool.access(i));
        Some(Download {
            source,
            client,
            password: self.network.credentials.remove(key),
        })
    }
}
impl Download {
    pub fn prepare(
        &mut self,
        job: &Job,
        options: &storage::WorkOptions,
        cancel: &Cancellation,
        protected: &[PathBuf],
    ) -> Result<storage::Prepared> {
        let parts = &self.source.location.parts;
        wdeck_remote::check_parts(parts)?;
        let (name, parent) = parts.split_last().ok_or(NetworkError::Invalid)?;
        let root = job
            .plan
            .library_root
            .as_ref()
            .ok_or(NetworkError::Invalid)?;
        ensure!(
            job.plan.source
                == storage::download::input_path(
                    root,
                    job.id,
                    job.plan.mode,
                    self.source.directory,
                    name
                )?,
            "wrong job input"
        );
        storage::download::prepare(job, options, cancel, protected, |sink| {
            let client = self.client.as_ref().ok_or(NetworkError::Changed)?;
            ensure!(
                client.matches(&self.source.location),
                NetworkError::Password
            );
            let result =
                client.transfer(self.password.take(), &|| cancel.is_cancelled(), |reader| {
                    let listing = reader.selected_parent(parts, self.source.directory)?;
                    if self.source.directory {
                        drop(listing);
                        tree(reader, sink, parts, Path::new(""), cancel)
                    } else if job.plan.mode == ImportMode::ExtractRar {
                        let family = remote_volume_family(&listing, name)?;
                        let names = family.iter().map(|i| i.name.as_str().into()).collect();
                        let volumes = storage::volume_names(names, name.as_ref())?;
                        ensure!(
                            volumes
                                .iter()
                                .any(|(original, _)| original.to_str() == Some(name.as_str())),
                            "selected volume disappeared"
                        );
                        for (original, local) in volumes {
                            let mut parts = parent.to_vec();
                            parts.push(original.into_string().map_err(|_| NetworkError::Invalid)?);
                            sink.file(Path::new(&local), |out| reader.stream(&parts, out))?;
                        }
                        if family != remote_volume_family(&reader.list(parent)?, name)? {
                            return Err(NetworkError::Changed.into());
                        }
                        Ok(())
                    } else {
                        drop(listing);
                        sink.file(Path::new(name), |out| reader.stream(parts, out))
                    }
                });
            if !cancel.is_cancelled()
                && result
                    .as_ref()
                    .err()
                    .and_then(|e: &anyhow::Error| e.downcast_ref::<NetworkError>())
                    == Some(&NetworkError::Cancelled)
            {
                return Err(NetworkError::Password.into());
            }
            result
        })
    }
}
fn tree(
    reader: &mut Reader,
    sink: &mut storage::download::Sink,
    source: &[String],
    local: &Path,
    cancel: &Cancellation,
) -> Result<()> {
    cancel.check()?;
    let listing = reader.list(source)?.complete()?;
    // Preserve the unmodified listing for the source-change check below.
    let mut order: Vec<_> = listing.iter().collect();
    order.sort_by_key(|item| {
        item.directory || storage::EntryKind::from_name(Path::new(&item.name)).is_none()
    });
    for item in order {
        let next = local.join(&item.name);
        let mut remote = source.to_vec();
        remote.push(item.name.clone());
        if item.directory {
            sink.directory(&next)?;
            tree(reader, sink, &remote, &next, cancel)?;
        } else {
            sink.file(&next, |out| reader.stream(&remote, out))?;
        }
    }
    if listing != reader.list(source)?.complete()? {
        return Err(NetworkError::Changed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_volume_is_scoped_to_the_selected_archive() {
        use wdeck_remote::{Omission, OmittedEntry};
        for (selected, blocked) in [("A.part01.rar", "a.PART02.RAR"), ("B.rar", "b.r00")] {
            let listing = DirectoryListing {
                items: vec![wdeck_protocol::RemoteItem {
                    name: selected.into(),
                    directory: false,
                    size: None,
                    modified: None,
                }],
                omitted: vec![OmittedEntry {
                    name: blocked.into(),
                    reason: Omission::UnsupportedType,
                }],
            };
            assert_eq!(
                remote_volume_family(&listing, selected),
                Err(NetworkError::UnsupportedEntry)
            );
            assert!(remote_volume_family(&listing, "other.rar")
                .unwrap()
                .is_empty());
            let mut unrelated = listing;
            unrelated.omitted[0].name = "other.rar".into();
            assert_eq!(remote_volume_family(&unrelated, selected).unwrap().len(), 1);
        }
    }
    #[test]
    fn queued_password_is_not_resubmitted_after_forgetting_connection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let mut w = Workflow::open(&db, tmp.path().join("games"), tmp.path().join("art"))?;
        let mut items = Vec::new();
        for id in ["busy", "queued", "also-queued"] {
            let mut task = Task::new(w.root.clone());
            let key = if id == "busy" { "a" } else { "b" };
            task.remote = Some(RemoteSource {
                location: wdeck_protocol::RemotePath {
                    key: key.into(),
                    revision: 1,
                    parts: vec!["Library".into(), "run.exe".into()],
                },
                directory: false,
            });
            w.tasks.insert(id.into(), task);
            w.network.credentials.insert(id.into(), "test-only".into());
            items.push(ConnectionInfo {
                key: key.into(),
                revision: 1,
                ..Default::default()
            });
        }
        w.set_connections(Pool::default(), items);
        w.network.active = Some(("busy".into(), Cancellation::default(), 1));
        w.revoke_network_login("b");
        w.network.active = None;
        for id in ["queued", "also-queued"] {
            assert!(w.download(id).unwrap().password.is_none());
        }
        assert!(w.download("busy").unwrap().password.is_some());
        Ok(())
    }
    #[test]
    fn archive_password_follows_source_not_staging_or_basename() {
        let mut a = Task::new("/games".into());
        a.source = Some("game.rar".into());
        a.remote = Some(RemoteSource {
            location: wdeck_protocol::RemotePath {
                key: "one".into(),
                revision: 1,
                parts: vec!["Library".into(), "game.rar".into()],
            },
            directory: false,
        });
        let mut b = a.clone();
        b.id = Uuid::new_v4();
        assert!(ArchiveKey::of(&a) == ArchiveKey::of(&b));
        b.remote.as_mut().unwrap().location.key = "two".into();
        assert!(ArchiveKey::of(&a) != ArchiveKey::of(&b));
        b.remote = None;
        assert!(ArchiveKey::of(&a) != ArchiveKey::of(&b));
    }
}
