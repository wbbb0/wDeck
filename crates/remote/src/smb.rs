//! One isolated Samba context per process. Resolve the public libsmbclient ABI
//! at runtime so local browsing still works on distributions without Samba.
use super::{
    check_parts,
    private_io::Secret,
    reader::{Provider, ReadEvent, ReadSpec},
    DirectoryListing, FileDetails, FileStamp, ListedVersion, NetworkError as Error, Omission,
    ReadFailure, ReadPhase, Result,
};
use libc::{c_char, c_int, c_void};
use std::{
    ffi::{CStr, CString},
    ptr,
    sync::OnceLock,
};
use wdeck_protocol::{Endpoint, NetworkProtocol, RemoteItem};

mod saves;
use saves::SaveOps;

type Ptr = *mut c_void;
type Auth = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *mut c_char,
    c_int,
    *mut c_char,
    c_int,
    *mut c_char,
    c_int,
);
struct Login {
    host: String,
    domain: String,
    user: String,
    password: Secret,
}
static LOGIN: OnceLock<Login> = OnceLock::new();
unsafe extern "C" fn login(
    server: *const c_char,
    _share: *const c_char,
    domain: *mut c_char,
    dl: c_int,
    user: *mut c_char,
    ul: c_int,
    pass: *mut c_char,
    pl: c_int,
) {
    // Never supply credentials to a different server (including a referral).
    let Some(auth) = LOGIN.get() else { return };
    for (dst, n) in [(domain, dl), (user, ul), (pass, pl)] {
        if !dst.is_null() && n > 0 {
            *dst = 0;
        }
    }
    if server.is_null()
        || !CStr::from_ptr(server)
            .to_bytes()
            .eq_ignore_ascii_case(auth.host.as_bytes())
    {
        return;
    }
    for (dst, n, value) in [
        (domain, dl, auth.domain.as_bytes()),
        (user, ul, auth.user.as_bytes()),
        (pass, pl, auth.password.as_bytes()),
    ] {
        if !dst.is_null() && n > 0 && value.len() < n as usize {
            ptr::copy_nonoverlapping(value.as_ptr(), dst.cast(), value.len());
            *dst.add(value.len()) = 0;
        }
    }
}

#[repr(C)]
struct Dirent {
    kind: u32,
    length: u32,
    comment_length: u32,
    comment: *const c_char,
    name_length: u32,
    name: [u8; 1],
}
// Public libsmb_file_info layout from libsmbclient.h. Unlike plain
// readdir this also exposes reparse points and file metadata in one call.
#[repr(C)]
struct FileInfo {
    size: u64,
    attrs: u16,
    uid: libc::uid_t,
    gid: libc::gid_t,
    birth: libc::timespec,
    modified: libc::timespec,
    accessed: libc::timespec,
    changed: libc::timespec,
    name: *const c_char,
    short_name: *const c_char,
}
type ReadPlus = unsafe extern "C" fn(Ptr, Ptr) -> *const FileInfo;
type OpenDir = unsafe extern "C" fn(Ptr, *const c_char) -> Ptr;
type ReadDir = unsafe extern "C" fn(Ptr, Ptr) -> *const Dirent;
type Close = unsafe extern "C" fn(Ptr, Ptr) -> c_int;
type Open = unsafe extern "C" fn(Ptr, *const c_char, c_int, libc::mode_t) -> Ptr;
type Read = unsafe extern "C" fn(Ptr, Ptr, Ptr, usize) -> isize;
type Seek = unsafe extern "C" fn(Ptr, Ptr, libc::off_t, c_int) -> libc::off_t;
type Stat = unsafe extern "C" fn(Ptr, Ptr, *mut libc::stat) -> c_int;
pub struct Smb {
    ctx: Ptr,
    host: String,
    root: Vec<String>,
    opendir: OpenDir,
    readdir: ReadDir,
    plus: ReadPlus,
    closedir: Close,
    open: Open,
    read: Read,
    seek: Option<Seek>,
    close: Close,
    stat: Stat,
    saves: Option<SaveOps>,
}
fn last_error() -> Error {
    smb_error(std::io::Error::last_os_error().raw_os_error())
}

fn smb_error(errno: Option<c_int>) -> Error {
    match errno {
        Some(libc::EACCES | libc::EPERM) => Error::Denied,
        Some(libc::ENOENT | libc::ENOTDIR) => Error::Missing,
        Some(libc::ETIMEDOUT) => Error::Timeout,
        _ => Error::Offline,
    }
}
fn encoded(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char)
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
impl Smb {
    pub fn connect(endpoint: Endpoint, password: Secret) -> Result<Self> {
        let NetworkProtocol::Smb { share, domain } = endpoint.protocol else {
            return Err(Error::Invalid);
        };
        let guest = endpoint.user.is_empty();
        LOGIN
            .set(Login {
                host: endpoint.host.clone(),
                domain,
                user: if guest { "guest".into() } else { endpoint.user },
                password,
            })
            .map_err(|_| Error::Invalid)?;
        let mut root = if share.is_empty() {
            Vec::new()
        } else {
            vec![share]
        };
        root.extend(endpoint.base);
        // Function signatures follow libsmbclient.h. The library and its context
        // live until exit of this single-purpose subprocess.
        unsafe {
            let lib = libc::dlopen(
                c"libsmbclient.so.0".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return Err(Error::Unavailable);
            }
            macro_rules! symbol {
                ($name:literal,$t:ty) => {{
                    let raw = libc::dlsym(lib, concat!("smbc_", $name, "\0").as_ptr().cast());
                    if raw.is_null() {
                        return Err(Error::Unavailable);
                    }
                    std::mem::transmute::<Ptr, $t>(raw)
                }};
            }
            let ctx = symbol!("new_context", unsafe extern "C" fn() -> Ptr)();
            if ctx.is_null() {
                return Err(Error::Unavailable);
            }
            symbol!("setFunctionAuthData", unsafe extern "C" fn(Ptr, Auth))(ctx, login);
            symbol!("setPort", unsafe extern "C" fn(Ptr, u16))(ctx, endpoint.port);
            if symbol!(
                "setOptionProtocols",
                unsafe extern "C" fn(Ptr, *const c_char, *const c_char) -> c_int
            )(ctx, c"SMB2".as_ptr(), c"SMB3".as_ptr())
                == 0
            {
                return Err(Error::Unavailable);
            }
            type Set = unsafe extern "C" fn(Ptr, c_int);
            symbol!("setTimeout", Set)(ctx, 4500);
            symbol!("setOptionUseKerberos", Set)(ctx, 0);
            symbol!("setOptionFallbackAfterKerberos", Set)(ctx, 0);
            symbol!("setOptionUseCCache", Set)(ctx, 0);
            symbol!("setOptionNoAutoAnonymousLogin", Set)(ctx, (!guest) as i32);
            symbol!("setOptionUrlEncodeReaddirEntries", Set)(ctx, 0);
            if symbol!("init_context", unsafe extern "C" fn(Ptr) -> Ptr)(ctx).is_null() {
                return Err(Error::Unavailable);
            }
            macro_rules! method {
                ($s:literal,$t:ty) => {
                    symbol!($s, unsafe extern "C" fn(Ptr) -> Option<$t>)(ctx)
                        .ok_or(Error::Unavailable)?
                };
            }
            // Missing write support must not disable ordinary browsing.
            let saves = (|| -> Result<SaveOps> {
                Ok(SaveOps {
                    write: method!("getFunctionWrite", saves::Write),
                    mkdir: method!("getFunctionMkdir", saves::Mkdir),
                    unlink: method!("getFunctionUnlink", saves::Unlink),
                    rename: method!("getFunctionRename", saves::Rename),
                    share_mode: symbol!("setOptionOpenShareMode", Set),
                })
            })()
            .ok();
            Ok(Self {
                ctx,
                root,
                host: endpoint.host,
                opendir: method!("getFunctionOpendir", OpenDir),
                readdir: method!("getFunctionReaddir", ReadDir),
                plus: method!("getFunctionReaddirPlus", ReadPlus),
                closedir: method!("getFunctionClosedir", Close),
                open: method!("getFunctionOpen", Open),
                read: method!("getFunctionRead", Read),
                seek: {
                    let accessor = libc::dlsym(lib, c"smbc_getFunctionLseek".as_ptr());
                    if accessor.is_null() {
                        None
                    } else {
                        let accessor = std::mem::transmute::<
                            Ptr,
                            unsafe extern "C" fn(Ptr) -> Option<Seek>,
                        >(accessor);
                        accessor(ctx)
                    }
                },
                close: method!("getFunctionClose", Close),
                stat: method!("getFunctionFstat", Stat),
                saves,
            })
        }
    }
    fn url(&self, path: &[String]) -> Result<CString> {
        let mut url = format!("smb://{}", self.host);
        check_parts(&self.root)?;
        check_parts(path)?;
        for part in self.root.iter().chain(path) {
            url.push('/');
            url.push_str(&encoded(part));
        }
        CString::new(url).map_err(|_| Error::Invalid)
    }
    unsafe fn stamp(&self, file: Ptr) -> Result<FileStamp> {
        let mut s = std::mem::zeroed::<libc::stat>();
        if (self.stat)(self.ctx, file, &mut s) != 0 {
            return Err(last_error());
        }
        if s.st_mode & libc::S_IFMT != libc::S_IFREG || s.st_size < 0 {
            return Err(Error::Invalid);
        }
        Ok(FileStamp {
            size: s.st_size as u64,
            modified: (s.st_mtime, s.st_mtime_nsec),
            changed: change_time(s.st_ctime, s.st_ctime_nsec),
            file_number: std::num::NonZeroU64::new(s.st_ino),
        })
    }

    unsafe fn stream_open(
        &self,
        file: Ptr,
        spec: ReadSpec,
        out: &mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> std::result::Result<bool, ReadFailure> {
        let before_error = ReadFailure::operation(ReadPhase::StatBefore);
        let before = self.stamp(file).map_err(before_error)?;
        let observed = FileDetails::from(before);
        if spec
            .expected
            .as_ref()
            .is_some_and(|expected| !expected.permits(&observed))
        {
            return Err(before_error(Error::Changed));
        }
        spec.validate(Some(before.size)).map_err(before_error)?;
        let read_error = ReadFailure::operation(ReadPhase::Read);
        out(ReadEvent::Start(observed)).map_err(read_error)?;
        let mut buf = vec![0u8; read_size(before.size - spec.offset)];
        if spec.offset != 0 {
            let mut at = 0;
            let mut position = 0;
            for (offset, bytes) in spec.probes {
                let start = offset as libc::off_t;
                if position != start && !self.seek_to(file, start).map_err(read_error)? {
                    return Ok(false);
                }
                let end = at + bytes;
                while at < end {
                    let desired = &mut buf[at..end];
                    let got =
                        (self.read)(self.ctx, file, desired.as_mut_ptr().cast(), desired.len());
                    if got < 0 {
                        return Err(read_error(last_error()));
                    }
                    if got == 0 {
                        return Err(read_error(Error::Changed));
                    }
                    if got as usize > desired.len() {
                        return Err(read_error(Error::Invalid));
                    }
                    at += got as usize;
                }
                position = start + bytes as libc::off_t;
            }
            let offset = spec.offset as libc::off_t;
            if position != offset && !self.seek_to(file, offset).map_err(read_error)? {
                return Ok(false);
            }
            if !out(ReadEvent::Probe(&buf[..at])).map_err(read_error)? {
                return Ok(false);
            }
        }
        let mut total = spec.offset;
        let mut request = super::CHUNK.min(buf.len());
        loop {
            let start = std::time::Instant::now();
            let size = (self.read)(self.ctx, file, buf.as_mut_ptr().cast(), request);
            if size < 0 {
                return Err(read_error(last_error()));
            }
            if size == 0 {
                break;
            }
            let chunk = buf[..request]
                .get(..size as usize)
                .ok_or_else(|| read_error(Error::Invalid))?;
            request = next_read(request, chunk.len(), start.elapsed()).min(buf.len());
            total += size as u64;
            if total > before.size {
                return Err(ReadFailure::LongRead {
                    expected: before.size,
                    read: total,
                });
            }
            // SMB request size is independent of IPC frames and cancellation points.
            for frame in chunk.chunks(super::CHUNK) {
                out(ReadEvent::Data(frame)).map_err(read_error)?;
            }
        }
        let after = self
            .stamp(file)
            .map_err(ReadFailure::operation(ReadPhase::StatAfter))?;
        if before != after || total != before.size {
            return Err(ReadFailure::EndOfFile {
                before,
                after,
                read: total,
            });
        }
        Ok(true)
    }

    unsafe fn seek_to(&self, file: Ptr, offset: libc::off_t) -> Result<bool> {
        let Some(seek) = self.seek else {
            return Ok(false);
        };
        let actual = seek(self.ctx, file, offset, libc::SEEK_SET);
        if actual >= 0 {
            return Ok(actual == offset);
        }
        let errno = std::io::Error::last_os_error().raw_os_error();
        match errno {
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::ESPIPE) => Ok(false),
            _ => Err(smb_error(errno)),
        }
    }

    fn with_file<T>(
        &self,
        path: &[String],
        read: impl FnOnce(Ptr) -> std::result::Result<T, ReadFailure>,
    ) -> std::result::Result<T, ReadFailure> {
        let open_error = ReadFailure::operation(ReadPhase::Open);
        if self.root.is_empty() && path.len() < 2 {
            return Err(open_error(Error::Invalid));
        }
        let url = self.url(path).map_err(open_error)?;
        unsafe {
            let file = (self.open)(self.ctx, url.as_ptr(), libc::O_RDONLY, 0);
            if file.is_null() {
                return Err(open_error(last_error()));
            }
            let result = read(file);
            let closed = (self.close)(self.ctx, file);
            let value = result?;
            if closed != 0 {
                return Err(ReadFailure::operation(ReadPhase::Close)(last_error()));
            }
            Ok(value)
        }
    }
}

fn change_time(seconds: i64, nanos: i64) -> Option<(i64, i64)> {
    (seconds > 0 && (0..1_000_000_000).contains(&nanos)).then_some((seconds, nanos))
}

fn listed_birth(
    modified: (i64, i64),
    changed: Option<(i64, i64)>,
    birth: Option<(i64, i64)>,
) -> Option<(i64, i64)> {
    // Samba 4.19 mirrors mtime in change and can synthesize birth from
    // access time. Reading the file can advance birth with no content change.
    birth.filter(|_| changed.is_some_and(|change| change != modified))
}

#[test]
fn smb_mirrored_times_do_not_report_an_atime_derived_birth() {
    let modified = (10, 0);
    assert_eq!(listed_birth(modified, Some(modified), Some((8, 0))), None);
    assert_eq!(listed_birth(modified, Some(modified), Some((10, 0))), None);
    assert_eq!(listed_birth(modified, None, Some((8, 0))), None);
    assert_eq!(
        listed_birth(modified, Some((11, 0)), Some((8, 0))),
        Some((8, 0))
    );
}

fn omission(attrs: u16) -> Option<Omission> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u16 = 0x400;
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(Omission::UnsupportedType)
}

impl Provider for Smb {
    fn make_save_directory(&mut self, dir: &crate::SaveDirectory) -> Result<()> {
        self.mkdir_save(dir)
    }

    fn publish_save(
        &mut self,
        target: &crate::SaveTarget,
        data: &[u8],
        commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        self.write_save(target, data, commit)
    }

    fn list(&mut self, path: &[String]) -> Result<DirectoryListing> {
        let shares = self.root.is_empty() && path.is_empty();
        let url = self.url(path)?;
        let mut listing = DirectoryListing::default();
        unsafe {
            let dir = (self.opendir)(self.ctx, url.as_ptr());
            if dir.is_null() {
                return Err(last_error());
            }
            loop {
                *libc::__errno_location() = 0;
                let (name, directory, size, modified, changed, omitted) = if shares {
                    let ptr = (self.readdir)(self.ctx, dir);
                    if ptr.is_null() {
                        if *libc::__errno_location() != 0 {
                            return Err(last_error());
                        }
                        break;
                    }
                    let entry = &*ptr;
                    if entry.kind != 3 {
                        continue;
                    }
                    let n = entry.name_length as usize;
                    if n > 1024 || n + std::mem::offset_of!(Dirent, name) >= entry.length as usize {
                        return Err(Error::Invalid);
                    }
                    let name = std::str::from_utf8(std::slice::from_raw_parts(
                        ptr::addr_of!((*ptr).name).cast(),
                        n,
                    ))
                    .map_err(|_| Error::Invalid)?;
                    (name, true, None, None, None, None)
                } else {
                    let ptr = (self.plus)(self.ctx, dir);
                    if ptr.is_null() {
                        if *libc::__errno_location() != 0 {
                            return Err(last_error());
                        }
                        break;
                    }
                    let e = &*ptr;
                    if e.name.is_null() {
                        return Err(Error::Invalid);
                    }
                    let name = CStr::from_ptr(e.name)
                        .to_str()
                        .map_err(|_| Error::Invalid)?;
                    let directory = e.attrs & 0x10 != 0;
                    let modified = (e.modified.tv_sec, e.modified.tv_nsec);
                    let changed = change_time(e.changed.tv_sec, e.changed.tv_nsec);
                    let birth = listed_birth(
                        modified,
                        changed,
                        change_time(e.birth.tv_sec, e.birth.tv_nsec),
                    );
                    (
                        name,
                        directory,
                        (!directory).then_some(e.size),
                        Some(modified),
                        Some(ListedVersion::Smb { changed, birth }),
                        omission(e.attrs),
                    )
                };
                if matches!(name, "." | "..") {
                    continue;
                }
                listing.push(
                    RemoteItem {
                        name: name.to_owned(),
                        directory,
                        size,
                        modified,
                    },
                    omitted,
                )?;
                if omitted.is_none() {
                    listing.versions.push(changed);
                }
            }
            if (self.closedir)(self.ctx, dir) != 0 {
                return Err(last_error());
            }
        }
        let mut entries: Vec<_> = listing.items.into_iter().zip(listing.versions).collect();
        entries.sort_by_cached_key(|(v, _)| (!v.directory, v.name.to_lowercase()));
        (listing.items, listing.versions) = entries.into_iter().unzip();
        Ok(listing)
    }
    fn stat(&mut self, path: &[String]) -> std::result::Result<FileDetails, ReadFailure> {
        self.with_file(path, |file| unsafe {
            self.stamp(file)
                .map(FileDetails::from)
                .map_err(ReadFailure::operation(ReadPhase::StatBefore))
        })
    }

    fn stream(
        &mut self,
        path: &[String],
        spec: ReadSpec,
        out: &mut dyn FnMut(ReadEvent<'_>) -> Result<bool>,
    ) -> std::result::Result<bool, ReadFailure> {
        self.with_file(path, |file| unsafe { self.stream_open(file, spec, out) })
    }
}

// Start with one frame. Only grow on a complete, timely response, keeping
// slow servers well inside the existing per-call and pipe deadlines.
fn next_read(request: usize, received: usize, elapsed: std::time::Duration) -> usize {
    if received < request || elapsed.as_millis() > 500 {
        super::CHUNK
    } else if elapsed.as_millis() < 200 {
        request * 2
    } else {
        request
    }
}

fn read_size(remaining: u64) -> usize {
    // The lower bound also covers the four 64 KiB resume probes.
    remaining.clamp(super::CHUNK as u64, 1024 * 1024) as usize
}

#[test]
fn smb_reads_are_bounded_and_still_fit_resume_probes() {
    use std::time::Duration;
    let frame = super::CHUNK;
    assert_eq!(
        next_read(frame, frame, Duration::from_millis(40)),
        frame * 2
    );
    assert_eq!(next_read(frame, frame, Duration::from_millis(400)), frame);
    assert_eq!(
        next_read(frame * 4, frame * 4, Duration::from_secs(1)),
        frame
    );
    assert_eq!(next_read(frame * 4, frame, Duration::from_millis(8)), frame);
    assert_eq!(read_size(0), super::CHUNK);
    assert_eq!(read_size(524288), 524288);
    assert_eq!(read_size(u64::MAX), 1024 * 1024);
}

#[test]
fn classify_reparse_points_independently_of_file_type_and_other_attributes() {
    for attrs in [0, 0x10, 0x20, 0x16] {
        assert_eq!(omission(attrs), None);
        assert_eq!(omission(attrs | 0x400), Some(Omission::UnsupportedType));
    }
}
