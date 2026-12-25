//! Admission, replacement and expiry in the local transaction pool (design §4.4).

use crate::pool_replacement::{PoolAction, ReplacementBid, ReplacementRefusal};
use starknet_pq_ledger_core::{Action, Delay, FeeParams, GasAmount, SchemeSet};

use crate::hash::TxHash;
use crate::message::Message;
use crate::node::fast_sync::count_of;
use crate::pool::{CheckedBid, PoolEntry};
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::transaction::{Transaction, TxBody, authorization_digest, size_bytes};
use crate::tx_execution::{ExecutionParams, TxFailure, TxOutcome, check_body};
use crate::tx_list_entry::TxListEntry;

use crate::node::{CopySource, Node, NotAdmitted, Offer, Refusal, SubmitOutcome};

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
    /// `None` means the caller must continue with verification. An exact retry is announced at
    /// the next head change (§5.3 E6).
    pub fn outcome_before_authorization(
        &mut self,
        transaction: &Transaction,
    ) -> Option<SubmitOutcome> {
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        // As in `admit_submitted`: an exact retry keeps its placement, and a copy with another
        // authorization is judged on its own below.
        if let Some(held) = self.pool.transaction(tx_hash) {
            if held.authorization == transaction.authorization {
                self.submitted_since_head_change.insert(tx_hash);
                return Some(SubmitOutcome::Pool);
            }
        } else if self.is_stored_or_held(tx_hash) {
            if self.is_included(tx_hash) {
                return Some(SubmitOutcome::AlreadyIncluded);
            }
            // Admission can reuse the signed copy for these keys if the node holds one.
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
                if let NotAdmitted::Refused(refusal) = &not_admitted {
                    self.metrics.txs_refused.count(refusal);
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
        let tx_hash = transaction.tx_hash(self.config.chain_id);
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
        if self.is_stored_or_held(tx_hash) {
            if self.is_included(tx_hash) {
                return SubmitOutcome::AlreadyIncluded;
            }
            // Only signatures for these keys can stand in for the submitted copy.
            // A proven entry needs a verified signature before it can rejoin the pool (§8.7).
            let entry = TxListEntry {
                tx_hash,
                keys: transaction.authorization.signers(),
            };
            if let Some(held_copy) = self.held_copy(&entry) {
                return self.place(held_copy, offer).into();
            }
        }
        self.admit_offered(transaction, offer, now)
    }

    /// Checks a submitted transaction and reports its placement or the reason for refusal.
    fn admit_offered(&mut self, transaction: Transaction, offer: Offer, now: u64) -> SubmitOutcome {
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        let outcome = match self.check_offered_tx(&transaction) {
            Err(not_admitted) => outcome_not_admitted(not_admitted),
            Ok(()) => self.accept_verified(transaction, offer, now, None),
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

    /// The rules of the block after the head, which the pool and the template are made for.
    pub(super) fn next_block_params(&self) -> ExecutionParams {
        self.config
            .execution_params(self.chain.head().next_height())
    }

    /// Returns the outcome at the current head or the reason for refusal.
    /// A later release or policy activation can change eligibility before inclusion.
    pub(super) fn check_state(&self, transaction: &Transaction) -> Result<TxOutcome, Refusal> {
        self.executor
            .check_action_at_head(
                &self.storage,
                &self.next_block_params(),
                self.chain.head_timestamp(),
                &transaction.body,
                &transaction.authorization.signers(),
            )
            .map_err(|failure| match failure {
                TxFailure::Nonce { expected, found } if found < expected => Refusal::NonceTooLow {
                    expected_nonce: expected,
                },
                TxFailure::Nonce { expected, .. } => Refusal::NonceTooHigh {
                    expected_nonce: expected,
                },
                TxFailure::Balance => Refusal::InsufficientFunds,
                failure => Refusal::RuleNotMet(failure),
            })
    }

    /// Checks whether `transaction` meets the admission rules, including signature validity (§4.4).
    pub(super) fn check_offered_tx(
        &mut self,
        transaction: &Transaction,
    ) -> Result<(), NotAdmitted> {
        if let Err(not_admitted) = self.check_before_signatures(transaction) {
            if let NotAdmitted::Refused(refusal) = &not_admitted {
                self.metrics.txs_refused.count(refusal);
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
        let entry = TxListEntry::of_transaction(transaction, self.config.chain_id);
        if !self.pending.lists_entry(&entry)
            && let Err(refusal) = self.check_state_and_replacement(transaction, entry.tx_hash)
        {
            return Err(NotAdmitted::Refused(refusal));
        }
        Ok(())
    }

    /// Checks eligibility and replacement at the head. Returns gas and any occupied slot.
    fn check_state_and_replacement(
        &mut self,
        transaction: &Transaction,
        tx_hash: TxHash,
    ) -> Result<(GasAmount, Option<TxHash>), Refusal> {
        let outcome = self.check_state(transaction)?;
        let incumbent = self.pool.of_sender(transaction.sender());
        // A new authorization for a known body does not bid against itself.
        if let Some(id) = incumbent
            && id != tx_hash
        {
            self.replacement(&transaction.body, outcome.base_delay, id)?;
        }
        Ok((outcome.gas, incumbent))
    }

    /// Compare bids at the same head. A stale incumbent yields to any valid replacement.
    fn replacement(&mut self, body: &TxBody, base_delay: Delay, id: TxHash) -> Result<(), Refusal> {
        let head = self.chain.head().hash;
        let entry = self.pool.get(id).expect("pooled incumbent");
        let bid = |body: &TxBody, delay| ReplacementBid {
            action: match body.action {
                Action::Transfer { .. } => PoolAction::Transfer(delay),
                Action::ChangePolicy { .. } => PoolAction::ChangePolicy(delay),
                Action::Alert { .. } => PoolAction::Alert,
            },
            price: body.price,
        };
        let checked_bid = if let Some(cached_bid) = entry.checked_bid
            && cached_bid.head == head
        {
            cached_bid
        } else {
            let checked_bid = CheckedBid {
                head,
                bid: self
                    .check_state(&entry.transaction)
                    .ok()
                    .map(|outcome| bid(&entry.transaction.body, outcome.base_delay)),
            };
            self.pool.record_bid(id, checked_bid);
            checked_bid
        };
        let Some(incumbent_bid) = checked_bid.bid else {
            return Ok(());
        };
        bid(body, base_delay)
            .replaces(
                incumbent_bid,
                self.config.replace_bump_percent,
                self.config.fee_params.max_price(),
            )
            .map_err(|reason| match reason {
                ReplacementRefusal::NotAllowed => {
                    Refusal::ReplacementNotAllowed { pool_tx_hash: id }
                }
                ReplacementRefusal::Underpriced => {
                    Refusal::ReplacementUnderpriced { pool_tx_hash: id }
                }
            })
    }

    /// Check every signature over the same network-bound digest.
    pub(super) fn authorization_verifies(&mut self, transaction: &Transaction) -> bool {
        let id = transaction.tx_hash(self.config.chain_id);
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

    /// Gives pending blocks the verified transaction before trying to add it to the pool.
    /// If `restorations` is `None`, writes restored signatures immediately. Otherwise the
    /// caller commits the batch before applying any peer penalty.
    pub(super) fn accept_verified(
        &mut self,
        transaction: Transaction,
        offer: Offer,
        now: u64,
        restorations: Option<&mut Vec<WriteOp>>,
    ) -> SubmitOutcome {
        let entry = TxListEntry::of_transaction(&transaction, self.config.chain_id);
        let tx_hash = entry.tx_hash;
        // After a reorg a verified copy can restore its own proven entry (§8.7).
        // A reply that arrives after proof sync included it leaves the mark in place.
        if self.storage.proven_by(&entry).is_some() && !self.is_included(tx_hash) {
            let restore = WriteOp::PutTx {
                tx_hash,
                transaction: transaction.clone(),
            };
            match restorations {
                Some(batch) => batch.push(restore),
                None => self.storage.write(vec![restore]),
            }
        } else if self.pending.lists_entry(&entry) && !self.storage.has_entry(&entry) {
            // Hold a new copy for validation until its block reaches storage (§4.4 step 3).
            self.pending.hold(transaction.clone(), self.config.chain_id);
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
                self.metrics.txs_refused.count(&refusal);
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
    /// can still fetch the announced copy before counting a refusal.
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
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        if source != CopySource::Reauthorized && self.pool.contains(tx_hash) {
            return Ok(());
        }
        let result = self.enter_pool(tx_hash, transaction, offer);
        match &result {
            Ok(()) => self.metrics.txs_pooled += 1,
            Err(Refusal::RuleNotMet(_)) if source == CopySource::Held => {}
            Err(refusal) => self.metrics.txs_refused.count(refusal),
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
        let (gas, incumbent) = self.check_state_and_replacement(&transaction, tx_hash)?;
        let size_bytes = size_bytes(&transaction);
        if let Some(id) = incumbent {
            if !self.pool.fits_replacement(id, size_bytes) {
                return Err(Refusal::PoolFull);
            }
            self.remove_from_pool(id);
        } else {
            let evicted = self
                .pool
                .room_for(size_bytes, transaction.body.price)
                .ok_or(Refusal::PoolFull)?;
            for id in evicted {
                let entry = self.pool.evict(id).expect("selected for eviction");
                self.clean_up_after_removal(id, entry.transaction);
            }
        }
        // The pool now serves this copy. Pending blocks may still need other signers.
        self.pending.unhold(&TxListEntry::of_transaction(
            &transaction,
            self.config.chain_id,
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
        self.in_memory_copy(entry)
            .cloned()
            .or_else(|| self.storage.listed_tx(entry))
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

    /// Whether the pool, a pending block or a stored block holds the body of `tx_hash`.
    pub fn is_stored_or_held(&self, tx_hash: TxHash) -> bool {
        self.pool.contains(tx_hash) || self.pending.holds(tx_hash) || self.storage.has_tx(tx_hash)
    }

    /// A copy held only for a pending or side-chain block can still enter the pool.
    pub(super) fn has_settled_copy(&self, tx_hash: TxHash) -> bool {
        self.pool.contains(tx_hash) || self.is_included(tx_hash)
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
        self.clean_up_after_removal(tx_hash, entry.transaction);
        true
    }

    /// Updates what the node keeps beside the pool when a transaction leaves it without being
    /// included in a block.
    fn clean_up_after_removal(&mut self, tx_hash: TxHash, transaction: Transaction) {
        self.submitted_since_head_change.remove(&tx_hash);
        self.forget_who_knows(tx_hash);
        self.retain_for_blocks(tx_hash, transaction);
    }

    /// Forgets which peers know a transaction that is in neither the pool nor the chain. It can
    /// come back signed again by other keys, under the same hash, and a hash is not announced
    /// to a peer that knows it.
    pub(super) fn forget_who_knows(&mut self, tx_hash: TxHash) {
        for state in self.peers.values_mut() {
            state.known_inventory.remove(&tx_hash.0);
        }
    }

    /// A removed transaction may still be needed by a pending block or an issued candidate.
    fn retain_for_blocks(&mut self, tx_hash: TxHash, transaction: Transaction) {
        if let Some(producer) = &mut self.producer
            && !producer.candidates.is_empty()
        {
            let entry = TxListEntry::of_transaction(&transaction, self.config.chain_id);
            if producer.candidates.listed_entries().contains(&entry) {
                producer.candidate_txs.insert(entry, transaction.clone());
            }
        }
        self.retain_for_pending(tx_hash, transaction);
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
        if !self.pending.lists(tx_hash) {
            return;
        }
        let entry = TxListEntry {
            tx_hash,
            keys: transaction.authorization.signers(),
        };
        if !self.storage.has_entry(&entry) {
            self.pending.hold(transaction, self.config.chain_id);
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
