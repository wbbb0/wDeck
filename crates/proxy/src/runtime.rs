//! Active connections have an independent lifetime from proxy.json. An
//! in-flight cross-file write retains both maps and uses proxy.json's atomic
//! publication to decide which one is visible, even after a process exits.
use crate::{
    invalid,
    persist::{read_private, write_atomic},
    policy::{ActiveIdentity, Temporary, TemporaryMap},
    MAX_TEMPORARY_BINDINGS,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{File, OpenOptions},
    io,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};
use uuid::Uuid;

const LIMIT: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bindings {
    revision: Option<Uuid>,
    entries: Vec<(ActiveIdentity, String)>,
}

impl Bindings {
    fn from_runtime(map: &Temporary) -> io::Result<Self> {
        let Temporary::Ready { revision, bindings } = map else {
            return Err(invalid("无法安全保存临时网络代理"));
        };
        Ok(Self {
            revision: *revision,
            entries: bindings
                .iter()
                .map(|(key, id)| (key.clone(), id.clone()))
                .collect(),
        })
    }

    fn into_runtime(self) -> io::Result<Temporary> {
        if self.entries.len() > MAX_TEMPORARY_BINDINGS {
            return Err(invalid("临时网络代理记录过多"));
        }
        let mut bindings = TemporaryMap::new();
        for (key, id) in self.entries {
            key.validate()?;
            if Uuid::parse_str(&id).is_err() || bindings.insert(key, id).is_some() {
                return Err(invalid("临时网络代理记录内容无效"));
            }
        }
        Ok(Temporary::Ready {
            revision: self.revision,
            bindings,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "phase", deny_unknown_fields)]
enum Document {
    Stable {
        bindings: Bindings,
    },
    Pending {
        before: [u8; 32],
        after: [u8; 32],
        old: Bindings,
        new: Bindings,
    },
}

fn fingerprint(bytes: Option<&[u8]>) -> [u8; 32] {
    let mut digest = Sha256::new();
    if let Some(bytes) = bytes {
        digest.update([1]);
        digest.update(bytes);
    }
    digest.finalize().into()
}

pub(crate) struct Runtime {
    dir: File,
    filename: String,
}

impl Runtime {
    pub(crate) fn current(config: &Path) -> io::Result<Self> {
        // SAFETY: geteuid takes no arguments and does not mutate process state.
        let uid = unsafe { libc::geteuid() };
        let dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
        Self::at(&dir, config)
    }

    pub(crate) fn at(dir: &Path, config: &Path) -> io::Result<Self> {
        if !dir.is_absolute() {
            return Err(invalid("用户运行目录无效"));
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)?;
        let metadata = dir.metadata()?;
        // SAFETY: geteuid takes no arguments and does not mutate process state.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7777 != 0o700 {
            return Err(invalid("用户运行目录不安全"));
        }
        let location = canonical_config(config)?;
        let name = Sha256::digest(location.as_os_str().as_encoded_bytes());
        Ok(Self {
            dir,
            filename: format!("wdeck-proxy-{name:x}.json"),
        })
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd())).join(&self.filename)
    }

    pub(crate) fn load(&self, config: Option<&[u8]>) -> io::Result<(Temporary, bool)> {
        let Some(bytes) = read_private(&self.path(), LIMIT)? else {
            return Ok((Temporary::empty(), false));
        };
        let doc: Document =
            serde_json::from_slice(&bytes).map_err(|_| invalid("无法读取临时网络代理记录"))?;
        let (value, pending) = match doc {
            Document::Stable { bindings } => (bindings, false),
            Document::Pending {
                before,
                after,
                old,
                new,
            } => {
                let moment = fingerprint(config);
                if moment == before {
                    (old, true)
                } else if moment == after {
                    (new, true)
                } else {
                    return Err(invalid("临时网络代理提交待核对，请重新登录后重试"));
                }
            }
        };
        Ok((value.into_runtime()?, pending))
    }

    fn save(&self, document: Document) -> io::Result<()> {
        let bytes =
            serde_json::to_vec(&document).map_err(|_| invalid("无法生成临时网络代理记录"))?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("临时网络代理记录过大"));
        }
        let path = self.path();
        write_atomic(&path, &bytes, path.exists())
    }

    pub(crate) fn stage(
        &self,
        config_before: Option<&[u8]>,
        config_after: Option<&[u8]>,
        old: &Temporary,
        new: &Temporary,
    ) -> io::Result<()> {
        let old = Bindings::from_runtime(old)?;
        let new = Bindings::from_runtime(new)?;
        let before = fingerprint(config_before);
        let after = fingerprint(config_after);
        if before == after {
            self.save(Document::Stable { bindings: new })?;
        } else {
            self.save(Document::Pending {
                before,
                after,
                old,
                new,
            })?;
        }
        Ok(())
    }

    pub(crate) fn settle(&self, temporary: &Temporary) -> io::Result<()> {
        self.save(Document::Stable {
            bindings: Bindings::from_runtime(temporary)?,
        })
    }
}

fn canonical_config(config: &Path) -> io::Result<PathBuf> {
    // The configuration directory may not exist on the first read.
    let mut parent = config;
    while let Some(dir) = parent.parent() {
        match dir.canonicalize() {
            Ok(canonical) => {
                let suffix = config
                    .strip_prefix(dir)
                    .map_err(|_| invalid("代理配置路径无效"))?;
                return Ok(canonical.join(suffix));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => parent = dir,
            Err(e) => return Err(e),
        }
    }
    Err(invalid("代理配置路径无效"))
}
