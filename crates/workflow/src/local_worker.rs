use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;
use wdeck_metadata::{
    cache_local_image, cache_pe_icon_file, cache_vndb_image, inspect_pe_bound, ImageCandidate,
    MetadataError, VndbClient, WorkerResponse,
};
use wdeck_proxy::Route;
use wdeck_storage::fs::{remove_child, Dir};
mod draft;
pub(crate) use draft::{promote, reap, stage_id, DraftCache, PreviewFile};

const IMAGE_INPUT_MAX: u64 = 24 * 1024 * 1024;
use wdeck_metadata::PE_INPUT_MAX;
const OUTPUT_MAX: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);
const REMOTE_TIMEOUT: Duration = wdeck_metadata::IMAGE_DOWNLOAD_BUDGET.saturating_add(TIMEOUT);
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
    Nup,
    Icon {
        group: String,
        language: u16,
        frame: u16,
    },
}

struct CacheScratch {
    owner: std::sync::Arc<draft::Folder>,
    root: Dir,
    directory: Dir,
    name: String,
    path: PathBuf,
}

impl CacheScratch {
    fn open(cache: &Path) -> Result<Self> {
        let owner = draft::acquire(cache)?;
        let root = owner.directory.clone_handle()?;
        let name = format!(".metadata-{}", Uuid::new_v4());
        let directory = root.mkdir(OsStr::new(&name), 0o700)?;
        let path = cache.join(&name);
        Ok(Self {
            owner,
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
        self.owner.accept(
            &self.directory,
            &image.digest,
            [
                (original, original_digest.into()),
                (thumbnail, thumbnail_digest.into()),
            ],
        )?;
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
    read_cancellable(backend, input, kind, cache, None)
}

pub(crate) fn read_cancellable(
    backend: Option<&LocalBackend>,
    input: File,
    kind: ReadKind,
    cache: Option<&Path>,
    cancel: Option<&wdeck_storage::Cancellation>,
) -> Result<WorkerResponse> {
    let backend = backend.ok_or_else(|| anyhow!("local metadata sandbox unavailable"))?;
    let metadata = input.metadata()?;
    let limit = match kind {
        ReadKind::Image => IMAGE_INPUT_MAX,
        ReadKind::Nup => wdeck_storage::Limits::default().bytes,
        _ => PE_INPUT_MAX,
    };
    ensure!(
        metadata.is_file(),
        "local metadata requires an ordinary file"
    );
    if metadata.len() > limit {
        if matches!(kind, ReadKind::Pe | ReadKind::Icon { .. }) {
            return Err(
                MetadataError::PeLimit(wdeck_metadata::PeLimit::File(metadata.len())).into(),
            );
        }
        return Err(MetadataError::TooLarge.into());
    }
    let args = match kind {
        ReadKind::Image => vec!["image".into()],
        ReadKind::Pe => vec!["pe".into()],
        ReadKind::Nup => vec!["nup".into()],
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
    run(backend, Stdio::from(input), args, None, cache, cancel)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImageRequest {
    candidate: ImageCandidate,
    reveal: bool,
}

pub(crate) fn remote(
    backend: Option<&LocalBackend>,
    candidate: ImageCandidate,
    reveal: bool,
    cache: &Path,
    fixed: Option<Route>,
) -> Result<WorkerResponse> {
    let backend = backend.ok_or_else(|| anyhow!("metadata sandbox unavailable"))?;
    let request = serde_json::to_vec(&ImageRequest { candidate, reveal })?;
    if request.len() as u64 > REQUEST_MAX {
        return Err(MetadataError::TooLarge.into());
    }
    run(
        backend,
        Stdio::piped(),
        vec!["vndb".into()],
        Some((request, fixed)),
        Some(cache),
        None,
    )
}

fn run(
    backend: &LocalBackend,
    input: Stdio,
    args: Vec<String>,
    request: Option<(Vec<u8>, Option<Route>)>,
    cache: Option<&Path>,
    cancel: Option<&wdeck_storage::Cancellation>,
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
    // Only an explicitly selected provider image enables the shared network.
    // The provider validates canonical CDN references and HTTPS.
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
    if let Some(token) = cancel {
        token.check()?;
    }
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("sandbox output unavailable"))?;
    let stdin = child.stdin.take();
    let reader = std::thread::spawn(move || -> Result<Vec<u8>> {
        let mut input = BufReader::new(stdout.take(OUTPUT_MAX + 1));
        if let Some((request, fixed)) = request {
            let mut channel = stdin.ok_or_else(|| anyhow!("sandbox input unavailable"))?;
            channel.write_all(&request)?;
            channel.write_all(b"\n")?;
            return serve_image(&mut input, &mut channel, || {
                fixed.clone().map_or_else(wdeck_metadata::network_route, Ok)
            });
        }
        let mut output = Vec::new();
        input.read_to_end(&mut output)?;
        Ok(output)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_some_and(wdeck_storage::Cancellation::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(MetadataError::LocalFileUnavailable.into());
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
    if let Some(token) = cancel {
        token.check()?;
    }
    let mut response: WorkerResponse = serde_json::from_slice(&output)?;
    let image = match &mut response {
        WorkerResponse::Image { image } => Some(image),
        WorkerResponse::Nup { evidence } => evidence.icon.as_mut(),
        _ => None,
    };
    if let Some(image) = image {
        let cache = cache.ok_or_else(|| anyhow!("sandbox unexpectedly returned an image"))?;
        scratch.as_ref().unwrap().promote(image, cache)?;
    }
    Ok(response)
}

// One validated image, at most two curl attempts. The sandbox never obtains
// access to the user configuration directory or the system bus.
fn serve_image(
    input: &mut impl BufRead,
    channel: &mut impl Write,
    mut resolve: impl FnMut() -> wdeck_metadata::Result<Route>,
) -> Result<Vec<u8>> {
    for n in 0..=2 {
        let mut line = Vec::new();
        input.read_until(b'\n', &mut line)?;
        if line != b"route\n" {
            ensure!(!line.ends_with(b"\n"), "unexpected sandbox message");
            return Ok(line);
        }
        ensure!(n < 2, "excessive route requests");
        serde_json::to_writer(&mut *channel, &resolve())?;
        channel.write_all(b"\n")?;
        channel.flush()?;
    }
    unreachable!()
}

fn request_route() -> wdeck_metadata::Result<Route> {
    let mut out = std::io::stdout().lock();
    out.write_all(b"route\n")
        .and_then(|()| out.flush())
        .map_err(|_| MetadataError::ProxyInvalid)?;
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(65536)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| MetadataError::ProxyInvalid)?;
    if !bytes.ends_with(b"\n") {
        return Err(MetadataError::ProxyInvalid);
    }
    serde_json::from_slice(&bytes).map_err(|_| MetadataError::ProxyInvalid)?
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
        [kind] if kind == OsStr::new("nup") => Ok(WorkerResponse::Nup {
            evidence: wdeck_metadata::inspect_nup_file(file()?, cache.is_dir().then_some(cache))?,
        }),
        [kind] if kind == OsStr::new("pe") => Ok(match inspect_pe_bound(file()?) {
            Ok(evidence) => WorkerResponse::Pe { evidence },
            Err((error, binding)) => WorkerResponse::PeRejected { error, binding },
        }),
        [kind] if kind == OsStr::new("image") => Ok(WorkerResponse::Image {
            image: cache_local_image(input, cache)?,
        }),
        [kind] if kind == OsStr::new("vndb") => {
            let mut request = Vec::new();
            std::io::stdin()
                .lock()
                .take(REQUEST_MAX + 2)
                .read_until(b'\n', &mut request)
                .map_err(|_| MetadataError::InvalidRequest)?;
            if request.pop() != Some(b'\n') || request.len() as u64 > REQUEST_MAX {
                return Err(MetadataError::TooLarge);
            }
            let ImageRequest { candidate, reveal } =
                serde_json::from_slice(&request).map_err(|_| MetadataError::InvalidRequest)?;
            let image = cache_vndb_image(
                &VndbClient::with_resolver(request_route),
                &candidate,
                reveal,
                cache,
            )?;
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
pub(crate) mod tests {
    use super::*;
    use wdeck_metadata::{CachedImage, ImageKind, ImageSource};

    pub(crate) fn sample(cache: &DraftCache, bytes: &[u8]) -> Result<CachedImage> {
        let scratch = CacheScratch::open(cache.path())?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        let mut image = CachedImage {
            original: PathBuf::from(format!("/cache/{digest}.png")),
            thumbnail: PathBuf::from(format!("/cache/{digest}.thumb-v1-384.png")),
            digest,
            source: ImageSource::Local,
            width: 1,
            height: 1,
        };
        for path in [&image.original, &image.thumbnail] {
            scratch
                .directory
                .create_file(path.file_name().unwrap(), 0o600)?
                .write_all(bytes)?;
        }
        scratch.promote(&mut image, cache.path())?;
        Ok(image)
    }

    #[test]
    fn images_stay_in_private_memory_until_chosen_and_disappear_on_drop() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let target = tempfile::tempdir()?;
        std::fs::set_permissions(target.path(), std::fs::Permissions::from_mode(0o700))?;
        assert!(CacheScratch::open(target.path()).is_err());
        let cache = DraftCache::new()?;
        let one = sample(&cache, b"one")?;
        let two = sample(&cache, b"two")?;
        assert_eq!(one, sample(&cache, b"one")?);
        assert_eq!(std::fs::read_dir(target.path())?.count(), 0);
        let input = vec![
            one.original.to_string_lossy().into_owned(),
            one.thumbnail.to_string_lossy().into_owned(),
            "existing".to_owned(),
        ];
        let output = cache.publish(target.path(), &input)?;
        assert_eq!(output, cache.publish(target.path(), &input)?);
        assert_eq!(std::fs::read(&output[0])?, b"one");
        assert_eq!(output[2], "existing");
        assert_eq!(std::fs::read_dir(target.path())?.count(), 2);
        assert!(!target
            .path()
            .join(two.original.file_name().unwrap())
            .exists());
        assert!(one.original.exists());
        let path = cache.path().to_owned();
        drop(cache);
        assert!(!path.exists());
        assert!(CacheScratch::open(&path).is_err());
        assert_eq!(std::fs::read(&output[1])?, b"one");
        Ok(())
    }

    #[test]
    fn conflicting_thumbnail_rolls_back_new_original_and_allows_retry() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let target = tempfile::tempdir()?;
        std::fs::set_permissions(target.path(), std::fs::Permissions::from_mode(0o700))?;
        let cache = DraftCache::new()?;
        let image = sample(&cache, b"image")?;
        let path = target.path().join(image.thumbnail.file_name().unwrap());
        let original = target.path().join(image.original.file_name().unwrap());
        std::fs::write(&path, b"previous")?;
        let selected = [image.thumbnail.to_string_lossy().into_owned()];
        assert!(cache.publish(target.path(), &selected).is_err());
        assert!(!original.exists());
        assert_eq!(std::fs::read(&path)?, b"previous");
        std::fs::remove_file(&path)?;
        assert!(cache.publish(target.path(), &selected).is_ok());
        assert_eq!(std::fs::read(&original)?, b"image");
        Ok(())
    }

    #[test]
    fn late_worker_or_other_draft_cannot_publish_discarded_files() -> Result<()> {
        let one = DraftCache::new()?;
        let two = DraftCache::new()?;
        let preview = sample(&one, b"original")?;
        let target = tempfile::tempdir()?;
        let selected = [preview.original.to_string_lossy().into_owned()];
        assert!(two.publish(target.path(), &selected).is_err());
        let worker = CacheScratch::open(one.path())?;
        let path = one.path().to_owned();
        drop(one);
        assert!(CacheScratch::open(&path).is_err());
        drop(worker);
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(target.path())?.count(), 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires Bubblewrap, metadata worker and public provider network access"]
    fn live_cover_downloads_remain_in_the_draft_sandbox() -> Result<()> {
        use wdeck_metadata::{ApprovedQuery, Provider};
        let backend = LocalBackend {
            worker: std::env::var_os("WD_TEST_METADATA_WORKER").unwrap().into(),
            bubblewrap: std::env::var_os("WD_TEST_BWRAP").unwrap().into(),
        };
        let route = std::env::var("WDECK_TEST_METADATA_PROXY").map_or(Route::default(), |url| {
            Route::Http {
                endpoint: url.parse().unwrap(),
                no_proxy: String::new(),
            }
        });
        for (provider, key) in [
            (Provider::Steam, "steam:620"),
            (Provider::Bangumi, "bangumi:10038"),
        ] {
            let cache = DraftCache::new()?;
            let client = VndbClient::with_route(route.clone());
            let works = client.lookup(&ApprovedQuery::for_provider(provider, key)?)?;
            let candidate = works[0].artwork(None).portrait[0].clone();
            let expected = candidate.source();
            let response = remote(
                Some(&backend),
                candidate,
                true,
                cache.path(),
                Some(route.clone()),
            )?;
            let WorkerResponse::Image { image } = response else {
                panic!("unexpected response for {provider:?} {response:?}")
            };
            assert_eq!(image.source, expected);
            assert!(image.original.starts_with(cache.path()) && image.original.is_file());
            assert!(image.thumbnail.starts_with(cache.path()) && image.thumbnail.is_file());
            drop(cache);
            assert!(!image.original.exists() && !image.thumbnail.exists());
        }
        Ok(())
    }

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
        let request = ImageRequest {
            candidate: candidate.clone(),
            reveal: false,
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!((bytes.len() as u64) < REQUEST_MAX);
        let decoded: ImageRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.candidate, request.candidate);
        assert!(!decoded.reveal);
        let mut calls = 0;
        let mut replies = Vec::new();
        let result = serve_image(&mut &b"route\nroute\n{}"[..], &mut replies, || {
            calls += 1;
            if calls == 1 {
                Ok(Route::default())
            } else {
                Err(MetadataError::ProxyInvalid)
            }
        })
        .unwrap();
        assert_eq!(result, b"{}");
        assert_eq!(calls, 2);
        assert!(String::from_utf8(replies)
            .unwrap()
            .contains("proxy_invalid"));
        assert!(
            serve_image(&mut &b"route\nroute\nroute\n"[..], &mut Vec::new(), || Ok(
                Route::default()
            ))
            .is_err()
        );
        let invalid = serde_json::json!({
            "candidate": candidate,
            "reveal": false,
            "route": {"http": {"endpoint": "http://user@proxy.example:80", "no_proxy": ""}},
        });
        assert!(serde_json::from_value::<ImageRequest>(invalid).is_err());
    }
}
