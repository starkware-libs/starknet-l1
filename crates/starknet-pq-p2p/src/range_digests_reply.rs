//! The reply to `GetRangeDigests` (design §8.5): the digest of each range of the proven chain
//! from the asker's end to the end of the replier's chain proof, and that proof. With it a node
//! verifies a proof that ends further than one reply of ranges reaches, before it takes any of
//! them.

use core::fmt;

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader, encode_len};

use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};

/// Most digests in one reply, one per range: 32 MiB of them. A node asks for the ranges
/// under a proof only once it holds every digest up to the proof, so this is also the most
/// ranges that may lie between the end of a node's proven chain and the end of a peer's
/// chain proof for the node to extend that chain from the peer. Provisional (design §8.11).
pub const MAX_RANGE_DIGESTS_PER_REPLY: usize = 1 << 20;

/// Why digests and a proof do not make a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigestListingError {
    /// No digest: a proof covers at least one range.
    NoDigests,
    /// More digests than [`MAX_RANGE_DIGESTS_PER_REPLY`].
    TooManyDigests { num_digests: usize },
}

impl fmt::Display for DigestListingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDigests => write!(formatter, "a listing holds at least one digest"),
            Self::TooManyDigests { num_digests } => write!(
                formatter,
                "{num_digests} digests, over the {MAX_RANGE_DIGESTS_PER_REPLY} of a reply"
            ),
        }
    }
}

impl std::error::Error for DigestListingError {}

/// The digests a reply lists, one per range in chain order, with the chain proof that ends at
/// the last of those ranges: at least one digest, within the cap of a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestListing {
    digests: Vec<ProofOutput>,
    format: u8,
    proof: ProofBytes,
}

impl DigestListing {
    /// A listing of `digests`, of consecutive ranges in chain order, with the chain proof
    /// `proof` of format `format` that ends at the last of those ranges.
    ///
    /// # Errors
    ///
    /// [`DigestListingError`] for no digest, or more than a reply holds.
    pub fn new(
        digests: Vec<ProofOutput>,
        format: u8,
        proof: ProofBytes,
    ) -> Result<Self, DigestListingError> {
        if digests.is_empty() {
            return Err(DigestListingError::NoDigests);
        }
        if digests.len() > MAX_RANGE_DIGESTS_PER_REPLY {
            return Err(DigestListingError::TooManyDigests {
                num_digests: digests.len(),
            });
        }
        Ok(Self {
            digests,
            format,
            proof,
        })
    }

    /// The digests, in chain order; never empty.
    pub fn digests(&self) -> &[ProofOutput] {
        &self.digests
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

/// The reply to `GetRangeDigests(after)`.
///
/// Encoded as a `u32` count of digests, and for a count above zero: each digest's 32 bytes,
/// then the proof's format byte and its bytes with their length. Decoding enforces
/// [`MAX_RANGE_DIGESTS_PER_REPLY`] and what [`ProofBytes`] asks: at least one byte, at most its
/// cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeDigestsReply {
    /// The replier lists nothing after the block asked from: it holds no range that starts
    /// there on its current chain, no proof that ends past it, or more ranges up to that proof
    /// than one reply holds digests.
    Nothing,
    /// The digest of each range from the block asked from to the end of the replier's
    /// chain proof, and that proof.
    Digests(DigestListing),
}

impl Encode for RangeDigestsReply {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self::Digests(listing) = self else {
            encode_len(0, out);
            return;
        };
        encode_len(listing.digests.len(), out);
        for digest in &listing.digests {
            digest.encode_to(out);
        }
        out.push(listing.format);
        listing.proof.encode_to(out);
    }
}

impl Decode for RangeDigestsReply {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let num_digests = reader.read_len("RangeDigests.digests", MAX_RANGE_DIGESTS_PER_REPLY)?;
        if num_digests == 0 {
            return Ok(Self::Nothing);
        }
        // No allocation is larger than the bytes left can fill: a count is a peer's claim
        // until the digests it counts are read.
        let mut digests = Vec::with_capacity(num_digests.min(reader.remaining_len() / 32));
        for _ in 0..num_digests {
            digests.push(ProofOutput::decode_from(reader)?);
        }
        let format = reader.read_u8()?;
        let proof = ProofBytes::decode_named(reader, "RangeDigests.proof")?;
        Ok(Self::Digests(DigestListing {
            digests,
            format,
            proof,
        }))
    }
}

#[cfg(test)]
#[path = "range_digests_reply_test.rs"]
mod range_digests_reply_test;
