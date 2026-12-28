//! Minimal Linux bindings for the public UnRAR DLL API. Loaded in the worker
//! only, after Bubblewrap has isolated input from writable output.

use super::{Damage, RecoveryStep};
use crate::fs::Dir;
use crate::names::{archive_path, ArchivePaths};
use crate::patch_archive::{
    catalog::{max_bytes, Output, PATH_BYTES},
    decoder, PasswordError,
};
use crate::tree::check_space;
use crate::{issue, problem, Issue, Limits, Result, SessionPassword};
use libc::{c_char, c_int, c_long, c_uint, c_void, wchar_t};
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::{mem, ptr, slice};

const DLL_VERSION_MIN: i32 = 8;
const DLL_VERSION_MAX: i32 = 11;
const END_ARCHIVE: i32 = 10;
const RAR_OPEN_EXTRACT: u32 = 1;
const RAR_TEST: i32 = 1;
const DIRECTORY: u32 = 0x20;
const SPLIT_BEFORE: u32 = 1;
const DICTIONARY_MAX_KIB: u32 = 256 * 1024;
const CHANGE_VOLUME: u32 = 0;
const PROCESS_DATA: u32 = 1;
const NEED_PASSWORD: u32 = 2;
const CHANGE_VOLUME_WIDE: u32 = 3;
const NEED_PASSWORD_WIDE: u32 = 4;
const LARGE_DICTIONARY: u32 = 5;

type Handle = *mut c_void;
type Callback = unsafe extern "C" fn(c_uint, c_long, c_long, c_long) -> c_int;

// RAROpenArchiveDataEx and RARHeaderDataEx in the RARLAB public dll.hpp use
// pack(1) and reserve storage for extensions. Keep sizes/order ABI exact.
#[repr(C, packed)]
struct OpenData {
    archive: *mut c_char,
    archive_wide: *mut wchar_t,
    mode: c_uint,
    result: c_uint,
    comment: *mut c_char,
    comment_buffer_size: c_uint,
    comment_size: c_uint,
    comment_state: c_uint,
    flags: c_uint,
    callback: Option<Callback>,
    user_data: c_long,
    op_flags: c_uint,
    comment_wide: *mut wchar_t,
    mark_of_web: *mut wchar_t,
    max_disk_write: c_uint,
    max_allocate: c_uint,
    max_runtime: c_uint,
    reserved: [c_uint; 20],
}

#[repr(C, packed)]
struct HeaderData {
    archive: [c_char; 1024],
    archive_wide: [wchar_t; 1024],
    name: [c_char; 1024],
    name_wide: [wchar_t; 1024],
    flags: c_uint,
    packed_size: c_uint,
    packed_high: c_uint,
    unpacked_size: c_uint,
    unpacked_high: c_uint,
    host: c_uint,
    crc: c_uint,
    time: c_uint,
    version: c_uint,
    method: c_uint,
    attributes: c_uint,
    comment: *mut c_char,
    comment_buffer_size: c_uint,
    comment_size: c_uint,
    comment_state: c_uint,
    dictionary_size: c_uint,
    hash_type: c_uint,
    hash: [c_char; 32],
    redirect: c_uint,
    redirect_name: *mut wchar_t,
    redirect_size: c_uint,
    target_directory: c_uint,
    modification_low: c_uint,
    modification_high: c_uint,
    creation_low: c_uint,
    creation_high: c_uint,
    access_low: c_uint,
    access_high: c_uint,
    expanded_archive: *mut wchar_t,
    expanded_archive_size: c_uint,
    expanded_name: *mut wchar_t,
    expanded_name_size: c_uint,
    reserved: [c_uint; 982],
}

pub(crate) struct Library(*mut c_void);

impl Library {
    pub(crate) fn open(path: &std::ffi::CStr) -> Result<Self> {
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(problem(
                Issue::BackendUnavailable,
                "native archive library cannot be loaded",
            ));
        }
        Ok(Self(handle))
    }

    pub(crate) fn lookup(&self, symbol: &std::ffi::CStr) -> Result<*mut c_void> {
        let address = unsafe { libc::dlsym(self.0, symbol.as_ptr()) };
        if address.is_null() {
            return Err(problem(
                Issue::BackendUnavailable,
                "native archive symbol unavailable",
            ));
        }
        Ok(address)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.0) };
    }
}

type GetVersion = unsafe extern "C" fn() -> c_int;
type Open = unsafe extern "C" fn(*mut OpenData) -> Handle;
type Close = unsafe extern "C" fn(Handle) -> c_int;
type ReadHeader = unsafe extern "C" fn(Handle, *mut HeaderData) -> c_int;
type Process = unsafe extern "C" fn(Handle, c_int, *mut wchar_t, *mut wchar_t) -> c_int;

struct Archive {
    handle: Handle,
    close: Close,
    header: ReadHeader,
    process: Process,
}

impl Archive {
    fn open(library: &Library, first: &str, context: &mut Context) -> Result<Self> {
        // The loaded symbols have these exact public C signatures on Linux.
        let version = unsafe {
            mem::transmute::<*mut c_void, GetVersion>(library.lookup(c"RARGetDllVersion")?)
        };
        if !(DLL_VERSION_MIN..=DLL_VERSION_MAX).contains(&unsafe { version() }) {
            return Err(problem(
                Issue::BackendUnavailable,
                "unsupported UnRAR ABI version",
            ));
        }
        let open =
            unsafe { mem::transmute::<*mut c_void, Open>(library.lookup(c"RAROpenArchiveEx")?) };
        let close =
            unsafe { mem::transmute::<*mut c_void, Close>(library.lookup(c"RARCloseArchive")?) };
        let header = unsafe {
            mem::transmute::<*mut c_void, ReadHeader>(library.lookup(c"RARReadHeaderEx")?)
        };
        let process =
            unsafe { mem::transmute::<*mut c_void, Process>(library.lookup(c"RARProcessFileW")?) };
        let name = CString::new(format!("/input/{first}"))?;
        // All-zero is the documented initialization. A null function pointer
        // is represented by None and all integer/pointer fields accept zero.
        let mut options: OpenData = unsafe { mem::zeroed() };
        options.archive = name.as_ptr().cast_mut();
        options.mode = RAR_OPEN_EXTRACT;
        options.callback = Some(callback);
        options.user_data = (context as *mut Context) as c_long;
        options.max_allocate = 512;
        options.max_runtime = 3600;
        let handle = unsafe { open(&mut options) };
        if handle.is_null() {
            return Err(context.decode_error(options.result as i32));
        }
        Ok(Self {
            handle,
            close,
            header,
            process,
        })
    }

    fn header(&self, context: &mut Context) -> Result<Option<(HeaderData, String)>> {
        let mut header: HeaderData = unsafe { mem::zeroed() };
        let mut expanded = [0; 4096];
        header.expanded_name = expanded.as_mut_ptr();
        header.expanded_name_size = expanded.len() as c_uint;
        let status = unsafe { (self.header)(self.handle, &mut header) };
        context.check_callback()?;
        if status == END_ARCHIVE {
            return Ok(None);
        }
        if status != 0 {
            return Err(context.decode_error(status));
        }
        let fallback = header.name_wide;
        let name = if expanded[0] != 0 {
            &expanded[..]
        } else {
            &fallback[..]
        };
        let length = name
            .iter()
            .position(|value| *value == 0)
            .filter(|length| *length < name.len() - 1)
            .ok_or_else(|| problem(Issue::UnsafePath, "RAR entry path is truncated"))?;
        let path = name[..length]
            .iter()
            .map(|value| {
                char::from_u32(*value as u32)
                    .ok_or_else(|| problem(Issue::UnsafePath, "invalid Unicode in RAR entry"))
            })
            .collect::<Result<String>>()?;
        Ok(Some((header, path)))
    }

    fn read_contents(&self, context: &mut Context) -> Result<()> {
        // TEST validates the decoder's CRC and exposes decompressed bytes in
        // PROCESS_DATA. Only Rust opens output paths; no native extract mode.
        let status =
            unsafe { (self.process)(self.handle, RAR_TEST, ptr::null_mut(), ptr::null_mut()) };
        context.check_callback()?;
        if status != 0 {
            return Err(context.decode_error(status));
        }
        Ok(())
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        unsafe { (self.close)(self.handle) };
    }
}

struct Context {
    password: Option<SessionPassword>,
    encrypted: bool,
    root: Dir,
    limits: Limits,
    file: Option<File>,
    discard: bool,
    left: u64,
    output_bytes: u64,
    checked_space_at: u64,
    failure: Option<anyhow::Error>,
}

impl Context {
    fn check_callback(&mut self) -> Result<()> {
        self.failure.take().map_or(Ok(()), Err)
    }

    fn decode_error(&mut self, status: i32) -> anyhow::Error {
        if let Some(error) = self.failure.take() {
            return error;
        }
        match status {
            // Pre-RAR5 encryption can report a data error for an incorrect
            // password. Never fetch more data on ambiguous failures.
            12 if !self.encrypted => Damage::Corrupt.error(),
            15 => problem(Issue::MissingVolume, "RAR volume could not be opened"),
            22 => problem(Issue::NeedPassword, "RAR password required"),
            24 => problem(Issue::BadPassword, "RAR password did not match"),
            11 | 25 | 26 => problem(Issue::Limit, "RAR decoder exceeded a resource limit"),
            _ => problem(Issue::InvalidArchive, "RAR archive could not be verified"),
        }
    }

    fn data(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let count = bytes.len() as u64;
        self.left = self.left.checked_sub(count).ok_or_else(|| {
            problem(
                Issue::InvalidArchive,
                "RAR entry exceeded its declared size",
            )
        })?;
        self.output_bytes = self
            .output_bytes
            .checked_add(count)
            .filter(|written| *written <= self.limits.bytes)
            .ok_or_else(|| problem(Issue::Limit, "RAR output exceeds byte limit"))?;
        if self.discard {
            return Ok(());
        }
        if self.output_bytes - self.checked_space_at >= 4 * 1024 * 1024 {
            check_space(&self.root, count, self.limits.keep_free_bytes)?;
            self.checked_space_at = self.output_bytes;
        }
        self.file
            .as_mut()
            .ok_or_else(|| problem(Issue::InvalidArchive, "unexpected data in RAR entry"))?
            .write_all(bytes)?;
        Ok(())
    }
}

unsafe extern "C" fn callback(
    message: c_uint,
    data: c_long,
    first: c_long,
    second: c_long,
) -> c_int {
    // UnRAR invokes callbacks synchronously for this archive. It supplies
    // valid buffers for the byte count/capacity associated with each message.
    let context = unsafe { &mut *(data as *mut Context) };
    if context.failure.is_some() {
        return -1;
    }
    let result = match message {
        PROCESS_DATA if second == 0 => Ok(()),
        PROCESS_DATA if first != 0 && second > 0 => {
            let bytes = unsafe { slice::from_raw_parts(first as *const u8, second as usize) };
            context.data(bytes)
        }
        CHANGE_VOLUME | CHANGE_VOLUME_WIDE if second == 0 => Err(Damage::Missing.error()),
        CHANGE_VOLUME | CHANGE_VOLUME_WIDE => Ok(()),
        NEED_PASSWORD | NEED_PASSWORD_WIDE => {
            context.encrypted = true;
            password(context, message, first, second)
        }
        LARGE_DICTIONARY => Err(problem(Issue::Limit, "RAR dictionary exceeds worker limit")),
        _ => Err(problem(Issue::InvalidArchive, "unexpected RAR callback")),
    };
    match result {
        Ok(()) => 1,
        Err(error) => {
            context.failure = Some(error);
            -1
        }
    }
}

fn password(context: &Context, message: c_uint, first: c_long, second: c_long) -> Result<()> {
    let password = context
        .password
        .as_ref()
        .ok_or_else(|| problem(Issue::NeedPassword, "RAR password required"))?;
    if first == 0 || second <= 0 {
        return Err(problem(
            Issue::InvalidArchive,
            "invalid RAR password buffer",
        ));
    }
    let capacity = second as usize;
    if message == NEED_PASSWORD_WIDE {
        let text = std::str::from_utf8(&password.0)?;
        if text.chars().count() >= capacity {
            return Err(problem(
                Issue::BadPassword,
                "password exceeds decoder capacity",
            ));
        }
        let buffer = first as *mut wchar_t;
        let mut length = 0;
        for character in text.chars() {
            unsafe { buffer.add(length).write(character as wchar_t) };
            length += 1;
        }
        unsafe { buffer.add(length).write(0) };
    } else {
        if password.0.len() >= capacity {
            return Err(problem(
                Issue::BadPassword,
                "password exceeds decoder capacity",
            ));
        }
        let buffer = first as *mut u8;
        unsafe {
            ptr::copy_nonoverlapping(password.0.as_ptr(), buffer, password.0.len());
            buffer.add(password.0.len()).write(0);
        };
    }
    Ok(())
}

fn extract(first: &str, context: &mut Context, mut patch: Option<Output>) -> Result<()> {
    let library = Library::open(c"/native-unrar.so")?;
    let archive = Archive::open(&library, first, context)?;
    let mut paths = ArchivePaths::new(
        context.limits,
        if patch.is_some() {
            PATH_BYTES
        } else {
            usize::MAX
        },
    );
    let mut notices = 0;
    while let Some((header, name)) = archive.header(context)? {
        context.encrypted |= header.flags & 4 != 0;
        if header.flags & SPLIT_BEFORE != 0 {
            return Err(Damage::Missing.error());
        }
        let directory = header.flags & DIRECTORY != 0;
        let unix = header.host == 3;
        let attributes = header.attributes;
        let kind = attributes & libc::S_IFMT;
        if header.redirect != 0
            || unix
                && kind != 0
                && kind
                    != if directory {
                        libc::S_IFDIR
                    } else {
                        libc::S_IFREG
                    }
            || !unix && attributes & 0x400 != 0
        {
            return Err(problem(
                Issue::UnsafePath,
                "RAR contains a link or special file",
            ));
        }
        if header.dictionary_size > DICTIONARY_MAX_KIB {
            return Err(problem(Issue::Limit, "RAR dictionary exceeds worker limit"));
        }
        let path = archive_path(&name, directory, context.limits.depth)?;
        let length = (u64::from(header.unpacked_high) << 32) | u64::from(header.unpacked_size);
        paths.reserve(&path, (!directory).then_some(length))?;
        if directory && length != 0 {
            return Err(problem(
                Issue::InvalidArchive,
                "directory entry declares file contents",
            ));
        }
        if length > context.limits.bytes.saturating_sub(context.output_bytes) {
            return Err(problem(Issue::Limit, "RAR output exceeds byte limit"));
        }
        let target = match &mut patch {
            Some(output) => output.record(&path, (!directory).then_some(length))?,
            None => Some(path.as_path()),
        };
        context.discard = target.is_none();
        let destination = target
            .map(|p| context.root.path_parent(p, true))
            .transpose()?;
        if let Some((parent, name)) = &destination {
            if directory {
                parent.ensure_child(name, 0o755)?.sync()?;
            } else {
                check_space(&context.root, length, context.limits.keep_free_bytes)?;
                let mode = 0o644
                    | if unix && patch.is_none() {
                        attributes & 0o111
                    } else {
                        0
                    };
                context.file = Some(parent.create_file(name, mode)?);
            }
        }
        context.left = length;
        archive.read_contents(context)?;
        if context.left != 0 {
            return Err(problem(
                Issue::InvalidArchive,
                "RAR entry yielded incomplete data",
            ));
        }
        if let Some(file) = context.file.take() {
            file.sync_all()?;
        }
        if let Some((parent, _)) = destination {
            parent.sync()?;
        }
        if patch.is_none()
            && !directory
            && notices < crate::ENTRY_PREVIEW_LIMIT
            && crate::EntryKind::from_name(&path).is_some()
        {
            super::preview::report(&path, length);
            notices += 1;
        }
    }
    if paths.is_empty() {
        return Err(problem(Issue::InvalidArchive, "RAR archive has no entries"));
    }
    if let Some(output) = patch {
        output.finish()?;
    }
    context.root.sync()?;
    Ok(())
}

fn limits() -> Result<(String, Limits)> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [first, bytes, entries, depth, reserve] = args.as_slice() else {
        return Err(problem(
            Issue::BackendUnavailable,
            "invalid RAR worker invocation",
        ));
    };
    if !first.starts_with("archive.")
        || !(first.ends_with(".rar")
            || patch_mode() && matches!(first.as_str(), "archive.zip" | "archive.7z"))
        || !first
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
    {
        return Err(problem(Issue::UnsafePath, "invalid first volume name"));
    }
    let limits = Limits {
        bytes: bytes.parse()?,
        entries: entries.parse()?,
        depth: depth.parse()?,
        keep_free_bytes: reserve.parse()?,
    };
    limits.validate()?;
    Ok((first.clone(), limits))
}

fn read_password() -> Result<Option<SessionPassword>> {
    let mut input = std::io::stdin().lock();
    let mut length = [0; 2];
    input.read_exact(&mut length)?;
    let length = u16::from_le_bytes(length) as usize;
    if length == 0 {
        return Ok(None);
    }
    if length > 508 {
        return Err(problem(
            Issue::BadPassword,
            "credential input exceeds maximum",
        ));
    }
    let mut password = SessionPassword(vec![0; length]);
    input.read_exact(&mut password.0)?;
    let text = std::str::from_utf8(&password.0)
        .map_err(|_| problem(Issue::BadPassword, "invalid credential input"))?;
    if text.chars().count() > 127 || password.0.contains(&0) {
        return Err(problem(
            Issue::BadPassword,
            "credential input exceeds maximum",
        ));
    }
    Ok(Some(password))
}

fn limit(resource: libc::__rlimit_resource_t, cap: libc::rlim_t) -> Result<()> {
    let mut current = mem::MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(resource, current.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut current = unsafe { current.assume_init() };
    current.rlim_cur = current.rlim_cur.min(cap);
    current.rlim_max = current.rlim_max.min(cap);
    if unsafe { libc::setrlimit(resource, &current) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn setup() -> Result<(String, Limits, Option<SessionPassword>)> {
    // The launcher passes the bind handles only to Bubblewrap. This process
    // uses the sandbox mounts and the password pipe, never inherited handles.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) } != 0 {
        return Err(problem(
            Issue::BackendUnavailable,
            "cannot close inherited archive handles",
        ));
    }
    limit(libc::RLIMIT_CORE, 0)?;
    limit(libc::RLIMIT_AS, 1536 * 1024 * 1024)?;
    limit(libc::RLIMIT_NOFILE, 256)?;
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(problem(
            Issue::BackendUnavailable,
            "cannot protect worker credential memory",
        ));
    }
    unsafe { libc::setlocale(libc::LC_CTYPE, c"C.UTF-8".as_ptr()) };
    let (first, limits) = limits()?;
    let size = if patch_mode() {
        limits.bytes.max(max_bytes(limits))
    } else {
        limits.bytes
    };
    limit(libc::RLIMIT_FSIZE, size)?;
    Ok((first, limits, read_password()?))
}

fn patch_mode() -> bool {
    std::env::var_os("WDECK_PATCH").is_some()
}

fn run() -> Result<()> {
    let (first, limits, password) = setup()?;
    let root = Dir::open(Path::new("/output"))?;
    let patch = patch_mode().then(|| Output::open(&root)).transpose()?;
    if !first.ends_with(".rar") {
        return decoder::run(
            &first,
            limits,
            password,
            root,
            patch.ok_or_else(|| problem(Issue::BackendUnavailable, "missing patch selection"))?,
        );
    }
    let mut context = Context {
        password,
        encrypted: false,
        root,
        limits,
        file: None,
        discard: false,
        left: 0,
        output_bytes: 0,
        checked_space_at: 0,
        failure: None,
    };
    extract(&first, &mut context, patch)
}

pub(super) fn main() -> i32 {
    status(run().map(|()| true))
}

pub(super) fn recovery(
    run: impl FnOnce(RecoveryStep, &str, Limits, Option<&str>) -> Result<bool>,
) -> i32 {
    status((|| {
        let (first, limits, password) = setup()?;
        let step = match std::env::var("WDECK_RECOVERY").as_deref() {
            Ok("record") => RecoveryStep::Record,
            Ok("volumes") => RecoveryStep::Volumes,
            _ => {
                return Err(problem(
                    Issue::BackendUnavailable,
                    "invalid RAR recovery operation",
                ))
            }
        };
        run(
            step,
            &first,
            limits,
            password
                .as_ref()
                .map(|p| std::str::from_utf8(&p.0))
                .transpose()?,
        )
    })())
}

fn status(result: Result<bool>) -> i32 {
    match result {
        Ok(true) => 0,
        Ok(false) => 52,
        Err(error) if error.is::<PasswordError>() => 53,
        Err(error) if error.is::<Damage>() => match error.downcast_ref::<Damage>() {
            Some(Damage::Corrupt) => 50,
            _ => 51,
        },
        Err(error) => match issue(&error) {
            Issue::NeedPassword => 40,
            Issue::BadPassword => 41,
            Issue::MissingVolume => 42,
            Issue::InvalidArchive => 43,
            Issue::NoSpace => 44,
            Issue::UnsafePath => 45,
            Issue::Limit => 46,
            Issue::Conflict => 47,
            Issue::BackendUnavailable => 48,
            _ => 49,
        },
    }
}

pub(super) fn worker_status(status: Option<i32>) -> Result<()> {
    let (issue, display) = match status {
        Some(0) => return Ok(()),
        Some(50) => return Err(Damage::Corrupt.error()),
        Some(51) => return Err(Damage::Missing.error()),
        Some(40) => (Issue::NeedPassword, "archive password required"),
        Some(41) => (Issue::BadPassword, "archive password did not match"),
        Some(42) => (Issue::MissingVolume, "RAR volume sequence is incomplete"),
        Some(43) => (Issue::InvalidArchive, "archive failed verification"),
        Some(44) => (Issue::NoSpace, "not enough space to unpack archive"),
        Some(45) => (
            Issue::UnsafePath,
            "archive contains an unsafe path or entry type",
        ),
        Some(46) => (Issue::Limit, "archive exceeds resource limits"),
        Some(47) => (Issue::Conflict, "archive contains colliding paths"),
        Some(49) => (Issue::Io, "archive worker failed to complete local I/O"),
        Some(53) => {
            return Err(
                problem(Issue::Unsupported, "archive encryption is unsupported")
                    .context(PasswordError::Unsupported),
            )
        }
        _ => (
            Issue::BackendUnavailable,
            "native archive worker or sandbox failed to start",
        ),
    };
    Err(problem(issue, display))
}
