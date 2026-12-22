use super::*;
use crate::compact_target::CompactTarget;
use proptest::prelude::*;
use starknet_pq_primitives::{DecodeError, decode_exact};

#[test]
fn work_of_a_header_target_is_between_2_and_2_to_the_192() {
    assert_eq!(CompactTarget::EASIEST.work(), Work::from(2));
    // 2^256 / (2^64 + 1), rounded down: 2^192 - 2^128 + 2^64 - 1.
    let mut hardest_work = [0u8; WORK_BYTES];
    hardest_work[8..16].fill(0xff);
    hardest_work[24..].fill(0xff);
    assert_eq!(
        CompactTarget::HARDEST.work(),
        Work::from_be_bytes(hardest_work)
    );
    let mut two_to_the_192 = [0u8; WORK_BYTES];
    two_to_the_192[7] = 1;
    assert!(CompactTarget::HARDEST.work() < Work::from_be_bytes(two_to_the_192));
    // Bitcoin's genesis block.
    assert_eq!(
        CompactTarget::from_bits(0x1d00_ffff).unwrap().work(),
        Work::from(0x0001_0001_0001)
    );
}

#[test]
fn work_adds_exactly_up_to_256_bits() {
    let mut largest = [0xff; WORK_BYTES];
    assert_eq!(
        Work::from_be_bytes(largest).plus(Work::ZERO),
        Work::from_be_bytes(largest)
    );
    largest[WORK_BYTES - 1] = 0xfe;
    assert_eq!(
        Work::from_be_bytes(largest).plus(Work::from(1)),
        Work::from_be_bytes([0xff; WORK_BYTES])
    );
    assert_eq!(Work::from(7).plus(Work::from(8)), Work::from(15));
    assert_eq!(Work::default(), Work::ZERO);
    assert_eq!(Work::ZERO, Work::from(0));
}

#[test]
#[should_panic(expected = "a chain's work fits 256 bits")]
fn work_past_256_bits_is_a_broken_invariant() {
    let _ = Work::from_be_bytes([0xff; WORK_BYTES]).plus(Work::from(1));
}

#[test]
fn work_is_ordered_as_a_number_and_prints_in_decimal() {
    let mut two_to_the_128 = [0u8; WORK_BYTES];
    two_to_the_128[15] = 1;
    assert!(Work::from(u128::MAX) < Work::from_be_bytes(two_to_the_128));
    assert!(Work::from(2) > Work::from(1));
    assert_eq!(Work::from(1234).to_string(), "1234");
    assert_eq!(
        Work::from_be_bytes(two_to_the_128).to_string(),
        "340282366920938463463374607431768211456"
    );
}

#[test]
fn work_encodes_as_32_little_endian_bytes() {
    let mut bytes = [0u8; WORK_BYTES];
    bytes[0] = 0x02;
    bytes[1] = 0x01;
    assert_eq!(Work::from(0x0102).encode(), bytes.to_vec());
    let mut big_endian = [0u8; WORK_BYTES];
    big_endian[0] = 0xab;
    big_endian[WORK_BYTES - 1] = 0xcd;
    let work = Work::from_be_bytes(big_endian);
    assert_eq!(work.to_be_bytes(), big_endian);
    let encoded = work.encode();
    assert_eq!(encoded[0], 0xcd);
    assert_eq!(encoded[WORK_BYTES - 1], 0xab);
    assert_eq!(decode_exact::<Work>(&encoded), Ok(work));
    assert_eq!(
        decode_exact::<Work>(&encoded[..WORK_BYTES - 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: 32,
            remaining: 31,
        })
    );
    let mut longer = encoded.clone();
    longer.push(0);
    assert_eq!(
        decode_exact::<Work>(&longer),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

proptest! {
    #[test]
    fn work_round_trips(bytes in any::<[u8; WORK_BYTES]>()) {
        let work = Work::from_be_bytes(bytes);
        prop_assert_eq!(work.to_be_bytes(), bytes);
        prop_assert_eq!(decode_exact::<Work>(&work.encode()), Ok(work));
    }

    #[test]
    fn work_adds_as_numbers(first in any::<u128>(), second in any::<u128>()) {
        let sum = Work::from(first).plus(Work::from(second));
        let (low, carried) = first.overflowing_add(second);
        let mut bytes = [0u8; WORK_BYTES];
        bytes[15] = u8::from(carried);
        bytes[16..].copy_from_slice(&low.to_be_bytes());
        prop_assert_eq!(sum, Work::from_be_bytes(bytes));
    }
}
