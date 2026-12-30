use super::*;
use std::fs::File;
use wdeck_share::{inbox, media, Admission, MediaType, Result as Reply};
use wdeck_storage::{lexical_overlap, source_volume_group, Cancellation};

pub(super) struct Authority {
    pub gate: Arc<Gate>,
    pub generation: Arc<AtomicBool>,
}
impl Authority {
    pub(super) fn send<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut Core) -> Reply<T> + Send + 'static,
    ) -> Reply<T> {
        let (tx, rx) = bounded(1);
        let gate = self.gate.clone();
        let live = self.generation.clone();
        if !live.load(Ordering::Acquire) || !gate.open() {
            return Err(Failure::Expired);
        }
        self.gate
            .send
            .try_send(Box::new(move |core| {
                let allowed =
                    live.load(Ordering::Acquire)
                        && gate.open()
                        && core.share.current.as_ref().is_some_and(|s| {
                            Arc::ptr_eq(&s.gate, &gate) && core.share_owner_valid(s)
                        });
                let _ = tx.send(if allowed {
                    call(core)
                } else {
                    Err(Failure::Expired)
                });
            }))
            .map_err(|_| Failure::Busy)?;
        rx.recv().unwrap_or(Err(Failure::Expired))
    }
}

impl Admission for Authority {
    fn admit(&self) -> Reply<()> {
        self.send(|core| {
            if !core.admit_task() {
                return Err(Failure::Busy);
            }
            Ok(())
        })
    }
    fn revoke(&self) {
        self.generation.store(false, Ordering::Release)
    }
}

struct Lease {
    authority: Authority,
    id: Uuid,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let id = self.id;
        let _ = self.authority.gate.send.send(Box::new(move |core| {
            if let Some(paths) = core.share.leases.remove(&id) {
                if core.update_file_claims().is_err() {
                    core.end_share(false)
                }
                let mut parents: Vec<_> = paths
                    .iter()
                    .filter_map(|p| p.parent().map(Path::to_owned))
                    .collect();
                parents.sort();
                parents.dedup();
                core.ui.emit(
                    Role::Files,
                    Event::FileAction(FileActionEvent::Refresh(parents)),
                );
            }
        }));
    }
}
fn protected(core: &Core, except: Option<Uuid>) -> Vec<PathBuf> {
    let mut roots = core.file_protected_without_shares(None);
    roots.extend(core.workflow.import_claims());
    roots.extend(core.patches.sources());
    roots.extend(
        core.share
            .leases
            .iter()
            .filter(|(id, _)| Some(**id) != except)
            .flat_map(|(_, v)| v.iter().cloned()),
    );
    roots
}
fn check(core: &mut Core, paths: &[PathBuf], except: Option<Uuid>) -> Reply<()> {
    if paths.is_empty() || !core.admit_task() || !core.steam_mutations_allowed() {
        return Err(Failure::Busy);
    }
    let occupied = protected(core, except);
    if paths.iter().any(|path| {
        let family = source_volume_group(path);
        occupied.iter().any(|p| {
            lexical_overlap(p, path) || family.is_some() && source_volume_group(p) == family
        })
    }) {
        return Err(Failure::Conflict("文件正被使用"));
    }
    Ok(())
}
impl inbox::Lease for Lease {
    fn commit(&self) -> Reply<()> {
        let id = self.id;
        self.authority.send(move |core| {
            let paths = core.share.leases.get(&id).ok_or(Failure::Expired)?.clone();
            check(core, &paths, Some(id))
        })
    }
}
impl inbox::Authority for Authority {
    fn protected(&self) -> Reply<Vec<PathBuf>> {
        self.send(|c| Ok(protected(c, None)))
    }
    fn excluded_roots(&self) -> Reply<Vec<PathBuf>> {
        self.send(|core| {
            let mut roots = core.workflow.library_claims();
            roots.extend(core.games.iter().map(|r| r.install.root.clone()));
            Ok(roots)
        })
    }
    fn reserve(&self, paths: &[PathBuf]) -> Reply<Box<dyn inbox::Lease>> {
        let paths = paths.to_vec();
        let id = Uuid::new_v4();
        self.send(move |core| {
            check(core, &paths, None)?;
            core.share.leases.insert(id, paths);
            if core.update_file_claims().is_err() {
                core.share.leases.remove(&id);
                return Err(Failure::Invalid);
            }
            Ok(())
        })?;
        Ok(Box::new(Lease {
            authority: Self {
                gate: self.gate.clone(),
                generation: self.generation.clone(),
            },
            id,
        }))
    }
}

impl media::Authority for Authority {
    fn thumbnail(&self, entry: &Entry, cancel: &Cancellation) -> Reply<Vec<u8>> {
        pages::gallery::shared_thumbnail(entry, cancel).map_err(|_| Failure::Expired)
    }
    fn validate(&self, file: &File, format: MediaType, cancel: &Cancellation) -> Reply<()> {
        pages::gallery::verify_upload(file, format, cancel)
            .map_err(|_| Failure::Conflict("无法识别媒体格式或内容"))
    }
    fn commit(&self) -> Reply<()> {
        self.admit()
    }
    fn changed(&self) {
        let _ = self.gate.send.send(Box::new(|core| {
            let _ = core.media_files_changed(Vec::new());
        }));
    }
    fn trash(&self, entries: Vec<Entry>) -> Reply<String> {
        let generation = self.generation.clone();
        let rx = self.send(move |core| {
            if core.share.trash.is_some() || core.gallery_busy() {
                return Err(Failure::Busy);
            }
            let (tx, rx) = bounded(1);
            core.trash_media(entries).map_err(|_| Failure::Busy)?;
            let token = core.media_token().ok_or(Failure::Expired)?;
            core.share.trash = Some(Trash {
                token,
                generation,
                reply: tx,
            });
            Ok(rx)
        })?;
        rx.recv().unwrap_or(Err(Failure::Expired))
    }
}
