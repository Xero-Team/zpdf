use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_TEMP_ATTEMPTS: usize = 64;
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Buffered, locked stdout writer so commands propagate `io::Error` (including
/// `BrokenPipe`) instead of panicking inside `println!`.
pub(crate) struct StdoutWriter {
    inner: BufWriter<io::StdoutLock<'static>>,
}

impl StdoutWriter {
    pub(crate) fn new() -> Self {
        Self {
            inner: BufWriter::new(io::stdout().lock()),
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    /// Flush buffered stdout, silently swallowing `BrokenPipe` while still
    /// propagating any other I/O error.
    pub(crate) fn flush_ignore_broken_pipe(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Write a formatted line to stdout, silently swallowing `BrokenPipe` while
    /// still propagating any other I/O error. Used for informational lines
    /// emitted before a file write that must still complete if stdout closes.
    pub(crate) fn write_line_ignore_broken_pipe(
        &mut self,
        args: std::fmt::Arguments<'_>,
    ) -> io::Result<()> {
        match self
            .inner
            .write_fmt(args)
            .and_then(|()| self.inner.write_all(b"\n"))
        {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Write for StdoutWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Write a progress/status or diagnostic line to stderr, ignoring I/O errors
/// (such as a closed pipe) so reporting can never panic or interrupt work.
pub(crate) fn status_fmt(args: std::fmt::Arguments<'_>) {
    let mut err = io::stderr().lock();
    let _ = err.write_fmt(args);
    let _ = err.write_all(b"\n");
}

macro_rules! outln {
    ($out:expr $(,)?) => {
        std::io::Write::write_all($out, b"\n").map_err(zpdf::Error::Io)
    };
    ($out:expr, $($arg:tt)*) => {
        writeln!($out, $($arg)*).map_err(zpdf::Error::Io)
    };
}

macro_rules! statusln {
    ($($arg:tt)*) => {
        crate::output::status_fmt(format_args!($($arg)*))
    };
}

/// Returns `true` if `a` and `b` refer to the same file on disk.
///
/// Compares paths literally first, then resolves `.`/`..`, symlinks, and
/// case-insensitive filesystem aliases via `fs::canonicalize`, and on Unix
/// additionally compares `(dev, ino)` to detect hard links.
pub(crate) fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }
    false
}

/// Returns `Ok(true)` if any directory entry (including a dangling symlink)
/// exists at `path`.
pub(crate) fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Refuse to overwrite an existing file at a derived output path unless
/// `force` is set.
pub(crate) fn check_derived_overwrite(path: &Path, force: bool) -> io::Result<()> {
    if !force && entry_exists(path)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "refusing to overwrite existing file '{}'; pass --force to overwrite",
                path.display()
            ),
        ));
    }
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
    remove_on_drop: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            remove_on_drop: true,
        }
    }

    fn disarm(&mut self) {
        self.remove_on_drop = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Atomically write to `path` via a unique sibling temporary file, allowing
/// replacement of an existing destination file.
pub(crate) fn write_atomic<F>(path: &Path, write_fn: F) -> io::Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    write_atomic_with_options(path, true, write_fn)
}

/// Atomically write `bytes` to `path`, allowing replacement of an existing
/// destination file.
pub(crate) fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic(path, |w| w.write_all(bytes))
}

/// Atomically write `bytes` to `path`, refusing to overwrite an existing file
/// when `allow_overwrite` is `false`.
pub(crate) fn write_atomic_bytes_checked(
    path: &Path,
    bytes: &[u8],
    allow_overwrite: bool,
) -> io::Result<()> {
    write_atomic_with_options(path, allow_overwrite, |w| w.write_all(bytes))
}

/// Atomically encode an RGBA8 image buffer to `path`.
pub(crate) fn write_atomic_image(
    path: &Path,
    allow_overwrite: bool,
    width: u32,
    height: u32,
    rgba: &[u8],
    format: image::ImageFormat,
) -> io::Result<()> {
    write_atomic_with_options(path, allow_overwrite, |w| {
        image::write_buffer_with_format(w, rgba, width, height, image::ColorType::Rgba8, format)
            .map_err(|err| match err {
                image::ImageError::IoError(io_err) => io_err,
                other => io::Error::other(other),
            })
    })
}

/// Create a unique sibling temp file in `path`'s parent directory, write
/// through a `BufWriter`, flush, call `sync_all()`, preserve existing
/// destination permissions when applicable, and atomically publish over `path`.
/// On any error or unwind, the temporary file is removed and any existing file
/// at `path` remains untouched.
pub(crate) fn write_atomic_with_options<F>(
    path: &Path,
    allow_overwrite: bool,
    write_fn: F,
) -> io::Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output path has no file name",
        ));
    }
    if !allow_overwrite {
        check_derived_overwrite(path, false)?;
    }

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    // Capture existing regular-file permissions before creating the temp file.
    // When replacing an existing file on Unix, create the temp file privately
    // (0600) while writing, then restore only the destination's standard rwx
    // permission bits (0o777, stripping setuid/setgid/sticky) prior to
    // publishing.
    let existing_perms = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    let (temp_path, file) = create_temp_file(parent, existing_perms.is_some())?;
    let mut guard = TempFileGuard::new(temp_path);

    let mut writer = BufWriter::new(file);
    write_fn(&mut writer)?;
    writer.flush()?;
    let file = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;

    if let Some(perms) = existing_perms {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let safe_perms = fs::Permissions::from_mode(safe_preserved_mode(perms.mode()));
            match file.set_permissions(safe_perms) {
                Ok(()) => file.sync_all()?,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        #[cfg(not(unix))]
        {
            if !perms.readonly() {
                let _ = file.set_permissions(perms);
            }
        }
    }

    // Close the file handle before renaming/linking (required on Windows).
    drop(file);

    if allow_overwrite {
        fs::rename(&guard.path, path)?;
        guard.disarm();
    } else {
        publish_no_clobber(&mut guard, path)?;
    }

    Ok(())
}

#[cfg(unix)]
fn safe_preserved_mode(mode: u32) -> u32 {
    mode & 0o777
}

fn create_temp_file(parent: &Path, private: bool) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".zpdf-tmp-{pid}-{id}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary output file",
    ))
}

fn publish_no_clobber(guard: &mut TempFileGuard, dest: &Path) -> io::Result<()> {
    match fs::hard_link(&guard.path, dest) {
        Ok(()) => {
            let _ = fs::remove_file(&guard.path);
            guard.disarm();
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "refusing to overwrite existing file '{}'; pass --force to overwrite",
                dest.display()
            ),
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
            ) =>
        {
            // Fallback for filesystems that do not support hard links (e.g. FAT32).
            check_derived_overwrite(dest, false)?;
            fs::rename(&guard.path, dest)?;
            guard.disarm();
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zpdf-output-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_atomic_preserves_original_and_cleans_temp_on_error() {
        let dir = temp_dir("err");
        let dest = dir.join("out.pdf");
        fs::write(&dest, b"original-bytes").unwrap();

        let err = write_atomic(&dest, |w| {
            w.write_all(b"partial-new-data")?;
            Err(io::Error::other("simulated write failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
        assert_eq!(fs::read(&dest).unwrap(), b"original-bytes");

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "leftover temp files: {entries:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_replaces_and_preserves_permissions() {
        let dir = temp_dir("perms");
        let dest = dir.join("out.pdf");
        fs::write(&dest, b"before").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).unwrap();
        }

        write_atomic_bytes(&dest, b"after").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"after");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }

        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_strips_special_permission_bits() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(safe_preserved_mode(0o106755), 0o755);
        assert_eq!(safe_preserved_mode(0o101640), 0o640);

        let dir = temp_dir("special-perms");
        let dest = dir.join("out.pdf");
        fs::write(&dest, b"before").unwrap();

        // Set setuid/setgid or sticky bits where permitted by the OS, then
        // verify atomic replacement copies only the 0o777 permission bits.
        if fs::set_permissions(&dest, fs::Permissions::from_mode(0o6640)).is_ok()
            || fs::set_permissions(&dest, fs::Permissions::from_mode(0o1640)).is_ok()
        {
            write_atomic_bytes(&dest, b"after").unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"after");
            let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o640, "special mode bits must not be preserved");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_no_clobber_refuses_existing_file() {
        let dir = temp_dir("noclobber");
        let dest = dir.join("derived.pdf");
        fs::write(&dest, b"keep-me").unwrap();

        let err = write_atomic_bytes_checked(&dest, b"new", false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"keep-me");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        write_atomic_bytes_checked(&dest, b"new", true).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_refer_to_same_file_handles_dot_symlink_and_hardlink() {
        let dir = temp_dir("identity");
        let file = dir.join("in.pdf");
        let other = dir.join("other.pdf");
        fs::write(&file, b"%PDF-1.7\n").unwrap();
        fs::write(&other, b"%PDF-1.7\n").unwrap();

        let dot_path = dir.join(".").join("in.pdf");
        let parent_path = dir.join("sub").join("..").join("in.pdf");
        fs::create_dir(dir.join("sub")).unwrap();

        assert!(paths_refer_to_same_file(&file, &file));
        assert!(paths_refer_to_same_file(&file, &dot_path));
        assert!(paths_refer_to_same_file(&file, &parent_path));
        assert!(!paths_refer_to_same_file(&file, &other));
        assert!(!paths_refer_to_same_file(&file, &dir.join("missing.pdf")));

        let hard = dir.join("hard.pdf");
        fs::hard_link(&file, &hard).unwrap();
        #[cfg(unix)]
        assert!(paths_refer_to_same_file(&file, &hard));

        #[cfg(unix)]
        {
            let sym = dir.join("sym.pdf");
            std::os::unix::fs::symlink(&file, &sym).unwrap();
            assert!(paths_refer_to_same_file(&file, &sym));
            assert!(paths_refer_to_same_file(&sym, &file));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
