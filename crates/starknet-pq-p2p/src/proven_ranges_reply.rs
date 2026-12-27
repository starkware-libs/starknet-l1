//! The reply to `GetProvenRanges` (design §8.5): the ranges of the proven chain from the
//! asker's end, up to the end of the replier's chain proof, and that proof; or,
//! where one reply does not hold them all, as many of them as it does, without the proof. The
//! asker derives what a range's proof covers from the blocks themselves ([`crate::proof_coverage`]).

use core::fmt;

use starknet_pq_ledger_core::{DIGEST_BYTES, Decode, DecodeError, Encode, Reader, encode_len};

use crate::hash::BlockHash;
use starknet_pq_authorization_proof::ProofBytes;

/// Most ranges in one reply. A range holds at least one entry, so the entries of an interval
/// allow as many ranges as entries; the ranges have a lower cap of their own. Provisional
/// (design §8.11).
pub const MAX_PROVEN_RANGES_PER_REPLY: usize = 8_192;

/// Why ranges are not those of one reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListingError {
    /// No range: a reply that lists ranges lists at least one.
    NoRanges,
    /// More ranges than [`MAX_PROVEN_RANGES_PER_REPLY`].
    TooManyRanges { num_ranges: usize },
}

impl fmt::Display for ListingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRanges => write!(formatter, "a listing holds at least one range"),
            Self::TooManyRanges { num_ranges } => write!(
                formatter,
                "{num_ranges} ranges, over the {MAX_PROVEN_RANGES_PER_REPLY} of a reply"
            ),
        }
    }
}

impl std::error::Error for ListingError {}

/// The ranges one reply lists, in chain order, each by its last block: at least one, and at most
/// [`MAX_PROVEN_RANGES_PER_REPLY`]. A range starts after the one listed before it, and the
/// first after the block the request named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedRanges(Vec<BlockHash>);

impl ListedRanges {
    /// The ranges of one reply that end at `range_ends`, in chain order.
    ///
    /// # Errors
    ///
    /// [`ListingError`] for no range, or more ranges than a reply holds.
    pub fn new(range_ends: Vec<BlockHash>) -> Result<Self, ListingError> {
        if range_ends.is_empty() {
            return Err(ListingError::NoRanges);
        }
        if range_ends.len() > MAX_PROVEN_RANGES_PER_REPLY {
            return Err(ListingError::TooManyRanges {
                num_ranges: range_ends.len(),
            });
        }
        Ok(Self(range_ends))
    }

    /// The last block of each range, in chain order; never empty.
    pub fn as_slice(&self) -> &[BlockHash] {
        &self.0
    }
}

/// The ranges a reply lists, with the chain proof that ends at the last of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeListing {
    ranges: ListedRanges,
    format: u8,
    proof: ProofBytes,
}

impl RangeListing {
    /// A listing of the ranges that end at `range_ends`, in chain order, with the chain proof
    /// `proof` of format `format` that ends at the last of them.
    ///
    /// # Errors
    ///
    /// [`ListingError`] for no range, or more ranges than a reply holds.
    pub fn new(
        range_ends: Vec<BlockHash>,
        format: u8,
        proof: ProofBytes,
    ) -> Result<Self, ListingError> {
        Ok(Self {
            ranges: ListedRanges::new(range_ends)?,
            format,
            proof,
        })
    }

    /// The last block of each range, in chain order; never empty.
    pub fn range_ends(&self) -> &[BlockHash] {
        self.ranges.as_slice()
    }

    /// The format tag of the proof (design §8.1).
    pub const fn format(&self) -> u8 {
        self.format
    }

    /// The chain proof that ends at the last range.
    pub const fn proof(&self) -> &ProofBytes {
        &self.proof
    }
}

/// The reply to `GetProvenRanges(after)`.
///
/// Encoded as a `u32` count of ranges, and for a count above zero: each range as its last
/// block's hash, then one byte, 1 for ranges with their proof and 0 for ranges without it, and
/// with a proof its format byte and its bytes with their length. Decoding enforces
/// [`MAX_PROVEN_RANGES_PER_REPLY`], and what [`ProofBytes`] asks: at least one byte, at most
/// its cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvenRangesReply {
    /// The replier lists nothing after the block asked from: it holds no range that starts
    /// there on its current chain, or no proof that ends past it.
    Nothing,
    /// The ranges from the block asked from to the end of the replier's chain proof, and that
    /// proof.
    Ranges(RangeListing),
    /// The first ranges from the block asked from, as many as one reply holds, where the
    /// replier's chain proof ends past them. The proof is the one a `RangeDigests` reply
    /// carries, with the digest of every range up to its end.
    WithoutProof(ListedRanges),
}

impl ProvenRangesReply {
    /// The byte after the ranges of a reply that carries no proof.
    const NO_PROOF_MARK: u8 = 0;
    /// The byte after the ranges of a reply whose proof follows.
    const PROOF_MARK: u8 = 1;
}

impl Encode for ProvenRangesReply {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let (ranges, proof) = match self {
            Self::Nothing => {
                encode_len(0, out);
                return;
            }
            Self::Ranges(listing) => (&listing.ranges, Some((listing.format, &listing.proof))),
            Self::WithoutProof(ranges) => (ranges, None),
        };
        encode_len(ranges.0.len(), out);
        for range_end in &ranges.0 {
            range_end.encode_to(out);
        }
        match proof {
            None => out.push(Self::NO_PROOF_MARK),
            Some((format, proof)) => {
                out.push(Self::PROOF_MARK);
                out.push(format);
                proof.encode_to(out);
            }
        }
    }
}

impl Decode for ProvenRangesReply {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let num_ranges = reader.read_len("ProvenRanges.ranges", MAX_PROVEN_RANGES_PER_REPLY)?;
        if num_ranges == 0 {
            return Ok(Self::Nothing);
        }
        // No allocation is larger than the bytes left can fill: a count is a peer's claim
        // until the items it counts are read.
        let mut range_ends =
            Vec::with_capacity(num_ranges.min(reader.remaining_len() / DIGEST_BYTES));
        for _ in 0..num_ranges {
            range_ends.push(BlockHash::decode_from(reader)?);
        }
        let ranges = ListedRanges(range_ends);
        match reader.read_u8()? {
            Self::NO_PROOF_MARK => Ok(Self::WithoutProof(ranges)),
            Self::PROOF_MARK => Ok(Self::Ranges(RangeListing {
                ranges,
                format: reader.read_u8()?,
                proof: ProofBytes::decode_named(reader, "ProvenRanges.proof")?,
            })),
            tag => Err(DecodeError::UnknownTag {
                type_name: "ProvenRanges.proof",
                tag,
            }),
        }
    }
}

#[cfg(test)]
#[path = "proven_ranges_reply_test.rs"]
mod proven_ranges_reply_test;
