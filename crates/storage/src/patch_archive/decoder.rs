//! ZIP/7z support via libarchive's stable C ABI, loaded only by the
//! restricted worker. No filter autodetection, external helpers or native
//! extraction to disk. All data including skipped blocks is verified.
use super::{
    catalog::{Output, PATH_BYTES},
    invalid,
};
use crate::{
    fs::Dir,
    names::{archive_path, ArchivePaths},
    problem,
    rar::Library,
    tree::check_space,
    Issue, Limits, Result, SessionPassword,
};
use libc::{c_char, c_int, c_void};
use std::{ffi::CStr, io::Write, mem, ptr, slice};

type Handle = *mut c_void;
type Operation = unsafe extern "C" fn(Handle) -> c_int;
type Text = unsafe extern "C" fn(Handle) -> *const c_char;
const EOF: c_int = 1;

struct Reader {
    handle: Handle,
    free: Operation,
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { (self.free)(self.handle) };
    }
}

fn encrypted_error(zip: bool, supplied: bool) -> anyhow::Error {
    if !zip {
        problem(Issue::Unsupported, "encrypted 7z is unsupported")
            .context(super::PasswordError::Unsupported)
    } else if supplied {
        problem(Issue::BadPassword, "archive password did not match")
    } else {
        problem(Issue::NeedPassword, "archive password required")
    }
}

pub(crate) fn run(
    first: &str,
    limits: Limits,
    mut password: Option<SessionPassword>,
    root: Dir,
    mut output: Output,
) -> Result<()> {
    let library = Library::open(c"/native-archive.so")?;
    // These exact Linux C signatures are valid for libarchive.so.13. All
    // symbols and borrowed entry/data pointers are used while their owners
    // are alive. No pointer survives the next read on the same handle.
    macro_rules! load {
        ($name:expr, $ty:ty) => {
            unsafe { mem::transmute::<*mut c_void, $ty>(library.lookup($name)?) }
        };
    }
    let (zip, filename, setup) = match first {
        "archive.zip" => (
            true,
            c"/input/archive.zip",
            c"archive_read_support_format_zip_seekable",
        ),
        "archive.7z" => (
            false,
            c"/input/archive.7z",
            c"archive_read_support_format_7zip",
        ),
        _ => return Err(invalid()),
    };
    let new = load!(c"archive_read_new", unsafe extern "C" fn() -> Handle);
    let free = load!(c"archive_read_free", Operation);
    let enable = load!(setup, Operation);
    let passphrase = load!(
        c"archive_read_add_passphrase",
        unsafe extern "C" fn(Handle, *const c_char) -> c_int
    );
    let open = load!(
        c"archive_read_open_filename",
        unsafe extern "C" fn(Handle, *const c_char, usize) -> c_int
    );
    let header = load!(
        c"archive_read_next_header",
        unsafe extern "C" fn(Handle, *mut Handle) -> c_int
    );
    let data = load!(
        c"archive_read_data_block",
        unsafe extern "C" fn(Handle, *mut *const c_void, *mut usize, *mut i64) -> c_int
    );
    let close = load!(c"archive_read_close", Operation);
    let contains_encrypted = load!(c"archive_read_has_encrypted_entries", Operation);
    let encrypted = load!(c"archive_entry_is_encrypted", Operation);
    let kind = load!(
        c"archive_entry_filetype",
        unsafe extern "C" fn(Handle) -> libc::mode_t
    );
    let hardlink = load!(c"archive_entry_hardlink", Text);
    let symlink = load!(c"archive_entry_symlink", Text);
    let name = load!(c"archive_entry_pathname_utf8", Text);
    let sized = load!(c"archive_entry_size_is_set", Operation);
    let size = load!(c"archive_entry_size", unsafe extern "C" fn(Handle) -> i64);

    let mut names = zip.then(|| super::zip::names(limits)).transpose()?;
    let handle = unsafe { new() };
    if handle.is_null() {
        return Err(problem(Issue::Limit, "archive reader allocation failed"));
    }
    let _reader = Reader { handle, free };
    if unsafe { enable(handle) } != 0 {
        return Err(problem(
            Issue::BackendUnavailable,
            "archive format is unavailable",
        ));
    }
    if let Some(secret) = &mut password {
        secret.0.push(0);
        if unsafe { passphrase(handle, secret.0.as_ptr().cast()) } != 0 {
            return Err(encrypted_error(zip, true));
        }
    }
    if unsafe { open(handle, filename.as_ptr(), 64 * 1024) } != 0 {
        return Err(invalid());
    }
    let mut paths = ArchivePaths::new(limits, PATH_BYTES);
    let mut budget = limits.bytes;
    let mut since_check = 0;
    loop {
        let mut entry = ptr::null_mut();
        let result = unsafe { header(handle, &mut entry) };
        if result == EOF {
            break;
        }
        if result != 0 || entry.is_null() {
            if !zip && unsafe { contains_encrypted(handle) } > 0 {
                return Err(encrypted_error(false, password.is_some()));
            }
            return Err(invalid());
        }
        let protected = unsafe { encrypted(entry) } != 0;
        if protected && (!zip || password.is_none()) {
            return Err(encrypted_error(zip, password.is_some()));
        }
        let file_type = unsafe { kind(entry) };
        if !matches!(file_type, libc::S_IFDIR | libc::S_IFREG)
            || unsafe { !hardlink(entry).is_null() || !symlink(entry).is_null() }
        {
            return Err(problem(
                Issue::UnsafePath,
                "archive contains a link or special file",
            ));
        }
        let path = unsafe { name(entry) };
        if path.is_null() || unsafe { sized(entry) } == 0 {
            return Err(invalid());
        }
        let directory = file_type == libc::S_IFDIR;
        let path = archive_path(
            unsafe { CStr::from_ptr(path) }
                .to_str()
                .map_err(|_| invalid())?,
            directory,
            limits.depth,
        )?;
        if names.as_mut().is_some_and(|set| !set.remove(&path)) {
            return Err(invalid());
        }
        let length = u64::try_from(unsafe { size(entry) }).map_err(|_| invalid())?;
        if directory && length != 0 {
            return Err(invalid());
        }
        budget = budget
            .checked_sub(length)
            .ok_or_else(|| problem(Issue::Limit, "archive exceeds byte limit"))?;
        let bytes = (!directory).then_some(length);
        paths.reserve(&path, bytes)?;
        let mut target = None;
        if let Some(relative) = output.record(&path, bytes)? {
            let (parent, leaf) = root.path_parent(relative, true)?;
            if directory {
                parent.ensure_child(&leaf, 0o755)?;
            } else {
                check_space(&root, length, limits.keep_free_bytes)?;
                target = Some(parent.create_file(&leaf, 0o644)?);
            }
        }
        let mut total = 0u64;
        loop {
            let mut block = ptr::null();
            let mut count = 0;
            let mut offset = 0;
            let result = unsafe { data(handle, &mut block, &mut count, &mut offset) };
            if result == EOF {
                break;
            }
            if result != 0 {
                return Err(if protected {
                    encrypted_error(zip, true)
                } else {
                    invalid()
                });
            }
            if u64::try_from(offset).ok() != Some(total)
                || count > isize::MAX as usize
                || count != 0 && block.is_null()
            {
                return Err(invalid());
            }
            total = total
                .checked_add(count as u64)
                .filter(|n| *n <= length)
                .ok_or_else(invalid)?;
            if let Some(file) = &mut target {
                if count == 0 {
                    continue;
                }
                let buffer = unsafe { slice::from_raw_parts(block.cast::<u8>(), count) };
                file.write_all(buffer)?;
                since_check += count as u64;
                if since_check >= 4 * 1024 * 1024 {
                    check_space(&root, 0, limits.keep_free_bytes)?;
                    since_check = 0;
                }
            }
        }
        if total != length {
            return Err(invalid());
        }
        if let Some(file) = target {
            file.sync_all()?;
        }
    }
    if unsafe { close(handle) } != 0 || paths.is_empty() || names.is_some_and(|set| !set.is_empty())
    {
        return Err(invalid());
    }
    output.finish()?;
    root.sync()?;
    Ok(())
}
