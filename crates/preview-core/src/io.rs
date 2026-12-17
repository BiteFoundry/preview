//! Bounded, non-blocking reads of regular files and stdin, and create-only writes.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

/// Default `--max-bytes` input cap (128 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Rejects Windows device paths (`\\.\`, non-disk `\\?\`) and reserved names such as `NUL` or
/// `COM1.txt` before any filesystem call. Every path is accepted on other platforms.
pub fn reject_unsafe_windows_path(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    for component in path.components() {
        use std::path::{Component, Prefix};
        match component {
            Component::Prefix(p)
                if matches!(p.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)) =>
            {
                return Err(invalid(format!(
                    "device path not allowed: {}",
                    path.display()
                )));
            }
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                let stem = name.split('.').next().unwrap_or_default();
                if bitefoundry_runtime::safe_text::is_windows_reserved_name(stem) {
                    return Err(invalid(format!(
                        "reserved device name not allowed: {}",
                        path.display()
                    )));
                }
            }
            _ => {}
        }
    }
    let _ = path;
    Ok(())
}

/// Reports whether `path` is a Windows UNC share path (`\\server\share` or `\\?\UNC\`). Always
/// `false` on other platforms.
pub fn is_unc_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Opens `path` for reading only if it is a regular on-disk file. Never blocks on FIFOs or
/// devices; with `no_follow` a final symlink or reparse point is refused.
pub fn open_regular_file(path: &Path, no_follow: bool) -> io::Result<File> {
    reject_unsafe_windows_path(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let nofollow = if no_follow { libc::O_NOFOLLOW } else { 0 };
        opts.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY | nofollow);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        if no_follow {
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if !winapi_util::file::typ(&file)?.is_disk() {
            return Err(invalid(format!("not a disk file: {}", path.display())));
        }
        if no_follow && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid(format!(
                "refusing link or reparse point: {}",
                path.display()
            )));
        }
    }
    if !meta.is_file() {
        return Err(invalid(format!("not a regular file: {}", path.display())));
    }
    Ok(file)
}

/// Reads all of `reader`, failing once it yields more than `max_bytes`.
pub fn read_bounded(reader: impl Read, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(invalid(format!("input exceeds --max-bytes {max_bytes}")));
    }
    Ok(buf)
}

/// Reads a whole regular file of at most `max_bytes`.
pub fn read_regular_bounded(path: &Path, max_bytes: u64, no_follow: bool) -> io::Result<Vec<u8>> {
    read_bounded(open_regular_file(path, no_follow)?, max_bytes)
}

/// Reads at most the first `max_bytes` of a regular file (for content sniffing).
pub fn read_header_prefix(path: &Path, max_bytes: u64, no_follow: bool) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    open_regular_file(path, no_follow)?
        .take(max_bytes)
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// Reads all of stdin, failing once it yields more than `max_bytes`.
pub fn read_stdin_bounded(max_bytes: u64) -> io::Result<Vec<u8>> {
    read_bounded(io::stdin().lock(), max_bytes)
}

/// Creates `path` and writes `bytes`; fails if anything (file or link) already exists there.
/// A partially written file is removed.
pub fn write_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    reject_unsafe_windows_path(path)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}
