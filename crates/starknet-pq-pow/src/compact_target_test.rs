use super::*;
use proptest::prelude::*;
use starknet_pq_primitives::decode_exact;

/// The full target whose 64 hex digits, most significant first, are `hex`.
fn full_target(hex: &str) -> FullTarget {
    assert_eq!(hex.len(), 2 * FULL_TARGET_BYTES, "{hex}");
    let mut bytes = [0u8; FULL_TARGET_BYTES];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).expect("hex digits");
    }
    FullTarget::from_be_bytes(bytes)
}

/// The full target of the number `value`.
fn small_full_target(value: u128) -> FullTarget {
    let mut bytes = [0u8; FULL_TARGET_BYTES];
    bytes[16..].copy_from_slice(&value.to_be_bytes());
    FullTarget::from_be_bytes(bytes)
}

/// `bits` read as Bitcoin's `SetCompact` reads it, written apart from the code under test, on
/// a number of 300 bytes, which holds any size, so that an overflow of 256 bits shows as a
/// byte above the 32nd:
/// `(negative, overflow, target)`.
fn set_compact_reference(bits: u32) -> (bool, bool, [u8; FULL_TARGET_BYTES]) {
    let size = usize::from(bits.to_be_bytes()[0]);
    let mut word = bits & 0x007f_ffff;
    let mut wide = [0u8; 300];
    if size <= 3 {
        word >>= 8 * (3 - size);
        wide[297..].copy_from_slice(&word.to_be_bytes()[1..]);
    } else {
        // The word's lowest byte is `size - 3` bytes above the low end.
        let end = 300 - (size - 3);
        wide[end - 3..end].copy_from_slice(&word.to_be_bytes()[1..]);
    }
    let negative = word != 0 && bits & 0x0080_0000 != 0;
    let overflow = wide[..300 - FULL_TARGET_BYTES]
        .iter()
        .any(|byte| *byte != 0);
    let mut target = [0u8; FULL_TARGET_BYTES];
    target.copy_from_slice(&wide[300 - FULL_TARGET_BYTES..]);
    (negative, overflow, target)
}

/// Four bytes: any at all, or a size from just below the smallest in range to just past the
/// largest that fits, with the sign bit clear, which is where the targets in range and their
/// second encodings are.
fn compact_bits() -> impl Strategy<Value = u32> {
    prop_oneof![
        any::<u32>(),
        (8u32..=35, 0u32..=0x007f_ffff).prop_map(|(size, mantissa)| (size << 24) | mantissa),
        (8u32..=35, 0u32..=0xffff).prop_map(|(size, mantissa)| (size << 24) | mantissa),
    ]
}

#[test]
fn bitcoin_mainnet_genesis_target() {
    // Bitcoin's genesis block: nBits 0x1d00ffff, the difficulty-1 target.
    let compact = CompactTarget::from_bits(0x1d00_ffff).expect("Bitcoin's genesis nBits");
    assert_eq!(compact.bits(), 0x1d00_ffff);
    assert_eq!(
        compact.full(),
        full_target("00000000ffff0000000000000000000000000000000000000000000000000000")
    );
    assert_eq!(compact.full().to_compact_rounded_down(), Ok(compact));
    assert_eq!(compact.to_string(), "1d00ffff");
}

#[test]
fn easiest_target_is_bitcoin_regtest_limit() {
    let compact = CompactTarget::from_bits(0x207f_ffff).expect("the easiest target");
    assert_eq!(compact, CompactTarget::EASIEST);
    assert_eq!(
        compact.full(),
        full_target("7fffff0000000000000000000000000000000000000000000000000000000000")
    );
    assert_eq!(compact.full(), FullTarget::EASIEST);
    assert_eq!(
        FullTarget::EASIEST.to_compact_rounded_down(),
        Ok(CompactTarget::EASIEST)
    );
    assert_eq!(
        FullTarget::EASIEST.to_string(),
        "7fffff0000000000000000000000000000000000000000000000000000000000"
    );
}

/// The values of Bitcoin Core's `bignum_SetCompact` test (`src/test/arith_uint256_tests.cpp`)
/// that Bitcoin reads as a target, with what its `GetCompact` writes for that target. All but
/// the last are below the hardest target of this chain, so no header may hold them.
#[test]
fn bitcoin_core_set_compact_values() {
    // (bits, the target, GetCompact of the target)
    let cases: [(u32, FullTarget, u32); 8] = [
        (0x0112_3456, small_full_target(0x12), 0x0112_0000),
        (0x0212_3456, small_full_target(0x1234), 0x0212_3400),
        (0x0312_3456, small_full_target(0x0012_3456), 0x0312_3456),
        (0x0412_3456, small_full_target(0x1234_5600), 0x0412_3456),
        (0x0500_9234, small_full_target(0x9234_0000), 0x0500_9234),
        // The sign bit: 0x80 takes a second byte of size (the same file checks it), 0x7f
        // does not.
        (0x0200_8000, small_full_target(0x80), 0x0200_8000),
        (0x017f_0000, small_full_target(0x7f), 0x017f_0000),
        (
            0x2012_3456,
            full_target("1234560000000000000000000000000000000000000000000000000000000000"),
            0x2012_3456,
        ),
    ];
    for (bits, full, compact) in cases {
        assert_eq!(FullTarget::set_compact(bits), Ok(full), "{bits:#010x}");
        assert_eq!(full.get_compact(), compact, "{bits:#010x}");
    }
    for (bits, _, _) in &cases[..7] {
        assert_eq!(
            CompactTarget::from_bits(*bits),
            Err(CompactTargetError::HarderThanHardest),
            "{bits:#010x}"
        );
    }
    assert_eq!(
        CompactTarget::from_bits(0x2012_3456).map(CompactTarget::bits),
        Ok(0x2012_3456)
    );
    assert_eq!(small_full_target(0).get_compact(), 0);
}

/// The values of the same test that Bitcoin reads as zero, each refused as zero.
#[test]
fn bitcoin_core_set_compact_values_that_are_zero() {
    for bits in [
        0x0000_0000,
        0x0012_3456,
        0x0100_3456,
        0x0200_0056,
        0x0300_0000,
        0x0400_0000,
        0x0092_3456,
        0x0180_3456,
        0x0280_0056,
        0x0380_0000,
        0x0480_0000,
    ] {
        assert_eq!(
            CompactTarget::from_bits(bits),
            Err(CompactTargetError::Zero),
            "{bits:#010x}"
        );
    }
}

/// The values of the same test that Bitcoin reads as negative or as an overflow.
#[test]
fn bitcoin_core_set_compact_values_that_are_negative_or_overflow() {
    assert_eq!(
        CompactTarget::from_bits(0x01fe_dcba),
        Err(CompactTargetError::Negative)
    );
    assert_eq!(
        CompactTarget::from_bits(0x0492_3456),
        Err(CompactTargetError::Negative)
    );
    assert_eq!(
        CompactTarget::from_bits(0xff12_3456),
        Err(CompactTargetError::Overflow)
    );
}

/// Four bytes that Bitcoin accepts and that are not the compact form of their target:
/// Bitcoin's `GetCompact` gives other bytes for it.
#[test]
fn a_second_encoding_of_a_target_is_refused() {
    // (refused, the one compact form of the same target)
    let cases: [(u32, u32); 5] = [
        // The same target with a mantissa shifted down a byte, or two.
        (0x0a00_0100, 0x0901_0000),
        (0x0b00_0001, 0x0901_0000),
        (0x1e00_00ff, 0x1d00_ff00),
        (0x1f00_00ff, 0x1e00_ff00),
        (0x2100_7fff, 0x207f_ff00),
    ];
    for (refused, canonical) in cases {
        assert_eq!(
            CompactTarget::from_bits(refused),
            Err(CompactTargetError::NotCanonical),
            "{refused:#010x}"
        );
        let (_, _, target) = set_compact_reference(refused);
        assert_eq!(
            FullTarget::from_be_bytes(target)
                .to_compact_rounded_down()
                .map(CompactTarget::bits),
            Ok(canonical),
            "{refused:#010x}"
        );
    }
}

#[test]
fn overflow_bounds() {
    // The largest size each width of mantissa fits in, and the first past it. What fits is
    // above the easiest target, which is the next check, or is the easiest target itself.
    for (fits, fits_result, overflows) in [
        (
            0x2200_00ff,
            Err(CompactTargetError::EasierThanEasiest),
            0x2300_00ff,
        ),
        (
            0x2100_ffff,
            Err(CompactTargetError::EasierThanEasiest),
            0x2200_ffff,
        ),
        (0x207f_ffff, Ok(0x207f_ffff), 0x2101_0000),
    ] {
        assert_eq!(
            CompactTarget::from_bits(fits).map(CompactTarget::bits),
            fits_result,
            "{fits:#010x}"
        );
        assert_eq!(
            CompactTarget::from_bits(overflows),
            Err(CompactTargetError::Overflow),
            "{overflows:#010x}"
        );
    }
}

#[test]
fn easiest_bound() {
    // The easiest target is accepted; the next compact target above it is `0x21008000`,
    // 2^255, and is refused.
    assert_eq!(
        CompactTarget::from_bits(0x207f_ffff).map(CompactTarget::bits),
        Ok(0x207f_ffff)
    );
    assert_eq!(
        CompactTarget::from_bits(0x2100_8000),
        Err(CompactTargetError::EasierThanEasiest)
    );
    // In full: the easiest target rounds to itself, and one more is refused.
    let mut one_above = FullTarget::EASIEST.to_be_bytes();
    one_above[FULL_TARGET_BYTES - 1] = 1;
    assert_eq!(
        FullTarget::from_be_bytes(one_above).to_compact_rounded_down(),
        Err(CompactTargetError::EasierThanEasiest)
    );
    assert_eq!(
        FullTarget::from_be_bytes([0xff; FULL_TARGET_BYTES]).to_compact_rounded_down(),
        Err(CompactTargetError::EasierThanEasiest)
    );
}

#[test]
fn hardest_bound() {
    // 2^64 is the hardest target a header holds.
    let hardest = CompactTarget::from_bits(0x0901_0000).expect("the hardest target");
    assert_eq!(hardest, CompactTarget::HARDEST);
    assert_eq!(hardest.full(), small_full_target(1 << 64));
    assert_eq!(hardest.full(), FullTarget::HARDEST);
    assert_eq!(FullTarget::HARDEST.to_compact_rounded_down(), Ok(hardest));
    // The compact target just below it, 0xffff * 2^48, and the target 1 are refused.
    assert_eq!(
        CompactTarget::from_bits(0x0900_ffff),
        Err(CompactTargetError::HarderThanHardest)
    );
    assert_eq!(
        CompactTarget::from_bits(0x0101_0000),
        Err(CompactTargetError::HarderThanHardest)
    );
    // In full: 2^64 - 1 is refused and does not round up, and zero is refused as zero.
    assert_eq!(
        small_full_target((1 << 64) - 1).to_compact_rounded_down(),
        Err(CompactTargetError::HarderThanHardest)
    );
    assert_eq!(
        small_full_target((1 << 64) + 1).to_compact_rounded_down(),
        Ok(hardest)
    );
    assert_eq!(
        small_full_target(0).to_compact_rounded_down(),
        Err(CompactTargetError::Zero)
    );
    assert_eq!(
        CompactTarget::from_bits(0x0100_0000),
        Err(CompactTargetError::Zero)
    );
}

#[test]
fn sign_bit_bound() {
    // A mantissa of 0x7fffff is the largest; the next bit is the sign, and the target
    // 0x800000 is written with one more byte of size.
    assert_eq!(
        CompactTarget::from_bits(0x1d7f_ffff).map(CompactTarget::bits),
        Ok(0x1d7f_ffff)
    );
    assert_eq!(
        CompactTarget::from_bits(0x1d80_0001),
        Err(CompactTargetError::Negative)
    );
    // The sign bit alone is a mantissa of zero, as Bitcoin reads it.
    assert_eq!(
        CompactTarget::from_bits(0x1d80_0000),
        Err(CompactTargetError::Zero)
    );
    assert_eq!(
        CompactTarget::from_bits(0x1e00_8000).map(CompactTarget::full),
        Ok(full_target(
            "0000008000000000000000000000000000000000000000000000000000000000"
        ))
    );
}

#[test]
fn rounding_goes_down() {
    // Every bit below the three most significant bytes is dropped.
    assert_eq!(
        full_target("00000000ffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
            .to_compact_rounded_down()
            .map(CompactTarget::bits),
        Ok(0x1d00_ffff)
    );
    assert_eq!(
        small_full_target(0x1234_56ff_ffff_ffff_ffff)
            .to_compact_rounded_down()
            .map(CompactTarget::bits),
        Ok(0x0a12_3456)
    );
    // With the sign bit in the way only two bytes are kept.
    assert_eq!(
        small_full_target(0x8012_34ff_ffff_ffff_ffff)
            .to_compact_rounded_down()
            .map(CompactTarget::bits),
        Ok(0x0b00_8012)
    );
}

#[test]
fn a_hash_meets_a_target_it_is_at_most() {
    let target = CompactTarget::from_bits(0x1d00_ffff)
        .expect("Bitcoin's genesis nBits")
        .full();
    let equal = Digest(target.to_be_bytes());
    assert!(target.is_met_by(&equal));

    // One more in the last byte, the least significant: the whole hash is compared.
    let mut one_above = equal;
    one_above.0[FULL_TARGET_BYTES - 1] = 1;
    assert!(!target.is_met_by(&one_above));

    let mut one_below = equal;
    one_below.0[5] = 0xfe;
    one_below.0[6..].fill(0xff);
    assert!(target.is_met_by(&one_below));

    assert!(target.is_met_by(&Digest([0; FULL_TARGET_BYTES])));
    assert!(!target.is_met_by(&Digest([0xff; FULL_TARGET_BYTES])));

    // Bitcoin's genesis block hash, as the number Bitcoin compares, meets its target.
    let genesis_hash =
        full_target("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f");
    assert!(target.is_met_by(&Digest(genesis_hash.to_be_bytes())));
}

#[test]
fn easiest_target_is_met_by_hashes_below_half_of_the_range() {
    let mut hash = Digest([0xff; FULL_TARGET_BYTES]);
    assert!(!FullTarget::EASIEST.is_met_by(&hash));
    hash.0[0] = 0x80;
    hash.0[1..].fill(0);
    assert!(!FullTarget::EASIEST.is_met_by(&hash));
    hash.0[0] = 0x7f;
    hash.0[1] = 0xff;
    hash.0[2] = 0xff;
    assert!(FullTarget::EASIEST.is_met_by(&hash));
    hash.0[3] = 1;
    assert!(!FullTarget::EASIEST.is_met_by(&hash));
}

#[test]
fn work_is_2_to_the_256_over_the_target_plus_one() {
    // Bitcoin's genesis block: its chain work is 0x100010001.
    let genesis = CompactTarget::from_bits(0x1d00_ffff).expect("Bitcoin's genesis nBits");
    assert_eq!(genesis.full().work(), Some(Work::from(0x0001_0001_0001)));
    // The easiest target: 2^256 / (0x7fffff * 2^232 + 1), two hashes and a fraction.
    assert_eq!(FullTarget::EASIEST.work(), Some(Work::from(2)));
    // The hardest: 2^256 / (2^64 + 1) rounds down to 2^192 - 2^128 + 2^64 - 1.
    let mut hardest_work = [0u8; FULL_TARGET_BYTES];
    hardest_work[8..16].fill(0xff);
    hardest_work[24..].fill(0xff);
    assert_eq!(
        FullTarget::HARDEST.work(),
        Some(Work::from_be_bytes(hardest_work))
    );
    // Every hash meets the target of all one bits; none meets zero.
    assert_eq!(
        FullTarget::from_be_bytes([0xff; FULL_TARGET_BYTES]).work(),
        Some(Work::from(1))
    );
    assert_eq!(small_full_target(0).work(), None);
    // The target 1: 2^255 hashes.
    let mut two_to_the_255 = [0u8; FULL_TARGET_BYTES];
    two_to_the_255[0] = 0x80;
    assert_eq!(
        small_full_target(1).work(),
        Some(Work::from_be_bytes(two_to_the_255))
    );
    // 2^128 - 1: 2^128 hashes.
    let mut two_to_the_128 = [0u8; FULL_TARGET_BYTES];
    two_to_the_128[15] = 1;
    assert_eq!(
        small_full_target(u128::MAX).work(),
        Some(Work::from_be_bytes(two_to_the_128))
    );
}

#[test]
fn the_work_of_a_compact_target_is_its_full_target_s() {
    for bits in [0x1d00_ffff, 0x207f_ffff, 0x0901_0000, 0x1b04_04cb] {
        let compact = CompactTarget::from_bits(bits).expect("a canonical target in range");
        assert_eq!(Some(compact.work()), compact.full().work(), "{bits:08x}");
    }
    assert_eq!(CompactTarget::EASIEST.work(), Work::from(2));
}

fn nonzero(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("not zero")
}

#[test]
fn scaling_a_target_is_exact_and_rounds_down() {
    assert_eq!(
        small_full_target(10).mul_div(3, nonzero(4)),
        Some(small_full_target(7))
    );
    assert_eq!(
        small_full_target(0).mul_div(3, nonzero(4)),
        Some(small_full_target(0))
    );
    // 2^128 * 2 / 3 is 0xaaaa...aaaa and two thirds.
    assert_eq!(
        full_target("0000000000000000000000000000000100000000000000000000000000000000")
            .mul_div(2, nonzero(3)),
        Some(full_target(
            "00000000000000000000000000000000aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ))
    );
    let all_ones = FullTarget::from_be_bytes([0xff; FULL_TARGET_BYTES]);
    assert_eq!(all_ones.mul_div(1, nonzero(1)), Some(all_ones));
    assert_eq!(
        all_ones.mul_div(u64::MAX, nonzero(u64::MAX)),
        Some(all_ones)
    );
    // (2^256 - 1) / 2 is 2^255 - 1.
    assert_eq!(
        all_ones.mul_div(1, nonzero(2)),
        Some(full_target(
            "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        ))
    );
    // (2^255 + 1) * 3 does not fit 256 bits; its half does: 2^255 + 2^254 + 1.
    assert_eq!(
        full_target("8000000000000000000000000000000000000000000000000000000000000001")
            .mul_div(3, nonzero(2)),
        Some(full_target(
            "c000000000000000000000000000000000000000000000000000000000000001"
        ))
    );
    // 2^128 - 1 is a multiple of 3: seven thirds of it is 0x2_5555...5553.
    assert_eq!(
        small_full_target(u128::MAX).mul_div(7, nonzero(3)),
        Some(full_target(
            "0000000000000000000000000000000255555555555555555555555555555553"
        ))
    );
}

#[test]
fn scaling_past_256_bits_has_no_result() {
    let all_ones = FullTarget::from_be_bytes([0xff; FULL_TARGET_BYTES]);
    assert_eq!(all_ones.mul_div(2, nonzero(1)), None);
    assert_eq!(all_ones.mul_div(u64::MAX, nonzero(u64::MAX - 1)), None);
    // 2^255 * 2 is the first product past the range; (2^255 - 1) * 2 is the last within it.
    assert_eq!(
        full_target("8000000000000000000000000000000000000000000000000000000000000000")
            .mul_div(2, nonzero(1)),
        None
    );
    assert_eq!(
        full_target("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
            .mul_div(2, nonzero(1)),
        Some(full_target(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe"
        ))
    );
}

proptest! {
    #[test]
    fn scaling_agrees_with_128_bit_arithmetic(
        value in any::<u64>(),
        numerator in any::<u64>(),
        denominator in 1..=u64::MAX,
    ) {
        // value * numerator fits 128 bits.
        let expected = u128::from(value) * u128::from(numerator) / u128::from(denominator);
        prop_assert_eq!(
            small_full_target(u128::from(value)).mul_div(numerator, nonzero(denominator)),
            Some(small_full_target(expected))
        );
    }
}

#[test]
fn encoding_is_four_little_endian_bytes_as_in_a_bitcoin_header() {
    let compact = CompactTarget::from_bits(0x1d00_ffff).expect("Bitcoin's genesis nBits");
    assert_eq!(compact.encode(), vec![0xff, 0xff, 0x00, 0x1d]);
    assert_eq!(
        decode_exact::<CompactTarget>(&compact.encode()),
        Ok(compact)
    );
}

#[test]
fn decoding_refuses_what_from_bits_refuses() {
    for (bits, reason) in [
        (0x0000_0000u32, "zero"),
        (0x0492_3456, "negative"),
        (0xff12_3456, "does not fit 256 bits"),
        (0x2100_8000, "easier than the easiest target"),
        (0x0900_ffff, "harder than the hardest target"),
        (0x1e00_00ff, "not the compact form of its target"),
    ] {
        assert_eq!(
            decode_exact::<CompactTarget>(&bits.to_le_bytes()),
            Err(DecodeError::Invalid {
                type_name: "CompactTarget",
                reason,
            }),
            "{bits:#010x}"
        );
    }
    assert_eq!(
        decode_exact::<CompactTarget>(&[0xff, 0xff, 0x00]),
        Err(DecodeError::UnexpectedEnd {
            needed: 4,
            remaining: 3,
        })
    );
    assert_eq!(
        decode_exact::<CompactTarget>(&[0xff, 0xff, 0x00, 0x1d, 0x00]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    assert_eq!(
        decode_exact::<CompactTarget>(&[]),
        Err(DecodeError::UnexpectedEnd {
            needed: 4,
            remaining: 0,
        })
    );
}

#[test]
fn error_display_names_the_reason() {
    assert_eq!(
        CompactTargetError::NotCanonical.to_string(),
        "compact target is not the compact form of its target"
    );
}

proptest! {
    /// Any four bytes are refused, or are the one compact form of a target in range: they
    /// agree with Bitcoin's reading, round-trip through the full target and through the
    /// encoding.
    #[test]
    fn four_bytes_are_refused_or_canonical(bits in compact_bits()) {
        let (negative, overflow, target) = set_compact_reference(bits);
        let target = FullTarget::from_be_bytes(target);
        match CompactTarget::from_bits(bits) {
            Ok(compact) => {
                prop_assert!(!negative && !overflow);
                prop_assert_eq!(compact.bits(), bits);
                prop_assert_eq!(compact.full(), target);
                prop_assert!(target <= FullTarget::EASIEST);
                prop_assert!(target >= FullTarget::HARDEST);
                prop_assert_eq!(target.to_compact_rounded_down(), Ok(compact));
                prop_assert_eq!(decode_exact::<CompactTarget>(&compact.encode()), Ok(compact));
            }
            Err(CompactTargetError::Negative) => prop_assert!(negative),
            Err(CompactTargetError::Overflow) => prop_assert!(overflow && !negative),
            Err(CompactTargetError::Zero) => {
                prop_assert_eq!(target, small_full_target(0));
                prop_assert!(!negative && !overflow);
            }
            Err(CompactTargetError::EasierThanEasiest) => {
                prop_assert!(!negative && !overflow);
                prop_assert!(target > FullTarget::EASIEST);
            }
            Err(CompactTargetError::HarderThanHardest) => {
                prop_assert!(!negative && !overflow);
                prop_assert!(target < FullTarget::HARDEST);
                prop_assert!(target > small_full_target(0));
            }
            Err(CompactTargetError::NotCanonical) => {
                prop_assert!(!negative && !overflow);
                let canonical = target.to_compact_rounded_down();
                prop_assert_eq!(canonical.map(CompactTarget::full), Ok(target));
                prop_assert!(canonical.is_ok_and(|canonical| canonical.bits() != bits));
            }
        }
    }

    /// A full target in range rounds down to the compact target of the largest target of at
    /// most three significant bytes that is not above it.
    #[test]
    fn rounding_keeps_the_most_significant_bytes(
        bytes in any::<[u8; FULL_TARGET_BYTES]>(),
        num_leading_zero_bytes in 0..FULL_TARGET_BYTES,
    ) {
        let mut bytes = bytes;
        bytes[..num_leading_zero_bytes].fill(0);
        let full = FullTarget::from_be_bytes(bytes);
        match full.to_compact_rounded_down() {
            Ok(compact) => {
                let rounded = compact.full();
                prop_assert!(rounded <= full);
                prop_assert_eq!(CompactTarget::from_bits(compact.bits()), Ok(compact));
                prop_assert_eq!(rounded.to_compact_rounded_down(), Ok(compact));
                // What was dropped is below the kept bytes: adding one to the last kept
                // byte passes the target.
                let rounded_bytes = rounded.to_be_bytes();
                let last_kept = rounded_bytes
                    .iter()
                    .rposition(|byte| *byte != 0)
                    .expect("a compact target is not zero");
                let first_kept = rounded_bytes
                    .iter()
                    .position(|byte| *byte != 0)
                    .expect("a compact target is not zero");
                prop_assert!(last_kept - first_kept < 3);
                prop_assert_eq!(&rounded_bytes[..first_kept], &bytes[..first_kept]);
                let num_kept = if bytes[first_kept] >= 0x80 { 2 } else { 3 };
                let end_kept = (first_kept + num_kept).min(FULL_TARGET_BYTES);
                prop_assert_eq!(&rounded_bytes[..end_kept], &bytes[..end_kept]);
                prop_assert!(rounded_bytes[end_kept..].iter().all(|byte| *byte == 0));
            }
            Err(CompactTargetError::Zero) => prop_assert_eq!(bytes, [0u8; FULL_TARGET_BYTES]),
            Err(CompactTargetError::EasierThanEasiest) => {
                prop_assert!(full > FullTarget::EASIEST);
            }
            Err(CompactTargetError::HarderThanHardest) => {
                prop_assert!(full < FullTarget::HARDEST);
                prop_assert!(full > small_full_target(0));
            }
            Err(other) => prop_assert!(false, "unexpected {other:?}"),
        }
    }

    /// Compact targets are ordered as their targets, and a hash meets the easier of two
    /// targets whenever it meets the harder.
    #[test]
    fn order_of_bits_is_order_of_targets(
        first in any::<[u8; FULL_TARGET_BYTES]>(),
        second in any::<[u8; FULL_TARGET_BYTES]>(),
        shift_first in 0..FULL_TARGET_BYTES,
        shift_second in 0..FULL_TARGET_BYTES,
        hash in any::<[u8; FULL_TARGET_BYTES]>(),
    ) {
        let compact_of = |mut bytes: [u8; FULL_TARGET_BYTES], shift: usize| {
            bytes[..shift].fill(0);
            bytes[0] &= 0x7f;
            FullTarget::from_be_bytes(bytes).to_compact_rounded_down()
        };
        let (Ok(first), Ok(second)) =
            (compact_of(first, shift_first), compact_of(second, shift_second))
        else {
            return Ok(());
        };
        prop_assert_eq!(first.cmp(&second), first.full().cmp(&second.full()));
        let (harder, easier) = if first <= second { (first, second) } else { (second, first) };
        let hash = Digest(hash);
        prop_assert!(!harder.full().is_met_by(&hash) || easier.full().is_met_by(&hash));
    }
}
