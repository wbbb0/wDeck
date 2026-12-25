//! Network selection is separate from the local picker. The storage job
//! always refers to its own local artifact, including during recovery.
use super::*;
use wdeck_protocol::{ConnectionInfo, NetworkError, RemoteSource};
use wdeck_remote::{Client, Pool, Reader};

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
            .any(|i| i.key == source.location.key && i.revision == source.location.revision);
        ensure!(!source.location.parts.is_empty() && valid, "连接已更改");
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
            .find(|i| i.key == source.location.key && i.revision == source.location.revision)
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
            ensure!(client.matches(&self.source.location), "connection changed");
            client.transfer(self.password.take(), &|| cancel.is_cancelled(), |reader| {
                if self.source.directory {
                    tree(reader, sink, parts, Path::new(""), cancel)
                } else if job.plan.mode == ImportMode::ExtractRar {
                    let listing = reader.list(parent, false)?;
                    let names = listing
                        .iter()
                        .filter(|item| !item.directory)
                        .map(|i| i.name.as_str().into())
                        .collect();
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
                    let group = storage::source_volume_group(Path::new(name));
                    let family = |items: Vec<wdeck_protocol::RemoteItem>| {
                        items
                            .into_iter()
                            .filter(|i| {
                                !i.directory
                                    && storage::source_volume_group(Path::new(&i.name)) == group
                            })
                            .collect::<Vec<_>>()
                    };
                    if family(listing) != family(reader.list(parent, false)?) {
                        return Err(NetworkError::Changed.into());
                    }
                    Ok(())
                } else {
                    sink.file(Path::new(name), |out| reader.stream(parts, out))
                }
            })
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
    let listing = reader.list(source, false)?;
    for item in &listing {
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
    if listing != reader.list(source, false)? {
        return Err(NetworkError::Changed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_password_follows_source_not_staging_or_basename() {
        let mut a = Task::new("/games".into());
        a.source = Some("game.rar".into());
        a.remote = Some(RemoteSource {
            location: wdeck_protocol::RemotePath {
                key: "one".into(),
                revision: 1,
                parts: vec!["game.rar".into()],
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
