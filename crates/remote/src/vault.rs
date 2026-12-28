use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    private_io::{nonblocking, Deadline, Secret, Sensitive},
    routes_match, ConnectionInfo, Endpoint, NetworkError, Result,
};

const RECORD_LIMIT: usize = 40 * 1024;
const CIPHER_LIMIT: usize = 20 * 1024;
const PLAIN_LIMIT: usize = 12 * 1024;
const CREDENTIAL_TOOL: &str = "/usr/bin/systemd-creds";

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) struct Key {
    connection: Uuid,
    revision: u64,
}

impl Key {
    pub(super) fn new(info: &ConnectionInfo) -> Option<Self> {
        let connection = Uuid::parse_str(&info.key).ok()?;
        let canonical = connection
            .hyphenated()
            .encode_lower(&mut Uuid::encode_buffer())
            .as_bytes()
            == info.key.as_bytes();
        (info.revision != 0 && canonical).then_some(Self {
            connection,
            revision: info.revision,
        })
    }

    fn parse(file: &str) -> Option<Self> {
        let (connection, revision) = file.strip_suffix(".json")?.split_once('-')?;
        let key = Self {
            connection: Uuid::parse_str(connection).ok()?,
            revision: revision.parse().ok()?,
        };
        (key.revision != 0 && key.filename() == file).then_some(key)
    }

    fn filename(self) -> String {
        format!("{}-{}.json", self.connection.simple(), self.revision)
    }

    fn stage_prefix(self) -> String {
        format!(".{}.stage-", self.filename())
    }

    fn name(self, id: Uuid) -> String {
        format!(
            "wdeck-nas-{}-{}-{}",
            self.connection.simple(),
            self.revision,
            id.simple()
        )
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Record {
    format: u8,
    id: Uuid,
    endpoint: Endpoint,
    pub(super) blocked: bool,
    cipher: String,
}

pub(super) struct Vault {
    root: PathBuf,
    // A bad record can still be forgotten. It must never be read as a password.
    index: Mutex<HashMap<Key, Option<Arc<Record>>>>,
}

impl Vault {
    pub(super) fn open(root: PathBuf) -> Self {
        let mut index = HashMap::new();
        if ensure_dir(&root).is_ok() {
            if let Ok(files) = fs::read_dir(&root) {
                for entry in files.take(1024).flatten() {
                    let name = entry.file_name();
                    let Some(key) = name.to_str().and_then(Key::parse) else {
                        continue;
                    };
                    index.insert(key, read_record(&entry.path()).ok().map(Arc::new));
                }
            }
        }
        Self {
            root,
            index: Mutex::new(index),
        }
    }

    pub(super) fn lookup(&self, key: Key, endpoint: &Endpoint) -> Result<Option<Arc<Record>>> {
        match self.index.lock().unwrap().get(&key) {
            Some(Some(record)) if routes_match(&record.endpoint, endpoint) => {
                Ok(Some(record.clone()))
            }
            Some(_) => Err(NetworkError::Vault),
            None => Ok(None),
        }
    }

    pub(super) fn summary(&self, key: Key, endpoint: &Endpoint) -> (bool, bool) {
        match self.index.lock().unwrap().get(&key) {
            Some(Some(record)) if routes_match(&record.endpoint, endpoint) => {
                (true, record.blocked)
            }
            Some(None) => (true, false),
            _ => (false, false),
        }
    }

    pub(super) fn seal(
        &self,
        key: Key,
        endpoint: &Endpoint,
        secret: &Secret,
        stop: &dyn Fn() -> bool,
    ) -> Result<Staged> {
        let id = Uuid::new_v4();
        let prefix = scope(key, id, endpoint)?;
        let mut plain = Sensitive(Vec::with_capacity(prefix.len() + secret.as_bytes().len()));
        plain.0.extend_from_slice(&prefix);
        plain.0.extend_from_slice(secret.as_bytes());
        let text = transform(
            key,
            id,
            "encrypt",
            &["--with-key=host"],
            &plain.0,
            CIPHER_LIMIT,
            stop,
        )?;
        let cipher = std::str::from_utf8(&text.0).map_err(|_| NetworkError::Vault)?;
        if !valid_cipher(cipher) {
            return Err(NetworkError::Vault);
        }
        let mut endpoint = endpoint.clone();
        endpoint.remember_session = false;
        self.stage(
            key,
            Record {
                format: 1,
                id,
                endpoint,
                blocked: false,
                cipher: cipher.to_owned(),
            },
        )
    }

    pub(super) fn unseal(
        &self,
        key: Key,
        endpoint: &Endpoint,
        record: &Record,
        stop: &dyn Fn() -> bool,
    ) -> Result<Secret> {
        let data = transform(
            key,
            record.id,
            "decrypt",
            &["--refuse-null", "--newline=no"],
            record.cipher.as_bytes(),
            PLAIN_LIMIT,
            stop,
        )?;
        let prefix = scope(key, record.id, endpoint)?;
        let bytes = data
            .0
            .strip_prefix(prefix.as_slice())
            .ok_or(NetworkError::Vault)?;
        let text = std::str::from_utf8(bytes).map_err(|_| NetworkError::Vault)?;
        Secret::new(text.to_owned()).map_err(|_| NetworkError::Vault)
    }

    fn stage(&self, key: Key, record: Record) -> Result<Staged> {
        ensure_dir(&self.root)?;
        let dir = File::open(&self.root).map_err(vault_error)?;
        let path = self.root.join(format!(
            "{}{}.tmp",
            key.stage_prefix(),
            Uuid::new_v4().simple()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(vault_error)?;
        let staged = Staged {
            path,
            key,
            record,
            dir,
        };
        serde_json::to_writer(&mut file, &staged.record).map_err(|_| NetworkError::Vault)?;
        file.flush().map_err(vault_error)?;
        file.sync_all().map_err(vault_error)?;
        Ok(staged)
    }

    // The caller serializes commits for this connection. The rename is the
    // commit point. A failure through this point preserves the previous record.
    pub(super) fn install(&self, staged: Staged, stop: &dyn Fn() -> bool) -> Result<Arc<Record>> {
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        fs::rename(&staged.path, self.root.join(staged.key.filename())).map_err(vault_error)?;
        let record = Arc::new(staged.record.clone());
        self.index
            .lock()
            .unwrap()
            .insert(staged.key, Some(record.clone()));
        let _ = staged.dir.sync_all();
        Ok(record)
    }

    pub(super) fn block(&self, key: Key, record: &Record, stop: &dyn Fn() -> bool) -> Result<()> {
        let mut record = record.clone();
        record.blocked = true;
        let staged = self.stage(key, record)?;
        self.install(staged, stop).map(|_| ())
    }

    pub(super) fn remove(&self, key: Key) -> Result<()> {
        match check_dir(&self.root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(vault_error(e)),
            Ok(()) => {
                // An interrupted process can leave staged ciphertext before
                // the rename. Forget it with the record for this revision.
                let prefix = key.stage_prefix();
                for entry in fs::read_dir(&self.root).map_err(vault_error)? {
                    let entry = entry.map_err(vault_error)?;
                    let name = entry.file_name();
                    let staged_id = name
                        .to_str()
                        .and_then(|name| name.strip_prefix(&prefix))
                        .and_then(|name| name.strip_suffix(".tmp"));
                    if staged_id.is_some_and(|id| id.len() == 32 && Uuid::parse_str(id).is_ok()) {
                        unlink(&entry.path())?;
                    }
                }
                unlink(&self.root.join(key.filename()))?;
                let _ = File::open(&self.root).and_then(|dir| dir.sync_all());
            }
        }
        self.index.lock().unwrap().remove(&key);
        Ok(())
    }
}

pub(super) struct Staged {
    path: PathBuf,
    key: Key,
    record: Record,
    dir: File,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn vault_error(_: io::Error) -> NetworkError {
    NetworkError::Vault
}

fn unlink(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(vault_error(e)),
    }
}

fn check_dir(root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0 {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn ensure_dir(root: &Path) -> Result<()> {
    if check_dir(root).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        match DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(vault_error(e)),
        }
    }
    check_dir(root).map_err(vault_error)
}

fn read_record(path: &Path) -> Result<Record> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(vault_error)?;
    let meta = file.metadata().map_err(vault_error)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > RECORD_LIMIT as u64
    {
        return Err(NetworkError::Vault);
    }
    let mut bytes = Vec::new();
    file.take((RECORD_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(vault_error)?;
    if bytes.len() > RECORD_LIMIT {
        return Err(NetworkError::Vault);
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| NetworkError::Vault)?;
    if record.format != 1 || record.id.is_nil() || !valid_cipher(&record.cipher) {
        return Err(NetworkError::Vault);
    }
    Ok(record)
}

fn valid_cipher(cipher: &str) -> bool {
    !cipher.is_empty()
        && cipher.len() <= CIPHER_LIMIT
        && cipher
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=\n\r".contains(&b))
}

fn scope(key: Key, id: Uuid, endpoint: &Endpoint) -> Result<Vec<u8>> {
    use crate::NetworkProtocol::*;
    let mut bytes = match &endpoint.protocol {
        // Retain the exact byte scope of existing SMB encryption.
        Smb { share, domain } => serde_json::to_vec(&(
            "smb-v1",
            key.name(id),
            &endpoint.host,
            endpoint.port,
            &endpoint.base,
            &endpoint.user,
            share,
            domain,
        )),
        Ftp { .. } => return Err(NetworkError::Vault),
        protocol => serde_json::to_vec(&(
            if matches!(protocol, WebDav) {
                "webdav-https-v1"
            } else {
                "ftps-explicit-v1"
            },
            key.name(id),
            &endpoint.host,
            endpoint.port,
            &endpoint.base,
            &endpoint.user,
        )),
    }
    .map_err(|_| NetworkError::Vault)?;
    bytes.push(0);
    if bytes.len() + crate::private_io::MAX_PASSWORD > PLAIN_LIMIT {
        return Err(NetworkError::Vault);
    }
    Ok(bytes)
}

fn transform(
    key: Key,
    id: Uuid,
    verb: &str,
    options: &[&str],
    input: &[u8],
    limit: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Sensitive> {
    let mut cmd = Command::new(CREDENTIAL_TOOL);
    cmd.args(["--user", "--no-ask-password"])
        .arg(format!("--name={}", key.name(id)))
        .args(options)
        .args([verb, "-", "-"]);
    run_command(
        &mut cmd,
        input,
        limit,
        &Deadline::new(Duration::from_secs(4), stop),
    )
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_command(
    cmd: &mut Command,
    input: &[u8],
    limit: usize,
    deadline: &Deadline<'_>,
) -> Result<Sensitive> {
    let process_error = |error| match error {
        NetworkError::Cancelled => error,
        _ => NetworkError::Vault,
    };
    deadline.check().map_err(process_error)?;
    // The helper can hold the unencrypted password while asking systemd.
    // Disable core files before exec and keep its diagnostics private.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .env_clear()
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(vault_error)?;
    let mut child = Running(child);
    let mut stdin = child.0.stdin.take().ok_or(NetworkError::Vault)?;
    let mut stdout = child.0.stdout.take().ok_or(NetworkError::Vault)?;
    nonblocking(&stdin).map_err(vault_error)?;
    nonblocking(&stdout).map_err(vault_error)?;
    deadline.write(&mut stdin, input).map_err(process_error)?;
    drop(stdin);
    let mut output = Sensitive(vec![0; limit + 1]);
    let mut len = 0;
    loop {
        let n = deadline
            .read(&mut stdout, &mut output.0[len..])
            .map_err(process_error)?;
        if n == 0 {
            break;
        }
        len += n;
        if len > limit {
            return Err(NetworkError::Vault);
        }
    }
    loop {
        deadline.check().map_err(process_error)?;
        if let Some(status) = child.0.try_wait().map_err(vault_error)? {
            if !status.success() {
                return Err(NetworkError::Vault);
            }
            output.0.truncate(len);
            return Ok(output);
        }
        deadline.pause().map_err(process_error)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NetworkProtocol, Pool};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("wdeck-vault-test-{}", Uuid::new_v4())))
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn info() -> ConnectionInfo {
        crate::save(
            &mut Vec::new(),
            ConnectionInfo {
                endpoint: Endpoint {
                    host: "fixture".into(),
                    port: 445,
                    user: "account".into(),
                    protocol: NetworkProtocol::Smb {
                        share: "games".into(),
                        domain: String::new(),
                    },
                    ..Endpoint::default()
                },
                ..ConnectionInfo::default()
            },
        )
        .unwrap()
    }

    fn record(info: &ConnectionInfo) -> Record {
        Record {
            format: 1,
            id: Uuid::new_v4(),
            endpoint: info.endpoint.clone(),
            blocked: false,
            cipher: "YQ==\n".into(),
        }
    }

    #[test]
    fn blocked_record_survives_restart_and_can_be_forgotten_offline() {
        let temp = Temp::new();
        let info = info();
        let key = Key::new(&info).unwrap();
        let vault = Vault::open(temp.0.clone());
        let stored = record(&info);
        let path = temp.0.join(key.filename());
        vault
            .install(vault.stage(key, stored.clone()).unwrap(), &|| false)
            .unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(temp.0.metadata().unwrap().mode() & 0o777, 0o700);
        vault.block(key, &stored, &|| false).unwrap();
        drop(vault);
        let stranded = temp.0.join(format!(
            "{}{}.tmp",
            key.stage_prefix(),
            Uuid::new_v4().simple()
        ));
        fs::write(&stranded, b"interrupted encrypted fixture").unwrap();

        let pool = Pool::with_vault(temp.0.clone());
        let summary = pool.summary(info.clone());
        assert!(summary.saved && summary.blocked && !summary.remembered);
        let client = pool.access(&info);
        assert_eq!(
            client.use_reader(None, &|| false, |_| Ok::<_, NetworkError>(())),
            Err(NetworkError::Denied)
        );
        assert_eq!(
            client.transfer(None, &|| false, |_| Ok::<_, NetworkError>(())),
            Err(NetworkError::Denied)
        );
        pool.disconnect(&info.key);
        assert!(pool.summary(info.clone()).saved && !client.matches(&info.root()));

        pool.forget(&info).unwrap();
        assert!(!path.exists());
        assert!(!stranded.exists());
        let restarted = Pool::with_vault(temp.0.clone());
        let summary = restarted.summary(info.clone());
        assert!(!summary.saved && !summary.blocked && !summary.remembered);
        let client = restarted.access(&info);
        assert_eq!(
            client.use_reader(None, &|| false, |_| Ok::<_, NetworkError>(())),
            Err(NetworkError::Password)
        );
    }

    #[test]
    fn unpublished_connections_clean_up_on_refusal_but_keep_committed_records() -> Result<()> {
        for outcome in [
            Err(NetworkError::Cancelled),
            Err(NetworkError::Unavailable),
            Ok(()),
        ] {
            let temp = Temp::new();
            let info = info();
            let key = Key::new(&info).unwrap();
            let vault = Vault::open(temp.0.clone());
            let staged = vault.stage(key, record(&info))?;
            vault.install(staged, &|| false)?;
            let pool = Pool::with_vault(temp.0.clone());
            let client = pool.access(&info);
            let cancelled = std::cell::Cell::new(false);
            let result = pool.finish_new(&info, &|| cancelled.get(), |_| {
                // Cancellation after the catalog owner's decision cannot change it.
                cancelled.set(true);
                outcome
            });
            assert_eq!(result, outcome);
            assert_eq!(client.matches(&info.root()), outcome.is_ok());
            assert_eq!(
                Vault::open(temp.0.clone()).summary(key, &info.endpoint).0,
                outcome.is_ok()
            );
        }
        Ok(())
    }

    #[test]
    fn cancelled_rotation_preserves_the_prior_record() {
        let temp = Temp::new();
        let info = info();
        let key = Key::new(&info).unwrap();
        let vault = Vault::open(temp.0.clone());
        let old = record(&info);
        vault
            .install(vault.stage(key, old.clone()).unwrap(), &|| false)
            .unwrap();
        let next = vault.stage(key, record(&info)).unwrap();
        assert!(matches!(
            vault.install(next, &|| true),
            Err(NetworkError::Cancelled)
        ));
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
        let cold = Vault::open(temp.0.clone());
        assert_eq!(
            cold.lookup(key, &info.endpoint).unwrap().unwrap().id,
            old.id
        );
        let mut other = info.endpoint.clone();
        other.user = "other".into();
        assert!(matches!(cold.lookup(key, &other), Err(NetworkError::Vault)));
        assert_eq!(cold.summary(key, &other), (false, false));
        let next = Key {
            revision: key.revision + 1,
            ..key
        };
        assert_ne!(key.name(old.id), next.name(old.id));
        assert!(cold.lookup(next, &info.endpoint).unwrap().is_none());
    }

    #[test]
    fn malformed_and_symlinked_records_are_never_opened_as_secrets() {
        let temp = Temp::new();
        let info = info();
        let key = Key::new(&info).unwrap();
        let vault = Vault::open(temp.0.clone());
        drop(vault);
        let path = temp.0.join(key.filename());
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        let pool = Pool::with_vault(temp.0.clone());
        let client = pool.access(&info);
        assert!(pool.summary(info.clone()).saved);
        assert_eq!(
            client.use_reader(None, &|| false, |_| Ok::<_, NetworkError>(())),
            Err(NetworkError::Vault)
        );
        pool.forget(&info).unwrap();
        assert!(!path.is_symlink());
    }

    #[test]
    fn helper_io_bounds_output_and_cancels_a_stalled_child() {
        let input = b"bounded\n\0input";
        let end = Deadline::new(Duration::from_secs(1), &|| false);
        let output = run_command(&mut Command::new("/usr/bin/cat"), input, 32, &end).unwrap();
        assert_eq!(output.0, input);
        assert!(matches!(
            run_command(&mut Command::new("/usr/bin/cat"), input, 2, &end),
            Err(NetworkError::Vault)
        ));

        let start = std::time::Instant::now();
        let stop = || start.elapsed() >= Duration::from_millis(100);
        let mut child = Command::new("/usr/bin/sleep");
        child.arg("10");
        assert!(matches!(
            run_command(
                &mut child,
                b"",
                32,
                &Deadline::new(Duration::from_secs(2), &stop)
            ),
            Err(NetworkError::Cancelled)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[ignore = "requires systemd-creds 259+ with noninteractive user-scoped host credentials"]
    fn live_systemd_user_vault_round_trip() {
        let temp = Temp::new();
        let info = info();
        let key = Key::new(&info).unwrap();
        let vault = Vault::open(temp.0.clone());
        let secret = Secret::new("synthetic-only~密码\n".into()).unwrap();
        let staged = vault.seal(key, &info.endpoint, &secret, &|| false).unwrap();
        vault.install(staged, &|| false).unwrap();
        drop(vault);

        let vault = Vault::open(temp.0.clone());
        let record = vault.lookup(key, &info.endpoint).unwrap().unwrap();
        let reopened = vault
            .unseal(key, &info.endpoint, &record, &|| false)
            .unwrap();
        assert!(reopened.as_bytes() == secret.as_bytes());
        let mut other = info.endpoint;
        other.user = "other".into();
        assert!(matches!(
            vault.unseal(key, &other, &record, &|| false),
            Err(NetworkError::Vault)
        ));
        let other_key = Key {
            revision: key.revision + 1,
            ..key
        };
        assert!(matches!(
            vault.unseal(other_key, &other, &record, &|| false),
            Err(NetworkError::Vault)
        ));
        vault.remove(key).unwrap();
    }
}
