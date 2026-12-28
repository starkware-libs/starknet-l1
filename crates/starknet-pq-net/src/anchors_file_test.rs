use std::net::SocketAddr;

use super::*;

fn peer_address(last: u8) -> PeerAddress {
    PeerAddress::new(SocketAddr::from(([8, 8, 8, last], 9000)))
}

#[test]
fn stored_anchors_are_taken_in_order_and_the_file_is_removed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("anchors");
    let anchors = [peer_address(1), peer_address(2)];
    store(&path, &anchors).unwrap();
    // A count, then two IPv4 addresses of a tag, four bytes and a port each.
    assert_eq!(fs::read(&path).unwrap().len(), 4 + 2 * 7);

    assert_eq!(take(&path).unwrap(), anchors);
    assert!(!path.exists());
    assert_eq!(take(&path).unwrap(), []);
}

#[test]
fn no_file_is_no_anchors() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(take(&directory.path().join("anchors")).unwrap(), []);
}

#[test]
fn rejects_more_anchors_than_a_file_holds_and_leaves_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("anchors");
    store(&path, &[peer_address(1), peer_address(2), peer_address(3)]).unwrap();
    let stored = fs::read(&path).unwrap();

    let error = take(&path).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        format!(
            "{} is not a list of anchors: {}",
            path.display(),
            DecodeError::LengthOverCap {
                type_name: "anchors",
                len: 3,
                cap: 2
            }
        )
    );
    assert_eq!(fs::read(&path).unwrap(), stored);
}

#[test]
fn rejects_a_truncated_file_and_one_with_a_trailing_byte() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("anchors");
    store(&path, &[peer_address(1)]).unwrap();
    let stored = fs::read(&path).unwrap();

    for len in 0..stored.len() {
        fs::write(&path, &stored[..len]).unwrap();
        let error = take(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{len} bytes");
    }
    let mut with_trailing_byte = stored;
    with_trailing_byte.push(0);
    fs::write(&path, &with_trailing_byte).unwrap();
    assert_eq!(take(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn rejects_a_file_longer_than_any_list_of_anchors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("anchors");
    store(&path, &[]).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(1 << 30).unwrap();

    let error = take(&path).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    // Of the file's 2^30 bytes, 43 were read: the empty list's four and 39 after them.
    assert_eq!(
        error.to_string(),
        format!(
            "{} is not a list of anchors: 39 trailing bytes after the value",
            path.display()
        )
    );
}
