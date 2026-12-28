use std::net::SocketAddr;

use starknet_pq_discovery::{AddressReport, BookKey, PeerAddress};

use super::*;

const NOW: u64 = 1_800_000_000;
const POLICY: AddressPolicy = AddressPolicy::PrivateNetwork;
/// The most bytes of a file that is a book.
const MAX_BOOK_BYTES: u64 = 9_339_119;

fn peer_address(last: u8) -> PeerAddress {
    PeerAddress::new(SocketAddr::from(([127, 0, 0, last], 9000)))
}

/// A book that holds `peer_address(1)`.
fn book_of_one_address() -> AddressBook {
    let mut book = AddressBook::new(BookKey::new([7; 32]), POLICY);
    let report = AddressReport {
        address: peer_address(1),
        last_seen: NOW,
        source: peer_address(2),
        time_penalty_secs: 0,
    };
    assert!(book.add(report, NOW, 0));
    book
}

#[test]
fn stored_book_loads_as_the_book_that_was_stored() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("address_book");
    let book = book_of_one_address();
    store(&path, &book.encode()).unwrap();

    let loaded = load(&path, POLICY).unwrap().expect("the file is there");
    assert_eq!(*loaded.encode(), *book.encode());
    assert!(loaded.contains(peer_address(1)));
}

#[test]
fn no_file_loads_as_no_book() {
    let directory = tempfile::tempdir().unwrap();
    let loaded = load(&directory.path().join("address_book"), POLICY).unwrap();
    assert!(loaded.is_none());
}

/// An empty file is what a write that stopped before its first byte would leave in place of
/// a book, were the file not written whole: it is no book, and no start on an empty book.
#[test]
fn empty_file_is_refused_as_no_book() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("address_book");
    fs::write(&path, []).unwrap();

    let Err(error) = load(&path, POLICY) else {
        panic!("an empty file loaded");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn file_that_is_no_book_is_refused_by_name() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("address_book");
    let mut encoded = book_of_one_address().encode().to_vec();
    encoded.push(0);
    fs::write(&path, encoded).unwrap();

    let Err(error) = load(&path, POLICY) else {
        panic!("a book followed by a byte loaded");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        format!(
            "{} is not an address book: 1 trailing bytes after the value",
            path.display()
        )
    );
}

#[test]
fn file_longer_than_a_book_is_refused_and_one_as_long_is_read_whole() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("address_book");
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_BOOK_BYTES + 1).unwrap();
    let error = load(&path, POLICY)
        .err()
        .expect("a file past the cap loaded");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        format!(
            "{} is not an address book: it is longer than 9339119 bytes",
            path.display()
        )
    );

    // A file at the cap is read to its end and refused for what it holds: a key and an
    // empty book, all zeros, in 41 bytes, and zeros after them.
    file.set_len(MAX_BOOK_BYTES).unwrap();
    let error = load(&path, POLICY).err().expect("a file of zeros loaded");
    assert_eq!(
        error.to_string(),
        format!(
            "{} is not an address book: 9339078 trailing bytes after the value",
            path.display()
        )
    );
}
