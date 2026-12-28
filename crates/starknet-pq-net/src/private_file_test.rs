use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::*;

fn file_names(directory: &Path) -> Vec<OsString> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect()
}

#[test]
fn write_replaces_the_file_and_leaves_no_other() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    write_replacing(&path, ".tmp", b"first").unwrap();
    write_replacing(&path, ".tmp", b"second").unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"second");
    assert_eq!(file_names(directory.path()), ["kept"]);
}

/// The rename fails: a file cannot take the place of a directory.
#[test]
fn failed_write_leaves_no_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    fs::create_dir(&path).unwrap();

    assert!(write_replacing(&path, ".tmp", b"second").is_err());
    assert_eq!(file_names(directory.path()), ["kept"]);
}

/// The write fails before the rename, here because what is at the temporary name cannot be
/// removed: the file of before is whole.
#[test]
fn failed_write_leaves_the_file_of_before() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    write_replacing(&path, ".tmp", b"first").unwrap();
    fs::create_dir(directory.path().join("kept.tmp")).unwrap();

    assert!(write_replacing(&path, ".tmp", b"second").is_err());
    assert_eq!(fs::read(&path).unwrap(), b"first");
}

#[test]
fn write_without_a_temporary_suffix_is_refused_and_leaves_the_file_of_before() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    write_replacing(&path, ".tmp", b"first").unwrap();

    let error = write_replacing(&path, "", b"second").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs::read(&path).unwrap(), b"first");
}

/// A process that died between the write and the rename left its temporary file, which the
/// next write removes.
#[test]
fn write_removes_the_temporary_file_an_earlier_write_left() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    fs::write(directory.path().join("kept.tmp"), b"left behind").unwrap();

    write_replacing(&path, ".tmp", b"first").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert_eq!(file_names(directory.path()), ["kept"]);
}

#[cfg(unix)]
#[test]
fn written_file_is_readable_and_writable_by_its_owner_alone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("kept");
    write_replacing(&path, ".tmp", b"first").unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}
