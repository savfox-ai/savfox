//! Filesystem helpers — atomic file replacement with optional Unix mode.
//!
//! `write_atomically` / `write_atomically_async` write to a sibling temp file
//! and `rename` it into place. `rename` is atomic on the same filesystem, so
//! either the existing file remains intact or it is replaced wholesale, even
//! if the process crashes mid-write.
//!
//! Pass `Some(mode)` (e.g. `0o600` for credentials) to set the temp file's
//! Unix permission bits *before* writing the contents — this avoids the
//! create-then-chmod race where another process could open the temp file
//! with the more permissive default mode. On non-Unix the mode is ignored.

use std::io::{self, Write};
use std::path::Path;

use tempfile::NamedTempFile;

/// Synchronously write `contents` to `path` via a sibling temp file + rename.
/// Always use a fresh, exclusively created file. Dropping it cleans up failures.
pub fn write_atomically(path: &Path, contents: &[u8], mode: Option<u32>) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no parent directory", path.display()),
        )
    })?;
    std::fs::create_dir_all(parent)?;

    let mut tmp = NamedTempFile::new_in(parent)?;

    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;

    tmp.write_all(contents)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(io::Error::from)?;
    Ok(())
}

/// Async variant of `write_atomically`. Honors `mode` on Unix.
///
/// After dispatch, cancellation of the caller does not interrupt the blocking
/// transaction. It either completes the rename or drops the staged file.
pub async fn write_atomically_async(
    path: &Path,
    contents: Vec<u8>,
    mode: Option<u32>,
) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || write_atomically(&path, &contents, mode))
        .await
        .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomically_replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("data.json");
        std::fs::write(&target, b"old").unwrap();

        write_atomically(&target, b"new", None).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomically_applies_unix_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret");

        write_atomically(&target, b"sk-secret", Some(0o600)).unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn failed_rename_leaves_no_staged_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("directory");
        std::fs::create_dir(&target).unwrap();
        write_atomically_async(&target, b"secret".to_vec(), Some(0o600))
            .await
            .unwrap_err();
        assert!(target.is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn write_atomically_async_writes_contents() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("async.json");

        write_atomically_async(&target, b"hello".to_vec(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomically_async_applies_unix_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret");

        write_atomically_async(&target, b"token".to_vec(), Some(0o600))
            .await
            .unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
