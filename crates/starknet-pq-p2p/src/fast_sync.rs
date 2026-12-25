//! Fast sync (design §8): what a node serves of its proven chain, and how that chain grows over
//! blocks the node already holds on its current chain, from a prover's listings or from those
//! it asks its peers for. Part of [`Node`]. Syncing an interval of blocks the node does not
//! hold yet is the `interval_sync` module.
//!
//! A peer's ranges come with the chain proof that ends at the last of them, or, where the
//! peer's next proof ends further than one reply of ranges reaches, without it. The node then
//! asks the peer for the digests of the ranges up to that proof, has the proof verified with
//! them ([`ProofAhead`]), and takes the ranges a reply at a time, each checked against its
//! digest and written as it comes.

use core::fmt;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::authorization_record::{
    AuthorizationRecord, NotTheSigners, SignerKeys, check_record, covered_entries,
};
use crate::chain::ChainIndex;
use crate::chain_proof::ChainProof;
use crate::hash::{BlockHash, TxHash};
use crate::interval_size::IntervalSize;
use crate::message::Message;
use crate::node::interval_sync::INTERVAL_REPLY_TIMEOUT_SECS;
use crate::node::{Action, DisconnectReason, Node};
use crate::proof_check::ProofCheckId;
use crate::proven_range::ProvenRange;
use crate::proven_ranges_reply::{ListedRange, ListedRanges, ProvenRangesReply, RangeListing};
use crate::range_digests_reply::{DigestListing, MAX_RANGE_DIGESTS_PER_REPLY, RangeDigestsReply};
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{CHECKPOINT_ENTRIES, ProofBytes, ProofOutput};

/// `PROOF_REQUEST_TIMEOUT` of design §8.10: how long a peer has to answer a request for proven
/// ranges before the node asks another.
pub const PROOF_REQUEST_TIMEOUT_SECS: u64 = 5;

/// `PROVEN_RANGES_ASK_INTERVAL` of design §8.10: how long a node waits before it asks a peer,
/// or another peer at its address, for proven ranges again, after a reply that did not
/// extend its proven chain or none at all.
pub const PROVEN_RANGES_ASK_INTERVAL_SECS: u64 = 10;

/// The number of transactions whose records, once read, end a tick's walk to replace
/// signatures at the end of the range it is in (design §8.7): a tick reads ranges whole, so
/// it reads this many and at most one range more. A local bound on the work of a tick: a node
/// set to replace them over a long proven chain goes through it a few ticks at a time.
pub(crate) const REPLACE_SIGNATURES_TXS_PER_TICK: usize = 8_192;

/// What a request asks a peer for of its proven chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProvenChainPart {
    /// Its ranges with their records: `GetProvenRanges`, answered by `ProvenRanges`.
    Ranges,
    /// The digests of its ranges up to its next proof: `GetRangeDigests`, answered by
    /// `RangeDigests`.
    Digests,
}

/// A request for proven ranges, or for their digests, that waits for its reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProvenRangesRequest {
    peer: PeerId,
    asked_for: ProvenChainPart,
    /// The block the request named: where the node's proven chain ended then.
    after: BlockHash,
    /// When the node stops waiting, in seconds since the Unix epoch.
    deadline: u64,
}

/// Where a node's proven chain ends, and how much of it lies past its last checkpoint. Kept in
/// memory and rebuilt from the storage at a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProvenHead {
    /// The last block of the node's last range; genesis for a node with no range.
    pub end: BlockHash,
    /// The height of `end`.
    pub end_height: Height,
    /// The ranges after the node's last checkpoint, or after genesis if it has none.
    pub since_checkpoint: IntervalSize,
}

impl ProvenHead {
    /// The proven head the rows of `storage` give, on the chain of `chain`: the ranges that
    /// follow one another from the last checkpoint, or from genesis.
    pub(crate) fn from_storage(storage: &impl Storage, chain: &ChainIndex) -> Self {
        let (mut end, mut end_height) = last_checkpoint(storage).map_or_else(
            || (chain.genesis_hash(), Height::GENESIS),
            |checkpoint| (checkpoint.last, checkpoint.last_height),
        );
        let mut since_checkpoint = IntervalSize::EMPTY;
        while let Some(range) = storage.proven_range(end) {
            // Rows that do not go forward are not a chain of ranges: stop at the last that
            // does.
            if range.last_height <= end_height {
                break;
            }
            let num_records: usize = (end_height.0 + 1..=range.last_height.0)
                .filter_map(|height| chain.main_chain_at(Height(height)))
                .filter_map(|block_hash| storage.block_records(block_hash))
                .map(|records| records.len())
                .sum();
            // A count past `u64::MAX` is of no range this node verified: the walk stops, as at
            // a row that does not go forward.
            let Some(with_range) = since_checkpoint.checked_plus(IntervalSize {
                num_ranges: 1,
                num_records: count_of(num_records),
                num_entries: range.num_entries,
            }) else {
                break;
            };
            since_checkpoint = with_range;
            (end, end_height) = (range.last, range.last_height);
        }
        Self {
            end,
            end_height,
            since_checkpoint,
        }
    }
}

/// Why a listing did not extend the node's proven chain. Nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtendProvenChainError {
    /// The node was given no verifier: it accepts no proof.
    NoVerifier,
    /// The proof is of format `found`, and the node's verifier is of another.
    WrongFormat { found: u8 },
    /// The listing does not start where the node's proven chain ends, which is `proven_end`;
    /// or that chain changed while the listing's proof was being verified, and the listing
    /// was not folded onto the chain that now ends there.
    NotAtProvenEnd { proven_end: BlockHash },
    /// The node's proven chain ends at `proven_end`, which is not a block of its current
    /// chain: a reorg reverted it, and no listing extends it until the reverted ranges are
    /// dropped (design §8.6).
    ProvenEndNotOnChain { proven_end: BlockHash },
    /// The range at `index` of the listing does not end at a block of the node's current
    /// chain above the range before it.
    RangeNotOnChain { index: usize },
    /// The range at `index` does not list one record per transaction of its blocks.
    RecordCount { index: usize },
    /// A record leaves the transaction uncovered and the node has a proof mark for the
    /// listed keys instead of signatures.
    NotCoveredWithoutSignature { tx_hash: TxHash },
    /// A covered record does not name `signer_keys`: the keys the block's transaction list
    /// names for the transaction, as bits under the policies in force at its point in its
    /// block, as executing the block found them. The header commits to the list, so the
    /// record is not the block's (design §8.4).
    NotTheListedKeys {
        tx_hash: TxHash,
        signer_keys: SignerKeys,
    },
    /// The range at `index` has no entry: no proof covers it, and a prover closes no such
    /// range (design §8.4).
    EmptyRange { index: usize },
    /// The range at `index` has an entry of a key whose scheme the node's proof format proves
    /// no leaf of: no proof of the format covers it (design §8.4).
    UnprovenScheme { index: usize },
    /// The listing has more entries than [`CHECKPOINT_ENTRIES`]: `num_entries` of them.
    TooManyEntries { num_entries: u64 },
    /// The range at `index`, listed without a proof, does not have the digest its sender gave
    /// for it with the proof that ends past it (design §8.5).
    NotTheDigestSent { index: usize },
    /// The proof is not a proof of the entries the listing gives.
    ProofRejected,
}

impl fmt::Display for ExtendProvenChainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoVerifier => write!(formatter, "the node has no proof verifier"),
            Self::WrongFormat { found } => {
                write!(
                    formatter,
                    "a proof of format {found}, which is not the node's"
                )
            }
            Self::NotAtProvenEnd { proven_end } => write!(
                formatter,
                "the listing does not start at {proven_end}, where the proven chain ends"
            ),
            Self::ProvenEndNotOnChain { proven_end } => write!(
                formatter,
                "the proven chain ends at {proven_end}, which is not on the current chain"
            ),
            Self::RangeNotOnChain { index } => write!(
                formatter,
                "range {index} does not end on the current chain above the range before it"
            ),
            Self::RecordCount { index } => write!(
                formatter,
                "range {index} does not list one record per transaction of its blocks"
            ),
            Self::NotCoveredWithoutSignature { tx_hash } => write!(
                formatter,
                "{tx_hash} is listed as not covered, and the node holds no signature of it"
            ),
            Self::NotTheListedKeys {
                tx_hash,
                signer_keys,
            } => write!(
                formatter,
                "the record of {tx_hash}: {}",
                NotTheSigners {
                    signer_keys: *signer_keys
                }
            ),
            Self::EmptyRange { index } => write!(formatter, "range {index} has no entry"),
            Self::UnprovenScheme { index } => write!(
                formatter,
                "range {index} has an entry of a scheme the proof format does not prove"
            ),
            Self::TooManyEntries { num_entries } => write!(
                formatter,
                "{num_entries} entries, over the {CHECKPOINT_ENTRIES} of an interval"
            ),
            Self::NotTheDigestSent { index } => write!(
                formatter,
                "range {index} does not have the digest its sender gave for it"
            ),
            Self::ProofRejected => write!(formatter, "the proof does not prove the listing"),
        }
    }
}

impl std::error::Error for ExtendProvenChainError {}

impl ExtendProvenChainError {
    /// Whether a listing refused with this error is wrong whoever is given it: its sender's
    /// fault. The other errors are of the node's own state.
    pub const fn is_the_listing_s_fault(&self) -> bool {
        match self {
            Self::WrongFormat { .. }
            | Self::RecordCount { .. }
            | Self::NotTheListedKeys { .. }
            | Self::EmptyRange { .. }
            | Self::UnprovenScheme { .. }
            | Self::TooManyEntries { .. }
            | Self::NotTheDigestSent { .. }
            | Self::ProofRejected => true,
            Self::NoVerifier
            | Self::NotAtProvenEnd { .. }
            | Self::ProvenEndNotOnChain { .. }
            | Self::RangeNotOnChain { .. }
            | Self::NotCoveredWithoutSignature { .. } => false,
        }
    }
}

/// The checkpoint that ends at `last_height`, a height the storage lists a checkpoint at.
fn checkpoint_at(storage: &impl Storage, last_height: Height) -> ChainProof {
    storage
        .checkpoint(last_height)
        .expect("a height the storage lists a checkpoint at has the checkpoint's row")
}

/// The last checkpoint the storage holds, if it holds one.
fn last_checkpoint(storage: &impl Storage) -> Option<ChainProof> {
    storage
        .checkpoint_heights()
        .last()
        .map(|last_height| checkpoint_at(storage, *last_height))
}

/// A count of items held in memory, as the `u64` the stored rows and the interval sizes use.
pub(crate) fn count_of(num_items: usize) -> u64 {
    u64::try_from(num_items).expect("a count of items in memory fits a u64")
}

/// One block of a range a node derives: its transaction list, each transaction's hash with the
/// keys that signed it, and the record of each, both in block order.
#[derive(Clone, Copy)]
pub(crate) struct RangeBlock<'a> {
    pub(crate) block_hash: BlockHash,
    pub(crate) tx_list: &'a [TxListEntry],
    pub(crate) records: &'a [AuthorizationRecord],
}

/// A range of a listing as the node derived it from its own blocks.
pub(crate) struct DerivedRange {
    pub(crate) range: ProvenRange,
    /// The records of each of the range's blocks, in chain order.
    pub(crate) block_records: Vec<(BlockHash, Vec<AuthorizationRecord>)>,
}

impl DerivedRange {
    /// The range at `index` of a listing, which starts after the block `after` and ends at
    /// `last`: its row, with the digest of its entries, and the records of its blocks.
    /// `blocks` are the range's blocks in chain order, each with its transaction list and one
    /// record per transaction; the entries are those of the covered ones, each under the
    /// scheme of its key ([`covered_entries`], design §8.3). The caller has checked each
    /// covered record against the bits of the keys the list names ([`check_record`]).
    pub(crate) fn derive<'a>(
        verifier: &dyn ProofVerifier,
        index: usize,
        after: BlockHash,
        (last, last_height): (BlockHash, Height),
        blocks: impl IntoIterator<Item = RangeBlock<'a>>,
    ) -> Result<Self, ExtendProvenChainError> {
        let mut entries = Vec::new();
        let mut block_records = Vec::new();
        for block in blocks {
            for (entry, record) in block.tx_list.iter().zip(block.records) {
                entries.extend(covered_entries(entry.tx_hash, *record, &entry.keys));
            }
            block_records.push((block.block_hash, block.records.to_vec()));
        }
        // The verifier says whether a proof of its format covers the entries: none covers no
        // entry, nor one of a scheme the format proves no leaf of.
        let digest = verifier
            .range_digest(&entries)
            .ok_or(if entries.is_empty() {
                ExtendProvenChainError::EmptyRange { index }
            } else {
                ExtendProvenChainError::UnprovenScheme { index }
            })?;
        Ok(Self {
            range: ProvenRange {
                after,
                last,
                last_height,
                num_entries: count_of(entries.len()),
                digest,
            },
            block_records,
        })
    }
}

/// The size of `listed_ranges`, the ranges of one reply, each of which the node derived as
/// the one of `derived_ranges` at its place.
///
/// # Errors
///
/// [`ExtendProvenChainError::TooManyEntries`] for more entries than [`CHECKPOINT_ENTRIES`].
pub(crate) fn listed_size(
    listed_ranges: &[ListedRange],
    derived_ranges: &[DerivedRange],
) -> Result<IntervalSize, ExtendProvenChainError> {
    let mut listed = IntervalSize::EMPTY;
    for (listed_range, DerivedRange { range, .. }) in listed_ranges.iter().zip(derived_ranges) {
        listed = listed
            .checked_plus(IntervalSize {
                num_ranges: 1,
                num_records: count_of(listed_range.records.len()),
                num_entries: range.num_entries,
            })
            .expect("the ranges of a reply are within its caps, far under u64::MAX");
    }
    if listed.num_entries > CHECKPOINT_ENTRIES {
        return Err(ExtendProvenChainError::TooManyEntries {
            num_entries: listed.num_entries,
        });
    }
    Ok(listed)
}

/// The output of the chain proof that ends at the last of `digests`, the digests of
/// consecutive ranges of which there is at least one: each folded in turn onto `output`, the
/// output of the proven chain the first of those ranges extends (`None` for one with no
/// range).
pub(crate) fn output_after(
    verifier: &dyn ProofVerifier,
    output: Option<ProofOutput>,
    digests: impl IntoIterator<Item = ProofOutput>,
) -> ProofOutput {
    digests
        .into_iter()
        .fold(output, |output, digest| {
            Some(folded(verifier, output, digest))
        })
        .expect("a proof covers at least one range")
}

/// `output`, the output of a chain proof, with `digest`, the digest of the range after it,
/// folded on: the output of the chain proof that ends at that range (design §8.4). The first
/// range's digest is the output itself.
fn folded(
    verifier: &dyn ProofVerifier,
    output: Option<ProofOutput>,
    digest: ProofOutput,
) -> ProofOutput {
    output.map_or(digest, |chain_output| {
        verifier.fold_output(&chain_output, &digest)
    })
}

/// The chain proof that ends at the last of `derived_ranges`: `proof`, of format `format`,
/// which verified with `output`.
pub(crate) fn chain_proof_at_end(
    format: u8,
    proof: ProofBytes,
    output: ProofOutput,
    derived_ranges: &[DerivedRange],
) -> ChainProof {
    let last = &derived_ranges
        .last()
        .expect("a listing holds at least one range")
        .range;
    ChainProof {
        format,
        last: last.last,
        last_height: last.last_height,
        output,
        proof,
    }
}

/// A listing over blocks the node holds, as the node derived it: what it writes if the
/// listing's proof verifies with `output`.
pub(crate) struct Extension {
    format: u8,
    proof: ProofBytes,
    /// The output the proof must have: the ranges' digests folded onto the output the proven
    /// chain ended with.
    output: ProofOutput,
    derived_ranges: Vec<DerivedRange>,
    /// The size of the listing.
    listed: IntervalSize,
    /// `Node::num_proven_head_changes` when the listing was derived.
    num_proven_head_changes: u64,
}

/// A chain proof of a peer that ends past the node's proven chain, verified with the digests
/// the peer gave of the ranges from that chain's end to the proof's (design §8.5). The digests
/// then say what each of those ranges is, so the node takes them from the peer a reply at a
/// time, checks each range against its digest and writes it, with no proof at its end until
/// the last. Kept in memory while the peer is connected and the proven chain changes in no
/// other way: a node that restarts, or whose peer leaves, asks for the digests again, from
/// where its proven chain then ends. Nothing the peer does short of that makes the node verify
/// its proof a second time.
pub(crate) struct ProofAhead {
    /// The peer that sent the digests and the proof. The node takes the ranges under them from
    /// it alone, so a range that is not its digest's is that peer's doing.
    pub(crate) peer: PeerId,
    format: u8,
    proof: ProofBytes,
    /// The output the proof verified with: the digests folded onto the output the proven
    /// chain ended with.
    output: ProofOutput,
    /// The digests of the ranges not taken yet, in chain order, the first that of the range
    /// after the proven chain's end; never empty.
    digests: VecDeque<ProofOutput>,
    /// Whether the peer, when last asked for ranges under the proof, gave none the node took.
    /// The proof stays for the ranges the peer gives later, but a prover does not wait for
    /// the proven chain to reach its end ([`ProvenEndProof::NotHeld`]).
    is_stalled: bool,
}

impl ProofAhead {
    /// How many ranges the proof covers past the proven chain's end: at least one.
    pub(crate) fn num_ranges_left(&self) -> usize {
        self.digests.len()
    }

    /// Takes `derived_ranges`, the next ranges after the proven chain's end as the node
    /// derived them, of which there is at least one, as the ranges the proof covers there: the
    /// proof they are written under.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError::NotTheDigestSent`] for the first range whose digest is not
    /// the one the peer gave for its place, or that lies past the proof's end. The proof ahead
    /// is then gone: its peer's ranges are not the ones it gave the digests of.
    ///
    /// A proof ahead that covers more ranges is no longer stalled: its peer gave these.
    pub(crate) fn matched(
        mut self,
        derived_ranges: &[DerivedRange],
    ) -> Result<RangesProof, ExtendProvenChainError> {
        for (index, derived) in derived_ranges.iter().enumerate() {
            if self.digests.pop_front() != Some(derived.range.digest) {
                return Err(ExtendProvenChainError::NotTheDigestSent { index });
            }
        }
        Ok(if self.digests.is_empty() {
            RangesProof::AtEnd(chain_proof_at_end(
                self.format,
                self.proof,
                self.output,
                derived_ranges,
            ))
        } else {
            RangesProof::Ahead(Self {
                is_stalled: false,
                ..self
            })
        })
    }
}

/// The verified proof that covers ranges the node writes.
pub(crate) enum RangesProof {
    /// The chain proof that ends at the last of them.
    AtEnd(ChainProof),
    /// A proof that ends past them, with the digests of the ranges between.
    Ahead(ProofAhead),
}

impl RangesProof {
    /// The chain proof to write at the last of the ranges, and the proof ahead to keep: one
    /// of the two.
    pub(crate) fn into_parts(self) -> (Option<ChainProof>, Option<ProofAhead>) {
        match self {
            Self::AtEnd(chain_proof) => (Some(chain_proof), None),
            Self::Ahead(proof_ahead) => (None, Some(proof_ahead)),
        }
    }
}

/// A proof ahead whose proof is being verified.
pub(crate) struct ProofAheadCheck {
    proof_ahead: ProofAhead,
    /// `Node::num_proven_head_changes` when the digests were folded onto the proven chain's
    /// output.
    num_proven_head_changes: u64,
}

/// What a node holds where its proven chain ends, for a prover, which folds its next range
/// onto the chain proof that ends there (design §8.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvenEndProof {
    /// The chain proof that ends there: the node's latest, or its last checkpoint when a
    /// reorg left the proven chain ending there.
    Held(ChainProof),
    /// No chain proof yet. The node extends its proven chain under a verified proof that
    /// ends past it (design §8.5), and holds that one once the proven chain reaches its end.
    Ahead,
    /// None, and none to wait for: at genesis, and where the proven chain ends at a range
    /// whose chain proof the node does not hold. That includes a node whose proof ahead is
    /// of a peer that gave no range under it when last asked.
    NotHeld,
}

/// Who gave the node a listing whose proof is being verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListingOrigin {
    /// A peer, in a `ProvenRanges` reply.
    Peer(PeerId),
    /// The node's caller ([`Node::begin_extend_proven_chain`]): a prover.
    Caller,
}

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Gives the node the verifier of its network's proof format (design §8.8). Without one
    /// it extends its proven chain by no listing.
    pub fn set_proof_verifier(&mut self, verifier: Box<dyn ProofVerifier + Send + Sync>) {
        self.proof_verifier = Some(Arc::from(verifier));
    }

    /// The node's verifier, for the one that carries out [`Action::VerifyProof`]; `None` for
    /// a node that was given none, which asks for no proof to be verified.
    pub fn proof_verifier(&self) -> Option<Arc<dyn ProofVerifier + Send + Sync>> {
        self.proof_verifier.clone()
    }

    /// Sets where the node's proven chain ends: what was derived of a listing before no
    /// longer holds ([`Extension`]), nor do the digests of a proof ahead, which continued the
    /// proven chain as it was. One the ranges were written under is kept by
    /// [`Self::proven_chain_extended`].
    pub(crate) fn set_proven_head(&mut self, proven_head: ProvenHead) {
        self.proven_head = proven_head;
        self.num_proven_head_changes = self
            .num_proven_head_changes
            .checked_add(1)
            .expect("a node's proven chain changes fewer than u64::MAX times while it runs");
        self.proof_ahead = None;
    }

    /// Sets where the node's proven chain ends once it wrote ranges under a proof that ends
    /// past them, `proof_ahead`, which it keeps for the ranges that follow; with `None` this
    /// is [`Self::set_proven_head`].
    pub(crate) fn proven_chain_extended(
        &mut self,
        proven_head: ProvenHead,
        proof_ahead: Option<ProofAhead>,
    ) {
        self.set_proven_head(proven_head);
        self.proof_ahead = proof_ahead;
    }

    /// The verified proof `peer` holds past the node's proven chain, if the node keeps one of
    /// that peer.
    pub(crate) fn proof_ahead_from(&self, peer: PeerId) -> Option<&ProofAhead> {
        self.proof_ahead
            .as_ref()
            .filter(|proof_ahead| proof_ahead.peer == peer)
    }

    /// How many times the node's proven head was set since it started: what was derived of a
    /// listing at one count holds only while the count is the same.
    pub(crate) const fn num_proven_head_changes(&self) -> u64 {
        self.num_proven_head_changes
    }

    /// Asks for `proof` to be verified with `output` ([`Action::VerifyProof`]), and returns
    /// the name the verdict comes back under ([`Self::proof_verified`]).
    pub(crate) fn ask_for_verdict(
        &mut self,
        proof: ProofBytes,
        output: ProofOutput,
    ) -> ProofCheckId {
        let check = ProofCheckId(self.num_proof_checks);
        self.num_proof_checks = self
            .num_proof_checks
            .checked_add(1)
            .expect("a node asks for fewer than u64::MAX proofs to be verified while it runs");
        self.actions.push(Action::VerifyProof {
            check,
            proof,
            output,
        });
        check
    }

    /// Whether `proof`, which the node asked to have verified under the name `check`
    /// ([`Action::VerifyProof`]), verifies with the output it named. If it does, the node
    /// writes what it derived of the listing, provided its chain is still the one the
    /// listing was derived on; for an interval that includes the writes of the blocks, which
    /// it executed before it asked (design §8.5).
    /// A proof that does not verify is the fault of the peer that sent it, which is
    /// disconnected if it is still connected. A peer that left meanwhile changes nothing
    /// else: a listing whose proof verifies holds whoever sent it.
    ///
    /// Returns the result of a listing the caller gave
    /// ([`Self::begin_extend_proven_chain`]), and `None` for a peer's.
    ///
    /// # Panics
    ///
    /// If the node waits for no verdict under the name `check`: it asked for none, or was
    /// told already.
    pub fn proof_verified(
        &mut self,
        check: ProofCheckId,
        verifies: bool,
        now: u64,
    ) -> Option<Result<(), ExtendProvenChainError>> {
        if self.interval_proof_verified(check, verifies, now) {
            return None;
        }
        if let Some(awaited_check) = self.proofs_ahead_awaiting_verdict.remove(&check) {
            self.proof_ahead_verified(check, awaited_check, verifies, now);
            return None;
        }
        let (extension, origin) = self
            .extensions_awaiting_verdict
            .remove(&check)
            .expect("a verdict names a check the node asked for and was not told of yet");
        match origin {
            ListingOrigin::Caller => Some(if verifies {
                self.write_extension(extension)
            } else {
                Err(ExtendProvenChainError::ProofRejected)
            }),
            ListingOrigin::Peer(peer) => {
                let is_connected = self.peers.contains_key(&peer);
                if !verifies {
                    if is_connected {
                        self.disconnect(
                            peer,
                            DisconnectReason::InvalidProvenRanges(
                                ExtendProvenChainError::ProofRejected,
                            ),
                            now,
                        );
                    }
                    return None;
                }
                // A listing that is not written is one the node's chain moved under while its
                // proof was verified: that costs the peer nothing, as when it moved before
                // the reply.
                if self.write_extension(extension).is_ok()
                    && is_connected
                    && self.may_ask_for_proven_ranges()
                {
                    self.send_proven_ranges_request(peer, ProvenChainPart::Ranges, now);
                }
                None
            }
        }
    }

    /// The verdict of the proof of `awaited_check`, a proof ahead, which the node asked for
    /// under the name `check`. One that verifies is kept if the proven chain is still the one its
    /// digests were folded onto and its peer is still there to give the ranges under it; the
    /// node then goes on with what waited for it: the sync of an interval, or else the
    /// request for the peer's ranges. One that does not verify is its peer's fault.
    fn proof_ahead_verified(
        &mut self,
        check: ProofCheckId,
        awaited_check: ProofAheadCheck,
        verifies: bool,
        now: u64,
    ) {
        let ProofAheadCheck {
            proof_ahead,
            num_proven_head_changes,
        } = awaited_check;
        let peer = proof_ahead.peer;
        let is_connected = self.peers.contains_key(&peer);
        let is_kept =
            verifies && is_connected && num_proven_head_changes == self.num_proven_head_changes;
        if is_kept {
            self.proof_ahead = Some(proof_ahead);
        }
        if self.interval_proof_ahead_verified(check, verifies, now) {
            return;
        }
        if !verifies {
            if is_connected {
                self.disconnect(
                    peer,
                    DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::ProofRejected),
                    now,
                );
            }
        } else if is_kept && self.may_ask_for_proven_ranges() {
            self.send_proven_ranges_request(peer, ProvenChainPart::Ranges, now);
        }
    }

    /// Where the node's proven chain ends, and how much of it lies past its last checkpoint.
    pub const fn proven_head(&self) -> ProvenHead {
        self.proven_head
    }

    /// Asking for proven ranges (design §8.5), on a tick: gives up a request past its
    /// deadline, with no penalty, and asks if it is time to.
    pub(crate) fn proven_ranges_tick(&mut self, now: u64) {
        if let Some(request) = self
            .proven_ranges_request
            .filter(|request| request.deadline <= now)
        {
            // The peer is not asked again until its answer comes: see
            // `proven_ranges_unanswered`.
            self.proven_ranges_request = None;
            self.proven_ranges_unanswered
                .insert(request.peer, request.asked_for);
        }
        // A peer that owes an answer is not asked again, so it gives no range under a proof
        // ahead the node holds of it. One an interval is being synced from is asked by that
        // sync's own requests, which the answer it owes here does not hold back.
        if let Some(peer) = self
            .proof_ahead
            .as_ref()
            .map(|proof_ahead| proof_ahead.peer)
            && self.proven_ranges_unanswered.contains_key(&peer)
            && !self.is_syncing_interval_from(peer)
        {
            self.stall_proof_ahead_from(peer);
        }
        self.proven_ranges_asked_at_ip
            .retain(|_, asked_at| !ask_interval_passed(*asked_at, now));
        self.ask_for_proven_ranges(now);
    }

    /// Whether the node has ranges to ask for and may ask now: it has a verifier, is synced,
    /// holds blocks past its proven chain's end, and waits for no such reply and for the
    /// verdict of no listing, which would move that end, and of no proof ahead, under which
    /// it would take the ranges.
    ///
    /// The node extends its proven chain over blocks it holds only
    /// ([`Self::extend_proven_chain`]): one that is behind syncs the blocks first, by their
    /// signatures, and asks once it is synced.
    fn may_ask_for_proven_ranges(&self) -> bool {
        self.proof_verifier.is_some()
            && self.proven_ranges_request.is_none()
            && self.extensions_awaiting_verdict.is_empty()
            && self.proofs_ahead_awaiting_verdict.is_empty()
            && self.is_synced()
            && self.chain.head().height > self.proven_head.end_height
    }

    /// Asks one peer for the ranges after the node's proven chain, if the node may ask
    /// ([`Self::may_ask_for_proven_ranges`]). The peer is the one asked longest ago, the
    /// lowest ID among equals, of those that owe no answer to an earlier request and whose
    /// address was not asked within [`PROVEN_RANGES_ASK_INTERVAL_SECS`], which covers the
    /// peer itself. The address is counted so that a peer that reconnects, which is a new
    /// peer to the node, waits like one that stayed.
    fn ask_for_proven_ranges(&mut self, now: u64) {
        if !self.may_ask_for_proven_ranges() {
            return;
        }
        let asked_at = |peer: &PeerId| self.proven_ranges_asked_at.get(peer).copied();
        let Some(peer) = self
            .peers
            .iter()
            .filter(|(peer, state)| {
                state.is_handshaken()
                    && !self.is_left_out_of_proofs(**peer, now)
                    && !self.proven_ranges_unanswered.contains_key(peer)
                    && self
                        .proven_ranges_asked_at_ip
                        .get(&state.ip)
                        .is_none_or(|asked_at| ask_interval_passed(*asked_at, now))
            })
            .map(|(peer, _)| *peer)
            .min_by_key(|peer| (asked_at(peer), *peer))
        else {
            return;
        };
        self.send_proven_ranges_request(peer, ProvenChainPart::Ranges, now);
    }

    /// Sends `peer` the request for `part` of what follows the node's proven chain. The
    /// digests have as long to come as a reply of an interval's sync: theirs can be a bulk
    /// one, of up to about 34 MB.
    fn send_proven_ranges_request(&mut self, peer: PeerId, part: ProvenChainPart, now: u64) {
        let after = self.proven_head.end;
        self.proven_ranges_asked_at.insert(peer, now);
        let ip = self
            .peers
            .get(&peer)
            .expect("a request goes to a connected peer: one chosen among them, or one whose reply is being handled")
            .ip;
        self.proven_ranges_asked_at_ip.insert(ip, now);
        let (timeout_secs, message) = match part {
            ProvenChainPart::Ranges => {
                (PROOF_REQUEST_TIMEOUT_SECS, Message::GetProvenRanges(after))
            }
            ProvenChainPart::Digests => {
                (INTERVAL_REPLY_TIMEOUT_SECS, Message::GetRangeDigests(after))
            }
        };
        self.proven_ranges_request = Some(ProvenRangesRequest {
            peer,
            asked_for: part,
            after,
            // A local deadline, which decides no block and no state: saturating at `u64::MAX`
            // only makes it never come.
            deadline: now.saturating_add(timeout_secs),
        });
        self.send(peer, message);
    }

    /// The request `peer` answers with a reply of `part`, which then waits no more; `None`
    /// for a reply the node does not wait for from that peer: one it never asked for, or the
    /// late answer to a request it gave up, after which the peer can be asked again.
    fn take_proven_ranges_request(
        &mut self,
        peer: PeerId,
        part: ProvenChainPart,
    ) -> Option<ProvenRangesRequest> {
        let request = self
            .proven_ranges_request
            .take_if(|request| request.peer == peer && request.asked_for == part);
        if request.is_none() && self.proven_ranges_unanswered.get(&peer) == Some(&part) {
            self.proven_ranges_unanswered.remove(&peer);
        }
        request
    }

    /// Design §8.5, a `ProvenRanges` reply. One the node does not wait for from this peer is
    /// ignored ([`Self::take_proven_ranges_request`]). The node derives what a listing must
    /// prove ([`Self::derive_extension`]) and asks for the proof to be verified; once it is
    /// ([`Self::proof_verified`]) the listing extends the proven chain and that peer is asked
    /// again at once: a reply is one interval, and more may follow. Ranges that come without
    /// a proof wait for one: the node asks the peer for the digests of its ranges up to its
    /// next proof ([`Self::on_range_digests`]). Once it holds that proof ahead, the peer's
    /// ranges extend the proven chain at once, under it, whether they come with a proof or
    /// not ([`Self::extend_under_proof_ahead`]); a reply of that peer that does not extend it
    /// leaves the proof ahead stalled ([`Self::stall_proof_ahead_from`]). A reply that is its
    /// sender's fault
    /// ([`ExtendProvenChainError::is_the_listing_s_fault`]) disconnects the peer, and any
    /// other costs it nothing.
    pub(crate) fn on_proven_ranges(&mut self, peer: PeerId, reply: ProvenRangesReply, now: u64) {
        if self.on_interval_listing(peer, &reply, now) {
            return;
        }
        let Some(request) = self.take_proven_ranges_request(peer, ProvenChainPart::Ranges) else {
            return;
        };
        if let Err(error) = self.take_proven_ranges(peer, request.after, &reply, now)
            && error.is_the_listing_s_fault()
        {
            self.disconnect(peer, DisconnectReason::InvalidProvenRanges(error), now);
        }
    }

    /// Takes `reply`, the answer of `peer` to the request for the ranges after the block
    /// `after`, as [`Self::on_proven_ranges`] says, and asks for what comes next.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError`] for ranges that do not extend the proven chain.
    fn take_proven_ranges(
        &mut self,
        peer: PeerId,
        after: BlockHash,
        reply: &ProvenRangesReply,
        now: u64,
    ) -> Result<(), ExtendProvenChainError> {
        let (listed_ranges, listing) = match reply {
            ProvenRangesReply::Nothing => {
                // The peer lists nothing where the node holds a proof ahead of it: it has
                // none of those ranges to give now.
                self.stall_proof_ahead_from(peer);
                return Ok(());
            }
            ProvenRangesReply::Ranges(listing) => (listing.ranges(), Some(listing)),
            ProvenRangesReply::WithoutProof(ranges) => (ranges.as_slice(), None),
        };
        if let Some(proof_ahead) = self.proof_ahead_from(peer) {
            // The peer lists to the next proof it holds now, which may end past the one the
            // node verified: it dropped that one since (design §8.7). The ranges past it wait
            // for the digests of the next.
            let num_ranges_taken = listed_ranges.len().min(proof_ahead.num_ranges_left());
            if let Err(error) =
                self.extend_under_proof_ahead(after, &listed_ranges[..num_ranges_taken])
            {
                self.stall_proof_ahead_from(peer);
                return Err(error);
            }
            // More ranges may follow, under this proof or past it.
            if self.may_ask_for_proven_ranges() {
                self.send_proven_ranges_request(peer, ProvenChainPart::Ranges, now);
            }
        } else if let Some(listing) = listing {
            let extension = self.derive_extension(after, listing)?;
            self.await_verdict(extension, ListingOrigin::Peer(peer));
        } else {
            self.send_proven_ranges_request(peer, ProvenChainPart::Digests, now);
        }
        Ok(())
    }

    /// Design §8.5, a `RangeDigests` reply. One the node does not wait for from this peer is
    /// ignored ([`Self::take_proven_ranges_request`]). The node folds the digests onto the
    /// output its proven chain ends with and asks for the proof to be verified with the
    /// result; once it is ([`Self::proof_verified`]) it keeps the proof and the digests, and
    /// asks the peer for the ranges under them.
    pub(crate) fn on_range_digests(&mut self, peer: PeerId, reply: RangeDigestsReply, now: u64) {
        if self.on_interval_digests(peer, &reply, now) {
            return;
        }
        let Some(request) = self.take_proven_ranges_request(peer, ProvenChainPart::Digests) else {
            return;
        };
        let RangeDigestsReply::Digests(listing) = reply else {
            return;
        };
        match self.fold_proof_ahead(peer, request.after, &listing) {
            Ok(proof_ahead) => {
                self.await_proof_ahead_verdict(proof_ahead);
            }
            Err(error) if error.is_the_listing_s_fault() => {
                self.disconnect(peer, DisconnectReason::InvalidProvenRanges(error), now);
            }
            Err(_) => {}
        }
    }

    /// What `listing`, the digests `peer` gave of its ranges after the block `after` with the
    /// proof that ends at the last of them, makes if that proof verifies: the proof ahead,
    /// with the output the proof must have, which is the digests folded onto the output the
    /// node's proven chain ends with. Nothing is kept.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError::NoVerifier`], [`ExtendProvenChainError::WrongFormat`], and
    /// [`ExtendProvenChainError::NotAtProvenEnd`] if the proven chain no longer ends at
    /// `after`.
    pub(crate) fn fold_proof_ahead(
        &self,
        peer: PeerId,
        after: BlockHash,
        listing: &DigestListing,
    ) -> Result<ProofAhead, ExtendProvenChainError> {
        let verifier = self
            .proof_verifier
            .as_deref()
            .ok_or(ExtendProvenChainError::NoVerifier)?;
        if listing.format() != verifier.format() {
            return Err(ExtendProvenChainError::WrongFormat {
                found: listing.format(),
            });
        }
        let proven_end = self.proven_head.end;
        if after != proven_end {
            return Err(ExtendProvenChainError::NotAtProvenEnd { proven_end });
        }
        let digests: VecDeque<ProofOutput> = listing.digests().iter().copied().collect();
        Ok(ProofAhead {
            peer,
            format: listing.format(),
            proof: listing.proof().clone(),
            output: output_after(
                verifier,
                self.output_at_proven_end(verifier),
                digests.iter().copied(),
            ),
            digests,
            is_stalled: false,
        })
    }

    /// Asks for the proof of `proof_ahead` to be verified, and keeps it aside until the
    /// verdict comes ([`Self::proof_verified`]). Returns the name of that check.
    pub(crate) fn await_proof_ahead_verdict(&mut self, proof_ahead: ProofAhead) -> ProofCheckId {
        let check = self.ask_for_verdict(proof_ahead.proof.clone(), proof_ahead.output);
        self.proofs_ahead_awaiting_verdict.insert(
            check,
            ProofAheadCheck {
                proof_ahead,
                num_proven_head_changes: self.num_proven_head_changes,
            },
        );
        check
    }

    /// Extends the proven chain from its end, `after`, by `listed_ranges`, of which there is
    /// at least one and no more than the proof ahead the node holds covers. Each is derived
    /// from the node's own blocks and must have the digest the peer gave for its place; they
    /// are then written, with the proof itself as the chain proof if they reach its end.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError`], with nothing written. The proof ahead stays, but for
    /// [`ExtendProvenChainError::NotTheDigestSent`]: ranges that are not the ones its peer
    /// gave the digests of end it.
    ///
    /// # Panics
    ///
    /// If the node holds no proof ahead.
    fn extend_under_proof_ahead(
        &mut self,
        after: BlockHash,
        listed_ranges: &[ListedRange],
    ) -> Result<(), ExtendProvenChainError> {
        let derived_ranges = self.derive_ranges(after, listed_ranges)?;
        let listed = listed_size(listed_ranges, &derived_ranges)?;
        let proof_ahead = self
            .proof_ahead
            .take()
            .expect("the caller found the proof ahead of the peer that sent the ranges");
        let (chain_proof, proof_ahead) = proof_ahead.matched(&derived_ranges)?.into_parts();
        let (ops, proven_head) = self.proven_chain_writes(derived_ranges, listed, chain_proof);
        self.storage.write(ops);
        self.proven_chain_extended(proven_head, proof_ahead);
        Ok(())
    }

    /// Forgets what the node keeps of a peer that is gone for asking it for proven ranges,
    /// its proof ahead included: the ranges under it were that peer's to give.
    pub(crate) fn forget_proven_ranges_peer(&mut self, peer: PeerId) {
        self.proven_ranges_asked_at.remove(&peer);
        self.proven_ranges_unanswered.remove(&peer);
        if self
            .proven_ranges_request
            .is_some_and(|request| request.peer == peer)
        {
            self.proven_ranges_request = None;
        }
        if self.proof_ahead_from(peer).is_some() {
            self.proof_ahead = None;
        }
    }

    /// Marks the proof ahead the node holds of `peer`, if it holds one of that peer, as
    /// stalled: asked for ranges, the peer gave none the node took under it. The proof was
    /// verified and nothing contradicts it, so it stays, and the ranges the peer gives later
    /// are taken under it with no second verification; only a prover stops waiting for it.
    pub(crate) fn stall_proof_ahead_from(&mut self, peer: PeerId) {
        if let Some(proof_ahead) = &mut self.proof_ahead
            && proof_ahead.peer == peer
        {
            proof_ahead.is_stalled = true;
        }
    }

    /// Verifies `listing` and extends the proven chain from its current tip, `after` (§8.4).
    /// For asynchronous verification use [`Self::begin_extend_proven_chain`].
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError`], with nothing written.
    pub fn extend_proven_chain(
        &mut self,
        after: BlockHash,
        listing: &RangeListing,
    ) -> Result<(), ExtendProvenChainError> {
        let extension = self.derive_extension(after, listing)?;
        let verifier = self
            .proof_verifier
            .as_deref()
            .expect("a listing is derived with the verifier");
        if !verifier.verifies(&extension.proof, &extension.output) {
            return Err(ExtendProvenChainError::ProofRejected);
        }
        self.write_extension(extension)
    }

    /// [`Self::extend_proven_chain`] without the wait for the proof: the node derives what
    /// `listing` must prove, asks for the proof to be verified ([`Action::VerifyProof`]),
    /// and returns the name of that check. The listing's result is what
    /// [`Self::proof_verified`] returns for it.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError`] for a listing that fails before its proof is looked at;
    /// nothing is asked for then.
    pub fn begin_extend_proven_chain(
        &mut self,
        after: BlockHash,
        listing: &RangeListing,
    ) -> Result<ProofCheckId, ExtendProvenChainError> {
        let extension = self.derive_extension(after, listing)?;
        Ok(self.await_verdict(extension, ListingOrigin::Caller))
    }

    /// Asks for the proof of `extension` to be verified, and keeps the extension until the
    /// verdict comes.
    fn await_verdict(&mut self, extension: Extension, origin: ListingOrigin) -> ProofCheckId {
        let check = self.ask_for_verdict(extension.proof.clone(), extension.output);
        self.extensions_awaiting_verdict
            .insert(check, (extension, origin));
        check
    }

    /// What `listing`, whose first range starts after the block `after`, must prove, and
    /// what the node writes if it does: every check of [`Self::extend_proven_chain`] but the
    /// proof's own. Nothing is written.
    fn derive_extension(
        &self,
        after: BlockHash,
        listing: &RangeListing,
    ) -> Result<Extension, ExtendProvenChainError> {
        let verifier = self
            .proof_verifier
            .as_deref()
            .ok_or(ExtendProvenChainError::NoVerifier)?;
        if listing.format() != verifier.format() {
            return Err(ExtendProvenChainError::WrongFormat {
                found: listing.format(),
            });
        }
        let derived_ranges = self.derive_ranges(after, listing.ranges())?;
        let listed = listed_size(listing.ranges(), &derived_ranges)?;
        Ok(Extension {
            format: listing.format(),
            proof: listing.proof().clone(),
            output: output_after(
                verifier,
                self.output_at_proven_end(verifier),
                derived_ranges.iter().map(|derived| derived.range.digest),
            ),
            derived_ranges,
            listed,
            num_proven_head_changes: self.num_proven_head_changes,
        })
    }

    /// `listed_ranges`, the first of which starts after the block `after`, each as the node
    /// derives it from its own blocks ([`Self::derive_range`]).
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError`]: the node has no verifier, its proven chain does not end at
    /// `after` or ends off its current chain, or a range does not derive.
    fn derive_ranges(
        &self,
        after: BlockHash,
        listed_ranges: &[ListedRange],
    ) -> Result<Vec<DerivedRange>, ExtendProvenChainError> {
        let verifier = self
            .proof_verifier
            .as_deref()
            .ok_or(ExtendProvenChainError::NoVerifier)?;
        let head = self.proven_head;
        if after != head.end {
            return Err(ExtendProvenChainError::NotAtProvenEnd {
                proven_end: head.end,
            });
        }
        if !self.is_on_current_chain(head.end, head.end_height) {
            return Err(ExtendProvenChainError::ProvenEndNotOnChain {
                proven_end: head.end,
            });
        }
        let mut derived_ranges = Vec::with_capacity(listed_ranges.len());
        let (mut range_start, mut range_start_height) = (head.end, head.end_height);
        for (index, listed_range) in listed_ranges.iter().enumerate() {
            let derived = self.derive_range(
                verifier,
                index,
                range_start,
                range_start_height,
                listed_range,
            )?;
            (range_start, range_start_height) = (derived.range.last, derived.range.last_height);
            derived_ranges.push(derived);
        }
        Ok(derived_ranges)
    }

    /// Writes `extension`, whose proof verified, if the node's chain is still the one it was
    /// derived on: the proven chain as it was, under the same blocks.
    ///
    /// # Errors
    ///
    /// [`ExtendProvenChainError::NotAtProvenEnd`] if the proven chain changed since, and
    /// [`ExtendProvenChainError::RangeNotOnChain`] if a reorg took a listed block off the
    /// current chain. Nothing is written then.
    fn write_extension(&mut self, extension: Extension) -> Result<(), ExtendProvenChainError> {
        if extension.num_proven_head_changes != self.num_proven_head_changes {
            return Err(ExtendProvenChainError::NotAtProvenEnd {
                proven_end: self.proven_head.end,
            });
        }
        // A block is on the current chain with every block below it, so the last block of
        // each range stands for the range.
        if let Some(index) = extension.derived_ranges.iter().position(|derived| {
            !self.is_on_current_chain(derived.range.last, derived.range.last_height)
        }) {
            return Err(ExtendProvenChainError::RangeNotOnChain { index });
        }
        let chain_proof = chain_proof_at_end(
            extension.format,
            extension.proof,
            extension.output,
            &extension.derived_ranges,
        );
        let (ops, proven_head) = self.proven_chain_writes(
            extension.derived_ranges,
            extension.listed,
            Some(chain_proof),
        );
        self.storage.write(ops);
        self.set_proven_head(proven_head);
        Ok(())
    }

    /// The writes that extend the proven chain by `derived_ranges`, of which there is at
    /// least one and whose size is `listed`, and the proven head once they are written.
    /// `chain_proof` is the verified chain proof that ends at the last of them, or `None` for
    /// ranges under a proof that ends past them ([`ProofAhead`]): the proven chain then ends
    /// where the node holds no chain proof.
    ///
    /// The chain proof at the end so far ends the interval so far. It is kept as a checkpoint
    /// if the new ranges do not fit that interval, and they then start the next one. It is
    /// also kept, whatever its interval holds, when no chain proof replaces it: it is then
    /// the last proof the node holds until the proven chain reaches the proof ahead. A node
    /// set to keep at most some checkpoints drops its oldest in the write that makes one.
    pub(crate) fn proven_chain_writes(
        &self,
        derived_ranges: Vec<DerivedRange>,
        listed: IntervalSize,
        chain_proof: Option<ChainProof>,
    ) -> (Vec<WriteOp>, ProvenHead) {
        let head = self.proven_head;
        let mut ops = Vec::new();
        let replaced = self
            .storage
            .chain_proof()
            .filter(|replaced| replaced.last == head.end);
        let ends_at_checkpoint = match chain_proof {
            Some(_) => head.since_checkpoint.ends_at_checkpoint_before(listed),
            // An interval with no range ends at a checkpoint already.
            None => !head.since_checkpoint.is_empty(),
        };
        let since_checkpoint = match replaced {
            Some(replaced) if ends_at_checkpoint => {
                ops.extend(self.checkpoint_drops_at_a_new_checkpoint());
                ops.push(WriteOp::PutCheckpoint {
                    chain_proof: replaced,
                });
                listed
            }
            _ => head
                .since_checkpoint
                .checked_plus(listed)
                .expect("an interval grows by one reply's counts at a time, far under u64::MAX"),
        };
        let last = derived_ranges
            .last()
            .expect("the proven chain is extended by at least one range")
            .range;
        for derived in derived_ranges {
            ops.push(WriteOp::PutProvenRange {
                range: derived.range,
            });
            ops.extend(
                derived
                    .block_records
                    .into_iter()
                    .map(|(block_hash, records)| WriteOp::PutBlockRecords {
                        block_hash,
                        records,
                    }),
            );
        }
        // The latest chain proof is the one at the proven chain's end, or none.
        ops.push(match chain_proof {
            Some(chain_proof) => WriteOp::PutChainProof { chain_proof },
            None => WriteOp::DeleteChainProof,
        });
        let proven_head = ProvenHead {
            end: last.last,
            end_height: last.last_height,
            since_checkpoint,
        };
        (ops, proven_head)
    }

    /// Replacing signatures (design §8.7), on a tick, for a node set to replace them.
    pub(crate) fn replace_signatures_tick(&mut self) {
        if self.config.replace_proven_signatures {
            self.replace_signatures(REPLACE_SIGNATURES_TXS_PER_TICK);
        }
    }

    /// Replaces the signatures of each covered entry with the block its range starts after
    /// (design §8.7). One write covers all the ranges after the last one visited (genesis
    /// after a start) through the range in which the node read the records of `max_txs`
    /// transactions, the proven chain's end, or the last range before the first with a block
    /// whose proven signatures the node's retention still keeps
    /// ([`Retention::proven_signatures`]): a range goes whole.
    ///
    /// [`Retention::proven_signatures`]: crate::retention::Retention::proven_signatures
    pub(crate) fn replace_signatures(&mut self, max_txs: usize) {
        let Some(first_kept) = self
            .config
            .retention
            .proven_signatures()
            .first_kept(self.chain.head().height)
        else {
            return;
        };
        let (mut range_start, mut range_start_height) = self.replaced_signatures_to;
        let mut ops = Vec::new();
        let mut num_txs = 0;
        while num_txs < max_txs
            && let Some(range) = self.storage.proven_range(range_start)
            // A row that does not go forward is not a chain of ranges.
            && range.last_height > range_start_height
            && range.last_height < first_kept
        {
            for height in range_start_height.0 + 1..=range.last_height.0 {
                let block_hash = self
                    .chain
                    .main_chain_at(Height(height))
                    .expect("a height at or below a block of the current chain");
                let records = self.storage.block_records(block_hash).expect(
                    "a stored range's blocks have their records, written and dropped with it",
                );
                let tx_list = self
                    .storage
                    .block_txs(block_hash)
                    .expect("a stored block's transaction list is stored with it");
                assert_eq!(
                    records.len(),
                    tx_list.len(),
                    "a block's records are one per transaction, checked when they are written"
                );
                num_txs += tx_list.len();
                for (entry, record) in tx_list.into_iter().zip(records) {
                    if record != AuthorizationRecord::NotCovered
                        && self.storage.required_proof(&entry).is_none()
                    {
                        ops.push(WriteOp::MarkProven {
                            entry,
                            after: range.after,
                        });
                    }
                }
            }
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        if !ops.is_empty() {
            self.storage.write(ops);
        }
        self.replaced_signatures_to = (range_start, range_start_height);
    }

    /// What the node holds where its proven chain ends ([`ProvenEndProof`]): the chain proof
    /// that ends there, which is its latest chain proof, or its last checkpoint when a reorg
    /// left the proven chain ending there (design §8.6); or none, which a node that takes
    /// ranges under a proof that ends past them tells apart from one with no proof to wait
    /// for.
    pub fn proven_end_proof(&self) -> ProvenEndProof {
        let end = self.proven_head.end;
        let held_chain_proof = self
            .storage
            .chain_proof()
            .filter(|chain_proof| chain_proof.last == end)
            .or_else(|| last_checkpoint(&self.storage).filter(|checkpoint| checkpoint.last == end));
        match held_chain_proof {
            Some(chain_proof) => ProvenEndProof::Held(chain_proof),
            None if self
                .proof_ahead
                .as_ref()
                .is_some_and(|proof_ahead| !proof_ahead.is_stalled) =>
            {
                ProvenEndProof::Ahead
            }
            None => ProvenEndProof::NotHeld,
        }
    }

    /// Takes the node's proven chain back to its last checkpoint, or to genesis if it has
    /// none: the ranges after it, their records and the latest chain proof are dropped. For
    /// a prover that holds no chain proof to fold the next range onto: it proves the ranges
    /// after the checkpoint again (design §8.6).
    pub fn rewind_proven_chain_to_last_checkpoint(&mut self) {
        let (start, start_height) = last_checkpoint(&self.storage).map_or_else(
            || (self.chain.genesis_hash(), Height::GENESIS),
            |checkpoint| (checkpoint.last, checkpoint.last_height),
        );
        let mut ops = self.range_drops_from(start, start_height);
        ops.push(WriteOp::DeleteChainProof);
        self.storage.write(ops);
        self.proven_chain_cut_back();
    }

    /// Rebuilds the proven head from the rows once a write dropped ranges of the proven chain,
    /// and takes the range end the node has replaced signatures up to back to the new end if
    /// it was past it: the ranges that follow that end from then on are new.
    pub(crate) fn proven_chain_cut_back(&mut self) {
        self.set_proven_head(ProvenHead::from_storage(&self.storage, &self.chain));
        if self.replaced_signatures_to.1 > self.proven_head.end_height {
            self.replaced_signatures_to = (self.proven_head.end, self.proven_head.end_height);
        }
    }

    /// The writes that drop what a reorg reverts of the proven chain (design §8.6), for the
    /// write that disconnects the head, the block at `height`: none for a block above the
    /// proven chain's end. Otherwise the range that holds the block goes, and every range
    /// after it, with their records; so do the latest chain proof and the checkpoints that
    /// end at or above the block. The ranges below stay: each keeps its digest, so the node
    /// computes the output its proven chain then ends with from the last checkpoint left, or
    /// from genesis. The caller rebuilds the proven head once the write is done.
    pub(crate) fn proven_drops_at_disconnect(&self, height: Height) -> Vec<WriteOp> {
        if height > self.proven_head.end_height {
            return Vec::new();
        }
        let mut ops = Vec::new();
        let mut kept_checkpoint = None;
        for checkpoint_height in self.storage.checkpoint_heights() {
            if checkpoint_height < height {
                kept_checkpoint = Some(checkpoint_height);
            } else {
                ops.push(WriteOp::DeleteCheckpoint {
                    last_height: checkpoint_height,
                });
            }
        }
        if self
            .storage
            .chain_proof()
            .is_some_and(|chain_proof| chain_proof.last_height >= height)
        {
            ops.push(WriteOp::DeleteChainProof);
        }
        let (mut range_start, mut range_start_height) = kept_checkpoint
            .map(|checkpoint_height| checkpoint_at(&self.storage, checkpoint_height))
            .map_or_else(
                || (self.chain.genesis_hash(), Height::GENESIS),
                |checkpoint| (checkpoint.last, checkpoint.last_height),
            );
        // The ranges that stay: those below the block.
        while let Some(range) = self.storage.proven_range(range_start) {
            if range.last_height >= height || range.last_height <= range_start_height {
                break;
            }
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        ops.extend(self.range_drops_from(range_start, range_start_height));
        ops
    }

    /// The writes that drop every range from the one that starts after `range_start`, at
    /// `range_start_height`, with the records of their blocks.
    fn range_drops_from(&self, range_start: BlockHash, range_start_height: Height) -> Vec<WriteOp> {
        let mut ops = Vec::new();
        let (mut range_start, mut range_start_height) = (range_start, range_start_height);
        while let Some(range) = self.storage.proven_range(range_start) {
            ops.push(WriteOp::DeleteProvenRange { after: range_start });
            if range.last_height <= range_start_height {
                // Not a range that goes forward: nothing follows it.
                break;
            }
            // The blocks are still on the current chain: a reorg disconnects from the head
            // down, and drops a range at the first of its blocks that goes.
            ops.extend(
                (range_start_height.0 + 1..=range.last_height.0)
                    .filter_map(|height| self.chain.main_chain_at(Height(height)))
                    .map(|block_hash| WriteOp::DeleteBlockRecords { block_hash }),
            );
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        ops
    }

    /// One range of a listing, the one at `index`, which starts after the block `range_start`
    /// at `range_start_height`: its row with the digest of its entries, and the records of
    /// each of its blocks. The entries are derived from the keys each block's transaction list
    /// names (design §8.3).
    fn derive_range(
        &self,
        verifier: &dyn ProofVerifier,
        index: usize,
        range_start: BlockHash,
        range_start_height: Height,
        listed_range: &ListedRange,
    ) -> Result<DerivedRange, ExtendProvenChainError> {
        let last_height = self
            .chain
            .get(listed_range.last)
            .map(|stored| stored.height)
            .filter(|height| {
                *height > range_start_height && self.chain.is_on_main_chain(listed_range.last)
            })
            .ok_or(ExtendProvenChainError::RangeNotOnChain { index })?;
        let mut records_left = listed_range.records.as_slice();
        let mut blocks = Vec::new();
        for height in range_start_height.0 + 1..=last_height.0 {
            let block_hash = self
                .chain
                .main_chain_at(Height(height))
                .expect("a height at or below a block of the current chain");
            let tx_list = self
                .storage
                .block_txs(block_hash)
                .expect("a stored block's transaction list is stored with it");
            let (records, rest) = records_left
                .split_at_checked(tx_list.len())
                .ok_or(ExtendProvenChainError::RecordCount { index })?;
            records_left = rest;
            // A covered record names exactly the keys the block lists for the transaction, as
            // executing the block found them under the policies in force at its point.
            let signer_keys = self.storage.block_signer_keys(block_hash).expect(
                "a block of the current chain above genesis has the keys that signed its \
                 transactions, written when it connected",
            );
            assert_eq!(
                signer_keys.len(),
                tx_list.len(),
                "a block's signer keys are one per transaction, as execution wrote them"
            );
            for ((entry, record), signer_keys) in tx_list.iter().zip(records).zip(signer_keys) {
                check_record(*record, signer_keys).map_err(|NotTheSigners { signer_keys }| {
                    ExtendProvenChainError::NotTheListedKeys {
                        tx_hash: entry.tx_hash,
                        signer_keys,
                    }
                })?;
            }
            if let Some((entry, _)) = tx_list.iter().zip(records).find(|(entry, record)| {
                **record == AuthorizationRecord::NotCovered
                    && self.storage.required_proof(entry).is_some()
            }) {
                return Err(ExtendProvenChainError::NotCoveredWithoutSignature {
                    tx_hash: entry.tx_hash,
                });
            }
            // The entries are of the keys the block lists, whichever copy the node holds.
            blocks.push((block_hash, tx_list, records));
        }
        if !records_left.is_empty() {
            return Err(ExtendProvenChainError::RecordCount { index });
        }
        DerivedRange::derive(
            verifier,
            index,
            range_start,
            (listed_range.last, last_height),
            blocks
                .iter()
                .map(|(block_hash, tx_list, records)| RangeBlock {
                    block_hash: *block_hash,
                    tx_list,
                    records,
                }),
        )
    }

    /// The output of the chain proof that ends where the node's proven chain does; `None` for
    /// a node with no range. It is the output of the node's latest chain proof when that one
    /// ends there, and otherwise the output of its last checkpoint, or none at genesis, with
    /// the digests of the ranges after it folded on: one read per range, of as many ranges as
    /// the proven chain holds past that checkpoint.
    pub(crate) fn output_at_proven_end(&self, verifier: &dyn ProofVerifier) -> Option<ProofOutput> {
        let head = self.proven_head;
        if let Some(chain_proof) = self.storage.chain_proof()
            && chain_proof.last == head.end
        {
            return Some(chain_proof.output);
        }
        let (mut output, mut range_start) = last_checkpoint(&self.storage).map_or_else(
            || (None, self.chain.genesis_hash()),
            |checkpoint| (Some(checkpoint.output), checkpoint.last),
        );
        while range_start != head.end {
            let range = self.storage.proven_range(range_start).expect(
                "the proven chain ends at the last of the ranges that follow one another from \
                 the last checkpoint, or from genesis",
            );
            output = Some(folded(verifier, output, range.digest));
            range_start = range.last;
        }
        output
    }

    /// The writes that drop the checkpoints a node stops keeping when it makes a new one
    /// (design §8.7): for a node set to keep at most some ([`NodeConfig::checkpoint_cap`]),
    /// its oldest, so that with the new one it holds the cap at most. None for a node that
    /// keeps every checkpoint. The checkpoint before the new one always stays: a reorg that
    /// reverts the new one leaves the node a proof to serve its ranges under.
    ///
    /// [`NodeConfig::checkpoint_cap`]: crate::config::NodeConfig::checkpoint_cap
    fn checkpoint_drops_at_a_new_checkpoint(&self) -> Vec<WriteOp> {
        let Some(cap) = self.config.checkpoint_cap else {
            return Vec::new();
        };
        // The new checkpoint is one of those the cap counts.
        let num_others_kept = cap
            .get()
            .checked_sub(1)
            .expect("a cap is at least two checkpoints");
        self.storage
            .checkpoint_heights()
            .into_iter()
            .rev()
            .skip(num_others_kept)
            .map(|last_height| WriteOp::DeleteCheckpoint { last_height })
            .collect()
    }

    /// Design §8.5, serving `GetProvenRanges(after)`: the ranges of the node's proven chain
    /// from the one that starts after `after` to the next checkpoint it holds, or to its
    /// latest chain proof if no checkpoint lies ahead, with their records and that proof; the
    /// first of them without the proof where one reply does not hold them all; nothing if it
    /// cannot list that.
    pub(crate) fn on_get_proven_ranges(&mut self, peer: PeerId, after: BlockHash) {
        let reply = self
            .proven_ranges_after(after)
            .unwrap_or(ProvenRangesReply::Nothing);
        self.send(peer, Message::ProvenRanges(reply));
    }

    /// Design §8.5, serving `GetRangeDigests(after)`: the digest of each range of the node's
    /// proven chain from the one that starts after `after` to the next checkpoint it holds,
    /// or to its latest chain proof if no checkpoint lies ahead, and that proof; nothing if
    /// it cannot list exactly that within a reply.
    pub(crate) fn on_get_range_digests(&mut self, peer: PeerId, after: BlockHash) {
        let reply = self
            .range_digests_after(after, MAX_RANGE_DIGESTS_PER_REPLY)
            .map_or(RangeDigestsReply::Nothing, RangeDigestsReply::Digests);
        self.send(peer, Message::RangeDigests(reply));
    }

    /// The reply [`Self::on_get_proven_ranges`] sends; `None` where the node has nothing to
    /// list. A node that dropped the checkpoint an interval ended at (design §8.7) holds no
    /// proof nearer than the one after it, and the ranges up to that one may pass what the
    /// asker takes in one reply: it refuses a listing of more entries than an interval's, as
    /// its sender's fault. The node then sends the ranges that fit, without the proof. It
    /// reads at most the ranges and the records of one reply, and of one range more.
    fn proven_ranges_after(&self, after: BlockHash) -> Option<ProvenRangesReply> {
        let (after_height, end) = self.next_proof_after(after)?;
        let mut ranges = Vec::new();
        let mut listed = IntervalSize::EMPTY;
        let (mut range_start, mut range_start_height) = (after, after_height);
        while range_start != end.last {
            let range = self.range_toward(&end, range_start, range_start_height)?;
            let mut records = Vec::new();
            for height in range_start_height.0 + 1..=range.last_height.0 {
                let block_hash = self.storage.main_chain_at(Height(height))?;
                records.extend(self.storage.block_records(block_hash)?);
            }
            // Counts past `u64::MAX` are past every cap of a reply.
            let Some(with_range) = listed
                .checked_plus(IntervalSize {
                    num_ranges: 1,
                    num_records: count_of(records.len()),
                    num_entries: range.num_entries,
                })
                .filter(IntervalSize::fits_one_reply)
            else {
                // A range a node wrote came in one reply, so the first always fits.
                return ListedRanges::new(ranges)
                    .ok()
                    .map(ProvenRangesReply::WithoutProof);
            };
            listed = with_range;
            ranges.push(ListedRange {
                last: range.last,
                records,
            });
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        RangeListing::new(ranges, end.format, end.proof)
            .ok()
            .map(ProvenRangesReply::Ranges)
    }

    /// The listing [`Self::on_get_range_digests`] sends, of at most `max_digests` digests;
    /// `None` where the node has none to send, which includes more ranges up to its next
    /// proof than that. It reads the row of each range and the current chain's block at its
    /// end, of at most `max_digests` ranges.
    fn range_digests_after(&self, after: BlockHash, max_digests: usize) -> Option<DigestListing> {
        let (after_height, end) = self.next_proof_after(after)?;
        let mut digests = Vec::new();
        let (mut range_start, mut range_start_height) = (after, after_height);
        while range_start != end.last {
            if digests.len() == max_digests {
                return None;
            }
            let range = self.range_toward(&end, range_start, range_start_height)?;
            digests.push(range.digest);
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        DigestListing::new(digests, end.format, end.proof).ok()
    }

    /// The height of `after` and the proof the node serves the ranges after it under: the
    /// first checkpoint it holds that ends past `after`, or its latest chain proof if no
    /// checkpoint lies ahead. `None` if `after` is not a block of its current chain, or it
    /// holds no proof that ends past it.
    fn next_proof_after(&self, after: BlockHash) -> Option<(Height, ChainProof)> {
        let after_height = self.chain.get(after)?.height;
        if !self.is_on_current_chain(after, after_height) {
            return None;
        }
        let next_checkpoint = self
            .storage
            .checkpoint_heights()
            .into_iter()
            .find(|last_height| *last_height > after_height)
            .and_then(|last_height| self.storage.checkpoint(last_height));
        let end = next_checkpoint.or_else(|| {
            self.storage
                .chain_proof()
                .filter(|chain_proof| chain_proof.last_height > after_height)
        })?;
        Some((after_height, end))
    }

    /// The range that starts after the block `range_start`, at `range_start_height`, if it is
    /// one the node serves under the proof `end`: it goes forward, ends on the current chain,
    /// and does not pass the proof's end.
    fn range_toward(
        &self,
        end: &ChainProof,
        range_start: BlockHash,
        range_start_height: Height,
    ) -> Option<ProvenRange> {
        self.storage.proven_range(range_start).filter(|range| {
            range.last_height > range_start_height
                && range.last_height <= end.last_height
                && self.is_on_current_chain(range.last, range.last_height)
        })
    }

    /// Whether the current chain's block at `height` is `block_hash`.
    fn is_on_current_chain(&self, block_hash: BlockHash, height: Height) -> bool {
        self.storage.main_chain_at(height) == Some(block_hash)
    }
}

/// Whether [`PROVEN_RANGES_ASK_INTERVAL_SECS`] have passed at `now` since `asked_at`, both in
/// seconds since the Unix epoch.
const fn ask_interval_passed(asked_at: u64, now: u64) -> bool {
    now >= asked_at.saturating_add(PROVEN_RANGES_ASK_INTERVAL_SECS)
}

#[cfg(test)]
#[path = "fast_sync_test.rs"]
pub(crate) mod fast_sync_test;
