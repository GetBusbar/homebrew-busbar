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
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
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

fn rename_at(directory: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    // SAFETY: `directory` is an open directory descriptor and `from` / `to`
    // are valid NUL-terminated single-component C strings for the call duration.
    let rc = unsafe {
        renameat(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unlink_at(directory: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: `directory` is an open directory descriptor and `name` is a valid
    // NUL-terminated single-component C string for the call duration.
    let rc = unsafe { unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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

    fn lock_path(&self) -> PathBuf {
        let lock_name = Path::new(".set-shas.lock");
        match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(lock_name),
            _ => lock_name.to_path_buf(),
        }
    }

    fn open_regular(&self, name: &CStr, path: &Path, flags: c_int) -> Result<File> {
        let file = open_at(&self.parent, name, flags | O_NONBLOCK)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // File::metadata uses fstat on the open descriptor.
        if !file
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?
            .is_file()
        {
            return Err(format!("{}: not a regular file", path.display()));
        }
        Ok(file)
    }

    pub(crate) fn open(&self) -> Result<File> {
        self.open_regular(&self.name, &self.path, O_RDONLY)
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
            return Err(format!(
                "{}: input exceeds {limit} bytes",
                self.path.display()
            ));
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
        let lock_path = self.lock_path();
        let lock = self.open_regular(c".set-shas.lock", &lock_path, O_RDWR | O_CREAT)?;
        #[cfg(test)]
        if let Some(notify) = LOCK_CONTENDED.with(|hook| hook.take()) {
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            notify.send(()).unwrap();
        }
        lock.lock()
            .map_err(|e| format!("{}: cannot lock formula: {e}", self.path.display()))?;
        Ok(lock)
    }

    pub(crate) fn open_for_update(&self, lock: &File) -> Result<File> {
        let input = self.open()?;
        let target = input.metadata().map_err(|e| self.error(e))?;
        let lock = lock.metadata().map_err(|e| self.error(e))?;
        if (target.dev(), target.ino()) == (lock.dev(), lock.ino()) {
            return Err(format!(
                "{}: cannot update the directory lock file",
                self.path.display()
            ));
        }
        Ok(input)
    }

    pub fn replace(&self, contents: &str) -> Result<()> {
        // Use the retained parent even if its original path has been replaced.
        let root = Root {
            directory: self.parent.try_clone().map_err(|e| self.error(e))?,
            path: self.path.parent().expect("file has a parent").to_owned(),
        };
        let target =
            root.confine_for_update(Path::new(std::ffi::OsStr::from_bytes(self.name.to_bytes())))?;
        let lock = target.lock()?;
        let input = target.open_for_update(&lock)?;
        let original = target.read_bytes(&input, MAX_FORMULA_BYTES)?;
        target.replace_locked(&input, &original, contents.as_bytes(), None)
    }

    pub(crate) fn replace_locked(
        &self,
        input: &File,
        original: &[u8],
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
        let expected = input.metadata().map_err(io)?;
        let mode = expected.permissions().mode() & 0o777;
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
        let result = (|| {
            out.write_all(contents).map_err(io)?;
            out.flush().map_err(io)?;
            out.set_permissions(Permissions::from_mode(mode))
                .map_err(io)?;
            out.sync_all().map_err(io)?;
            // Check for edits after staging. The directory lock serializes cooperating writers.
            let conflict = |detail: &str| {
                format!(
                    "{}: formula changed during update ({detail})",
                    self.path.display()
                )
            };
            let current = self.open().map_err(|e| conflict(&e))?;
            let metadata = current.metadata().map_err(|e| conflict(&e.to_string()))?;
            if (metadata.dev(), metadata.ino()) != (expected.dev(), expected.ino()) {
                return Err(conflict("file identity differs"));
            }
            let bytes = self
                .read_bytes(&current, MAX_FORMULA_BYTES)
                .map_err(|e| conflict(&e))?;
            if bytes.as_slice() != original {
                return Err(conflict("file contents differ"));
            }
            // POSIX renameat cannot combine the checks above with replacement.
            // Manual saves require exclusive checkout access while set-shas is idle.
            // Both NUL-terminated names are relative to the same retained directory.
            rename_at(&self.parent, &name, &self.name).map_err(io)?;
            Ok(())
        })();
        if let Err(original) = result {
            // This invocation created the temporary file.
            if let Err(cleanup) = unlink_at(&self.parent, &name) {
                if cleanup.kind() != io::ErrorKind::NotFound {
                    return Err(format!(
                        "{original}; failed to remove staging file {name:?}: {cleanup}"
                    ));
                }
            }
            return Err(original);
        }
        self.sync_parent(true)
    }

    pub(crate) fn sync_parent(&self, after_rename: bool) -> Result<()> {
        self.parent.sync_all().map_err(|e| {
            if after_rename {
                format!(
                    "{}: failed to sync parent directory after atomic rename (replacement is visible, durability unconfirmed): {e}",
                    self.path.display()
                )
            } else {
                format!(
                    "{}: failed to sync parent directory after verifying no-op update: {e}",
                    self.path.display()
                )
            }
        })
    }
}

pub(crate) struct Root {
    directory: File,
    path: PathBuf,
}

impl Root {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let io = |e| format!("cannot open working directory {}: {e}", path.display());
        let directory = if path == Path::new(".") {
            File::options()
                .read(true)
                .custom_flags(ANCESTOR_OPEN | O_CLOEXEC)
                .open(".")
                .map_err(io)?
        } else {
            let canonical = fs::canonicalize(path).map_err(io)?;
            let mut dir = File::options()
                .read(true)
                .custom_flags(ANCESTOR_OPEN | O_CLOEXEC)
                .open("/")
                .map_err(io)?;
            for component in canonical.components() {
                if let Component::Normal(name) = component {
                    let name = component_name(name).map_err(io)?;
                    dir = open_at(&dir, &name, ANCESTOR_OPEN).map_err(io)?;
                }
            }
            dir
        };
        Ok(Self {
            directory,
            path: path.to_owned(),
        })
    }

    fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        if !path.is_absolute() {
            return Ok(path);
        }
        let root = self.directory.metadata().map_err(|e| {
            format!(
                "cannot inspect working directory {}: {e}",
                self.path.display()
            )
        })?;
        // Find the first prefix that names the retained directory, including
        // platform aliases such as /var on macOS. Walk the suffix with openat.
        let ancestors: Vec<_> = path.ancestors().skip(1).collect();
        for prefix in ancestors.into_iter().rev() {
            let Ok(metadata) = fs::metadata(prefix) else {
                break;
            };
            if (metadata.dev(), metadata.ino()) == (root.dev(), root.ino()) {
                return Ok(path.strip_prefix(prefix).expect("ancestor is a prefix"));
            }
        }
        Err(format!(
            "{}: path resolves outside the working directory {}",
            path.display(),
            self.path.display()
        ))
    }

    pub(crate) fn resolved_path(&self) -> Option<PathBuf> {
        if self.path == Path::new(".") {
            fs::canonicalize(&self.path)
                .ok()
                .or_else(|| std::env::current_dir().ok())
        } else {
            Some(self.path.clone())
        }
    }

    pub(crate) fn confine(&self, path: &Path) -> Result<Confined> {
        self.confine_with_parent_flags(path, ANCESTOR_OPEN)
    }

    pub(crate) fn confine_for_update(&self, path: &Path) -> Result<Confined> {
        // The replacement must sync its parent after renaming.
        self.confine_with_parent_flags(path, O_RDONLY | O_DIRECTORY)
    }

    fn confine_with_parent_flags(&self, path: &Path, parent_flags: c_int) -> Result<Confined> {
        let io = |e| format!("{}: {}", path.display(), e);
        let raw_path = path.as_os_str().as_bytes();
        if raw_path.ends_with(b"/") || raw_path.ends_with(b"/.") {
            return Err(format!("{}: expected a regular file path", path.display()));
        }
        if path.components().any(|c| c == Component::ParentDir) {
            return Err(format!(
                "{}: path must not contain '..' components",
                path.display()
            ));
        }

        let relative = self.relative(path)?;
        let name = relative
            .file_name()
            .ok_or_else(|| format!("{}: expected a regular file path", path.display()))?;
        let name = component_name(name).map_err(io)?;
        let mut parent = self.directory.try_clone().map_err(io)?;
        let mut components = relative
            .parent()
            .expect("file has a parent")
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .peekable();
        if components.peek().is_none() && parent_flags != ANCESTOR_OPEN {
            parent = open_at(&self.directory, c".", parent_flags).map_err(io)?;
        }
        while let Some(name) = components.next() {
            let name = component_name(name).map_err(io)?;
            let flags = if components.peek().is_some() {
                ANCESTOR_OPEN
            } else {
                parent_flags
            };
            parent = open_at(&parent, &name, flags).map_err(io)?;
        }
        let confined = Confined {
            path: self.path.join(path),
            parent,
            name,
        };
        confined.open()?;
        Ok(confined)
    }
}

/// Rejects parent traversal and opens each component beneath the retained root without following symlinks.
pub fn confine(root: &Path, path: &Path) -> Result<Confined> {
    Root::open(root)?.confine(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "set-shas-confined-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn non_regular_directory_and_fifo_are_rejected_without_blocking() {
        let dir = TempDir::new("non-regular");
        fs::create_dir(dir.0.join("subdir")).expect("mkdir");
        let err = confine(&dir.0, Path::new("subdir")).unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected directory rejection, got: {err}"
        );

        let fifo = dir.0.join("pipe-sums");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let (tx, rx) = mpsc::channel();
        let root = dir.0.clone();
        std::thread::spawn(move || {
            let _ = tx.send(confine(&root, Path::new("pipe-sums")));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("FIFO open must not block without writer");
        let err = res.unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected FIFO rejection, got: {err}"
        );
    }

    #[test]
    fn lock_errors_name_lock_file_instead_of_formula() {
        let dir = TempDir::new("lock-error");
        let formula_dir = dir.0.join("Formula");
        fs::create_dir(&formula_dir).expect("mkdir Formula");
        fs::write(
            formula_dir.join("busbar.rb"),
            "class Busbar < Formula\nend\n",
        )
        .expect("write");

        let lock_dir = formula_dir.join(".set-shas.lock");
        fs::create_dir(&lock_dir).expect("mkdir lock");
        let root = Root::open(&dir.0).expect("open root");
        let confined = root
            .confine_for_update(Path::new("Formula/busbar.rb"))
            .expect("confine formula");
        let err = confined.lock().unwrap_err();
        assert!(
            err.contains(".set-shas.lock") && !err.contains("busbar.rb"),
            "expected directory lock error to name .set-shas.lock, got: {err}"
        );
        fs::remove_dir(&lock_dir).expect("rmdir lock");

        let status = Command::new("mkfifo")
            .arg(&lock_dir)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let err = confined.lock().unwrap_err();
        assert!(
            err.contains(".set-shas.lock")
                && err.contains("not a regular file")
                && !err.contains("busbar.rb"),
            "expected FIFO lock error to name .set-shas.lock, got: {err}"
        );
    }
}
