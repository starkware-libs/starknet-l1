//! Fast sync (design §8): what a node serves of its proven chain, and how that chain grows over
//! blocks the node already holds on its current chain, from a prover's listings or from those
//! it asks its peers for. Part of [`Node`]. Syncing an interval of blocks the node does not
//! hold yet is the `interval_sync` module.
//!
//! A peer's ranges come with the chain proof that ends at the last of them, or, where the
//! peer's chain proof ends further than one reply of ranges reaches, without it. The node then
//! asks the peer for the digests of the ranges up to that proof, has the proof verified with
//! them ([`ProofAhead`]), and takes the ranges a reply at a time, each checked against its
//! digest and written as it comes.

use core::fmt;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::chain::ChainIndex;
use crate::chain_proof::ChainProof;
use crate::hash::BlockHash;
use crate::interval_size::{IntervalSize, MAX_INTERVAL_TXS};
use crate::message::Message;
use crate::node::interval_sync::{INTERVAL_REPLY_TIMEOUT_SECS, MAX_INTERVAL_BLOCKS};
use crate::node::{Action, DisconnectReason, Node};
use crate::proof_check::ProofCheckId;
use crate::proof_coverage::{covered_entries, is_covered};
use crate::proven_range::ProvenRange;
use crate::proven_ranges_reply::{ListedRanges, ProvenRangesReply, RangeListing};
use crate::range_digests_reply::{DigestListing, MAX_RANGE_DIGESTS_PER_REPLY, RangeDigestsReply};
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{MAX_INTERVAL_ENTRIES, ProofBytes, ProofOutput};
use tracing::error;

/// `PROOF_REQUEST_TIMEOUT` of design §8.10: how long a peer has to answer a request for proven
/// ranges before the node asks another.
pub const PROOF_REQUEST_TIMEOUT_SECS: u64 = 5;

/// `PROVEN_RANGES_ASK_INTERVAL` of design §8.10: how long a node waits before it asks a peer,
/// or another peer at its address, for proven ranges again, after a reply that did not
/// extend its proven chain or none at all.
pub const PROVEN_RANGES_ASK_INTERVAL_SECS: u64 = 10;

/// The number of transactions whose list entries, once read, end a tick's walk to replace
/// signatures at the end of the range it is in (design §8.7): a tick reads ranges whole, so
/// it reads this many and at most one range more. A local bound on the work of a tick: a node
/// set to replace them over a long proven chain goes through it a few ticks at a time.
pub(crate) const REPLACE_SIGNATURES_TXS_PER_TICK: usize = 8_192;

/// What a request asks a peer for of its proven chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProvenChainPart {
    /// The ends of its ranges: `GetProvenRanges`, answered by `ProvenRanges`.
    Ranges,
    /// The digests of its ranges up to its chain proof's end: `GetRangeDigests`, answered by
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

/// Where a node's proven chain ends. Kept in memory and rebuilt from the storage at a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProvenHead {
    /// The last block of the node's last range; genesis for a node with no range.
    pub end: BlockHash,
    /// The height of `end`.
    pub end_height: Height,
}

impl ProvenHead {
    /// The proven head the rows of `storage` give, on the chain of `chain`: the end of the
    /// ranges that follow one another from the end of the node's chain proof, or from genesis
    /// for a node that holds none.
    pub(crate) fn from_storage(storage: &impl Storage, chain: &ChainIndex) -> Self {
        let (mut end, mut end_height) = held_proof_end(storage, chain);
        while let Some(range) = storage.proven_range(end) {
            // Rows that do not go forward are not a chain of ranges: stop at the last that
            // does.
            if range.last_height <= end_height {
                break;
            }
            (end, end_height) = (range.last, range.last_height);
        }
        Self { end, end_height }
    }
}

/// The block the node's chain proof ends at, with its height; genesis for a node that holds no
/// chain proof.
fn held_proof_end(storage: &impl Storage, chain: &ChainIndex) -> (BlockHash, Height) {
    storage.chain_proof().map_or_else(
        || (chain.genesis_hash(), Height::GENESIS),
        |chain_proof| (chain_proof.last, chain_proof.last_height),
    )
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
    /// The range at `index` has no entry: no proof covers it, and a prover closes no such
    /// range (design §8.4).
    EmptyRange { index: usize },
    /// The listing has more entries than [`MAX_INTERVAL_ENTRIES`]: `num_entries` of them.
    TooManyEntries { num_entries: u64 },
    /// The blocks of the listing's ranges have more transactions than [`MAX_INTERVAL_TXS`]:
    /// at least `num_txs` of them. The node stops at the block that passes the cap.
    TooManyTxs { num_txs: u64 },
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
            Self::EmptyRange { index } => write!(formatter, "range {index} has no entry"),
            Self::TooManyEntries { num_entries } => write!(
                formatter,
                "{num_entries} entries, over the {MAX_INTERVAL_ENTRIES} of an interval"
            ),
            Self::TooManyTxs { num_txs } => write!(
                formatter,
                "{num_txs} transactions, over the {MAX_INTERVAL_TXS} of an interval"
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
            | Self::EmptyRange { .. }
            | Self::TooManyEntries { .. }
            | Self::TooManyTxs { .. }
            | Self::NotTheDigestSent { .. }
            | Self::ProofRejected => true,
            Self::NoVerifier
            | Self::NotAtProvenEnd { .. }
            | Self::ProvenEndNotOnChain { .. }
            | Self::RangeNotOnChain { .. } => false,
        }
    }
}

/// A count of items held in memory, as the `u64` the stored rows and the interval sizes use.
pub(crate) fn count_of(num_items: usize) -> u64 {
    u64::try_from(num_items).expect("a count of items in memory fits a u64")
}

/// The transactions of a reply's blocks once `num_block_txs` follow `num_txs` counted before.
///
/// # Errors
///
/// [`ExtendProvenChainError::TooManyTxs`] past [`MAX_INTERVAL_TXS`]. No peer sends the count,
/// so a node keeps it as it reads the blocks and stops there.
pub(crate) fn count_interval_txs(
    num_txs: u64,
    num_block_txs: usize,
) -> Result<u64, ExtendProvenChainError> {
    let num_txs = num_txs
        .checked_add(count_of(num_block_txs))
        .expect("a count within the cap and one block's transactions are far under u64::MAX");
    if num_txs > MAX_INTERVAL_TXS {
        return Err(ExtendProvenChainError::TooManyTxs { num_txs });
    }
    Ok(num_txs)
}

/// The range at `index` of a reply, which starts after the block `after` and ends at `last`,
/// as its blocks give it: its row, with the digest of its entries. `tx_lists` are the blocks'
/// transaction lists, in chain order; the entries are those of the covered transactions
/// ([`covered_entries`], design §8.3).
///
/// # Errors
///
/// [`ExtendProvenChainError::EmptyRange`] for a range with no entry.
pub(crate) fn derive_proven_range<'a>(
    verifier: &dyn ProofVerifier,
    index: usize,
    after: BlockHash,
    (last, last_height): (BlockHash, Height),
    tx_lists: impl IntoIterator<Item = &'a [TxListEntry]>,
) -> Result<ProvenRange, ExtendProvenChainError> {
    let mut entries = Vec::new();
    let mut num_txs = 0_usize;
    for tx_list in tx_lists {
        num_txs = num_txs
            .checked_add(tx_list.len())
            .expect("lists held in memory have fewer than usize::MAX entries");
        for entry in tx_list {
            entries.extend(covered_entries(entry, |scheme| {
                verifier.proves_scheme(scheme)
            }));
        }
    }
    // Each entry is of a scheme the format proves, so there is no digest only for no entry.
    let digest = verifier
        .range_digest(&entries)
        .ok_or(ExtendProvenChainError::EmptyRange { index })?;
    Ok(ProvenRange {
        after,
        last,
        last_height,
        num_txs: count_of(num_txs),
        num_entries: count_of(entries.len()),
        digest,
    })
}

/// Checks that `derived_ranges`, the ranges of one reply as the node derived them, hold no more
/// entries than a reply may.
///
/// # Errors
///
/// [`ExtendProvenChainError::TooManyEntries`] for more entries than [`MAX_INTERVAL_ENTRIES`].
pub(crate) fn check_listed_entries(
    derived_ranges: &[ProvenRange],
) -> Result<(), ExtendProvenChainError> {
    let num_entries = derived_ranges
        .iter()
        .try_fold(0_u64, |num_entries, range| {
            num_entries.checked_add(range.num_entries)
        })
        .expect("the entries of a reply's blocks, held in memory, are far under u64::MAX");
    if num_entries > MAX_INTERVAL_ENTRIES {
        return Err(ExtendProvenChainError::TooManyEntries { num_entries });
    }
    Ok(())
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
    derived_ranges: &[ProvenRange],
) -> ChainProof {
    let last = derived_ranges
        .last()
        .expect("a listing holds at least one range");
    ChainProof {
        format,
        last: last.last,
        last_height: last.last_height,
        output,
        proof,
    }
}

/// The writes that extend the proven chain by `derived_ranges`, of which there is at least one,
/// and the proven head once they are written. `chain_proof` is the verified chain proof that
/// ends at the last of them, and takes the place of the one the node holds. It is `None` for
/// ranges under a proof that ends past them ([`ProofAhead`]): the node then keeps the chain
/// proof it holds, which ends below them, until the proven chain reaches the proof ahead. A
/// restart, or a peer that leaves, thus never costs the node the proof it started from.
pub(crate) fn proven_chain_writes(
    derived_ranges: Vec<ProvenRange>,
    chain_proof: Option<ChainProof>,
) -> (Vec<WriteOp>, ProvenHead) {
    let last = derived_ranges
        .last()
        .expect("the proven chain is extended by at least one range");
    let proven_head = ProvenHead {
        end: last.last,
        end_height: last.last_height,
    };
    let ops = derived_ranges
        .into_iter()
        .map(|range| WriteOp::PutProvenRange { range })
        .chain(chain_proof.map(|chain_proof| WriteOp::PutChainProof { chain_proof }))
        .collect();
    (ops, proven_head)
}

/// A listing over blocks the node holds, as the node derived it: what it writes if the
/// listing's proof verifies with `output`.
pub(crate) struct Extension {
    format: u8,
    proof: ProofBytes,
    /// The output the proof must have: the ranges' digests folded onto the output the proven
    /// chain ended with.
    output: ProofOutput,
    derived_ranges: Vec<ProvenRange>,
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
        derived_ranges: &[ProvenRange],
    ) -> Result<RangesProof, ExtendProvenChainError> {
        for (index, derived) in derived_ranges.iter().enumerate() {
            if self.digests.pop_front() != Some(derived.digest) {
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
    /// The node's chain proof, which ends there.
    Held(ChainProof),
    /// No chain proof yet. The node extends its proven chain under a verified proof that
    /// ends past it (design §8.5), and holds that one once the proven chain reaches its end.
    Ahead,
    /// None, and none to wait for: at genesis, and where the proven chain ends at a range
    /// whose chain proof the node does not hold, as after a reorg that reverted the end of
    /// its chain proof. That includes a node whose proof ahead is of a peer that gave no
    /// range under it when last asked.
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
    /// the name the verdict comes back under ([`Self::on_proof_verdict`]).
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
    pub fn on_proof_verdict(
        &mut self,
        check: ProofCheckId,
        verifies: bool,
        now: u64,
    ) -> Option<Result<(), ExtendProvenChainError>> {
        if self.on_interval_proof_verdict(check, verifies, now) {
            return None;
        }
        if let Some(awaited_check) = self.proofs_ahead_awaiting_verdict.remove(&check) {
            self.on_proof_ahead_verdict(check, awaited_check, verifies, now);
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
    fn on_proof_ahead_verdict(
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
        if self.on_interval_proof_ahead_verdict(check, verifies, now) {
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

    /// Where the node's proven chain ends.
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
    /// ([`Self::on_proof_verdict`]) the listing extends the proven chain and that peer is asked
    /// again at once: a reply is one interval, and more may follow. Ranges that come without
    /// a proof wait for one: the node asks the peer for the digests of its ranges up to
    /// its chain proof's end ([`Self::on_range_digests`]). Once it holds that proof ahead, the
    /// peer's ranges extend the proven chain at once, under it, whether they come with a proof
    /// or not ([`Self::extend_under_proof_ahead`]); a reply of that peer that does not extend it
    /// leaves the proof ahead stalled ([`Self::stall_proof_ahead_from`]). A reply that is its
    /// sender's fault ([`ExtendProvenChainError::is_the_listing_s_fault`]) disconnects the peer,
    /// and any other costs it nothing; of those, a proven chain that ends off the current
    /// chain is the node's own broken rule, and is logged.
    pub(crate) fn on_proven_ranges(&mut self, peer: PeerId, reply: ProvenRangesReply, now: u64) {
        if self.on_interval_listing(peer, &reply, now) {
            return;
        }
        let Some(request) = self.take_proven_ranges_request(peer, ProvenChainPart::Ranges) else {
            return;
        };
        let Err(error) = self.take_proven_ranges(peer, request.after, &reply, now) else {
            return;
        };
        if error.is_the_listing_s_fault() {
            self.disconnect(peer, DisconnectReason::InvalidProvenRanges(error), now);
        } else if let ExtendProvenChainError::ProvenEndNotOnChain { proven_end } = error {
            // A reorg drops the ranges it reverts with their blocks (design §8.6), so this is
            // the state breaking its own rule.
            error!(
                target: "producer::chain",
                %proven_end,
                "the proven chain ends off the current chain: no listing extends it"
            );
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
            ProvenRangesReply::Ranges(listing) => (listing.range_ends(), Some(listing)),
            ProvenRangesReply::WithoutProof(ranges) => (ranges.as_slice(), None),
        };
        if let Some(proof_ahead) = self.proof_ahead_from(peer) {
            // The peer lists up to the chain proof it holds now, which may end past the one
            // the node verified: it advanced since. The ranges past it wait for the digests
            // up to the later one.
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
            self.ask_for_extension_verdict(extension, ListingOrigin::Peer(peer));
        } else {
            self.send_proven_ranges_request(peer, ProvenChainPart::Digests, now);
        }
        Ok(())
    }

    /// Design §8.5, a `RangeDigests` reply. One the node does not wait for from this peer is
    /// ignored ([`Self::take_proven_ranges_request`]). The node folds the digests onto the
    /// output its proven chain ends with and asks for the proof to be verified with the
    /// result; once it is ([`Self::on_proof_verdict`]) it keeps the proof and the digests, and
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
                self.ask_for_proof_ahead_verdict(proof_ahead);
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
    /// verdict comes ([`Self::on_proof_verdict`]). Returns the name of that check.
    pub(crate) fn ask_for_proof_ahead_verdict(&mut self, proof_ahead: ProofAhead) -> ProofCheckId {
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
        listed_ranges: &[BlockHash],
    ) -> Result<(), ExtendProvenChainError> {
        let derived_ranges = self.derive_ranges(after, listed_ranges)?;
        check_listed_entries(&derived_ranges)?;
        let proof_ahead = self
            .proof_ahead
            .take()
            .expect("the caller found the proof ahead of the peer that sent the ranges");
        let (chain_proof, proof_ahead) = proof_ahead.matched(&derived_ranges)?.into_parts();
        let (ops, proven_head) = proven_chain_writes(derived_ranges, chain_proof);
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
    /// [`Self::on_proof_verdict`] returns for it.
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
        Ok(self.ask_for_extension_verdict(extension, ListingOrigin::Caller))
    }

    /// Asks for the proof of `extension` to be verified, and keeps the extension until the
    /// verdict comes.
    fn ask_for_extension_verdict(
        &mut self,
        extension: Extension,
        origin: ListingOrigin,
    ) -> ProofCheckId {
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
        let derived_ranges = self.derive_ranges(after, listing.range_ends())?;
        check_listed_entries(&derived_ranges)?;
        Ok(Extension {
            format: listing.format(),
            proof: listing.proof().clone(),
            output: output_after(
                verifier,
                self.output_at_proven_end(verifier),
                derived_ranges.iter().map(|range| range.digest),
            ),
            derived_ranges,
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
        listed_ranges: &[BlockHash],
    ) -> Result<Vec<ProvenRange>, ExtendProvenChainError> {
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
        let mut num_txs = 0;
        for (index, range_end) in listed_ranges.iter().enumerate() {
            let derived = self.derive_range(
                verifier,
                index,
                range_start,
                range_start_height,
                *range_end,
                &mut num_txs,
            )?;
            (range_start, range_start_height) = (derived.last, derived.last_height);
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
        if let Some(index) = extension
            .derived_ranges
            .iter()
            .position(|range| !self.is_on_current_chain(range.last, range.last_height))
        {
            return Err(ExtendProvenChainError::RangeNotOnChain { index });
        }
        let chain_proof = chain_proof_at_end(
            extension.format,
            extension.proof,
            extension.output,
            &extension.derived_ranges,
        );
        let (ops, proven_head) = proven_chain_writes(extension.derived_ranges, Some(chain_proof));
        self.storage.write(ops);
        self.set_proven_head(proven_head);
        Ok(())
    }

    /// Replacing signatures (design §8.7), on a tick, for a node set to replace them.
    pub(crate) fn replace_signatures_tick(&mut self) {
        if self.config.replace_proven_signatures {
            self.replace_signatures(REPLACE_SIGNATURES_TXS_PER_TICK);
        }
    }

    /// Replaces the signatures of each covered entry with the block its range starts after
    /// (design §8.7). One write covers all the ranges after the last one visited (genesis
    /// after a start, or the last range the pruning pass deleted the lists of) through the range
    /// in which the node read the entries of `max_txs` transactions, the proven chain's end, or
    /// the last range before the first with a block whose signatures stay: one the node's
    /// retention keeps them for ([`Retention::signatures`]), or one the finality windows have not
    /// decided. A range goes whole.
    ///
    /// [`Retention::signatures`]: crate::retention::Retention::signatures
    pub(crate) fn replace_signatures(&mut self, max_txs: usize) {
        let retention = self.config.retention;
        // Such a node's pruning pass deletes both at once.
        if retention.signatures() == retention.bodies() {
            return;
        }
        let Some(first_kept) = retention.signatures().first_kept(self.chain.head().height) else {
            return;
        };
        let first_kept = self
            .first_undecided()
            .map_or(first_kept, |height| height.min(first_kept));
        // A node without a verifier cannot tell which entries a proof covers.
        let Some(verifier) = self.proof_verifier.as_deref() else {
            return;
        };
        let (mut range_start, mut range_start_height) = self.replaced_signatures_to;
        let last_pruned = self.storage.prune_floors().last_of_pruned_ranges();
        if last_pruned > range_start_height {
            range_start = self
                .chain
                .main_chain_at(last_pruned)
                .expect("the pruning pass deletes blocks below the head");
            range_start_height = last_pruned;
        }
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
                let tx_list = self
                    .storage
                    .block_txs(block_hash)
                    .expect("a stored block's transaction list is stored with it");
                num_txs += tx_list.len();
                for entry in tx_list {
                    if is_covered(&entry.keys, |scheme| verifier.proves_scheme(scheme))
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
    /// that ends there; or none, which a node that takes ranges under a proof that ends past
    /// them tells apart from one with no proof to wait for.
    pub fn proven_end_proof(&self) -> ProvenEndProof {
        let held_chain_proof = self
            .storage
            .chain_proof()
            .filter(|chain_proof| chain_proof.last == self.proven_head.end);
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

    /// Takes the node's proven chain back to the end of the chain proof it holds, or to
    /// genesis if it holds none: the ranges after it are dropped. For a prover, which holds no
    /// chain proof to fold the next range onto: it proves those ranges again (design §8.6).
    pub fn rewind_proven_chain_to_held_proof(&mut self) {
        let (start, start_height) = held_proof_end(&self.storage, &self.chain);
        let ops = self.range_drops_from(start, start_height);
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
    /// after it; so does the chain proof if it ends at or above the block. The ranges below
    /// stay: each keeps its digest, so the node computes the output its proven chain then ends
    /// with from genesis, or from its chain proof if that one stays. The caller rebuilds the
    /// proven head once the write is done.
    pub(crate) fn proven_drops_at_disconnect(&self, height: Height) -> Vec<WriteOp> {
        if height > self.proven_head.end_height {
            return Vec::new();
        }
        let mut ops = Vec::new();
        let kept_proof = self
            .storage
            .chain_proof()
            .filter(|chain_proof| chain_proof.last_height < height);
        let (mut range_start, mut range_start_height) = match kept_proof {
            Some(chain_proof) => (chain_proof.last, chain_proof.last_height),
            None => {
                ops.push(WriteOp::DeleteChainProof);
                (self.chain.genesis_hash(), Height::GENESIS)
            }
        };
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
    /// `range_start_height`.
    fn range_drops_from(&self, range_start: BlockHash, range_start_height: Height) -> Vec<WriteOp> {
        let mut ops = Vec::new();
        let (mut range_start, mut range_start_height) = (range_start, range_start_height);
        while let Some(range) = self.storage.proven_range(range_start) {
            ops.push(WriteOp::DeleteProvenRange { after: range_start });
            if range.last_height <= range_start_height {
                // Not a range that goes forward: nothing follows it.
                break;
            }
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        ops
    }

    /// One range of a listing, the one at `index`, which starts after the block `range_start`
    /// at `range_start_height` and ends at the block `range_end`: its row, with the digest of
    /// its entries, derived from the keys each block's transaction list names (design §8.3).
    /// `num_txs` counts the transactions of the listing's ranges so far, and grows by this
    /// one's.
    fn derive_range(
        &self,
        verifier: &dyn ProofVerifier,
        index: usize,
        range_start: BlockHash,
        range_start_height: Height,
        range_end: BlockHash,
        num_txs: &mut u64,
    ) -> Result<ProvenRange, ExtendProvenChainError> {
        let last_height = self
            .chain
            .get(range_end)
            .map(|stored| stored.height)
            .filter(|height| *height > range_start_height && self.chain.is_on_main_chain(range_end))
            .ok_or(ExtendProvenChainError::RangeNotOnChain { index })?;
        let mut tx_lists = Vec::new();
        for height in range_start_height.0 + 1..=last_height.0 {
            let block_hash = self
                .chain
                .main_chain_at(Height(height))
                .expect("a height at or below a block of the current chain");
            let tx_list = self
                .storage
                .block_txs(block_hash)
                .expect("a stored block's transaction list is stored with it");
            *num_txs = count_interval_txs(*num_txs, tx_list.len())?;
            // The entries are of the keys the block lists, whichever copy the node holds.
            tx_lists.push(tx_list);
        }
        derive_proven_range(
            verifier,
            index,
            range_start,
            (range_end, last_height),
            tx_lists.iter().map(Vec::as_slice),
        )
    }

    /// The output of the chain proof that ends where the node's proven chain does; `None` for
    /// a node with no range. It is the output of the chain proof the node holds, or none at
    /// genesis for a node that holds none, with the digests of the ranges after it folded on:
    /// one read per range, of as many ranges as the proven chain holds past that proof.
    pub(crate) fn output_at_proven_end(&self, verifier: &dyn ProofVerifier) -> Option<ProofOutput> {
        let (mut output, mut range_start) = self.storage.chain_proof().map_or_else(
            || (None, self.chain.genesis_hash()),
            |chain_proof| (Some(chain_proof.output), chain_proof.last),
        );
        while range_start != self.proven_head.end {
            let range = self.storage.proven_range(range_start).expect(
                "the proven chain ends at the last of the ranges that follow one another from \
                 the end of the chain proof, or from genesis",
            );
            output = Some(folded(verifier, output, range.digest));
            range_start = range.last;
        }
        output
    }

    /// Design §8.5, serving `GetProvenRanges(after)`: the ranges of the node's proven chain
    /// from the one that starts after `after` to the end of its chain proof, with that proof;
    /// the first of them without the proof where one reply does not hold them all; nothing if
    /// it cannot list that.
    pub(crate) fn on_get_proven_ranges(&mut self, peer: PeerId, after: BlockHash) {
        let reply = self
            .proven_ranges_after(after, count_of(MAX_INTERVAL_BLOCKS))
            .unwrap_or(ProvenRangesReply::Nothing);
        self.send(peer, Message::ProvenRanges(reply));
    }

    /// Design §8.5, serving `GetRangeDigests(after)`: the digest of each range of the node's
    /// proven chain from the one that starts after `after` to the end of its chain proof, and
    /// that proof; nothing if it cannot list exactly that within a reply.
    pub(crate) fn on_get_range_digests(&mut self, peer: PeerId, after: BlockHash) {
        let reply = self
            .range_digests_after(after, MAX_RANGE_DIGESTS_PER_REPLY)
            .map_or(RangeDigestsReply::Nothing, RangeDigestsReply::Digests);
        self.send(peer, Message::RangeDigests(reply));
    }

    /// The reply [`Self::on_get_proven_ranges`] sends; `None` where the node has nothing to
    /// list. The ranges up to the node's one proof may pass what the asker takes in one reply:
    /// it refuses a listing of more entries than an interval's, as its sender's fault, and does
    /// not sync an interval of more than `max_blocks` blocks from proofs. The node then sends
    /// the ranges that fit, without the proof. A first range that spans more blocks than that
    /// by itself is sent all the same: an asker that holds its blocks takes it. The node reads
    /// the row of each range it sends, and of one range more at most.
    fn proven_ranges_after(&self, after: BlockHash, max_blocks: u64) -> Option<ProvenRangesReply> {
        let (after_height, end) = self.chain_proof_past(after)?;
        let mut range_ends = Vec::new();
        let mut listed = IntervalSize::EMPTY;
        let (mut range_start, mut range_start_height) = (after, after_height);
        while range_start != end.last {
            let range = self.range_toward(&end, range_start, range_start_height)?;
            let num_blocks = range
                .last_height
                .0
                .checked_sub(after_height.0)
                .expect("a range toward the proof's end goes forward from `after`");
            // Counts past `u64::MAX` are past every cap of a reply.
            let Some(with_range) = listed
                .checked_plus(IntervalSize {
                    num_ranges: 1,
                    num_txs: range.num_txs,
                    num_entries: range.num_entries,
                })
                .filter(IntervalSize::fits_one_reply)
                .filter(|_| range_ends.is_empty() || num_blocks <= max_blocks)
            else {
                // A range a node wrote came in one reply, so the first always fits.
                return ListedRanges::new(range_ends)
                    .ok()
                    .map(ProvenRangesReply::WithoutProof);
            };
            listed = with_range;
            range_ends.push(range.last);
            (range_start, range_start_height) = (range.last, range.last_height);
        }
        RangeListing::new(range_ends, end.format, end.proof)
            .ok()
            .map(ProvenRangesReply::Ranges)
    }

    /// The listing [`Self::on_get_range_digests`] sends, of at most `max_digests` digests;
    /// `None` where the node has none to send, which includes more ranges up to the end
    /// of its chain proof than that. It reads the row of each range and the current chain's block at its
    /// end, of at most `max_digests` ranges.
    fn range_digests_after(&self, after: BlockHash, max_digests: usize) -> Option<DigestListing> {
        let (after_height, end) = self.chain_proof_past(after)?;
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

    /// The height of `after` and the chain proof the node serves the ranges after it under.
    /// `None` if `after` is not a block of its current chain, if the pruning pass deleted the
    /// bodies of the block after it or is to, being inside its range, or if it holds no proof
    /// that ends past `after`. A node that asks for the ranges may lack their blocks, and
    /// fetches those from the peer that listed them.
    fn chain_proof_past(&self, after: BlockHash) -> Option<(Height, ChainProof)> {
        let after_height = self.chain.get(after)?.height;
        if !self.is_on_current_chain(after, after_height)
            || after_height < self.storage.prune_floors().last_of_pruned_ranges()
        {
            return None;
        }
        let chain_proof = self
            .storage
            .chain_proof()
            .filter(|chain_proof| chain_proof.last_height > after_height)?;
        Some((after_height, chain_proof))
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
