//! The prover that follows a chain (design §8.9): it takes each block of its node's chain that
//! is deep enough into a range, closes ranges by the [`RangePolicy`], has the proving workers
//! prove them, folds each range's proof onto the chain proof, and gives its node the result,
//! which the node verifies like any other listing, stores and serves.
//!
//! Closed ranges are proven in parallel, as many at once as the prover is told. Their proofs
//! are folded onto the chain proof in chain order, one fold per range, and the node's proven
//! chain grows by one range each time.

use core::fmt;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::AuthorizationEntry;
use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_net::service::{NodeHandle, ServiceStopped};
use starknet_pq_p2p::authorization_record::AuthorizationRecord;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::node::{ExtendProvenChainError, ProvenEndProof};
use starknet_pq_p2p::proven_ranges_reply::{ListedRange, RangeListing};
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{Height, NetworkId};
use starknet_pq_proof_verifier::{AuthorizationVerifier, ProofFormat};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tracing::{error, info};

use crate::block_authorizations::{BlockAuthorizations, block_authorizations};
use crate::chain_proof_window::{ChainProofWindow, HeldChainProof};
use crate::range_policy::{NextBlock, RangePolicy, RecordsRoom, records_room};
use crate::worker_pool::{FinishedProof, WorkerPool};
use crate::worker_protocol::{JobId, NotProvenReason, ProofToCombine};

/// The scheme whose signatures the circuit verifies (design §8.1): the transactions a proof
/// covers.
pub const PROVEN_SCHEME: SignatureScheme = SignatureScheme::SlhBlake2s128s;

/// How often a prover looks at its node's chain when it does not say.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long a prover waits after a range failed before it starts it again when it does not say.
pub const DEFAULT_FAILURE_BACKOFF: Duration = Duration::from_secs(30);
/// Closed ranges that wait for their proofs at once when a prover does not say.
pub const DEFAULT_RANGES_IN_FLIGHT: usize = 16;
/// Most closed ranges a prover lets wait for their proofs at once.
pub const MAX_RANGES_IN_FLIGHT: usize = 1_024;
/// `PROVER_REORG_DEPTH` of design §8.10 when a prover does not say.
pub const DEFAULT_REORG_DEPTH: u64 = 100;

/// A prover on a node: what [`ChainProver::run`] needs.
pub struct ChainProver {
    /// The node's handle. The node must have a verifier of `format`'s proofs: it verifies
    /// the prover's listings before it keeps them.
    pub handle: NodeHandle,
    /// Network used when computing the signed transaction hashes.
    pub network: NetworkId,
    /// The proving workers.
    pub pool: WorkerPool,
    pub policy: RangePolicy,
    pub format: ProofFormat,
    /// Closed ranges that wait for their proofs at once, at least 1.
    pub max_ranges_in_flight: usize,
    /// Blocks back from the head for which the prover keeps, in memory, the chain proof at
    /// every range end, and the last one at or before them, to resume from after a reorg
    /// (design §8.6).
    pub reorg_depth: u64,
    /// The time between two looks at the chain.
    pub poll_interval: Duration,
    /// The wait before a range that was not proven, or a fold that failed, is given to the
    /// workers again, and after a listing the node refused: such a failure is a fault, and
    /// proving again at once would keep the workers busy for nothing.
    pub failure_backoff: Duration,
}

impl ChainProver {
    /// Proves ranges until the node stops.
    ///
    /// # Panics
    ///
    /// If `max_ranges_in_flight` is zero: such a prover would take no block, and say nothing.
    pub async fn run(self) -> ProverStopped {
        assert!(
            self.max_ranges_in_flight >= 1,
            "a prover lets at least one closed range wait for its proof"
        );
        let mut work = Work::default();
        loop {
            let pace = match self.step(&mut work).await {
                Ok(pace) => pace,
                Err(stopped) => return stopped,
            };
            match (pace, work.closed.front_mut()) {
                // The first proof due can arrive before the next look at the chain.
                (Pace::Poll, Some(first)) => {
                    tokio::select! {
                        () = first.proof.wait() => {}
                        () = tokio::time::sleep(self.poll_interval) => {}
                    }
                }
                (Pace::Poll, None) => tokio::time::sleep(self.poll_interval).await,
                (Pace::Backoff, _) => tokio::time::sleep(self.failure_backoff).await,
            }
        }
    }

    /// One look at the chain: gives the node the listings of the ranges whose proofs are
    /// made, in chain order, then takes every block now deep enough into ranges, closing
    /// those the policy closes, while fewer ranges wait for their proofs than the prover
    /// takes.
    async fn step(&self, work: &mut Work) -> Result<Pace, ProverStopped> {
        let head = self.handle.head().await?;
        let proven_head = self.handle.proven_head().await?;
        let mut end = (proven_head.end, proven_head.end_height);
        if self.handle.main_chain_at(end.1).await? != Some(end.0) {
            // No listing extends such a proven chain (design §8.4): nothing to prove from it.
            self.abandon(work);
            if work.reported_stuck_at != Some(end.0) {
                work.reported_stuck_at = Some(end.0);
                error!(
                    target: "prover",
                    end_height = end.1.0,
                    "the node's proven chain ends at a block that is not on its current chain; \
                     the prover waits until it is, or until the node drops the reverted ranges"
                );
            }
            return Ok(Pace::Poll);
        }
        // The ranges go on only from the end of the node's proven chain and on its current
        // chain: a reorg that took blocks from under them starts them again from that end.
        if work.starts_after().is_some_and(|after| after != end.0)
            || !self.is_on_chain(work).await?
        {
            self.abandon(work);
        }
        if !self.holds_chain_proof_at(work, end).await? {
            return Ok(Pace::Poll);
        }
        while let Some(first) = work.closed.front_mut() {
            if first
                .not_before
                .is_some_and(|not_before| Instant::now() < not_before)
            {
                break;
            }
            first.not_before = None;
            if matches!(first.proof, RangeProof::NotSubmitted) {
                let answer = self
                    .pool
                    .submit(JobId(work.next_job), first.signatures.clone());
                work.next_job += 1;
                first.proof = RangeProof::Pending(answer);
            }
            let Some(ended) = first.proof.take_if_ended() else {
                break;
            };
            let Some(made) = ended else {
                // The pool dropped the range: it was abandoned.
                self.abandon(work);
                return Ok(Pace::Poll);
            };
            let mut closed = work
                .closed
                .pop_front()
                .expect("the range whose proof was just taken");
            let range_end = (closed.last, closed.last_height);
            match self.deliver(work, &mut closed, made).await? {
                Delivered::Folding => {
                    work.closed.push_front(closed);
                    break;
                }
                Delivered::Retry => {
                    closed.not_before = Some(Instant::now() + self.failure_backoff);
                    work.closed.push_front(closed);
                    break;
                }
                Delivered::Kept => {
                    end = range_end;
                    // The head as it is now: the fold and the node's check took time, and a
                    // reorg meanwhile may have left a head below the one this step began with.
                    let head_now = self.handle.head().await?;
                    work.chain_proofs
                        .forget_below(head_now.height, self.reorg_depth);
                }
                Delivered::Abandoned => {
                    self.abandon(work);
                    return Ok(Pace::Poll);
                }
                Delivered::Failed => {
                    self.abandon(work);
                    return Ok(Pace::Backoff);
                }
            }
        }
        let mut range = match work.open.take() {
            Some(range) => range,
            None => OpenRange::starting_after(work.next_start(end)),
        };
        let deep_height = head.height.0.saturating_sub(self.policy.depth);
        loop {
            if work.closed.len() >= self.max_ranges_in_flight {
                break;
            }
            let next_height = range.last_height().plus(1);
            if next_height.0 > deep_height {
                break;
            }
            let Some(block_hash) = self.handle.main_chain_at(next_height).await? else {
                break;
            };
            let Some(stored) = self.handle.header(block_hash).await? else {
                break;
            };
            if stored.header.parent_hash != range.last {
                // A reorg since the range's last block was read; the next step starts again.
                work.open = Some(range);
                self.abandon(work);
                return Ok(Pace::Poll);
            }
            let Some(transactions) = self.handle.block_transactions(block_hash).await? else {
                // A prover proves from the signatures of the copies a block's list names, and
                // its node holds this block without all of them: it synced the block from
                // another prover's proof, or its row of a transaction holds a copy signed by
                // other keys (design item 35).
                if work.reported_stuck_at != Some(block_hash) {
                    work.reported_stuck_at = Some(block_hash);
                    error!(
                        target: "prover",
                        height = next_height.0,
                        "the node holds a block without the signed copies its list names; \
                         the prover cannot prove past it"
                    );
                }
                // What the range holds so far is proven all the same.
                if !range.signatures.is_empty() {
                    range = self.close(work, range);
                }
                break;
            };
            let Some(block_signer_keys) = self.handle.block_signer_keys(block_hash).await? else {
                // The block left the current chain since it was read; the next step starts
                // again.
                work.open = Some(range);
                self.abandon(work);
                return Ok(Pace::Poll);
            };
            if block_signer_keys.len() != transactions.len() {
                return Err(ProverStopped::SignerKeysCount {
                    height: next_height,
                });
            }
            // The record of each transaction, with the keys that signed it as the node found
            // them when it executed the block, and the signatures of each one a proof covers.
            let BlockAuthorizations {
                records: block_records,
                signatures: block_signatures,
            } = block_authorizations(self.network, &transactions, &block_signer_keys);
            match records_room(
                range.records.len(),
                range.signatures.len(),
                transactions.len(),
            ) {
                RecordsRoom::Fits => {}
                RecordsRoom::CloseBefore => {
                    // The block is taken again, by the next range, which it fits: a block
                    // holds far fewer transactions than a listing has records.
                    range = self.close(work, range);
                    continue;
                }
                RecordsRoom::CannotBeListed => {
                    error!(
                        target: "prover",
                        height = next_height.0,
                        num_records = range.records.len(),
                        "the open range holds no signature, and with this block's transactions \
                         it has more records than a listing holds: no listing can hold it"
                    );
                    return Err(ProverStopped::RangeCannotBeListed {
                        height: next_height,
                    });
                }
            }
            match self.policy.next_block(
                usize::try_from(range.num_blocks).unwrap_or(usize::MAX),
                range.signatures.len(),
                block_signatures.len(),
            ) {
                NextBlock::CloseBefore => {
                    // The block is taken again, by the next range.
                    range = self.close(work, range);
                }
                NextBlock::OverSignatureCap => {
                    error!(
                        target: "prover",
                        height = next_height.0,
                        num_signatures = block_signatures.len(),
                        "the block holds more signatures than a range: no range can take it"
                    );
                    return Err(ProverStopped::BlockOverSignatureCap {
                        height: next_height,
                    });
                }
                NextBlock::Add { close } => {
                    range.records.extend(block_records);
                    range.signatures.extend(block_signatures);
                    range.num_blocks += 1;
                    range.last = block_hash;
                    if close {
                        range = self.close(work, range);
                    }
                }
            }
        }
        work.open = Some(range);
        Ok(Pace::Poll)
    }

    /// Whether the prover holds the chain proof that ends at `end`, the end of the node's
    /// proven chain, as the latest of its window (design §8.6). It does at genesis, where
    /// there is none to hold. Where its window has none it reads the node's, which replaces
    /// the window. Where the node has none either it returns `false`. A node that takes its
    /// peers' ranges under a proof it verified, which ends past them (design §8.5), holds
    /// that proof once its proven chain reaches the proof's end: the prover waits for it.
    /// With no such proof to wait for, the prover has the node take the proven chain back to
    /// its last checkpoint, and the next step goes on from there.
    async fn holds_chain_proof_at(
        &self,
        work: &mut Work,
        end: (BlockHash, Height),
    ) -> Result<bool, ProverStopped> {
        if work.chain_proofs.go_back_to(end.0, end.1) {
            return Ok(true);
        }
        if end.1 == Height::GENESIS {
            return Ok(true);
        }
        let end_proof = self.handle.proven_end_proof().await?;
        self.resume_from_end_proof(work, end, end_proof).await
    }

    /// What [`Self::holds_chain_proof_at`] does with `end_proof`, the node's answer about the
    /// chain proof at `end`, once the prover's window has none there.
    async fn resume_from_end_proof(
        &self,
        work: &mut Work,
        end: (BlockHash, Height),
        end_proof: ProvenEndProof,
    ) -> Result<bool, ProverStopped> {
        let waited_for_proof_ahead = std::mem::replace(
            &mut work.waits_for_proof_ahead,
            end_proof == ProvenEndProof::Ahead,
        );
        match end_proof {
            ProvenEndProof::Held(chain_proof) => {
                if chain_proof.format != self.format.tag() {
                    return Err(ProverStopped::OtherFormat {
                        found: chain_proof.format,
                    });
                }
                // What the window holds below is of a chain the prover did not follow to here.
                work.chain_proofs = ChainProofWindow::default();
                work.chain_proofs.push(HeldChainProof {
                    last: chain_proof.last,
                    last_height: chain_proof.last_height,
                    proof_bytes: chain_proof.proof,
                    output: chain_proof.output.0,
                });
                Ok(chain_proof.last == end.0)
            }
            ProvenEndProof::Ahead => {
                self.abandon(work);
                if !waited_for_proof_ahead {
                    info!(
                        target: "prover",
                        end_height = end.1.0,
                        "the node extends its proven chain by its peers' ranges under a proof \
                         that ends past them; the prover waits until the proven chain ends at \
                         that proof"
                    );
                }
                Ok(false)
            }
            ProvenEndProof::NotHeld => {
                self.abandon(work);
                let rewound = self.handle.rewind_proven_chain_to_last_checkpoint().await?;
                info!(
                    target: "prover",
                    from_height = end.1.0,
                    to_height = rewound.end_height.0,
                    "no chain proof is held where the node's proven chain ended; the prover \
                     goes back to the node's last checkpoint and proves the ranges after it \
                     again"
                );
                Ok(false)
            }
        }
    }

    /// Whether the last block of the ranges is still on the current chain, and with it the
    /// rest: each range starts where the one before ends.
    async fn is_on_chain(&self, work: &Work) -> Result<bool, ServiceStopped> {
        let Some((last, last_height)) = work.last_block() else {
            return Ok(true);
        };
        Ok(self.handle.main_chain_at(last_height).await? == Some(last))
    }

    /// Gives up every range: the workers stop proving them.
    fn abandon(&self, work: &mut Work) {
        let num_closed = work.closed.len();
        let open_blocks = work.open.as_ref().map_or(0, |open| open.num_blocks);
        work.closed.clear();
        work.open = None;
        if num_closed == 0 && open_blocks == 0 {
            return;
        }
        self.pool.abandon_before(JobId(work.next_job));
        info!(
            target: "prover",
            num_closed,
            open_blocks,
            "the chain moved under the prover's ranges; starting them again"
        );
    }

    /// Gives the closed `range` to the workers and opens the range after it.
    fn close(&self, work: &mut Work, range: OpenRange) -> OpenRange {
        let last_height = range.last_height();
        let entries = range.signatures.iter().map(TxSignature::entry).collect();
        let proof = self
            .pool
            .submit(JobId(work.next_job), range.signatures.clone());
        work.next_job += 1;
        work.closed.push_back(ClosedRange {
            after: range.after,
            after_height: range.after_height,
            last: range.last,
            last_height,
            signatures: range.signatures,
            entries,
            records: range.records,
            proof: RangeProof::Pending(proof),
            not_before: None,
            fold: None,
        });
        OpenRange::starting_after((range.last, last_height))
    }

    /// Folds the proof of `range`, the first range, onto the chain proof and gives the node
    /// the listing. `made` is how the range's proving ended.
    ///
    /// A failure of the range's own proving, or of its fold, is the range's alone
    /// ([`Delivered::Retry`]): a worker is not trusted, so a proof it did not make, or one
    /// that does not verify, costs the prover that one job again and nothing of the ranges
    /// after it. The range is left ready for its next try: to be given to the workers again,
    /// or holding its proof for the fold.
    async fn deliver(
        &self,
        work: &mut Work,
        range: &mut ClosedRange,
        made: ProvingEnded,
    ) -> Result<Delivered, ProverStopped> {
        let (from_height, to_height) = (range.after_height.0 + 1, range.last_height.0);
        let verifier = AuthorizationVerifier::of_format(self.format);
        let digest = verifier
            .list_output(&range.entries)
            .expect("a closed range holds a signature");
        let range_proof = match made {
            // Whoever takes a worker's proof verifies it (design §8.9).
            Ok(range_proof)
                if verifier
                    .verify_output(range_proof.proof_bytes.as_slice(), &digest)
                    .is_ok() =>
            {
                range_proof
            }
            Ok(_) => {
                error!(
                    target: "prover",
                    from_height,
                    to_height,
                    "a worker's proof of a range does not verify; the range is proven again"
                );
                range.proof = RangeProof::NotSubmitted;
                return Ok(Delivered::Retry);
            }
            Err(reason) => {
                error!(
                    target: "prover",
                    ?reason,
                    from_height,
                    to_height,
                    "a range was not proven; it is given to the workers again"
                );
                range.proof = RangeProof::NotSubmitted;
                return Ok(Delivered::Retry);
            }
        };
        // The time the worker took to fold the range's proof onto the chain proof; `None` for
        // the first range, whose proof is the chain proof.
        let mut folding_time = None;
        // The chain proof that ends at the first range is that range's proof.
        let chain_proof = match work.chain_proofs.latest() {
            None => HeldChainProof {
                last: range.last,
                last_height: range.last_height,
                proof_bytes: range_proof.proof_bytes,
                output: digest.0,
            },
            Some(held) => {
                let output = verifier
                    .combined_output(&starknet_pq_ledger_core::Digest(held.output), &digest);
                // The fold waits for a worker for as long as none is free, or none is
                // connected. The loop does not wait with it past its next look at the chain:
                // it keeps the fold, goes on watching the chain, and comes back to it.
                let mut fold = match range.fold.take() {
                    Some(fold) => fold,
                    None => self.pool.combine(
                        ProofToCombine {
                            proof_bytes: held.proof_bytes.clone(),
                            output: held.output,
                        },
                        ProofToCombine {
                            proof_bytes: range_proof.proof_bytes.clone(),
                            output: digest.0,
                        },
                    ),
                };
                let folded = match tokio::time::timeout(self.poll_interval, &mut fold).await {
                    Ok(folded) => folded,
                    Err(_still_folding) => {
                        range.fold = Some(fold);
                        range.proof = RangeProof::Ended(Some(Ok(range_proof)));
                        return Ok(Delivered::Folding);
                    }
                };
                match folded {
                    Ok(Ok(folded))
                        if verifier
                            .verify_output(folded.proof_bytes.as_slice(), &output)
                            .is_ok() =>
                    {
                        folding_time = Some(folded.proving_time);
                        HeldChainProof {
                            last: range.last,
                            last_height: range.last_height,
                            proof_bytes: folded.proof_bytes,
                            output: output.0,
                        }
                    }
                    // Not folded, folded into a proof that does not verify, or a job the
                    // pool dropped: the fold is tried again, with the range's proof kept.
                    not_folded => {
                        let reason = match not_folded {
                            Ok(Ok(_)) => "the folded proof does not verify".to_string(),
                            Ok(Err(reason)) => format!("{reason:?}"),
                            Err(_) => "the workers dropped the fold".to_string(),
                        };
                        error!(
                            target: "prover",
                            reason,
                            to_height,
                            "a range's proof was not folded onto the chain proof; the fold is \
                             tried again"
                        );
                        range.proof = RangeProof::Ended(Some(Ok(range_proof)));
                        return Ok(Delivered::Retry);
                    }
                }
            }
        };
        let num_proof_bytes = chain_proof.proof_bytes.as_slice().len();
        let num_entries = range.entries.len();
        let listed = vec![ListedRange {
            last: range.last,
            records: range.records.clone(),
        }];
        let listing =
            match RangeListing::new(listed, self.format.tag(), chain_proof.proof_bytes.clone()) {
                Ok(listing) => listing,
                Err(error) => {
                    error!(target: "prover", %error, to_height, "a range does not fit a listing");
                    return Ok(Delivered::Failed);
                }
            };
        match self
            .handle
            .extend_proven_chain(range.after, listing)
            .await?
        {
            Ok(()) => {
                info!(
                    target: "prover",
                    from_height,
                    to_height,
                    num_entries,
                    num_proof_bytes,
                    proving_ms =
                        u64::try_from(range_proof.proving_time.as_millis()).unwrap_or(u64::MAX),
                    folding_ms = ?folding_time.map(|time| time.as_millis()),
                    "range proven and folded onto the chain proof"
                );
                work.chain_proofs.push(chain_proof);
                Ok(Delivered::Kept)
            }
            Err(ExtendProvenChainError::NoVerifier) => Err(ProverStopped::NoVerifier),
            Err(
                ExtendProvenChainError::NotAtProvenEnd { .. }
                | ExtendProvenChainError::ProvenEndNotOnChain { .. }
                | ExtendProvenChainError::RangeNotOnChain { .. },
            ) => {
                info!(target: "prover", to_height, "the chain moved before the range was proven");
                Ok(Delivered::Abandoned)
            }
            Err(refusal) => {
                error!(target: "prover", %refusal, to_height, "the node refused the prover's listing");
                Ok(Delivered::Failed)
            }
        }
    }
}

/// Why [`ChainProver::run`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProverStopped {
    /// The node stopped.
    ServiceStopped,
    /// The node has no verifier, so it keeps no listing.
    NoVerifier,
    /// The node's proven chain ends with a chain proof of the format tagged `found`, which
    /// is not the prover's: the prover was started in another format than the one that
    /// proved this chain, and cannot fold onto its proof.
    OtherFormat { found: u8 },
    /// The open range holds no signature, and its records with those of every transaction
    /// of the block at `height`, covered or not, are more than a listing holds. A range
    /// closes only with a signature (design §8.4) and is listed whole, so no listing can hold
    /// the range that would take this block, and the proven chain cannot pass it.
    RangeCannotBeListed { height: Height },
    /// The block at `height` holds more covered signatures than a range, which is given to
    /// a worker whole, so the proven chain cannot pass it.
    BlockOverSignatureCap { height: Height },
    /// The node holds, for the block at `height`, signer keys that are not one per
    /// transaction: its storage breaks its own rule.
    SignerKeysCount { height: Height },
}

impl fmt::Display for ProverStopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServiceStopped => write!(formatter, "the node stopped"),
            Self::NoVerifier => write!(formatter, "the node has no proof verifier"),
            Self::RangeCannotBeListed { height } => write!(
                formatter,
                "the open range holds no signature, and with the transactions of the block at \
                 height {} it has more records than a listing holds",
                height.0
            ),
            Self::BlockOverSignatureCap { height } => write!(
                formatter,
                "the block at height {} holds more signatures than a range",
                height.0
            ),
            Self::SignerKeysCount { height } => write!(
                formatter,
                "the node's signer keys of the block at height {} are not one per transaction",
                height.0
            ),
            Self::OtherFormat { found } => write!(
                formatter,
                "the node's chain proof is of format {found}, not the prover's"
            ),
        }
    }
}

impl std::error::Error for ProverStopped {}

impl From<ServiceStopped> for ProverStopped {
    fn from(_: ServiceStopped) -> Self {
        Self::ServiceStopped
    }
}

/// The range being filled.
struct OpenRange {
    after: BlockHash,
    after_height: Height,
    /// The range's last block; `after` while it has none.
    last: BlockHash,
    num_blocks: u64,
    /// The signatures of the range's covered transactions, in chain order and block order.
    signatures: Vec<TxSignature>,
    /// The record of each transaction of the range's blocks, in the same order.
    records: Vec<AuthorizationRecord>,
}

impl OpenRange {
    const fn starting_after((after, after_height): (BlockHash, Height)) -> Self {
        Self {
            after,
            after_height,
            last: after,
            num_blocks: 0,
            signatures: Vec::new(),
            records: Vec::new(),
        }
    }

    const fn last_height(&self) -> Height {
        self.after_height.plus(self.num_blocks)
    }
}

/// A range whose last block is in, waiting for its proof.
struct ClosedRange {
    after: BlockHash,
    after_height: Height,
    last: BlockHash,
    last_height: Height,
    /// The signatures the workers prove, kept to give the range to them again if its
    /// proving fails.
    signatures: Vec<TxSignature>,
    /// What its proof states, one entry per signature.
    entries: Vec<AuthorizationEntry>,
    records: Vec<AuthorizationRecord>,
    proof: RangeProof,
    /// After a failure: when the range is next looked at.
    not_before: Option<Instant>,
    /// The fold of the range's proof onto the chain proof, while a worker has not answered
    /// it yet.
    fold: Option<oneshot::Receiver<ProvingEnded>>,
}

/// How a range's proving ended: with its proof, or with why there is none.
type ProvingEnded = Result<FinishedProof, NotProvenReason>;

/// The proof a closed range waits for.
enum RangeProof {
    /// Its proving failed, and the range is not with the workers again yet.
    NotSubmitted,
    Pending(oneshot::Receiver<ProvingEnded>),
    /// The proving ended; `None` if the pool dropped the range, which it does to one that
    /// was abandoned.
    Ended(Option<ProvingEnded>),
}

impl RangeProof {
    /// Returns once the proving that is pending ended, and never for a proof that is not
    /// pending. The answer is kept for [`Self::take_if_ended`].
    async fn wait(&mut self) {
        match self {
            Self::Pending(answer) => {
                let ended = answer.await.ok();
                *self = Self::Ended(ended);
            }
            Self::NotSubmitted | Self::Ended(_) => std::future::pending().await,
        }
    }

    /// How the proving ended, if it has; `Some(None)` for a range the pool dropped.
    fn take_if_ended(&mut self) -> Option<Option<ProvingEnded>> {
        match self {
            Self::Pending(answer) => match answer.try_recv() {
                Ok(ended) => Some(Some(ended)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Closed) => Some(None),
            },
            Self::NotSubmitted => None,
            Self::Ended(ended) => Some(ended.take()),
        }
    }
}

/// What the loop works on, in chain order: each range starts where the one before ends, and
/// the first where the node's proven chain ends.
#[derive(Default)]
struct Work {
    closed: VecDeque<ClosedRange>,
    open: Option<OpenRange>,
    /// The number of the next range given to the workers. It only rises, so that abandoning
    /// every range so far is abandoning the jobs below it.
    next_job: u64,
    /// The chain proofs the prover holds to fold onto: the latest ends where the node's
    /// proven chain does once [`ChainProver::holds_chain_proof_at`] said so, and those
    /// before it are what a reorg can take the proven chain back to.
    chain_proofs: ChainProofWindow,
    /// The block at which the prover last reported that it cannot go on, so that it reports
    /// each once: the next block of the chain, where the node holds it without its
    /// signatures, or the end of the node's proven chain, where that is off the current
    /// chain.
    reported_stuck_at: Option<BlockHash>,
    /// Whether the prover found, the last time it read what the node holds at its proven
    /// chain's end, that the node waits there for a proof that ends past it: so that it says
    /// so once, and not at each look.
    waits_for_proof_ahead: bool,
}

impl Work {
    /// The block the first range starts after; `None` without ranges.
    fn starts_after(&self) -> Option<BlockHash> {
        self.closed
            .front()
            .map(|closed| closed.after)
            .or(self.open.as_ref().map(|open| open.after))
    }

    /// The last block any range holds, with its height; `None` if none holds a block.
    fn last_block(&self) -> Option<(BlockHash, Height)> {
        match &self.open {
            Some(open) if open.num_blocks > 0 => Some((open.last, open.last_height())),
            _ => self
                .closed
                .back()
                .map(|closed| (closed.last, closed.last_height)),
        }
    }

    /// Where the next range starts: after the last closed range, or after `end`, the end of
    /// the node's proven chain, without one.
    fn next_start(&self, end: (BlockHash, Height)) -> (BlockHash, Height) {
        self.closed
            .back()
            .map_or(end, |closed| (closed.last, closed.last_height))
    }
}

/// What the loop does after a step.
enum Pace {
    /// Looks again after the poll interval.
    Poll,
    /// Waits out the failure backoff first.
    Backoff,
}

/// What became of a closed range whose proving ended.
enum Delivered {
    /// The node kept the listing: its proven chain ends at the range's end.
    Kept,
    /// The range's proof is made and its fold onto the chain proof waits for a worker. The
    /// range stays the first, and is looked at again at the next look at the chain.
    Folding,
    /// The range's proving or its fold failed. The range stays the first, to be tried again
    /// after the failure backoff; the ranges after it keep their proofs.
    Retry,
    /// The chain moved under the range.
    Abandoned,
    /// A fault of the prover itself: the node refused its listing for a reason other than
    /// the chain moving, or the range does not make a listing. Every range, not this one
    /// alone, is dropped and started again after the failure backoff.
    Failed,
}

#[cfg(test)]
#[path = "chain_prover_test.rs"]
mod chain_prover_test;
