//! Admission, replacement and expiry in the local transaction pool (design §4.4).

use crate::pool_replacement::{PoolAction, ReplacementBid, ReplacementRefusal};
use starknet_pq_ledger_core::{Action, FeeParams, GasAmount, PolicyRef, SchemeSet};

use crate::authorization_record::RecordSigners;
use crate::hash::TxHash;
use crate::message::Message;
use crate::node::fast_sync::count_of;
use crate::pool::{CheckedBid, PoolEntry};
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::transaction::{Transaction, TxBody, authorization_digest, size_bytes};
use crate::tx_execution::{TxFailure, check_body};
use crate::tx_list_entry::TxListEntry;

use crate::node::{CopySource, Node, NotAdmitted, Offer, Refusal, SubmitOutcome, row_signers};

/// Network-wide admission requirements.
#[derive(Clone, Copy, Debug)]
pub struct AdmissionRules {
    pub signature_schemes: SchemeSet,
    fee_params: FeeParams,
}

impl AdmissionRules {
    /// Validate `body` against the network rules, including the price bounds.
    pub fn check_body(&self, body: &TxBody) -> Result<(), TxFailure> {
        check_body(self.signature_schemes, self.fee_params, body)
    }
}

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Returns the submission outcome for `transaction` when no signature check is needed (§4.4).
    /// `None` means the caller must continue with verification.
    pub fn outcome_before_authorization(
        &mut self,
        transaction: &Transaction,
    ) -> Option<SubmitOutcome> {
        let tx_hash = transaction.tx_hash(self.config.network);
        // As in `admit_submitted`: an exact retry keeps its placement, and a copy with another
        // authorization is judged on its own below.
        if let Some(held) = self.pool.transaction(tx_hash) {
            if held.authorization == transaction.authorization {
                return Some(SubmitOutcome::Pool);
            }
        } else if self.is_stored_or_held(tx_hash) {
            if self.is_included(tx_hash) {
                return Some(SubmitOutcome::AlreadyIncluded);
            }
            // A copy held for a block, or a body stored alone, is offered in this one's place,
            // and its own standing decides.
            return None;
        }
        match self.check_before_signatures(transaction) {
            Ok(())
            // A replacement refusal names the sender's pool transaction, which only a caller
            // with the sender's keys learns.
            | Err(NotAdmitted::Refused(
                Refusal::ReplacementUnderpriced { .. } | Refusal::ReplacementNotAllowed { .. },
            )) => None,
            Err(not_admitted) => {
                if matches!(not_admitted, NotAdmitted::Refused(_)) {
                    self.metrics.txs_refused += 1;
                }
                Some(outcome_not_admitted(not_admitted))
            }
        }
    }

    pub fn admission_rules(&self) -> AdmissionRules {
        AdmissionRules {
            signature_schemes: self.config.signature_schemes,
            fee_params: self.config.fee_params,
        }
    }

    pub(super) fn admit_submitted(
        &mut self,
        transaction: Transaction,
        announce: bool,
        now: u64,
    ) -> SubmitOutcome {
        let tx_hash = transaction.tx_hash(self.config.network);
        let offer = Offer {
            from: None,
            announce,
            seen: now,
        };
        // Only an exact retry can reuse the earlier admission decision. The transaction hash
        // identifies the body alone, so another authorization needs its own checks.
        if let Some(held) = self.pool.transaction(tx_hash) {
            if held.authorization == transaction.authorization {
                return SubmitOutcome::Pool;
            }
            return self.admit_offered(transaction, offer, now);
        }
        // A copy held on a proof alone, outside the current chain, is replaced by this one if
        // its signature verifies, below (design §8.7): its own bytes may verify nothing.
        if self.is_stored_or_held(tx_hash) {
            if self.is_included(tx_hash) {
                return SubmitOutcome::AlreadyIncluded;
            }
            // Held with its authorization: placed as held. Held on a proof alone, which keeps
            // the body only (design §8.7): this copy replaces it below if its signature verifies.
            // Not in the pool (checked above) nor in a block of the current chain. A held copy
            // signed by other keys than this one that is refused for a rule may be a block's
            // copy signed by keys that are not the account's: this copy is then judged on its
            // own (E1 step 3).
            if let Some(held) = self.held_only(tx_hash) {
                let is_other_copy = TxListEntry::of_transaction(&held, self.config.network)
                    != TxListEntry::of_transaction(&transaction, self.config.network);
                let placement = self.offer_held_copy(held, offer);
                if let Err(Refusal::RuleNotMet(_)) = placement {
                    if is_other_copy {
                        // This copy is judged, and counted, in the held one's place.
                        return self.admit_offered(transaction, offer, now);
                    }
                    // Signed by this copy's keys, the held one's refusal is this one's.
                    self.metrics.txs_refused += 1;
                }
                return placement.into();
            }
        }
        self.admit_offered(transaction, offer, now)
    }

    /// The rest of [`Self::admit_submitted`], for a copy judged on its own: its checks, its
    /// authorization and its placement (design §4.4 steps 2 to 5).
    fn admit_offered(&mut self, transaction: Transaction, offer: Offer, now: u64) -> SubmitOutcome {
        let tx_hash = transaction.tx_hash(self.config.network);
        let outcome = match self.check_offered_tx(&transaction) {
            Err(not_admitted) => outcome_not_admitted(not_admitted),
            Ok(()) => self.accept_verified(transaction, offer, now),
        };
        // A request in flight for the transaction is still needed while a pending block misses
        // a copy of it: the peer asked may hold the copy that block lists (design §4.4 step 3),
        // and its answer is awaited, not dropped.
        if !self.pending.misses(tx_hash) {
            self.in_flight.remove(&tx_hash);
        }
        outcome
    }

    /// Checks the body and signature schemes against the network rules (§4.4).
    pub(super) fn check_includable(&self, transaction: &Transaction) -> Result<(), TxFailure> {
        let rules = self.admission_rules();
        rules.check_body(&transaction.body)?;
        transaction
            .authorization
            .check_schemes(rules.signature_schemes)
            .map_err(|_| TxFailure::DisabledScheme)
    }

    /// Fast sync can check a body without its authorization (design §8.7).
    pub(super) fn is_body_includable(&self, body: &TxBody) -> bool {
        self.admission_rules().check_body(body).is_ok()
    }

    /// Returns the gas required at the current head or the reason for refusal.
    /// A later release or policy activation can change eligibility before inclusion.
    pub(super) fn check_state(&self, transaction: &Transaction) -> Result<GasAmount, Refusal> {
        match self.executor.check_action_at_head(
            &self.storage,
            &self.config.execution_params(),
            self.chain.head_timestamp(),
            &transaction.body,
            &transaction.authorization.signers(),
        ) {
            Ok(outcome) => Ok(outcome.gas),
            Err(TxFailure::Nonce { expected, found }) if found < expected => {
                Err(Refusal::NonceTooLow {
                    expected_nonce: expected,
                })
            }
            Err(TxFailure::Nonce { expected, .. }) => Err(Refusal::NonceTooHigh {
                expected_nonce: expected,
            }),
            Err(TxFailure::Balance) => Err(Refusal::InsufficientFunds),
            Err(failure) => Err(Refusal::RuleNotMet(failure)),
        }
    }

    /// Checks whether `transaction` meets the admission rules, including signature validity (§4.4).
    pub(super) fn check_offered_tx(
        &mut self,
        transaction: &Transaction,
    ) -> Result<(), NotAdmitted> {
        if let Err(not_admitted) = self.check_before_signatures(transaction) {
            if matches!(not_admitted, NotAdmitted::Refused(_)) {
                self.metrics.txs_refused += 1;
            }
            return Err(not_admitted);
        }
        if !self.authorization_verifies(transaction) {
            self.metrics.invalid_signatures += 1;
            return Err(NotAdmitted::InvalidSignature);
        }
        Ok(())
    }

    /// Checks the network rules for `transaction`. An exact match for a pending block
    /// entry is exempt from checks against the current head and pool (§4.4).
    fn check_before_signatures(&mut self, transaction: &Transaction) -> Result<(), NotAdmitted> {
        self.check_includable(transaction)
            .map_err(NotAdmitted::NeverIncludable)?;
        // A copy a pending block lists skips the state checks, since the block may hold its
        // sender's earlier transactions.
        let entry = TxListEntry::of_transaction(transaction, self.config.network);
        if !self.pending.lists_entry(&entry)
            && let Err(refusal) = self.check_state_and_replacement(transaction, entry.tx_hash)
        {
            return Err(NotAdmitted::Refused(refusal));
        }
        Ok(())
    }

    /// Checks eligibility at the head and any required replacement bid.
    fn check_state_and_replacement(
        &mut self,
        transaction: &Transaction,
        tx_hash: TxHash,
    ) -> Result<(), Refusal> {
        self.check_state(transaction)?;
        // A new authorization for a known body does not bid against itself.
        if let Some(id) = self.pool.of_sender(transaction.sender())
            && id != tx_hash
        {
            self.replacement(&transaction.body, id)?;
        }
        Ok(())
    }

    /// Compare bids at the same head. A stale incumbent yields to any valid replacement.
    fn replacement(&mut self, body: &TxBody, id: TxHash) -> Result<(), Refusal> {
        let head = self.chain.head().hash;
        let forbidden_replacement = Refusal::ReplacementNotAllowed { pool_tx_hash: id };
        let cached = self.pool.get(id).and_then(|entry| entry.checked_bid);
        let policy_state = self.account_policy_state(body.sender);
        let active = policy_state
            .active
            .as_ref()
            .map_or(PolicyRef::Initial, PolicyRef::Stored);
        let bid = |body: &TxBody| {
            let action = match &body.action {
                Action::Transfer {
                    triplet_index: index,
                    ..
                } => PoolAction::Transfer(
                    active
                        .transfer_triplets()
                        .get(usize::from(index.get()))?
                        .delay(),
                ),
                Action::ChangePolicy {
                    triplet_index: index,
                    ..
                } => PoolAction::ChangePolicy(
                    active
                        .change_policy_triplets()
                        .get(usize::from(index.get()))?
                        .delay(),
                ),
                Action::Alert { .. } => PoolAction::Alert,
            };
            Some(ReplacementBid {
                action,
                price: body.price,
            })
        };
        let old = if let Some(checked) = cached.filter(|checked| checked.head == head) {
            checked.bid
        } else {
            let incumbent = self.pool.transaction(id).expect("pooled incumbent");
            let old = if self.check_state(incumbent).is_ok() {
                Some(bid(&incumbent.body).ok_or(forbidden_replacement)?)
            } else {
                None
            };
            self.pool.record_bid(id, CheckedBid { head, bid: old });
            old
        };
        let Some(old) = old else {
            return Ok(());
        };
        bid(body)
            .ok_or(forbidden_replacement)?
            .replaces(
                old,
                self.config.replace_bump_percent,
                self.config.fee_params.max_price(),
            )
            .map_err(|reason| match reason {
                ReplacementRefusal::NotAllowed => forbidden_replacement,
                ReplacementRefusal::Underpriced => {
                    Refusal::ReplacementUnderpriced { pool_tx_hash: id }
                }
            })
    }

    /// Check every signature over the same network-bound digest.
    pub(super) fn authorization_verifies(&mut self, transaction: &Transaction) -> bool {
        let id = transaction.tx_hash(self.config.network);
        let key = (id, authorization_digest(transaction));
        if self.valid_signatures.contains(&key) {
            return true;
        }
        if self.invalid_signatures.contains(&key) {
            return false;
        }
        self.metrics.signatures_verified += count_of(transaction.num_signatures());
        let signatures_valid = transaction
            .authorization
            .verify_signatures(&id, self.config.signature_schemes)
            .is_ok();
        if signatures_valid {
            self.valid_signatures.insert(key);
        } else {
            self.invalid_signatures.insert(key);
        }
        signatures_valid
    }

    /// E1 for a transaction whose authorization verified: the hold for the pending blocks that
    /// list it, those blocks' validation, and its place against the state.
    pub(super) fn accept_verified(
        &mut self,
        transaction: Transaction,
        offer: Offer,
        now: u64,
    ) -> SubmitOutcome {
        let entry = TxListEntry::of_transaction(&transaction, self.config.network);
        let tx_hash = entry.tx_hash;
        // A copy held as its body alone gives way to this one, whose signature verified
        // (design §8.7): it is then pooled and served like any verified transaction.
        if self.storage.proven_signers(tx_hash) == Some(entry.signers()) {
            self.storage.write(vec![WriteOp::PutTx {
                tx_hash,
                transaction: transaction.clone(),
            }]);
        }
        // A copy a pending block lists, signed by the keys the block names, is held for that
        // block's validation (design §4.4 step 3). It reaches disk with a stored block.
        if self.pending.lists_entry(&entry)
            && row_signers(&self.storage, tx_hash) != Some(entry.signers())
        {
            self.pending.hold(transaction.clone(), self.config.network);
        }
        // The blocks that waited for it go first: if one of them joins the chain, the
        // transaction is included, and is neither pooled nor announced on its own.
        self.validate_waiting_blocks(&entry, now);
        if self.is_included(tx_hash) {
            return SubmitOutcome::AlreadyIncluded;
        }
        // Pending blocks may have changed the head. Keep a valid local copy, but let a
        // valid new authorization replace a stale one without a price bump.
        if offer.from.is_none()
            && let Some(held) = self.pool.transaction(tx_hash)
        {
            if let Err(refusal) = self.check_state(&transaction) {
                self.metrics.txs_refused += 1;
                return SubmitOutcome::Refused(refusal);
            }
            if self.check_state(held).is_ok() {
                return SubmitOutcome::Pool;
            }
            return self
                .place_copy(transaction, offer, CopySource::Reauthorized)
                .into();
        }
        self.place(transaction, offer).into()
    }

    pub(super) fn place(&mut self, transaction: Transaction, offer: Offer) -> Result<(), Refusal> {
        self.place_copy(transaction, offer, CopySource::Offered)
    }

    /// A block's copy can have different signers. On a policy refusal the caller
    /// can still try the submitted copy before counting a refusal.
    pub(super) fn offer_held_copy(
        &mut self,
        held: Transaction,
        offer: Offer,
    ) -> Result<(), Refusal> {
        self.place_copy(held, offer, CopySource::Held)
    }

    fn place_copy(
        &mut self,
        transaction: Transaction,
        offer: Offer,
        source: CopySource,
    ) -> Result<(), Refusal> {
        let tx_hash = transaction.tx_hash(self.config.network);
        if source != CopySource::Reauthorized && self.pool.contains(tx_hash) {
            return Ok(());
        }
        let result = self.enter_pool(tx_hash, transaction, offer);
        match result {
            Ok(()) => self.metrics.txs_pooled += 1,
            Err(Refusal::RuleNotMet(_)) if source == CopySource::Held => {}
            Err(_) => self.metrics.txs_refused += 1,
        }
        result
    }

    /// Admit a verified transaction if it fits after replacement or eviction.
    fn enter_pool(
        &mut self,
        tx_hash: TxHash,
        transaction: Transaction,
        offer: Offer,
    ) -> Result<(), Refusal> {
        let body = &transaction.body;
        let gas = self.check_state(&transaction)?;
        let size_bytes = size_bytes(&transaction);
        if let Some(id) = self.pool.of_sender(body.sender) {
            if id != tx_hash {
                self.replacement(body, id)?;
            }
            if !self.pool.fits_replacement(id, size_bytes) {
                return Err(Refusal::PoolFull);
            }
            self.remove_from_pool(id);
        } else {
            let evicted = self
                .pool
                .room_for(size_bytes, body.price)
                .ok_or(Refusal::PoolFull)?;
            for id in evicted {
                let entry = self.pool.evict(id).expect("selected for eviction");
                self.retain_for_blocks(id, entry.transaction);
            }
        }
        // The pool now serves this copy. Pending blocks may still need other signers.
        self.pending.unhold(&TxListEntry::of_transaction(
            &transaction,
            self.config.network,
        ));
        self.pool.insert(
            tx_hash,
            PoolEntry {
                transaction,
                gas,
                size_bytes,
                first_seen: offer.seen,
                checked_bid: None,
            },
        );
        if offer.announce {
            for peer in self.pool_peers(offer.from, tx_hash.0) {
                self.send(peer, Message::TxAnnounce(vec![tx_hash]));
            }
        }
        Ok(())
    }

    /// Prefer the pool copy for relay. Pending blocks can hold another authorization.
    pub(super) fn held_tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        self.pool
            .transaction(tx_hash)
            .or_else(|| self.pending.held(tx_hash))
            .cloned()
            .or_else(|| self.storage.tx(tx_hash))
    }

    /// The in-memory copy signed by the keys the block lists.
    pub(super) fn in_memory_copy(&self, entry: &TxListEntry) -> Option<&Transaction> {
        self.pending
            .held_copy(entry)
            .or_else(|| self.pool.listed_copy(entry))
    }

    /// The signed copy matching the block entry.
    pub(super) fn held_copy(&self, entry: &TxListEntry) -> Option<Transaction> {
        self.in_memory_copy(entry).cloned().or_else(|| {
            self.storage
                .tx(entry.tx_hash)
                .filter(|tx| tx.authorization.signers() == entry.keys)
        })
    }

    /// The body of a transaction the node holds, with or without its authorization (design
    /// §8.7): what the stateless block rules and execution read.
    pub(crate) fn held_body(&self, tx_hash: TxHash) -> Option<TxBody> {
        self.pool
            .transaction(tx_hash)
            .or_else(|| self.pending.held(tx_hash))
            .map(|tx| tx.body.clone())
            .or_else(|| self.storage.tx_body(tx_hash))
    }

    /// Whether the pool, a pending block or a stored block holds this transaction.
    pub fn is_stored_or_held(&self, tx_hash: TxHash) -> bool {
        self.pool.contains(tx_hash) || self.pending.holds(tx_hash) || self.storage.has_tx(tx_hash)
    }

    /// A copy held only for a pending or side-chain block can still enter the pool.
    pub(super) fn has_settled_copy(&self, tx_hash: TxHash) -> bool {
        self.pool.contains(tx_hash) || self.is_included(tx_hash)
    }

    /// A transaction held with its authorization only for a pending block or with a side-chain
    /// block: verified, but neither in the pool nor in a block of the current chain. Offered to
    /// the pool when it is submitted locally or announced by a peer. `None` for one held as its
    /// body alone, on a proof (design §8.7).
    fn held_only(&self, tx_hash: TxHash) -> Option<Transaction> {
        if let Some(held) = self.pending.held(tx_hash) {
            return Some(held.clone());
        }
        if self.pool.contains(tx_hash) || self.is_included(tx_hash) {
            return None;
        }
        self.storage.tx(tx_hash)
    }

    /// Whether a block of the current chain includes the transaction.
    pub(super) fn is_included(&self, tx_hash: TxHash) -> bool {
        self.tx_inclusion(tx_hash).is_some()
    }

    /// Returns whether an entry was removed, preserving copies for pending blocks and candidates.
    pub(super) fn remove_from_pool(&mut self, tx_hash: TxHash) -> bool {
        let Some(entry) = self.pool.remove(tx_hash) else {
            return false;
        };
        self.retain_for_blocks(tx_hash, entry.transaction);
        true
    }

    /// A removed transaction may still be needed by a pending block or an issued candidate.
    fn retain_for_blocks(&mut self, tx_hash: TxHash, transaction: Transaction) {
        if let Some(producer) = &mut self.producer
            && !producer.candidates.is_empty()
        {
            let entry = TxListEntry::of_transaction(&transaction, self.config.network);
            if producer.candidates.listed_entries().contains(&entry) {
                producer.candidate_txs.insert(entry, transaction.clone());
            }
        }
        self.retain_for_pending(tx_hash, transaction);
    }

    /// Preserve the previous signed row when a pending sibling still needs it.
    pub(super) fn retain_displaced(&mut self, tx_hash: TxHash, previous: Transaction) {
        let displaced = TxListEntry {
            tx_hash,
            keys: previous.authorization.signers(),
        };
        if self.pool.listed_copy(&displaced).is_none() {
            self.pending.hold(previous, self.config.network);
        }
    }

    /// A conflicting copy may still belong to a pending block or a candidate on a failed switch.
    pub(super) fn remove_included(&mut self, entry: &TxListEntry) {
        self.pending.unhold(entry);
        if let Some(removed) = self.pool.remove(entry.tx_hash)
            && removed.transaction.authorization.signers() != entry.keys
        {
            self.retain_for_blocks(entry.tx_hash, removed.transaction);
        }
    }

    /// Keeps a pending block's listed copy if storage lacks a copy with the same signer keys.
    fn retain_for_pending(&mut self, tx_hash: TxHash, transaction: Transaction) {
        if self.pending.lists(tx_hash)
            && row_signers(&self.storage, tx_hash)
                != Some(RecordSigners::of_transaction(&transaction))
        {
            self.pending.hold(transaction, self.config.network);
        }
    }

    /// Local expiry does not prevent inclusion by another producer.
    pub(super) fn age_out(&mut self, now: u64) {
        let old = self
            .pool
            .first_seen_before(now.saturating_sub(self.config.pool_tx_ttl_secs));
        for tx_hash in old {
            self.remove_from_pool(tx_hash);
        }
        self.pool.clear_eviction_price_if_room();
    }
}

/// What a submission is answered when admission does not take it.
fn outcome_not_admitted(not_admitted: NotAdmitted) -> SubmitOutcome {
    match not_admitted {
        NotAdmitted::NeverIncludable(reason) => SubmitOutcome::NeverIncludable(reason),
        NotAdmitted::Refused(refusal) => SubmitOutcome::Refused(refusal),
        NotAdmitted::InvalidSignature => SubmitOutcome::InvalidSignature,
    }
}
