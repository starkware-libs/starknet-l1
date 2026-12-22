//! A proof-of-work target in Bitcoin's compact form, the four bytes of a Bitcoin header's
//! `nBits`, and the full 256-bit target it stands for (design §6.8, "The target becomes
//! compact").
//!
//! The rules are Bitcoin's (`arith_uint256::SetCompact` and `GetCompact`), and stricter in two
//! places: a target has one compact form, and any other four bytes that would give the same
//! target are refused; and a target is at least 2^64, where Bitcoin takes any above zero.

use core::fmt;
use core::num::NonZeroU64;

use crate::work::Work;
use ruint::aliases::U256;
#[cfg(feature = "serde")]
use serde::{Serialize, Serializer};
use starknet_pq_primitives::{Decode, DecodeError, Digest, Encode, Reader};

/// Bytes of a full target.
pub const FULL_TARGET_BYTES: usize = 32;

/// The sign bit of a compact target's mantissa.
const MANTISSA_SIGN_BIT: u32 = 0x0080_0000;

/// The bits of a compact target's mantissa below the sign bit.
const MANTISSA_MASK: u32 = 0x007f_ffff;

/// Bytes of a compact target's mantissa.
const MANTISSA_BYTES: usize = 3;

/// A proof-of-work target in full: a 256-bit number. An AuxPoW's PoW digest
/// ([`crate::aux_pow::AuxPow::pow_digest`]) meets it when the digest, read as a 256-bit big-endian
/// number, is at most the target. Larger targets are easier.
///
/// Any 256-bit number is a `FullTarget`; the ones a header may hold are those a
/// [`CompactTarget`] stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FullTarget([u8; FULL_TARGET_BYTES]);

impl FullTarget {
    /// The easiest target a header may hold: that of [`CompactTarget::EASIEST`], `0x7fffff`
    /// followed by 29 zero bytes, which a hash meets with a probability just under a half.
    pub const EASIEST: Self = {
        let mut bytes = [0u8; FULL_TARGET_BYTES];
        bytes[0] = 0x7f;
        bytes[1] = 0xff;
        bytes[2] = 0xff;
        Self(bytes)
    };

    /// The hardest target a header may hold: that of [`CompactTarget::HARDEST`], 2^64, which
    /// keeps the expected hashes of a block at 2^192 or fewer. Bitcoin has no such bound.
    pub const HARDEST: Self = {
        let mut bytes = [0u8; FULL_TARGET_BYTES];
        bytes[FULL_TARGET_BYTES - 9] = 1;
        Self(bytes)
    };

    /// The target whose big-endian bytes are `bytes`.
    pub const fn from_be_bytes(bytes: [u8; FULL_TARGET_BYTES]) -> Self {
        Self(bytes)
    }

    /// The target as big-endian bytes.
    pub const fn to_be_bytes(self) -> [u8; FULL_TARGET_BYTES] {
        self.0
    }

    /// Whether `pow_digest`, all 32 bytes of it as a big-endian number, is at most this target.
    pub fn is_met_by(&self, pow_digest: &Digest) -> bool {
        // Arrays of bytes compare as the big-endian numbers they hold.
        pow_digest.as_bytes() <= &self.0
    }

    /// Expected hash attempts to meet this target: `2^256 / (target + 1)`, computed as Bitcoin
    /// does, `(!target / (target + 1)) + 1`. `None` for the target zero, whose work is 2^256
    /// and does not fit.
    pub fn work(self) -> Option<Work> {
        let target = U256::from_be_bytes(self.0);
        if target == U256::ZERO {
            return None;
        }
        let Some(divisor) = target.checked_add(U256::ONE) else {
            // The target 2^256 - 1, which every hash meets: one attempt.
            return Some(Work::from(1));
        };
        // The quotient is below 2^255, since the divisor is at least 2.
        let hashes = (!target / divisor)
            .checked_add(U256::ONE)
            .expect("a quotient by 2 or more is below 2^256 - 1");
        Some(Work::from_be_bytes(hashes.to_be_bytes()))
    }

    /// `self * numerator / denominator`, rounded down, as a difficulty adjustment scales a
    /// target by the time a period took over the time it should have taken. `None` when the
    /// result does not fit 256 bits.
    pub fn mul_div(self, numerator: u64, denominator: NonZeroU64) -> Option<Self> {
        let target = U256::from_be_bytes(self.0);
        let numerator = U256::from(numerator);
        let denominator = U256::from(denominator.get());
        // target = quotient * denominator + remainder, so the result is
        // quotient * numerator + remainder * numerator / denominator, exactly.
        let (quotient, remainder) = target.div_rem(denominator);
        let from_remainder = remainder
            .checked_mul(numerator)
            .expect("both factors are below 2^64")
            / denominator;
        let scaled = quotient
            .checked_mul(numerator)?
            .checked_add(from_remainder)?;
        Some(Self(scaled.to_be_bytes()))
    }

    /// The compact form of the largest target a [`CompactTarget`] can hold that is at most
    /// this one, as Bitcoin's `GetCompact` rounds: this target with every bit cleared below
    /// its three most significant bytes, or below its two most significant when the first of
    /// them is `0x80` or more. Rounding goes down, toward harder.
    ///
    /// # Errors
    ///
    /// [`CompactTargetError::Zero`] for the target zero,
    /// [`CompactTargetError::HarderThanHardest`] for another target below [`Self::HARDEST`],
    /// and [`CompactTargetError::EasierThanEasiest`] for a target above [`Self::EASIEST`].
    pub fn to_compact_rounded_down(self) -> Result<CompactTarget, CompactTargetError> {
        self.check_in_range()?;
        // `HARDEST` is its own compact form, so rounding down does not pass it.
        Ok(CompactTarget(self.get_compact()))
    }

    /// Checks that a header may hold this target.
    fn check_in_range(self) -> Result<(), CompactTargetError> {
        if self.0 == [0u8; FULL_TARGET_BYTES] {
            return Err(CompactTargetError::Zero);
        }
        if self < Self::HARDEST {
            return Err(CompactTargetError::HarderThanHardest);
        }
        if self > Self::EASIEST {
            return Err(CompactTargetError::EasierThanEasiest);
        }
        Ok(())
    }

    /// Bitcoin's `arith_uint256::SetCompact`: the target `bits` stands for, with no rule of
    /// this chain on its range or on its form.
    fn set_compact(bits: u32) -> Result<Self, CompactTargetError> {
        // The size is a byte, so it fits a `usize`.
        let size = usize::from(bits.to_be_bytes()[0]);
        let mut mantissa = bits & MANTISSA_MASK;
        if size < MANTISSA_BYTES {
            mantissa >>= 8 * (MANTISSA_BYTES - size);
        }
        if mantissa == 0 {
            return Err(CompactTargetError::Zero);
        }
        if bits & MANTISSA_SIGN_BIT != 0 {
            return Err(CompactTargetError::Negative);
        }
        if size > 34 || (mantissa > 0xff && size > 33) || (mantissa > 0xffff && size > 32) {
            return Err(CompactTargetError::Overflow);
        }
        // The mantissa's bytes, most significant first, end `size` bytes from the target's
        // low end, or at the low end for a size below three. `size` is at most 34 here, so
        // at most two of them fall above the 32nd byte, and none for a size of 32 or less.
        let mut bytes = [0u8; FULL_TARGET_BYTES];
        let mantissa_bytes = mantissa.to_be_bytes();
        let num_bytes_above_32nd = size.saturating_sub(FULL_TARGET_BYTES);
        for (index, byte) in mantissa_bytes[1..].iter().enumerate() {
            if index < num_bytes_above_32nd {
                assert_eq!(*byte, 0, "the overflow check refused a byte above the 32nd");
            } else {
                let position = FULL_TARGET_BYTES + index - size.max(MANTISSA_BYTES);
                bytes[position] = *byte;
            }
        }
        Ok(Self(bytes))
    }

    /// Bitcoin's `arith_uint256::GetCompact`, without a sign: zero for the target zero.
    fn get_compact(self) -> u32 {
        let num_leading_zero_bytes = self.0.iter().take_while(|byte| **byte == 0).count();
        let mut num_bytes = FULL_TARGET_BYTES - num_leading_zero_bytes;
        // The three most significant bytes. The `unwrap_or` is the rule itself: a target of
        // fewer bytes is padded with zeros on the right, which the size takes back.
        let mut mantissa: u32 = 0;
        for index in 0..MANTISSA_BYTES {
            let byte = self
                .0
                .get(num_leading_zero_bytes + index)
                .copied()
                .unwrap_or(0);
            mantissa = (mantissa << 8) | u32::from(byte);
        }
        // A mantissa with its sign bit set would read as negative: one more byte of size and
        // one less of mantissa.
        if mantissa & MANTISSA_SIGN_BIT != 0 {
            mantissa >>= 8;
            num_bytes = num_bytes
                .checked_add(1)
                .expect("a target has at most 32 bytes");
        }
        let size = u32::try_from(num_bytes).expect("a size is at most 33");
        (size << 24) | mantissa
    }
}

/// 64 lowercase hex digits, most significant first, no `0x` prefix.
impl fmt::Display for FullTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Why four bytes are not the compact target of a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactTargetError {
    /// The mantissa's sign bit is set on a mantissa that is not zero, as in Bitcoin.
    Negative,
    /// The target does not fit 256 bits, as in Bitcoin.
    Overflow,
    /// Zero is an invalid target.
    Zero,
    /// The four bytes give a target whose compact form is other bytes: one target has one
    /// encoding.
    NotCanonical,
    /// The target is above [`FullTarget::EASIEST`].
    EasierThanEasiest,
    /// The target is below [`FullTarget::HARDEST`] and is not zero.
    HarderThanHardest,
}

impl CompactTargetError {
    /// The reason in words, for a [`DecodeError::Invalid`] and for `Display`.
    const fn reason(self) -> &'static str {
        match self {
            Self::Negative => "negative",
            Self::Overflow => "does not fit 256 bits",
            Self::Zero => "zero",
            Self::NotCanonical => "not the compact form of its target",
            Self::EasierThanEasiest => "easier than the easiest target",
            Self::HarderThanHardest => "harder than the hardest target",
        }
    }
}

impl fmt::Display for CompactTargetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "compact target is {}", self.reason())
    }
}

impl std::error::Error for CompactTargetError {}

/// A target in Bitcoin's compact form: `bits`, whose high byte is the target's size in bytes
/// and whose low three bytes are its most significant bytes, the mantissa. Only
/// [`CompactTarget::from_bits`] and [`FullTarget::to_compact_rounded_down`] build one, so a
/// `CompactTarget` is always the one compact form of a target from [`FullTarget::HARDEST`]
/// to [`FullTarget::EASIEST`].
///
/// Ordered by `bits`, which is the order of the targets: larger is easier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CompactTarget(u32);

impl CompactTarget {
    /// The easiest target a header may hold, `0x207fffff`: that of Bitcoin's regression test
    /// network.
    pub const EASIEST: Self = Self(0x207f_ffff);

    /// The hardest target a header may hold, `0x09010000`: 2^64.
    pub const HARDEST: Self = Self(0x0901_0000);

    /// The compact target `bits`, read as Bitcoin's `SetCompact` reads it.
    ///
    /// # Errors
    ///
    /// The first of these that holds: the target is zero, is negative, does not fit 256 bits,
    /// is harder than [`Self::HARDEST`], is easier than [`Self::EASIEST`], or has another
    /// compact form.
    pub fn from_bits(bits: u32) -> Result<Self, CompactTargetError> {
        let full = FullTarget::set_compact(bits)?;
        full.check_in_range()?;
        if full.get_compact() != bits {
            return Err(CompactTargetError::NotCanonical);
        }
        Ok(Self(bits))
    }

    /// Expected hash attempts to meet this target: `2^256 / (target + 1)`, at most 2^192.
    pub fn work(self) -> Work {
        self.full()
            .work()
            .expect("a compact target is at least 2^64, so it is not zero")
    }

    /// The four bytes as a number, Bitcoin's `nBits`.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The target in full.
    pub fn full(self) -> FullTarget {
        // The size is a byte, so it fits a `usize`; the range leaves it between 9 and 32.
        let size = usize::from(self.0.to_be_bytes()[0]);
        let mantissa = self.0 & MANTISSA_MASK;
        let mut bytes = [0u8; FULL_TARGET_BYTES];
        let first_position = FULL_TARGET_BYTES
            .checked_sub(size)
            .expect("a compact target's size is at most 32");
        bytes[first_position..first_position + MANTISSA_BYTES]
            .copy_from_slice(&mantissa.to_be_bytes()[1..]);
        FullTarget(bytes)
    }
}

/// Eight lowercase hex digits, no `0x` prefix: the `bits` of Bitcoin's RPC.
impl fmt::Display for CompactTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:08x}", self.0)
    }
}

#[cfg(feature = "serde")]
/// `0x` and the eight lowercase hex digits of `bits`.
impl Serialize for CompactTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("0x{self}"))
    }
}

/// Four bytes, little-endian, as in a Bitcoin header.
impl Encode for CompactTarget {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for CompactTarget {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::from_bits(reader.read_u32()?).map_err(|error| DecodeError::Invalid {
            type_name: "CompactTarget",
            reason: error.reason(),
        })
    }
}

#[cfg(test)]
#[path = "compact_target_test.rs"]
mod compact_target_test;
