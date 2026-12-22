//! The AuxPoW of a merge-mined block: the proof that a Bitcoin-format block header carrying enough
//! SHA-256d work commits to one Starknet L1 block.
//!
//! The format is Bitcoin merged mining as Namecoin defined it (AuxPoW, `CAuxPow::check` in
//! namecoin-core's `src/auxpow.cpp`), so that existing pool software can produce an AuxPoW: the
//! parent block's coinbase transaction carries, in its input script, the root of a Merkle tree
//! of the blocks the miner works on, and each chain's leaf sits in a slot fixed by the chain's
//! ID. The leaf is the block hash, as in Namecoin, and so are the byte orders and the slot
//! formula. Three things are stricter here: the magic bytes are required, the coinbase
//! transaction is parsed in full, and it must be longer than a Merkle node.
//!
//! Nothing about the Bitcoin block is checked beyond that: not its previous block, its
//! timestamp, its own target or its other transactions. The header is a container for work.
//!
//! # Encoding
//!
//! An AuxPoW is stored and relayed in the layout of Namecoin's `CAuxPow` (`src/auxpow.h` in
//! namecoin-core), which Dogecoin shares and tools for merge-mined chains read. In order:
//!
//! | Bytes | Field |
//! |---|---|
//! | variable | the parent block's coinbase transaction, serialized without its witness |
//! | 32 | the parent block's hash: the SHA-256d of the header below, in the order SHA-256 outputs it |
//! | `CompactSize`, then 32 each | the coinbase's Merkle branch |
//! | 4 | the coinbase's index in the parent block, little-endian: always 0 |
//! | `CompactSize`, then 32 each | the chain's Merkle branch in the aux tree |
//! | 4 | the chain's index in the aux tree, little-endian |
//! | 80 | the parent block's header |
//!
//! The reference nodes read that layout loosely: they check nothing of the parent block's
//! hash (Namecoin writes zeros there), and they take the coinbase with or without its witness.
//! Here an AuxPoW has one encoding, and [`Decode`] refuses every other: a parent block hash
//! that is not the header's, a coinbase with a witness, a coinbase index other than 0, a
//! length that is not in its shortest form. A block's hash does not cover its AuxPoW, so two
//! nodes could otherwise hold different bytes for one block. The loose reading is for the
//! bytes a pool hands in, and it gives an AuxPoW: [`crate::submitted_aux_pow::read_submitted_aux_pow`].

use core::fmt;
use core::ops::Range;

use sha2::{Digest as _, Sha256};
use starknet_pq_ledger_core::{BoundedBytes, BoundedVec, Decode, DecodeError, Encode, Reader};

use crate::compact_target::CompactTarget;
use starknet_pq_ledger_core::{BlockHash, Digest};

/// The bytes that announce the aux Merkle root in a coinbase input script (Namecoin's
/// `pchMergedMiningHeader`).
pub const MERGED_MINING_MAGIC: [u8; 4] = [0xfa, 0xbe, 0x6d, 0x6d];

/// Size of a Bitcoin block header, in bytes.
pub const BITCOIN_HEADER_BYTES: usize = 80;

/// Most bytes of an AuxPoW's coinbase transaction. A coinbase that pays many outputs can be a few
/// kilobytes; a miner whose coinbase is larger cannot mine a block.
pub const MAX_COINBASE_TX_BYTES: usize = 16_384;

/// Most hashes on the path from the coinbase transaction to the Bitcoin header's Merkle root.
/// A Bitcoin block holds fewer than 2^15 transactions.
pub const MAX_COINBASE_BRANCH_LEN: usize = CoinbaseBranch::MAX_LEN;
/// Merkle path from the coinbase to the Bitcoin root.
pub type CoinbaseBranch = BoundedVec<Sha256dHash, 32>;

/// Most hashes on the path from a chain's leaf to the aux Merkle root (Namecoin's limit).
pub const MAX_AUX_BRANCH_LEN: usize = AuxBranch::MAX_LEN;
/// Merkle path from a chain leaf to the auxiliary root.
pub type AuxBranch = BoundedVec<Sha256dHash, 30>;

/// Offset of the Merkle root in a Bitcoin block header: after the version and the previous
/// block hash.
pub(crate) const MERKLE_ROOT_OFFSET: usize = 4 + 32;

/// A Merkle node is two hashes. A transaction of this size could be passed off as one.
const MERKLE_NODE_BYTES: usize = 64;

/// A SHA-256d hash in the byte order SHA-256 outputs it, which is the order Bitcoin hashes and
/// stores it in. Block explorers print the reverse.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Sha256dHash(pub [u8; 32]);

impl Sha256dHash {
    /// `SHA-256(SHA-256(bytes))`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(Sha256::digest(bytes)).into())
    }

    /// The hash of a Merkle node whose children are `left` and `right`.
    fn of_node(left: &Self, right: &Self) -> Self {
        let mut node = [0u8; MERKLE_NODE_BYTES];
        node[..32].copy_from_slice(&left.0);
        node[32..].copy_from_slice(&right.0);
        Self::of(&node)
    }

    /// The bytes in the reverse order: the hash as a big-endian number, as Bitcoin compares it
    /// against a target and as the coinbase carries the aux root.
    fn reversed(&self) -> [u8; 32] {
        let mut bytes = self.0;
        bytes.reverse();
        bytes
    }
}

impl fmt::Debug for Sha256dHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sha256dHash({})", Digest(self.0))
    }
}

impl Encode for Sha256dHash {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

impl Decode for Sha256dHash {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.take_array().map(Self)
    }
}

/// The ID that fixes a chain's slot in a miner's aux Merkle tree. Each merge-mined chain has
/// its own, so that one coinbase can commit to a block of each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChainId(pub u32);

/// Why a coinbase transaction was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoinbaseError {
    /// Longer than [`MAX_COINBASE_TX_BYTES`].
    TooLong,
    /// No longer than a Merkle node, so it could be an inner node of the transaction tree.
    NotLongerThanAMerkleNode,
    /// The bytes end before the transaction does.
    Truncated,
    /// Bytes follow the transaction.
    TrailingBytes,
    /// A length is not in its shortest encoding.
    NonCanonicalLength,
    /// The transaction is serialized with its witness (BIP 144): a zero where the number of
    /// inputs would be, then a flag of 1.
    SerializedWithWitness,
    /// Not exactly one input.
    NotOneInput,
    /// The input spends an output, so the transaction is not a coinbase.
    PreviousOutputNotNull,
}

impl CoinbaseError {
    /// The refusal in words, for a [`DecodeError::Invalid`].
    const fn reason(self) -> &'static str {
        match self {
            Self::TooLong => "the coinbase transaction is over its cap",
            Self::NotLongerThanAMerkleNode => {
                "the coinbase transaction is no longer than a Merkle node"
            }
            Self::Truncated => "the bytes end before the coinbase transaction does",
            Self::TrailingBytes => "bytes follow the coinbase transaction",
            Self::NonCanonicalLength => {
                "a length in the coinbase transaction is not in its shortest encoding"
            }
            Self::SerializedWithWitness => "the coinbase transaction is serialized with a witness",
            Self::NotOneInput => "the coinbase transaction has not exactly one input",
            Self::PreviousOutputNotNull => "the coinbase transaction spends an output",
        }
    }
}

impl fmt::Display for CoinbaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for CoinbaseError {}

/// Why one of Bitcoin's variable-length integers was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CompactSizeError {
    /// The bytes end before the integer does.
    Truncated(DecodeError),
    /// The encoding is longer than the value needs.
    NonCanonical,
}

/// Why an AuxPoW was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxPowError {
    /// The Bitcoin header's hash is above the target.
    WorkNotMet,
    /// The coinbase transaction does not hash up its branch, at index 0, to the Bitcoin
    /// header's Merkle root.
    CoinbaseNotInHeader,
    /// The coinbase input script has no merged-mining magic.
    NoMagic,
    /// The coinbase input script has the magic more than once, so it could commit twice.
    RepeatedMagic,
    /// The coinbase input script ends before the aux root, tree size and slot nonce do.
    CommitmentTruncated,
    /// The tree size in the coinbase is not two to the power of the aux branch's length.
    TreeSizeMismatch,
    /// The block hash does not hash up the aux branch, at this chain's slot, to the aux root in
    /// the coinbase: the AuxPoW is for another block or another chain.
    WrongAuxRoot,
    /// The AuxPoW names another slot of the aux tree for this chain than the one its coinbase
    /// and the chain ID fix (Namecoin's "Aux POW wrong index").
    WrongChainIndex,
    /// The transaction of a proof as it was handed in is no coinbase transaction an AuxPoW
    /// holds. An [`AuxPow`] holds one, so no check of an AuxPoW answers this: the node does, for
    /// the bytes of [`crate::submitted_aux_pow::read_submitted_aux_pow`].
    NotACoinbase(CoinbaseError),
}

impl fmt::Display for AuxPowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

impl std::error::Error for AuxPowError {}

/// A Bitcoin coinbase transaction, serialized without its witness: the bytes its transaction
/// ID hashes. It is exactly one transaction with a single input that spends nothing, longer
/// than a Merkle node and at most [`MAX_COINBASE_TX_BYTES`]; only [`Self::new`] and the
/// decoding of an [`AuxPow`] build one, and both check that.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CoinbaseTx {
    bytes: BoundedBytes<MAX_COINBASE_TX_BYTES>,
    /// Where the input script is in `bytes`.
    input_script: Range<usize>,
}

impl CoinbaseTx {
    /// The coinbase transaction that `bytes` are.
    ///
    /// # Errors
    ///
    /// A [`CoinbaseError`] when `bytes` are not exactly one coinbase transaction as the type
    /// describes it.
    pub fn new(bytes: Vec<u8>) -> Result<Self, CoinbaseError> {
        let layout = CoinbaseLayout::of_prefix(&bytes)?;
        if layout.num_bytes != bytes.len() {
            return Err(CoinbaseError::TrailingBytes);
        }
        Ok(Self {
            bytes: BoundedBytes::new(bytes).expect("the layout is of at most the cap"),
            input_script: layout.input_script,
        })
    }

    /// Reads the coinbase transaction that the unread bytes of `reader` start with.
    fn read_from(reader: &mut Reader<'_>) -> Result<Self, CoinbaseError> {
        let layout = CoinbaseLayout::of_prefix(reader.peek_remaining())?;
        let bytes = reader
            .take(layout.num_bytes)
            .expect("the layout is of bytes the reader holds");
        Ok(Self {
            bytes: BoundedBytes::new(bytes.to_vec()).expect("the layout is of at most the cap"),
            input_script: layout.input_script,
        })
    }

    /// The transaction's bytes.
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// The number of bytes of the transaction.
    #[expect(
        clippy::len_without_is_empty,
        reason = "a coinbase transaction is never empty"
    )]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// The script of the transaction's one input, where a miner commits to the aux tree.
    pub fn input_script(&self) -> &[u8] {
        &self.bytes.as_slice()[self.input_script.clone()]
    }

    /// The transaction's ID: the leaf of the parent block's transaction tree.
    pub fn txid(&self) -> Sha256dHash {
        Sha256dHash::of(self.bytes.as_slice())
    }
}

/// Where a coinbase transaction that some bytes start with ends, and where its input script is.
struct CoinbaseLayout {
    /// The length of the transaction, at most [`MAX_COINBASE_TX_BYTES`].
    num_bytes: usize,
    /// The input script, as a range of the transaction's bytes.
    input_script: Range<usize>,
}

impl CoinbaseLayout {
    /// The layout of the coinbase transaction that `bytes` start with: one transaction in
    /// Bitcoin's serialization without witness, with a single input that spends nothing,
    /// longer than a Merkle node and at most [`MAX_COINBASE_TX_BYTES`]. Bytes may follow it.
    fn of_prefix(bytes: &[u8]) -> Result<Self, CoinbaseError> {
        const NULL_OUTPUT_INDEX: u32 = u32::MAX;
        const WITNESS_FLAG: u8 = 1;
        // A transaction ends within the cap or is refused, so no more than the cap is read.
        let window = &bytes[..bytes.len().min(MAX_COINBASE_TX_BYTES)];
        // Where the window is all of `bytes` the transaction is cut short; where it is not,
        // the transaction runs past the cap.
        let ended = || {
            if window.len() == bytes.len() {
                CoinbaseError::Truncated
            } else {
                CoinbaseError::TooLong
            }
        };
        let compact_size = |reader: &mut Reader<'_>| {
            read_compact_size(reader).map_err(|error| match error {
                CompactSizeError::Truncated(_) => ended(),
                CompactSizeError::NonCanonical => CoinbaseError::NonCanonicalLength,
            })
        };
        let script = |reader: &mut Reader<'_>| -> Result<Range<usize>, CoinbaseError> {
            let len = compact_size(reader)?;
            // A length that does not fit a `usize` is longer than any input.
            let len = usize::try_from(len).map_err(|_| ended())?;
            let start = window.len() - reader.remaining_len();
            reader.take(len).map_err(|_| ended())?;
            Ok(start..start + len)
        };
        let mut reader = Reader::new(window);

        let _version = reader.read_u32().map_err(|_| ended())?;
        match compact_size(&mut reader)? {
            1 => {}
            // BIP 144: a transaction has an input, so a zero there is the marker of a
            // serialization with witness when the flag follows it.
            0 if reader.peek_remaining().first() == Some(&WITNESS_FLAG) => {
                return Err(CoinbaseError::SerializedWithWitness);
            }
            _ => return Err(CoinbaseError::NotOneInput),
        }
        let previous_tx: [u8; 32] = reader.take_array().map_err(|_| ended())?;
        let previous_output_index = reader.read_u32().map_err(|_| ended())?;
        if previous_tx != [0u8; 32] || previous_output_index != NULL_OUTPUT_INDEX {
            return Err(CoinbaseError::PreviousOutputNotNull);
        }
        let input_script = script(&mut reader)?;
        let _sequence = reader.read_u32().map_err(|_| ended())?;

        let num_outputs = compact_size(&mut reader)?;
        // Each pass takes bytes or fails, so the window bounds the passes whatever the count.
        for _ in 0..num_outputs {
            let _value = reader.read_u64().map_err(|_| ended())?;
            script(&mut reader)?;
        }
        let _lock_time = reader.read_u32().map_err(|_| ended())?;

        let num_bytes = window.len() - reader.remaining_len();
        if num_bytes <= MERKLE_NODE_BYTES {
            return Err(CoinbaseError::NotLongerThanAMerkleNode);
        }
        Ok(Self {
            num_bytes,
            input_script,
        })
    }
}

/// The proof of work of one block (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AuxPow {
    /// The Bitcoin block's coinbase transaction.
    pub coinbase_tx: CoinbaseTx,
    /// The sibling hashes from the coinbase transaction, the first leaf, up to the Bitcoin
    /// header's Merkle root.
    pub coinbase_branch: CoinbaseBranch,
    /// The sibling hashes from this chain's slot up to the aux Merkle root. Empty when the
    /// miner commits to this chain alone.
    pub aux_branch: AuxBranch,
    /// The slot the AuxPoW names for this chain in the aux tree. [`Self::check`] refuses one
    /// that is not the chain's, so an AuxPoW that passes names [`expected_slot`].
    pub chain_index: u32,
    /// The Bitcoin-format block header the work was done on.
    pub bitcoin_header: [u8; BITCOIN_HEADER_BYTES],
}

impl AuxPow {
    /// Largest encoded size, in bytes: the coinbase transaction at its cap, the parent block's
    /// hash, each branch at its cap behind its one-byte count and before its 4-byte index, and
    /// the header.
    pub const MAX_ENCODED_BYTES: usize = MAX_COINBASE_TX_BYTES
        + 32
        + 1
        + MAX_COINBASE_BRANCH_LEN * 32
        + 4
        + 1
        + MAX_AUX_BRANCH_LEN * 32
        + 4
        + BITCOIN_HEADER_BYTES;

    /// The hash of the Bitcoin header in the order SHA-256 outputs it: the parent block's
    /// hash of the encoding.
    pub fn parent_block_hash(&self) -> Sha256dHash {
        Sha256dHash::of(&self.bitcoin_header)
    }

    /// The hash of the Bitcoin header as a big-endian number, the way Bitcoin compares it
    /// against a target: what [`crate::compact_target::FullTarget::is_met_by`] is given.
    pub fn pow_digest(&self) -> Digest {
        Self::pow_digest_of(&self.bitcoin_header)
    }

    /// [`Self::pow_digest`] of an AuxPoW whose Bitcoin header is `bitcoin_header`.
    pub fn pow_digest_of(bitcoin_header: &[u8; BITCOIN_HEADER_BYTES]) -> Digest {
        Digest(Sha256dHash::of(bitcoin_header).reversed())
    }

    /// Checks that this AuxPoW is `target`'s worth of work on the block `block_hash`, for the
    /// chain `chain_id`: the Bitcoin header meets the target and commits, through its coinbase
    /// transaction, to `block_hash` in the slot of `chain_id`, and to nothing else in that
    /// slot, which is the slot the AuxPoW names.
    ///
    /// # Errors
    ///
    /// The first check that fails, in the order work, inclusion, commitment, chain index.
    pub fn check(
        &self,
        block_hash: &BlockHash,
        chain_id: ChainId,
        target: CompactTarget,
    ) -> Result<(), AuxPowError> {
        if !target.full().is_met_by(&self.pow_digest()) {
            return Err(AuxPowError::WorkNotMet);
        }
        self.check_commitment(block_hash, chain_id)
    }

    /// The part of [`Self::check`] that reads no target: the Bitcoin header commits, through
    /// its coinbase transaction, to `block_hash` in the slot of `chain_id`, and to nothing
    /// else in that slot, and [`Self::chain_index`] is that slot: the last check of Namecoin's
    /// and Dogecoin's `CAuxPow::check`, which refuse a proof that names another. It says
    /// nothing of the work.
    ///
    /// # Errors
    ///
    /// The first check that fails, in the order inclusion, commitment, chain index.
    pub fn check_commitment(
        &self,
        block_hash: &BlockHash,
        chain_id: ChainId,
    ) -> Result<(), AuxPowError> {
        let merkle_root =
            merkle_root_from_branch(&self.coinbase_tx.txid(), self.coinbase_branch.as_slice(), 0);
        let header_merkle_root = &self.bitcoin_header[MERKLE_ROOT_OFFSET..MERKLE_ROOT_OFFSET + 32];
        if merkle_root.0 != header_merkle_root {
            return Err(AuxPowError::CoinbaseNotInHeader);
        }

        let AuxCommitment {
            aux_root_reversed,
            tree_size,
            slot_nonce,
        } = aux_commitment(self.coinbase_tx.input_script())?;

        // At most MAX_AUX_BRANCH_LEN = 30, so the shift does not overflow.
        let tree_height = self.aux_branch.len();
        if tree_size != 1u32 << tree_height {
            return Err(AuxPowError::TreeSizeMismatch);
        }
        let slot = expected_slot(slot_nonce, chain_id, tree_height);
        let leaf = Sha256dHash(*block_hash.as_bytes());
        let aux_root = merkle_root_from_branch(&leaf, self.aux_branch.as_slice(), slot);
        if aux_root.reversed() != aux_root_reversed {
            return Err(AuxPowError::WrongAuxRoot);
        }
        if self.chain_index != slot {
            return Err(AuxPowError::WrongChainIndex);
        }
        Ok(())
    }
}

impl Encode for AuxPow {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.coinbase_tx.as_slice());
        out.extend_from_slice(&self.parent_block_hash().0);
        encode_branch(self.coinbase_branch.as_slice(), out);
        out.extend_from_slice(&COINBASE_INDEX.to_le_bytes());
        encode_branch(self.aux_branch.as_slice(), out);
        out.extend_from_slice(&self.chain_index.to_le_bytes());
        out.extend_from_slice(&self.bitcoin_header);
    }
}

impl Decode for AuxPow {
    /// Reads the one encoding of an AuxPoW (see the module documentation) and refuses every
    /// other reading of the layout, each with its own error.
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let coinbase_tx =
            CoinbaseTx::read_from(reader).map_err(|error| invalid_aux_pow(error.reason()))?;
        let parent_block_hash = Sha256dHash::decode_from(reader)?;
        let coinbase_branch = decode_branch(reader, "AuxPow.coinbase_branch")?;
        if reader.read_u32()? != COINBASE_INDEX {
            return Err(invalid_aux_pow(COINBASE_NOT_FIRST));
        }
        let aux_branch = decode_branch(reader, "AuxPow.aux_branch")?;
        let chain_index = reader.read_u32()?;
        let aux_pow = Self {
            coinbase_tx,
            coinbase_branch,
            aux_branch,
            chain_index,
            bitcoin_header: reader.take_array()?,
        };
        if parent_block_hash != aux_pow.parent_block_hash() {
            return Err(invalid_aux_pow(WRONG_PARENT_BLOCK_HASH));
        }
        Ok(aux_pow)
    }
}

/// The index of the coinbase transaction in the parent block: it is the first.
const COINBASE_INDEX: u32 = 0;

/// Why [`Decode`] refuses an AuxPoW whose coinbase index is not 0.
pub(crate) const COINBASE_NOT_FIRST: &str = "the coinbase index is not 0";
/// Why [`Decode`] refuses an AuxPoW whose parent block hash field is not its header's hash.
pub(crate) const WRONG_PARENT_BLOCK_HASH: &str =
    "the parent block hash is not the hash of the parent header";
/// Why [`Decode`] refuses an AuxPoW with a count that is not in its shortest encoding.
pub(crate) const NON_CANONICAL_COUNT: &str = "a count is not in its shortest encoding";

/// The error of an AuxPoW's bytes that are not its one encoding, for `reason`.
fn invalid_aux_pow(reason: &'static str) -> DecodeError {
    DecodeError::Invalid {
        type_name: "AuxPow",
        reason,
    }
}

/// Writes a Merkle branch: a `CompactSize` count, then the hashes.
fn encode_branch(branch: &[Sha256dHash], out: &mut Vec<u8>) {
    write_compact_size(
        out,
        u64::try_from(branch.len()).expect("a length fits 64 bits"),
    );
    for hash in branch {
        hash.encode_to(out);
    }
}

/// Reads a Merkle branch of at most `MAX` hashes: a `CompactSize` count in its shortest
/// encoding, then that many hashes. A count over `MAX` is refused before anything is allocated.
fn decode_branch<const MAX: u16>(
    reader: &mut Reader<'_>,
    type_name: &'static str,
) -> Result<BoundedVec<Sha256dHash, MAX>, DecodeError> {
    let num_hashes = read_compact_size(reader).map_err(|error| match error {
        CompactSizeError::Truncated(error) => error,
        CompactSizeError::NonCanonical => invalid_aux_pow(NON_CANONICAL_COUNT),
    })?;
    let within_cap = usize::try_from(num_hashes)
        .ok()
        .filter(|num_hashes| *num_hashes <= usize::from(MAX));
    let Some(num_hashes) = within_cap else {
        return Err(DecodeError::LengthOverCap {
            type_name,
            len: num_hashes,
            cap: usize::from(MAX),
        });
    };
    let mut hashes = Vec::with_capacity(num_hashes);
    for _ in 0..num_hashes {
        hashes.push(Sha256dHash::decode_from(reader)?);
    }
    Ok(BoundedVec::new(hashes).expect("the count was checked against MAX"))
}

/// What a coinbase input script says after the merged-mining magic.
pub(crate) struct AuxCommitment {
    /// The root of the aux Merkle tree, in reversed byte order.
    pub(crate) aux_root_reversed: [u8; 32],
    /// The number of slots of the aux Merkle tree.
    pub(crate) tree_size: u32,
    /// The miner's choice that, with a chain ID, fixes that chain's slot.
    pub(crate) slot_nonce: u32,
}

/// The commitment in the coinbase input script `input_script`: what follows its one
/// merged-mining magic.
///
/// # Errors
///
/// [`AuxPowError::NoMagic`], [`AuxPowError::RepeatedMagic`] or [`AuxPowError::CommitmentTruncated`].
pub(crate) fn aux_commitment(input_script: &[u8]) -> Result<AuxCommitment, AuxPowError> {
    let magic_offset = find_magic(input_script).ok_or(AuxPowError::NoMagic)?;
    if find_magic(&input_script[magic_offset + 1..]).is_some() {
        return Err(AuxPowError::RepeatedMagic);
    }
    // After the magic: the aux root, the tree size, the slot nonce.
    let mut commitment = Reader::new(&input_script[magic_offset + MERGED_MINING_MAGIC.len()..]);
    let truncated = |_: DecodeError| AuxPowError::CommitmentTruncated;
    Ok(AuxCommitment {
        aux_root_reversed: commitment.take_array().map_err(truncated)?,
        tree_size: commitment.read_u32().map_err(truncated)?,
        slot_nonce: commitment.read_u32().map_err(truncated)?,
    })
}

/// The slot of the chain `chain_id` in an aux Merkle tree of height `tree_height` whose miner
/// chose `slot_nonce`: Namecoin's `CAuxPow::getExpectedIndex`. Fixing the slot keeps a miner
/// from committing to two blocks of one chain in one tree.
///
/// `tree_height` is at most [`MAX_AUX_BRANCH_LEN`].
pub fn expected_slot(slot_nonce: u32, chain_id: ChainId, tree_height: usize) -> u32 {
    const MULTIPLIER: u32 = 1_103_515_245;
    const INCREMENT: u32 = 12_345;
    let mut slot = slot_nonce;
    slot = slot.wrapping_mul(MULTIPLIER).wrapping_add(INCREMENT);
    slot = slot.wrapping_add(chain_id.0);
    slot = slot.wrapping_mul(MULTIPLIER).wrapping_add(INCREMENT);
    slot % (1u32 << tree_height)
}

/// The root of the Merkle tree in which `leaf` is leaf number `leaf_index` and `branch` holds
/// its sibling hashes from the leaves up: Namecoin's `CAuxPow::CheckMerkleBranch`.
pub fn merkle_root_from_branch(
    leaf: &Sha256dHash,
    branch: &[Sha256dHash],
    leaf_index: u32,
) -> Sha256dHash {
    let mut node = *leaf;
    let mut node_index = leaf_index;
    for sibling in branch {
        node = if node_index & 1 == 1 {
            Sha256dHash::of_node(sibling, &node)
        } else {
            Sha256dHash::of_node(&node, sibling)
        };
        node_index >>= 1;
    }
    node
}

/// Reads one of Bitcoin's variable-length integers (`CompactSize`), refusing an encoding longer
/// than the value needs, as Bitcoin does.
pub(crate) fn read_compact_size(reader: &mut Reader<'_>) -> Result<u64, CompactSizeError> {
    let truncated = CompactSizeError::Truncated;
    let (value, least_for_width) = match reader.read_u8().map_err(truncated)? {
        0xfd => (u64::from(reader.read_u16().map_err(truncated)?), 0xfd),
        0xfe => (u64::from(reader.read_u32().map_err(truncated)?), 0x1_0000),
        0xff => (reader.read_u64().map_err(truncated)?, 0x1_0000_0000),
        short => (u64::from(short), 0),
    };
    if value < least_for_width {
        return Err(CompactSizeError::NonCanonical);
    }
    Ok(value)
}

/// Writes `value` as one of Bitcoin's variable-length integers (`CompactSize`), in the shortest
/// encoding, the only one [`read_compact_size`] accepts.
pub(crate) fn write_compact_size(out: &mut Vec<u8>, value: u64) {
    if let Ok(short) = u8::try_from(value)
        && short < 0xfd
    {
        out.push(short);
    } else if let Ok(two_bytes) = u16::try_from(value) {
        out.push(0xfd);
        out.extend_from_slice(&two_bytes.to_le_bytes());
    } else if let Ok(four_bytes) = u32::try_from(value) {
        out.push(0xfe);
        out.extend_from_slice(&four_bytes.to_le_bytes());
    } else {
        out.push(0xff);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// The offset of the first [`MERGED_MINING_MAGIC`] in `bytes`.
pub(crate) fn find_magic(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(MERGED_MINING_MAGIC.len())
        .position(|window| window == MERGED_MINING_MAGIC)
}

#[cfg(test)]
#[path = "aux_pow_test.rs"]
pub(crate) mod aux_pow_test;
