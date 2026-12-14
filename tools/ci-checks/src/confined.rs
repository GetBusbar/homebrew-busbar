#[cfg(not(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
compile_error!("unsupported target");

use std::ffi::{c_char, c_int, CStr, CString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Result;

#[cfg(test)]
std::thread_local! {
    pub(crate) static LOCK_CONTENDED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::Cell::new(None) };
}

const O_RDONLY: c_int = 0;
const O_RDWR: c_int = 2;
const O_WRONLY: c_int = 1;

#[cfg(target_os = "macos")]
const O_CREAT: c_int = 0x0200;
#[cfg(target_os = "macos")]
const O_EXCL: c_int = 0x0800;
#[cfg(target_os = "macos")]
const O_NOFOLLOW: c_int = 0x0100;
#[cfg(target_os = "macos")]
const O_DIRECTORY: c_int = 0x100000;
#[cfg(target_os = "macos")]
const ANCESTOR_OPEN: c_int = 0x4000_0000 | O_DIRECTORY; // O_SEARCH
#[cfg(target_os = "macos")]
const O_CLOEXEC: c_int = 0x1000000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: c_int = 0x0004;

#[cfg(target_os = "linux")]
const O_CREAT: c_int = 0x40;
#[cfg(target_os = "linux")]
const O_EXCL: c_int = 0x80;
#[cfg(target_os = "linux")]
const O_CLOEXEC: c_int = 0x80000;
#[cfg(target_os = "linux")]
const O_NONBLOCK: c_int = 0x800;
#[cfg(target_os = "linux")]
const ANCESTOR_OPEN: c_int = 0x0020_0000 | O_DIRECTORY; // O_PATH | O_DIRECTORY
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW: c_int = 0x8000;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_DIRECTORY: c_int = 0x4000;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const O_NOFOLLOW: c_int = 0x20000;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const O_DIRECTORY: c_int = 0x10000;

unsafe extern "C" {
    fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn renameat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char) -> c_int;
    fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int;
}

fn open_at(directory: &File, name: &CStr, flags: c_int) -> io::Result<File> {
    // The name is a single NUL-terminated component. mode_t is passed as a
    // promoted int in the variadic arguments on all supported targets.
    let fd = unsafe {
        openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | O_CLOEXEC | O_NOFOLLOW,
            0o600 as c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // A successful openat returns a new, owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn component_name(component: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(component.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path component"))
}

/// A regular file beneath the working directory, accessed relative to its
/// retained parent descriptor. The display path is only used in diagnostics.
#[derive(Debug)]
pub struct Confined {
    path: PathBuf,
    parent: File,
    name: CString,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
pub(crate) const MAX_FORMULA_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_CHECKSUM_BYTES: u64 = 16 * 1024 * 1024;

impl Confined {
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn error(&self, error: io::Error) -> String {
        format!("{}: {}", self.path.display(), error)
    }

    fn open_regular(&self, name: &CStr, flags: c_int) -> Result<File> {
        let file = open_at(&self.parent, name, flags | O_NONBLOCK)
            .map_err(|e| self.error(e))?;
        // File::metadata uses fstat on the open descriptor.
        if !file.metadata().map_err(|e| self.error(e))?.is_file() {
            return Err(format!("{}: not a regular file", self.path.display()));
        }
        Ok(file)
    }

    pub(crate) fn open(&self) -> Result<File> {
        self.open_regular(&self.name, O_RDONLY)
    }

    pub fn read(&self) -> Result<String> {
        self.read_text(&self.open()?, MAX_FORMULA_BYTES)
    }

    pub(crate) fn read_text(&self, file: &File, limit: u64) -> Result<String> {
        String::from_utf8(self.read_bytes(file, limit)?)
            .map_err(|e| format!("{}: {}", self.path.display(), e))
    }

    pub(crate) fn read_bytes(&self, file: &File, limit: u64) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| self.error(e))?;
        if bytes.len() as u64 > limit {
            return Err(format!("{}: input exceeds {limit} bytes", self.path.display()));
        }
        Ok(bytes)
    }

    fn temporary_name() -> CString {
        CString::new(format!(
            ".set-shas-{}-{}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
        .expect("temporary names contain no NUL")
    }

    pub(crate) fn lock(&self) -> Result<File> {
        // Keep one lock inode per parent directory so different spellings of a
        // formula on a case-insensitive filesystem serialize through the same file.
        let lock = self.open_regular(c".set-shas.lock", O_RDWR | O_CREAT)?;
        #[cfg(test)]
        if let Some(notify) = LOCK_CONTENDED.with(|hook| hook.take()) {
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            notify.send(()).unwrap();
        }
        lock.lock().map_err(|e| format!("{}: cannot lock formula: {e}", self.path.display()))?;
        Ok(lock)
    }

    pub fn replace(&self, contents: &str) -> Result<()> {
        let _lock = self.lock()?;
        self.replace_locked(&self.open()?, contents.as_bytes(), None)
    }

    pub(crate) fn replace_locked(
        &self,
        input: &File,
        contents: &[u8],
        temporary: Option<&CStr>,
    ) -> Result<()> {
        if contents.len() as u64 > MAX_FORMULA_BYTES {
            return Err(format!(
                "{}: updated formula exceeds {MAX_FORMULA_BYTES} bytes",
                self.path.display()
            ));
        }
        let io = |e| self.error(e);
        let mode = input.metadata().map_err(io)?.permissions().mode() & 0o777;
        let mut name = temporary.map_or_else(Self::temporary_name, CStr::to_owned);
        let mut retries = 7;
        let mut out = loop {
            match open_at(&self.parent, &name, O_WRONLY | O_CREAT | O_EXCL) {
                Ok(file) => break file,
                Err(e)
                    if temporary.is_none()
                        && retries > 0
                        && e.kind() == io::ErrorKind::AlreadyExists =>
                {
                    retries -= 1;
                    name = Self::temporary_name();
                }
                Err(e) => return Err(io(e)),
            }
        };
        let dir = self.parent.as_raw_fd();
        let result = (|| {
            out.write_all(contents).map_err(io)?;
            out.flush().map_err(io)?;
            out.set_permissions(Permissions::from_mode(mode)).map_err(io)?;
            out.sync_all().map_err(io)?;
            // Both NUL-terminated names are relative to the same retained directory.
            if unsafe { renameat(dir, name.as_ptr(), dir, self.name.as_ptr()) } != 0 {
                return Err(io(std::io::Error::last_os_error()));
            }
            Ok(())
        })();
        if result.is_err() {
            // This invocation created the temporary file.
            unsafe { unlinkat(dir, name.as_ptr(), 0) };
        } else {
            // The rename already succeeded, so a directory sync failure cannot roll it back.
            let _ = self.parent.sync_all();
        }
        result
    }
}

/// Rejects parent traversal and opens every directory component without following symlinks.
pub fn confine(root: &Path, path: &Path) -> Result<Confined> {
    let io = |e| format!("{}: {}", path.display(), e);
    let raw_path = path.as_os_str().as_bytes();
    if raw_path.ends_with(b"/") || raw_path.ends_with(b"/.") {
        return Err(format!("{}: expected a regular file path", path.display()));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("{}: path must not contain '..' components", path.display()));
    }

    let canonical_root = fs::canonicalize(root).map_err(io)?;
    let relative = if path.is_absolute() {
        // On macOS callers may use the platform spelling of the trusted root, such as /var.
        path.strip_prefix(&canonical_root)
            .or_else(|_| path.strip_prefix(root))
            .map_err(|_| format!("{}: path resolves outside the working directory {}", path.display(), canonical_root.display()))?
    } else {
        path
    };
    let full = canonical_root.join(relative);
    let name = relative.file_name()
        .ok_or_else(|| format!("{}: expected a regular file path", path.display()))?;
    let name = component_name(name).map_err(io)?;
    let mut parent = File::open("/").map_err(io)?;
    let mut components = full.parent().expect("path is absolute").components().peekable();
    while let Some(component) = components.next() {
        if let Component::Normal(name) = component {
            let name = component_name(name).map_err(io)?;
            let flags = if components.peek().is_some() {
                ANCESTOR_OPEN
            } else {
                O_RDONLY | O_DIRECTORY
            };
            parent = open_at(&parent, &name, flags).map_err(io)?;
        }
    }
    let confined = Confined { path: full, parent, name };
    confined.open()?;
    Ok(confined)
}
