use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;
use wdeck_metadata::{
    cache_local_image, cache_pe_icon_file, cache_vndb_image, inspect_pe_file, ImageCandidate,
    MetadataError, VndbClient, WorkerResponse,
};
use wdeck_proxy::Route;
use wdeck_storage::fs::{remove_child, Dir};

const IMAGE_INPUT_MAX: u64 = 24 * 1024 * 1024;
const PE_INPUT_MAX: u64 = 4 * 1024 * 1024 * 1024;
const OUTPUT_MAX: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);
// Images may take two 18 s attempts plus the bounded backoff and decode.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(43);
const REQUEST_MAX: u64 = 8192;
const THUMBNAIL_MAX: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct LocalBackend {
    pub bubblewrap: PathBuf,
    pub worker: PathBuf,
}

impl LocalBackend {
    pub fn discover() -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        let worker = executable.parent()?.join("wdeck-workflow-metadata");
        let bubblewrap = PathBuf::from("/usr/bin/bwrap");
        if !worker.is_file() || !bubblewrap.is_file() {
            return None;
        }
        Some(Self { worker, bubblewrap })
    }
}

pub(crate) enum ReadKind {
    Image,
    Pe,
    Icon {
        group: String,
        language: u16,
        frame: u16,
    },
}

struct CacheScratch {
    root: Dir,
    directory: Dir,
    name: String,
    path: PathBuf,
}

impl CacheScratch {
    fn open(cache: &Path) -> Result<Self> {
        let root = Dir::open(cache)?;
        root.check_private()?;
        let name = format!(".metadata-{}", Uuid::new_v4());
        let directory = root.mkdir(OsStr::new(&name), 0o700)?;
        let path = cache.join(&name);
        Ok(Self {
            root,
            directory,
            name,
            path,
        })
    }

    fn promote(&self, image: &mut wdeck_metadata::CachedImage, cache: &Path) -> Result<()> {
        ensure!(
            image.digest.len() == 64
                && image.digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                && (1..=8192).contains(&image.width)
                && (1..=8192).contains(&image.height)
                && u64::from(image.width) * u64::from(image.height) <= 16 * 1024 * 1024,
            "invalid decoded image description"
        );
        let original = image
            .original
            .file_name()
            .ok_or_else(|| anyhow!("invalid image name"))?;
        let thumbnail = image
            .thumbnail
            .file_name()
            .ok_or_else(|| anyhow!("invalid thumbnail name"))?;
        ensure!(
            image.original.parent() == Some(Path::new("/cache"))
                && image.thumbnail.parent() == Some(Path::new("/cache"))
                && image.original.file_stem() == Some(OsStr::new(&image.digest))
                && image
                    .original
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|extension| matches!(
                        extension,
                        "png" | "jpg" | "webp" | "ico" | "bmp"
                    ))
                && thumbnail == OsStr::new(&format!("{}.thumb-v1-384.png", image.digest)),
            "invalid decoded image paths"
        );
        let original_digest = file_digest(self.directory.read(original)?, IMAGE_INPUT_MAX)?;
        ensure!(
            format!("{original_digest:x}") == image.digest,
            "image cache digest mismatch"
        );
        let thumbnail_digest = file_digest(self.directory.read(thumbnail)?, THUMBNAIL_MAX)?;
        for (name, digest, limit) in [
            (original, original_digest, IMAGE_INPUT_MAX),
            (thumbnail, thumbnail_digest, THUMBNAIL_MAX),
        ] {
            match self.directory.rename_noreplace(name, &self.root, name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure!(
                        file_digest(self.root.read(name)?, limit)? == digest,
                        "image cache entry already differs"
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
        self.root.sync()?;
        image.original = cache.join(original);
        image.thumbnail = cache.join(thumbnail);
        Ok(())
    }
}

impl Drop for CacheScratch {
    fn drop(&mut self) {
        let name = OsStr::new(&self.name);
        if let Ok(current) = self.root.child(name) {
            if current
                .identity()
                .ok()
                .is_some_and(|id| self.directory.identity().ok() == Some(id))
            {
                let _ = remove_child(&self.root, name, 8);
            }
        }
    }
}

fn file_digest(file: File, limit: u64) -> Result<sha2::digest::Output<Sha256>> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit,
        "invalid image cache file"
    );
    let mut file = file.take(limit + 1);
    let mut hasher = Sha256::new();
    let mut bytes = 0;
    let mut chunk = [0; 64 * 1024];
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        ensure!(bytes <= limit, "image cache file exceeds size limit");
        hasher.update(&chunk[..count]);
    }
    Ok(hasher.finalize())
}

pub(crate) fn read(
    backend: Option<&LocalBackend>,
    input: File,
    kind: ReadKind,
    cache: Option<&Path>,
) -> Result<WorkerResponse> {
    let backend = backend.ok_or_else(|| anyhow!("local metadata sandbox unavailable"))?;
    let metadata = input.metadata()?;
    let limit = if matches!(kind, ReadKind::Image) {
        IMAGE_INPUT_MAX
    } else {
        PE_INPUT_MAX
    };
    ensure!(
        metadata.is_file(),
        "local metadata requires an ordinary file"
    );
    if metadata.len() > limit {
        return Err(MetadataError::TooLarge.into());
    }
    let args = match kind {
        ReadKind::Image => vec!["image".into()],
        ReadKind::Pe => vec!["pe".into()],
        ReadKind::Icon {
            group,
            language,
            frame,
        } => {
            vec![
                "icon".into(),
                group,
                language.to_string(),
                frame.to_string(),
            ]
        }
    };
    run(backend, Stdio::from(input), args, None, cache)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImageRequest {
    candidate: ImageCandidate,
    reveal: bool,
    route: Route,
}

pub(crate) fn remote(
    backend: Option<&LocalBackend>,
    candidate: ImageCandidate,
    reveal: bool,
    cache: &Path,
    route: Route,
) -> Result<WorkerResponse> {
    let backend = backend.ok_or_else(|| anyhow!("metadata sandbox unavailable"))?;
    let request = serde_json::to_vec(&ImageRequest {
        candidate,
        reveal,
        route,
    })?;
    if request.len() as u64 > REQUEST_MAX {
        return Err(MetadataError::TooLarge.into());
    }
    run(
        backend,
        Stdio::piped(),
        vec!["vndb".into()],
        Some(request),
        Some(cache),
    )
}

fn run(
    backend: &LocalBackend,
    input: Stdio,
    args: Vec<String>,
    request: Option<Vec<u8>>,
    cache: Option<&Path>,
) -> Result<WorkerResponse> {
    ensure!(
        backend.bubblewrap.is_absolute() && backend.worker.is_absolute(),
        "sandbox paths must be absolute"
    );
    let mut command = Command::new(backend.bubblewrap.canonicalize()?);
    command.env_clear().args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--proc",
        "/proc",
    ]);
    for runtime in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
        if Path::new(runtime).is_dir() {
            command.args(["--ro-bind", runtime, runtime]);
        }
    }
    let network = request.is_some();
    // Only an explicitly selected VNDB image request enables the shared
    // network. The provider validates canonical CDN references and HTTPS.
    // Curl, its name resolution configuration and CA store are read-only.
    if network {
        command
            .arg("--share-net")
            .args(["--dev-bind", "/dev/null", "/dev/null"]);
        for path in [
            "/usr/bin/curl",
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/ssl/certs",
            "/etc/pki",
        ] {
            if Path::new(path).exists() {
                command.args(["--ro-bind", path, path]);
            }
        }
    }
    command
        .arg("--ro-bind")
        .arg(backend.worker.canonicalize()?)
        .arg("/worker");
    let scratch = cache.map(CacheScratch::open).transpose()?;
    if let Some(scratch) = &scratch {
        command.arg("--bind").arg(&scratch.path).arg("/cache");
    }
    command
        .args(["--remount-ro", "/", "--chdir", "/", "--", "/worker"])
        .args(args);
    // A prechecked file is the only local input. In particular, the parser
    // cannot reinterpret a user-controlled path in its sandbox.
    command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            let cores = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &cores) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    if let Some(request) = request {
        if let Some(mut channel) = child.stdin.take() {
            let _ = channel.write_all(&request);
        }
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("sandbox output unavailable"))?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout.take(OUTPUT_MAX + 1).read_to_end(&mut output)?;
        Ok::<_, std::io::Error>(output)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= if network { REMOTE_TIMEOUT } else { TIMEOUT } {
            let _ = child.kill();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Err(MetadataError::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    ensure!(status.success(), "local metadata sandbox failed");
    let output = reader
        .join()
        .map_err(|_| anyhow!("metadata output reader stopped"))??;
    ensure!(
        output.len() as u64 <= OUTPUT_MAX,
        "metadata output too large"
    );
    let mut response: WorkerResponse = serde_json::from_slice(&output)?;
    if let WorkerResponse::Image { image } = &mut response {
        let cache = cache.ok_or_else(|| anyhow!("sandbox unexpectedly returned an image"))?;
        scratch.as_ref().unwrap().promote(image, cache)?;
    }
    Ok(response)
}

fn limited(resource: libc::__rlimit_resource_t, bound: libc::rlim_t) -> bool {
    let mut current = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(resource, current.as_mut_ptr()) } != 0 {
        return false;
    }
    let mut current = unsafe { current.assume_init() };
    current.rlim_cur = current.rlim_cur.min(bound);
    current.rlim_max = current.rlim_max.min(bound);
    unsafe { libc::setrlimit(resource, &current) == 0 }
}

fn parse() -> wdeck_metadata::Result<WorkerResponse> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let input = Path::new("/proc/self/fd/0");
    let cache = Path::new("/cache");
    let file = || File::open(input).map_err(|_| MetadataError::LocalFileUnavailable);
    match args.as_slice() {
        [kind] if kind == OsStr::new("pe") => Ok(WorkerResponse::Pe {
            evidence: inspect_pe_file(file()?)?,
        }),
        [kind] if kind == OsStr::new("image") => Ok(WorkerResponse::Image {
            image: cache_local_image(input, cache)?,
        }),
        [kind] if kind == OsStr::new("vndb") => {
            let mut request = Vec::new();
            std::io::stdin()
                .take(REQUEST_MAX + 1)
                .read_to_end(&mut request)
                .map_err(|_| MetadataError::InvalidRequest)?;
            if request.len() as u64 > REQUEST_MAX {
                return Err(MetadataError::TooLarge);
            }
            let ImageRequest {
                candidate,
                reveal,
                route,
            } = serde_json::from_slice(&request).map_err(|_| MetadataError::InvalidRequest)?;
            let image =
                cache_vndb_image(&VndbClient::with_route(route), &candidate, reveal, cache)?;
            Ok(WorkerResponse::Image { image })
        }
        [kind, group, language, frame] if kind == OsStr::new("icon") => {
            let group = group.to_str().ok_or(MetadataError::InvalidRequest)?;
            let parse_id = |value: &OsStr| {
                value
                    .to_str()
                    .and_then(|value| value.parse::<u16>().ok())
                    .ok_or(MetadataError::InvalidRequest)
            };
            let image =
                cache_pe_icon_file(file()?, group, parse_id(language)?, parse_id(frame)?, cache)?;
            Ok(WorkerResponse::Image { image })
        }
        _ => Err(MetadataError::InvalidRequest),
    }
}

#[doc(hidden)]
pub fn metadata_worker_main() -> i32 {
    if !limited(libc::RLIMIT_AS, 768 * 1024 * 1024)
        || !limited(libc::RLIMIT_CPU, 12)
        || !limited(libc::RLIMIT_CORE, 0)
        || !limited(libc::RLIMIT_FSIZE, 64 * 1024 * 1024)
    {
        return 1;
    }
    let response = parse().unwrap_or_else(|error| WorkerResponse::Error { error });
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    if serde_json::to_writer(&mut stdout, &response).is_err() || stdout.flush().is_err() {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_metadata::ImageKind;

    #[test]
    fn image_worker_wire_request_carries_only_a_validated_proxy_route() {
        let candidate = ImageCandidate {
            id: "cv47663".into(),
            url: "https://t.vndb.org/cv/63/47663.jpg".into(),
            width: 256,
            height: 360,
            kind: ImageKind::WorkCover,
            work_id: None,
            release_id: None,
            languages: None,
            photo: false,
            sexual: None,
            violence: None,
            votes: None,
        };
        for route in [
            Route::Direct,
            Route::Http {
                endpoint: "http://127.0.0.1:7890".parse().unwrap(),
                no_proxy: "localhost,127.0.0.1,::1".into(),
            },
        ] {
            let request = ImageRequest {
                candidate: candidate.clone(),
                reveal: false,
                route,
            };
            let bytes = serde_json::to_vec(&request).unwrap();
            assert!((bytes.len() as u64) < REQUEST_MAX);
            let decoded: ImageRequest = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded.candidate, request.candidate);
            assert_eq!(decoded.route, request.route);
            assert!(!decoded.reveal);
        }
        let invalid = serde_json::json!({
            "candidate": candidate,
            "reveal": false,
            "route": {"http": {"endpoint": "http://user@proxy.example:80", "no_proxy": ""}},
        });
        assert!(serde_json::from_value::<ImageRequest>(invalid).is_err());
    }
}
