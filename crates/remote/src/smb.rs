//! One isolated Samba context per process. Resolve the public libsmbclient ABI
//! at runtime so local browsing still works on distributions without Samba.
use super::{
    check_parts, private_io::Secret, reader::Provider, DirectoryListing, FileStamp,
    NetworkError as Error, Omission, ReadFailure, ReadPhase, Result,
};
use libc::{c_char, c_int, c_void};
use std::{
    ffi::{CStr, CString},
    ptr,
    sync::OnceLock,
};
use wdeck_protocol::{Endpoint, NetworkProtocol, RemoteItem};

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
    close: Close,
    stat: Stat,
}
fn last_error() -> Error {
    match std::io::Error::last_os_error().raw_os_error() {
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
        let NetworkProtocol::Smb { share, domain } = endpoint.protocol;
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
                close: method!("getFunctionClose", Close),
                stat: method!("getFunctionFstat", Stat),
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
        })
    }

    unsafe fn stream_open(
        &self,
        file: Ptr,
        out: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> std::result::Result<(), ReadFailure> {
        let before = self
            .stamp(file)
            .map_err(ReadFailure::operation(ReadPhase::StatBefore))?;
        let mut total = 0;
        let mut buf = vec![0u8; super::CHUNK];
        let read_error = ReadFailure::operation(ReadPhase::Read);
        loop {
            let size = (self.read)(self.ctx, file, buf.as_mut_ptr().cast(), buf.len());
            if size < 0 {
                return Err(read_error(last_error()));
            }
            if size == 0 {
                break;
            }
            let chunk = buf
                .get(..size as usize)
                .ok_or_else(|| read_error(Error::Invalid))?;
            total += size as u64;
            if total > before.size {
                return Err(ReadFailure::LongRead {
                    expected: before.size,
                    read: total,
                });
            }
            out(chunk).map_err(ReadFailure::operation(ReadPhase::Read))?;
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
        Ok(())
    }
}
fn omission(attrs: u16) -> Option<Omission> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u16 = 0x400;
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(Omission::UnsupportedType)
}

impl Provider for Smb {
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
                let (name, directory, size, modified, omitted) = if shares {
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
                    (name, true, None, None, None)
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
                    (
                        name,
                        directory,
                        (!directory).then_some(e.size),
                        Some((e.modified.tv_sec, e.modified.tv_nsec)),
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
            }
            if (self.closedir)(self.ctx, dir) != 0 {
                return Err(last_error());
            }
        }
        listing
            .items
            .sort_by_cached_key(|v| (!v.directory, v.name.to_lowercase()));
        Ok(listing)
    }
    fn stream(
        &mut self,
        path: &[String],
        out: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> std::result::Result<(), ReadFailure> {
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
            self.stream_open(file, out)?;
            if (self.close)(self.ctx, file) != 0 {
                return Err(ReadFailure::operation(ReadPhase::Close)(last_error()));
            }
        }
        Ok(())
    }
}

#[test]
fn classify_reparse_points_independently_of_file_type_and_other_attributes() {
    for attrs in [0, 0x10, 0x20, 0x16] {
        assert_eq!(omission(attrs), None);
        assert_eq!(omission(attrs | 0x400), Some(Omission::UnsupportedType));
    }
}
