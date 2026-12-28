//! Writing a file a node keeps beside its chain so that a reader never sees half of it and,
//! on Unix, only its owner reads it.

use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Writes `bytes` to `path`, in place of any file there. The bytes are written to a file
/// beside it, `path` with `temporary_suffix` after it, synced and renamed, so a process that
/// stops halfway leaves the file of before, whole; what it leaves under the temporary name
/// the next write under that name removes. One process writes under one temporary name at a
/// time: the caller is the one node of its data directory, or puts its process's ID in the
/// suffix. On Unix only the file's owner reads and writes it.
///
/// # Errors
///
/// The file could not be written, or `temporary_suffix` is empty, which would name the file
/// itself ([`io::ErrorKind::InvalidInput`]). The file of before, if any, is then still there.
pub fn write_replacing(path: &Path, temporary_suffix: &str, bytes: &[u8]) -> io::Result<()> {
    if temporary_suffix.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the temporary file needs a name of its own",
        ));
    }
    let mut temporary_name = path.as_os_str().to_owned();
    temporary_name.push(temporary_suffix);
    let temporary_path = PathBuf::from(temporary_name);
    // What a process that died between the write and the rename left.
    match fs::remove_file(&temporary_path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let renamed = create_owner_only(&temporary_path)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary_path, path));
    if renamed.is_err() {
        // Nothing of a file that is not in use stays behind; the first error is the one
        // reported.
        let _ = fs::remove_file(&temporary_path);
    }
    renamed
}

/// Creates the file at `path`, which must not exist, on Unix for only its owner to read and
/// write.
fn create_owner_only(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
#[path = "private_file_test.rs"]
mod private_file_test;
