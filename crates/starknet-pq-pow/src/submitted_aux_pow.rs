//! Reading a merge-mining proof in the bytes pool software sends it: Namecoin's
//! `CAuxPow` (`src/auxpow.h` in namecoin-core), the argument of `submitauxblock`.
//!
//! The bytes are, in order: the parent block's coinbase transaction, the parent block's hash,
//! the coinbase's Merkle branch and its index in the parent block, the chain's Merkle branch
//! and its index in the aux tree, and the parent block's 80-byte header. Lists are a
//! `CompactSize` count and then the items; the indexes are 4 bytes, little-endian.
//!
//! That is the layout an [`AuxPow`] is stored and relayed in, read here as loosely as the
//! reference nodes read it, where an AuxPoW's own decoding takes one encoding alone (see
//! [`crate::aux_pow`]). Two things a pool may send differently give the same AuxPoW. The parent
//! block's hash is not read: Namecoin itself writes zeros there, and an AuxPoW's encoding has
//! the hash of the header. The coinbase may come serialized with its witness (BIP 144); the
//! AuxPoW keeps it without, which is what its transaction ID hashes. A witness in which no
//! input has an item is refused, as Bitcoin's reader refuses it. The coinbase's index is
//! always 0, and a proof that says otherwise is refused here, as Dogecoin refuses it. The
//! chain's index is kept as written, for [`AuxPow::check`] to judge.
//!
//! A proof that is already the encoding of its AuxPoW reads as that AuxPoW, so the miner of the
//! devnets hands in [`AuxPow`]'s encoding as it is.
//!
//! Nothing is verified here beyond that the transaction is a coinbase: [`AuxPow::check`] does
//! that.

use core::fmt;

use starknet_pq_ledger_core::{BoundedVec, DecodeError, Reader};

use crate::aux_pow::{
    AuxPow, BITCOIN_HEADER_BYTES, CoinbaseError, CoinbaseTx, CompactSizeError,
    MAX_COINBASE_TX_BYTES, Sha256dHash, read_compact_size,
};

/// Most bytes of a proof. One whose parts fit an AuxPoW is under 19 KiB without the coinbase's
/// witness; the rest is room for a witness, which is not kept.
pub const MAX_SUBMITTED_AUX_POW_BYTES: usize = 32_768;

/// Why the bytes of a proof were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmittedAuxPowError {
    /// More than [`MAX_SUBMITTED_AUX_POW_BYTES`].
    TooLong,
    /// The bytes end before the proof does.
    Truncated,
    /// Bytes follow the proof.
    TrailingBytes,
    /// A length is not in its shortest encoding.
    NonCanonicalLength,
    /// The coinbase transaction has the marker of a witness serialization but not its flag.
    WitnessFlag,
    /// The coinbase transaction is serialized with a witness in which no input has an item.
    /// Bitcoin's and Namecoin's readers refuse that encoding, whose transaction is the one the
    /// serialization without a witness already holds.
    SuperfluousWitness,
    /// The coinbase transaction, without its witness, is longer than an AuxPoW holds.
    CoinbaseTooLong,
    /// The transaction, without its witness, reads as one and is no coinbase transaction an
    /// AuxPoW holds: it has not one input, it spends an output, or it is no longer than a
    /// Merkle node.
    NotACoinbase(CoinbaseError),
    /// The proof places the coinbase transaction elsewhere than first in the parent block.
    CoinbaseNotFirst,
    /// The coinbase's Merkle branch is longer than an AuxPoW holds.
    CoinbaseBranchTooLong,
    /// The chain's Merkle branch is longer than an AuxPoW holds.
    AuxBranchTooLong,
}

impl fmt::Display for SubmittedAuxPowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

impl std::error::Error for SubmittedAuxPowError {}

impl From<DecodeError> for SubmittedAuxPowError {
    /// The reads here take fixed numbers of bytes, so the only way one fails is by running out.
    fn from(_: DecodeError) -> Self {
        Self::Truncated
    }
}

impl From<CompactSizeError> for SubmittedAuxPowError {
    fn from(error: CompactSizeError) -> Self {
        match error {
            CompactSizeError::Truncated(_) => Self::Truncated,
            CompactSizeError::NonCanonical => Self::NonCanonicalLength,
        }
    }
}

/// The AuxPoW that `aux_pow_bytes` hold, when they are exactly one proof in Namecoin's
/// serialization, read loosely (see the module documentation). The parent block's hash is
/// read and dropped, whatever it is, and a coinbase's witness is dropped.
///
/// # Errors
///
/// A [`SubmittedAuxPowError`] when the bytes are not one proof, or when a part is not one an AuxPoW
/// holds.
pub fn read_submitted_aux_pow(aux_pow_bytes: &[u8]) -> Result<AuxPow, SubmittedAuxPowError> {
    if aux_pow_bytes.len() > MAX_SUBMITTED_AUX_POW_BYTES {
        return Err(SubmittedAuxPowError::TooLong);
    }
    let mut reader = Reader::new(aux_pow_bytes);

    let tx_without_witness = take_tx_without_witness(aux_pow_bytes, &mut reader)?;
    if tx_without_witness.len() > MAX_COINBASE_TX_BYTES {
        return Err(SubmittedAuxPowError::CoinbaseTooLong);
    }
    let _parent_block_hash: [u8; 32] = reader.take_array()?;
    let coinbase_branch = read_branch(&mut reader, SubmittedAuxPowError::CoinbaseBranchTooLong)?;
    if reader.read_u32()? != 0 {
        return Err(SubmittedAuxPowError::CoinbaseNotFirst);
    }
    let aux_branch = read_branch(&mut reader, SubmittedAuxPowError::AuxBranchTooLong)?;
    let chain_index = reader.read_u32()?;
    let bitcoin_header: [u8; BITCOIN_HEADER_BYTES] = reader.take_array()?;
    if reader.remaining_len() != 0 {
        return Err(SubmittedAuxPowError::TrailingBytes);
    }
    // Last, once the bytes are known to be one proof: whether its transaction is a coinbase.
    let coinbase_tx =
        CoinbaseTx::new(tx_without_witness).map_err(SubmittedAuxPowError::NotACoinbase)?;
    Ok(AuxPow {
        coinbase_tx,
        coinbase_branch,
        aux_branch,
        chain_index,
        bitcoin_header,
    })
}

/// Reads the Bitcoin transaction that `bytes` start with, with or without its witness, and
/// returns it serialized without: the version, the inputs and outputs, and the lock time.
/// `reader` is a reader over `bytes` that has read nothing yet.
///
/// Only the lengths are followed. Whether it is a coinbase is [`CoinbaseTx::new`]'s question.
fn take_tx_without_witness(
    bytes: &[u8],
    reader: &mut Reader<'_>,
) -> Result<Vec<u8>, SubmittedAuxPowError> {
    const VERSION_BYTES: usize = 4;
    const OUTPOINT_BYTES: usize = 32 + 4;
    // The reader started at the first of `bytes`, so what it has read is what is not left.
    let offset = |reader: &Reader<'_>| bytes.len() - reader.remaining_len();
    let version = reader.take(VERSION_BYTES)?;

    // BIP 144: a zero where the number of inputs would be, then a flag of 1. A transaction
    // has at least one input, so a zero there is never a count.
    let has_witness = bytes.get(VERSION_BYTES) == Some(&0);
    if has_witness {
        reader.take(1)?;
        if reader.read_u8()? != 1 {
            return Err(SubmittedAuxPowError::WitnessFlag);
        }
    }

    let inputs_start = offset(reader);
    let num_inputs = read_compact_size(reader)?;
    // Each pass takes bytes or fails, so the bytes left bound the passes whatever the count.
    for _ in 0..num_inputs {
        reader.take(OUTPOINT_BYTES)?;
        skip_bytes_with_length(reader)?;
        let _sequence = reader.take(4)?;
    }
    let num_outputs = read_compact_size(reader)?;
    for _ in 0..num_outputs {
        let _value = reader.take(8)?;
        skip_bytes_with_length(reader)?;
    }
    let inputs_and_outputs = &bytes[inputs_start..offset(reader)];

    if has_witness {
        let mut some_input_has_an_item = false;
        for _ in 0..num_inputs {
            let num_items = read_compact_size(reader)?;
            some_input_has_an_item |= num_items != 0;
            for _ in 0..num_items {
                skip_bytes_with_length(reader)?;
            }
        }
        if !some_input_has_an_item {
            return Err(SubmittedAuxPowError::SuperfluousWitness);
        }
    }
    let lock_time = reader.take(4)?;

    let mut tx = Vec::with_capacity(version.len() + inputs_and_outputs.len() + lock_time.len());
    tx.extend_from_slice(version);
    tx.extend_from_slice(inputs_and_outputs);
    tx.extend_from_slice(lock_time);
    Ok(tx)
}

/// Skips a `CompactSize` length and that many bytes: a script, or an item of a witness.
fn skip_bytes_with_length(reader: &mut Reader<'_>) -> Result<(), SubmittedAuxPowError> {
    let len = read_compact_size(reader)?;
    // A length that does not fit a `usize` is longer than any input.
    let len = usize::try_from(len).map_err(|_| SubmittedAuxPowError::Truncated)?;
    reader.take(len)?;
    Ok(())
}

/// Reads a Merkle branch: a `CompactSize` count, then that many hashes. A count over `MAX` is
/// refused with `too_long` before anything is allocated.
fn read_branch<const MAX: u16>(
    reader: &mut Reader<'_>,
    too_long: SubmittedAuxPowError,
) -> Result<BoundedVec<Sha256dHash, MAX>, SubmittedAuxPowError> {
    let num_hashes = read_compact_size(reader)?;
    let num_hashes = usize::try_from(num_hashes)
        .ok()
        .filter(|num_hashes| *num_hashes <= usize::from(MAX))
        .ok_or(too_long)?;
    let mut hashes = Vec::with_capacity(num_hashes);
    for _ in 0..num_hashes {
        hashes.push(Sha256dHash(reader.take_array()?));
    }
    Ok(BoundedVec::new(hashes)
        .expect("the count was checked against MAX before the hashes were read"))
}

#[cfg(test)]
#[path = "submitted_aux_pow_test.rs"]
mod submitted_aux_pow_test;
