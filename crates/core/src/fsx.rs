//! Small file helpers shared by the settings store, the Save journal and the cache.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use uuid::Uuid;

/// Reads a whole file of at most `limit` bytes. `Ok(None)` when it does not exist.
///
/// # Errors
/// I/O errors, or `InvalidData` when the file is larger than `limit`.
pub fn read_limited(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    // One byte past the limit tells a file that grew after open from one that fits.
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is larger than {limit} bytes", path.display())));
    }
    Ok(Some(bytes))
}

/// Whether `path` is a regular file whose exact contents equal `expected`.
/// Never reads more than `expected.len() + 1` bytes, so an oversized file
/// cannot exhaust memory.
#[must_use]
pub fn matches_bytes(path: &Path, expected: &[u8]) -> bool {
    let Ok(limit) = u64::try_from(expected.len()) else {
        return false;
    };
    matches!(read_limited(path, limit), Ok(Some(current)) if current == expected)
}

/// Drops a UTF-8 byte order mark, which Windows editors add to JSON files.
#[must_use]
pub fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Removes a file; a file that is already gone is not an error.
///
/// # Errors
/// Any I/O error other than `NotFound`.
pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Creates a new file that only the current user can read (on Unix; Windows
/// inherits the ACL of the app folder). Fails if the name exists.
///
/// # Errors
/// I/O errors, `AlreadyExists` included.
pub fn create_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Replaces `path` with `bytes` so that readers see either the old or the new
/// contents, never a mix: temporary file in the same folder, flush to disk, rename.
///
/// # Errors
/// I/O errors. The temporary file is removed when a step fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a file path", path.display())));
    };
    fs::create_dir_all(folder)?;
    let temporary = folder.join(format!(".{}.{}.tmp", name.to_string_lossy(), Uuid::new_v4().simple()));
    let written = (|| {
        let mut file = create_new_private(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        // On Unix the rename is a change to the folder and needs its own flush.
        // NTFS journals renames itself, and std cannot open a folder on Windows.
        #[cfg(unix)]
        File::open(folder)?.sync_all()?;
        Ok(())
    })();
    match written {
        Ok(()) => Ok(()),
        Err(error) => match remove_if_exists(&temporary) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(io::Error::new(error.kind(), format!("{error} (temporary file {} left: {cleanup})", temporary.display()))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temporary_file() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("nested/value.json");
        write_atomic(&file, b"one").unwrap();
        write_atomic(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(file.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["value.json"]);
    }

    #[test]
    fn read_limited_rejects_large_files_and_reports_missing_ones() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("big");
        fs::write(&file, [0_u8; 11]).unwrap();
        assert_eq!(read_limited(&file, 11).unwrap().unwrap().len(), 11);
        assert_eq!(read_limited(&file, 10).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(read_limited(&folder.path().join("missing"), 10).unwrap().is_none());
    }

    #[test]
    fn bom_is_stripped_once() {
        assert_eq!(strip_bom(b"\xEF\xBB\xBF{}"), b"{}");
        assert_eq!(strip_bom(b"{}"), b"{}");
    }

    #[test]
    fn matches_bytes_checks_contents_within_bound() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("value");
        assert!(!matches_bytes(&file, b""));

        fs::write(&file, b"").unwrap();
        assert!(matches_bytes(&file, b""));
        assert!(!matches_bytes(&file, b"a"));

        fs::write(&file, b"hello").unwrap();
        assert!(matches_bytes(&file, b"hello"));
        assert!(!matches_bytes(&file, b"hell!"));
        assert!(!matches_bytes(&file, b"hell"));
        assert!(!matches_bytes(&file, b"hello!"));

        let big = folder.path().join("big");
        fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).unwrap();
        assert!(!matches_bytes(&big, b"xxxx"));

        let dir = folder.path().join("dir");
        fs::create_dir(&dir).unwrap();
        assert!(!matches_bytes(&dir, b""));
    }
}
