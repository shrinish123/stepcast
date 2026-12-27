//! Writing the host's files safely: the data folder, and files that readers
//! must never find half written.

use crate::paths::Paths;
use anyhow::{Context, Result};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Numbers the temporary files of [`write_atomic`], so that two threads
/// writing the same file never share one.
static TEMP_FILES: AtomicU64 = AtomicU64::new(0);

/// Writes `contents` to `path` through a temporary file in the same folder,
/// so a reader never finds the file half written, and makes it durable: the
/// file and then its folder are synced, so a crash of the system right after
/// does not leave an empty file or the old one. Only its owner can read it.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let n = TEMP_FILES.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    if let Some(dir) = path.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// Syncs a folder, so the files just renamed or made in it last. Not every
/// file system can sync a folder; the file itself is synced already, so a
/// failure here is ignored.
pub(crate) fn sync_dir(dir: &Path) {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// Opens a file of a session for reading, only if it is a regular file. The
/// host writes nothing else there, so a link was put there by something else
/// and could point anywhere.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let refused = || io::Error::new(io::ErrorKind::InvalidInput, "not a regular file (a link?)");
    // O_NONBLOCK: opening a FIFO would otherwise wait for a writer.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP) => refused(),
            _ => err,
        })?;
    if !file.metadata()?.is_file() {
        return Err(refused());
    }
    Ok(file)
}

/// Creates the data folder and its `sessions` folder, readable only by the
/// user: sessions hold page data, and the control socket lives there.
///
/// Only folders the host creates are made private. A data folder that exists
/// already keeps its permissions: `STEPCAST_HOME` may name a folder of the
/// user's own, such as `~/Documents` or `/tmp`. Sessions are still private,
/// in their own folder, and so is the control socket.
pub(crate) fn prepare_root(paths: &Paths) -> Result<()> {
    let root = paths.root();
    let created = fs::symlink_metadata(root).is_err();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.sessions())
        .with_context(|| format!("creating {}", paths.sessions().display()))?;
    if created {
        fs::set_permissions(root, Permissions::from_mode(0o700))
            .with_context(|| format!("making {} private", root.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn atomic_writes_leave_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("latest");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        // `latest` names a session folder, in a data folder others may read.
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn concurrent_atomic_writes_do_not_collide() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Arc::new(tmp.path().join("latest"));
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                thread::spawn(move || {
                    for _ in 0..20 {
                        write_atomic(&path, format!("writer {i}").as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let text = fs::read_to_string(&*path).unwrap();
        assert!(text.starts_with("writer "), "{text}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_regular_files_are_opened_for_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(open_regular(&file).is_ok());

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for refused in [link.as_path(), tmp.path()] {
            let err = open_regular(refused).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }
        let err = open_regular(&tmp.path().join("missing")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_data_folder_the_host_creates_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("new").join("home"));
        prepare_root(&paths).unwrap();
        for dir in [paths.root(), paths.sessions().as_path()] {
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn an_existing_data_folder_keeps_its_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), Permissions::from_mode(0o755)).unwrap();
        let paths = Paths::new(tmp.path());
        prepare_root(&paths).unwrap();
        let mode = |dir: &Path| fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(tmp.path()), 0o755);
        assert_eq!(mode(&paths.sessions()), 0o700);
    }
}
