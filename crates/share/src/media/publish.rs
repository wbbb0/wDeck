//! A private upload room is independent of capture packages and the gallery
//! index. Only the final, validated, randomly named file enters the library.
use super::*;
use crate::{upload::Destination, Member};
use serde::{Deserialize, Serialize};
use std::{ffi::OsStr, os::unix::fs::MetadataExt, path::Path};
use wdeck_storage::{
    fs::{Dir, Identity, Stamp},
    RootIdentity,
};

const STAGING: &str = ".wdeck-staging";

fn extension(name: &str) -> Result<MediaType> {
    match Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Ok(MediaType::Png),
        "jpeg" | "jpg" => Ok(MediaType::Jpeg),
        "mp4" => Ok(MediaType::Mp4),
        _ => Err(Failure::Conflict("仅支持 PNG、JPEG 和 MP4")),
    }
}

fn store<T: Serialize>(room: &Dir, name: &str, data: &T) -> Result<File> {
    let file = room.create_unnamed_file(0o600)?;
    file.try_lock().map_err(|_| Failure::Storage)?;
    serde_json::to_writer(&file, data).map_err(|_| Failure::Storage)?;
    file.sync_all()?;
    room.link_unnamed_file(&file, name.as_ref())?;
    room.sync()?;
    Ok(file)
}

fn private_file(dir: &Dir, name: &str) -> Result<File> {
    let file = dir.read(name.as_ref())?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || meta.mode() & 0o177 != 0
    {
        return Err(Failure::Expired);
    }
    Ok(file)
}

fn load<T: serde::de::DeserializeOwned>(file: &File) -> Result<T> {
    if file.metadata()?.len() > 4096 {
        return Err(Failure::Storage);
    }
    serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| Failure::Storage)
}

#[derive(Serialize, Deserialize)]
struct Owner {
    id: Uuid,
    parent: RootIdentity,
    room: RootIdentity,
}
#[derive(Serialize, Deserialize)]
struct Ready {
    destination: String,
    payload: RootIdentity,
}

impl Owner {
    fn name(&self) -> String {
        format!("web-{}", self.id.simple())
    }
    fn target(&self, format: MediaType) -> String {
        format!("upload-{}.{}", self.id.simple(), read::suffix(format))
    }

    fn verify(&self, parent: &Dir, owner: &File) -> Result<Dir> {
        parent.check_private()?;
        let room = parent.child(self.name().as_ref())?;
        room.check_private()?;
        if self.parent != RootIdentity::from_dir(parent)?
            || self.room != RootIdentity::from_dir(&room)?
            || Identity::of(&private_file(&room, "owner")?)? != Identity::of(owner)?
        {
            return Err(Failure::Expired);
        }
        Ok(room)
    }

    // Unknown objects or mismatched versions are left intact for review.
    // If the rename already happened, never delete or recreate the visible file.
    fn cleanup(&self, root: &Dir, owner: &File) -> Result<bool> {
        let parent = root.child(STAGING.as_ref())?;
        let room = self.verify(&parent, owner)?;
        for name in room.entries(3)? {
            if name != "owner" && name != "ready" && name != "payload" {
                return Err(Failure::Expired);
            }
        }
        let payload = room.has_name("payload".as_ref())?;
        let ready = room.has_name("ready".as_ref())?;
        if ready {
            let marker: Ready = load(&private_file(&room, "ready")?)?;
            if marker.destination != self.target(extension(&marker.destination)?) {
                return Err(Failure::Expired);
            }
            let current = if payload {
                private_file(&room, "payload")?
            } else {
                private_file(root, &marker.destination)?
            };
            if RootIdentity::from_file(&current)? != marker.payload {
                return Err(Failure::Expired);
            }
            if !payload {
                root.sync()?;
                room.sync()?;
            }
            room.unlink("ready".as_ref(), false)?;
        }
        if payload {
            private_file(&room, "payload")?;
            room.unlink("payload".as_ref(), false)?;
        }
        self.verify(&parent, owner)?;
        room.unlink("owner".as_ref(), false)?;
        room.sync()?;
        parent.unlink(self.name().as_ref(), true)?;
        parent.sync()?;
        Ok(ready && !payload)
    }
}

fn recover(root: &Dir, cancel: &Cancellation) -> Result<bool> {
    if !root.has_name(STAGING.as_ref())? {
        return Ok(false);
    }
    let parent = root.child(STAGING.as_ref())?;
    parent.check_private()?;
    let mut changed = false;
    for name in parent.entries(512)? {
        live(cancel)?;
        let Some(name) = name
            .to_str()
            .filter(|n| n.starts_with("web-") && n.len() == 36)
        else {
            continue;
        };
        let Ok(room) = parent.child(name.as_ref()) else {
            continue;
        };
        let Ok(file) = private_file(&room, "owner") else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        let Ok(record) = load::<Owner>(&file) else {
            continue;
        };
        if record.name() == name {
            changed |= record.cleanup(root, &file).unwrap_or(false);
        }
    }
    Ok(changed)
}

impl Media {
    pub(super) fn recover(&self, library: &Library) -> Result<()> {
        let root = library.open_root().map_err(|_| Failure::Storage)?;
        if recover(&root, &self.cancel)? {
            self.authority.changed();
        }
        Ok(())
    }

    pub(super) fn begin(&self, start: Begin) -> Result<Value> {
        if start.parent != "media" || start.directory || start.count != 1 || start.bytes == 0 {
            return Err(Failure::Invalid);
        }
        let format = extension(&start.name)?;
        let library = self.library.as_ref().ok_or(Failure::Invalid)?;
        self.uploads.begin(start, || {
            self.recover(library)?;
            let root = library.open_root().map_err(|_| Failure::Storage)?;
            let parent = root.ensure_child(STAGING.as_ref(), 0o700)?;
            parent.check_private()?;
            root.sync()?;
            let id = Uuid::new_v4();
            let name = format!("web-{}", id.simple());
            let room = parent.mkdir(name.as_ref(), 0o700)?;
            room.check_private()?;
            let record = Owner {
                id,
                parent: RootIdentity::from_dir(&parent)?,
                room: RootIdentity::from_dir(&room)?,
            };
            let owner = store(&room, "owner", &record)?;
            parent.sync()?;
            Ok(Box::new(Incoming {
                library: library.clone(),
                room,
                record,
                owner,
                format,
                authority: self.authority.clone(),
                cancel: self.cancel.clone(),
                publishing: self.publishing.clone(),
            }))
        })
    }
}

struct Incoming {
    library: Library,
    room: Dir,
    record: Owner,
    owner: File,
    format: MediaType,
    authority: Arc<dyn Authority>,
    cancel: Cancellation,
    publishing: Arc<Mutex<()>>,
}

impl Destination for Incoming {
    fn room(&self) -> &Dir {
        &self.room
    }
    fn validate(&self, item: &Member) -> Result<()> {
        if item.target.is_some() || item.directory || extension(&item.path)? != self.format {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
    fn publish(&self, files: &[Member], permit: &dyn Fn() -> Result<()>) -> Result<()> {
        let [item] = files else {
            return Err(Failure::Invalid);
        };
        let file = private_file(&self.room, "payload")?;
        let meta = file.metadata()?;
        let stamp = Stamp::of(&meta);
        if meta.len() != item.size || read::format(&file)? != Some(self.format) {
            return Err(Failure::Conflict("文件内容与媒体格式不符"));
        }
        let _guard = lock(&self.publishing);
        live(&self.cancel)?;
        self.authority.validate(&file, self.format, &self.cancel)?;
        live(&self.cancel)?;
        let ready = Ready {
            destination: self.record.target(self.format),
            payload: RootIdentity::from_file(&file)?,
        };
        store(&self.room, "ready", &ready)?;
        self.library
            .with_external_publish(&self.cancel, |root| -> Result<()> {
                self.authority.commit()?;
                let room = self
                    .record
                    .verify(&root.child(STAGING.as_ref())?, &self.owner)?;
                if Stamp::of(&private_file(&room, "payload")?.metadata()?) != stamp {
                    return Err(Failure::Expired);
                }
                permit()?;
                room.rename_noreplace("payload".as_ref(), root, ready.destination.as_ref())?;
                self.authority.changed();
                root.sync()?;
                room.sync()?;
                if RootIdentity::from_file(&private_file(root, &ready.destination)?)?
                    != ready.payload
                {
                    return Err(Failure::Expired);
                }
                Ok(())
            })
            .map_err(|_| Failure::Conflict("图库正忙或容量已满，请稍后重试"))?
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Ok(root) = self.library.open_root() {
            let _ = self.record.cleanup(&root, &self.owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn recovery_skips_live_rooms_and_never_touches_replacements() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = Dir::open(temp.path()).unwrap();
        let parent = root.mkdir(STAGING.as_ref(), 0o700).unwrap();
        let cancel = Cancellation::default();
        for (publish, replace) in [(false, false), (true, false), (true, true)] {
            let id = Uuid::new_v4();
            let name = format!("web-{}", id.simple());
            let room = parent.mkdir(name.as_ref(), 0o700).unwrap();
            let record = Owner {
                id,
                parent: RootIdentity::from_dir(&parent).unwrap(),
                room: RootIdentity::from_dir(&room).unwrap(),
            };
            let owner = store(&room, "owner", &record).unwrap();
            let file = room.create_file("payload".as_ref(), 0o600).unwrap();
            let destination = record.target(MediaType::Png);
            let ready = Ready {
                destination: destination.clone(),
                payload: RootIdentity::from_file(&file).unwrap(),
            };
            store(&room, "ready", &ready).unwrap();
            assert!(!recover(&root, &cancel).unwrap());
            assert!(room.has_name("payload".as_ref()).unwrap());
            if publish {
                room.rename_noreplace("payload".as_ref(), &root, destination.as_ref())
                    .unwrap();
            }
            if replace {
                root.unlink(destination.as_ref(), false).unwrap();
                root.create_file(destination.as_ref(), 0o600).unwrap();
            }
            drop(owner);
            assert_eq!(recover(&root, &cancel).unwrap(), publish && !replace);
            assert_eq!(root.has_name(destination.as_ref()).unwrap(), publish);
            assert_eq!(parent.has_name(name.as_ref()).unwrap(), replace);
        }
    }
}
