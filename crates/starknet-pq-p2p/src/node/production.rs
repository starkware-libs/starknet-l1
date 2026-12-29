//! Block production (design §6.5, §6.8): the template a producer builds on the head, the
//! candidates it makes for the reward addresses miners name, and storing its own block once a
//! proof of work comes for one.

use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, error, info};

use crate::candidate_book::{Candidate, CandidateBook};
use crate::executor::BuiltBlock;
use crate::hash::{Address, BlockHash, TxHash};
use crate::merkle::tx_list_root;
use crate::producer::{BlockContent, SharedTemplate, Template};
use crate::rules::ConsensusRules;
use crate::storage::{Arrival, ArrivalSource, BlockStatus, Storage, StoredHeader, WriteOp};
use crate::tx_list_entry::TxListEntry;
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow, AuxPowError};
use starknet_pq_pow::submitted_aux_pow::{SubmittedAuxPowError, read_submitted_aux_pow};

use crate::node::{
    AddressCandidate, AuxProofRefusal, CandidateRefusal, IDLE_PRODUCTION_INTERVALS, Node,
    NotStored, ProducerState, RECENT_HEAD_INTERVALS,
};
use crate::peer::Peer;

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// Requests a mining template at Unix time `now`. Within the rebuild interval the last one
    /// stands, unless one of its transactions left the pool (§6.5).
    ///
    /// This is a mining call: a node that produces nothing starts producing here, with a
    /// template built for this call when it may produce (none until then), and goes on until
    /// no call came for [`IDLE_PRODUCTION_INTERVALS`] block intervals ([`Node::tick`]).
    pub fn request_template(&mut self, now: u64) -> Option<&Arc<SharedTemplate>> {
        let config = self.config.producer?;
        self.update_caught_up(now);
        let producer = self.producer.get_or_insert_with(|| {
            info!(target: "producer::chain", "block production started: a mining call came");
            ProducerState {
                last_mining_call: now,
                template: None,
                last_shared: None,
                // Built at once: no rebuild interval has run.
                last_rebuild: 0,
                candidates: CandidateBook::new(config.candidate_cap),
                candidate_txs: HashMap::new(),
            }
        });
        producer.last_mining_call = now;
        if !self.may_produce() {
            return None;
        }
        let producer = self.producer.as_ref().expect("inserted above");
        if now.saturating_sub(producer.last_rebuild) >= config.rebuild_interval_secs
            || producer
                .shared_template()
                .is_none_or(|shared| !shared.all_in_pool(&self.pool))
        {
            self.rebuild_template(now);
            self.forget_past_held_cap(now);
        }
        self.template()
    }

    /// Requests work for `reward_address` at Unix time `now` (§6.8).
    ///
    /// On the same head an address keeps its candidate, timestamp included, until the template
    /// lists other transactions. Earlier candidates can still receive proofs until forgotten.
    pub fn request_candidate(
        &mut self,
        reward_address: Address,
        now: u64,
    ) -> Result<AddressCandidate, CandidateRefusal> {
        let shared = self
            .request_template(now)
            .map(Arc::clone)
            .ok_or(CandidateRefusal::NoTemplate)?;
        let producer = self
            .producer
            .as_mut()
            .expect("a node with a template has a producer");
        let standing = producer
            .candidates
            .latest_of(reward_address)
            .filter(|latest| latest.template().tx_list == shared.tx_list);
        if let Some(candidate) = standing {
            return AddressCandidate::new(candidate, &self.rules);
        }
        // As for a template: a block stamped further ahead of the clock than nodes accept
        // is not built yet (design §6.3). The candidate is stamped at the template's time,
        // which was in the bound when the template was built, so this refuses only a clock
        // that went back.
        if self.config.is_too_new(shared.timestamp, now) {
            return Err(CandidateRefusal::NoTemplate);
        }
        let candidate = Candidate::new(shared, reward_address);
        // Before the candidate is remembered: a refusal changes nothing.
        let mut response = AddressCandidate::new(&candidate, &self.rules)?;
        response.forgotten = producer.candidates.insert(candidate).forgotten;
        if response.forgotten.is_some() {
            producer.forget_unlisted_candidate_txs();
        }
        Ok(response)
    }

    /// The candidate whose block hash is `block_hash`, if this producer made it for a reward
    /// address on the current head ([`Node::request_candidate`]) and still remembers it.
    pub fn address_candidate(&self, block_hash: BlockHash) -> Option<&Candidate> {
        self.producer.as_ref()?.candidates.get(block_hash)
    }

    /// A proof of work came for the candidate `block_hash`, which [`Node::request_candidate`]
    /// answered with (design §6.8); `aux_pow_bytes` are the proof as pool software sends it
    /// ([`read_submitted_aux_pow`]), and `now` is in seconds since the Unix epoch. When the proof
    /// passes the AuxPoW check of design §6.1, which includes that it names the chain's slot of
    /// the aux tree, the candidate's block is stored with the AuxPoW the proof reads as,
    /// becomes the head and is relayed (design §6.5). Returns the block's hash, which is
    /// `block_hash`.
    ///
    /// The candidate is looked up before the proof is read, as Namecoin's `submitauxblock`
    /// does. A proof that fails says nothing about the candidate, which stays held: another
    /// proof may still complete it.
    ///
    /// # Errors
    ///
    /// An [`AuxProofRefusal`]; the node is then as it was, but for
    /// [`AuxProofRefusal::NotConnected`], where the block is stored and is not the head, and
    /// for the time of its last mining call: a refused proof is a mining call too.
    pub fn submit_aux_proof(
        &mut self,
        block_hash: BlockHash,
        aux_pow_bytes: &[u8],
        now: u64,
    ) -> Result<BlockHash, AuxProofRefusal> {
        if let Some(producer) = self.producer.as_mut() {
            producer.last_mining_call = now;
        }
        self.update_caught_up(now);
        if !self.may_produce() {
            return Err(AuxProofRefusal::Syncing);
        }
        let head_hash = self.chain.head().hash;
        let template = self
            .address_candidate(block_hash)
            .filter(|candidate| candidate.header().parent_hash == head_hash)
            .map(|candidate| {
                SharedTemplate::clone(candidate.template())
                    .into_template(candidate.reward_address())
            })
            .ok_or(AuxProofRefusal::UnknownCandidate)?;
        let aux_pow = read_submitted_aux_pow(aux_pow_bytes).map_err(|error| match error {
            // A transaction that reads and is no coinbase is a proof that fails, as the
            // reference nodes answer one, not bytes that are no proof.
            SubmittedAuxPowError::NotACoinbase(not_a_coinbase) => {
                AuxProofRefusal::ProofFails(AuxPowError::NotACoinbase(not_a_coinbase))
            }
            undecodable => AuxProofRefusal::Undecodable(undecodable),
        })?;
        aux_pow
            .check(
                &block_hash,
                AUX_POW_CHAIN_ID,
                template.header.difficulty_target,
            )
            .map_err(AuxProofRefusal::ProofFails)?;
        let stored = self
            .store_own_block(template, aux_pow, now)
            .map_err(|not_stored| match not_stored {
                NotStored::TransactionGone => AuxProofRefusal::TransactionGone,
                NotStored::NotConnected => AuxProofRefusal::NotConnected,
            })?;
        self.own_blocks.insert(stored);
        Ok(stored)
    }

    /// Whether this node stored `block_hash` from a proof handed in to it
    /// ([`Node::submit_aux_proof`]) since it started, among the last
    /// [`OWN_BLOCKS_REMEMBERED`](crate::node::OWN_BLOCKS_REMEMBERED) such blocks. For figures and logs alone: no rule reads it.
    pub fn is_own_block(&self, block_hash: BlockHash) -> bool {
        self.own_blocks.contains(&block_hash)
    }

    /// Stores the block of `template`, a candidate on the current head, with `aux_pow`, which the
    /// caller checked, and makes it the head.
    fn store_own_block(
        &mut self,
        template: Template,
        aux_pow: AuxPow,
        now: u64,
    ) -> Result<BlockHash, NotStored> {
        let header = template.header;
        let block_hash = header.hash();
        let head = self.chain.head();
        // A second AuxPoW of a block that is stored and did not become the head: its state
        // validation failed, and another AuxPoW does not change that.
        if self.chain.contains(block_hash) {
            return Err(NotStored::NotConnected);
        }
        // Check availability before taking any copies from pending blocks.
        let producer = self.producer.as_ref().expect("a candidate has a producer");
        if template.tx_list.iter().any(|entry| {
            self.in_memory_copy(entry).is_none()
                && !producer.candidate_txs.contains_key(entry)
                && !self.storage.has_entry(entry)
        }) {
            return Err(NotStored::TransactionGone);
        }
        let transactions = self.take_block_transactions(template.tx_list);
        let arrival = Arrival::after(
            self.chain
                .get(head.hash)
                .expect("the head is in the chain index")
                .arrival,
            ArrivalSource::Live,
            now,
        );
        let stored = StoredHeader {
            header,
            height: template.height,
            total_work: head.total_work.plus(header.difficulty_target.work()),
            status: BlockStatus::Stored,
            arrival,
            validated_secs: Some(arrival.validated_secs(now)),
        };
        self.storage.write(vec![WriteOp::PutBlock {
            block_hash,
            stored,
            aux_pow: Some(Box::new(aux_pow)),
            transactions,
        }]);
        self.insert_header(block_hash, stored);
        self.announce_stored_block(block_hash);
        self.activate_best_chain(Some(block_hash), now);
        // A new head drops expired pool transactions, which may move to `held`.
        self.forget_past_held_cap(now);
        if self.chain.is_on_main_chain(block_hash) {
            Ok(block_hash)
        } else {
            Err(NotStored::NotConnected)
        }
    }

    /// Whether the node may produce blocks (design §3.7). A sync by signatures pauses
    /// production only until the node has caught up once after its start: a block it builds on
    /// its head later competes like any other.
    ///
    /// A sync of an interval from proofs pauses it at any time: a block of its own would move
    /// the head the interval starts at, and the interval would be discarded (design §8.5).
    pub(super) fn may_produce(&self) -> bool {
        self.interval_sync.is_none() && (self.has_caught_up || self.is_synced())
    }

    /// Records that the node has caught up with the network, if at Unix time `now` its head is
    /// stamped within [`RECENT_HEAD_INTERVALS`] block intervals, or a peer completed its
    /// handshake and no sync is under way (design §3.7), and resumes the production its first
    /// sync paused. With no peer only a recent head counts: there is no one to sync with yet.
    ///
    /// Called at the start of a tick, of a peer's message, of a connection's end and of a mining
    /// call, so that what the event before left is seen before a sync starts, a peer goes or
    /// work is given out. Not later in an event, where a sync can have ended whose successor has
    /// not started. The verdict of a proof needs no call: the reply with the proof was a
    /// message, and a sync the verdict starts follows an interval, which paused production.
    pub(super) fn update_caught_up(&mut self, now: u64) {
        if self.has_caught_up {
            return;
        }
        // Saturating is the rule itself: a bound past `u64::MAX` makes every head recent, and a
        // head stamped ahead of the clock is recent too.
        let recent_secs = RECENT_HEAD_INTERVALS.saturating_mul(self.config.block_interval_secs);
        let is_caught_up = now.saturating_sub(self.chain.head_timestamp()) <= recent_secs
            || (self.is_synced() && self.peers.values().any(Peer::is_handshaken));
        if is_caught_up {
            self.has_caught_up = true;
            self.resume_production(now);
        }
    }

    /// Stops the production of a node no mining call came to for
    /// [`IDLE_PRODUCTION_INTERVALS`] block intervals before `now`: its template and candidates
    /// are dropped, and it builds none until the next call ([`Node::request_template`]).
    pub(super) fn stop_idle_production(&mut self, now: u64) {
        // A local timer, which decides no block and no state: a product past `u64::MAX`
        // waits forever, and a clock that went back counts as no time passed.
        let idle_secs = IDLE_PRODUCTION_INTERVALS.saturating_mul(self.config.block_interval_secs);
        if self
            .producer
            .as_ref()
            .is_some_and(|producer| now.saturating_sub(producer.last_mining_call) >= idle_secs)
        {
            self.producer = None;
            info!(
                target: "producer::chain",
                idle_secs, "block production stopped: no mining call"
            );
        }
    }

    /// Rebuilds the template, or pauses production where the node may not produce
    /// ([`Node::may_produce`]).
    /// Transactions that fail in the block leave the pool (account design §4.5).
    pub(super) fn rebuild_template(&mut self, now: u64) {
        let Some(producer_config) = self.config.producer else {
            return;
        };
        if self.producer.is_none() {
            return;
        }
        let head = self.chain.head();
        let built = self.build_template(producer_config.maturity_secs, now);
        let producer = self.producer.as_mut().expect("checked above");
        let (shared, failed) = match built {
            Some((shared, failed)) => (Some(Arc::new(shared)), failed),
            None if producer.template.is_none() => return,
            None => (None, Vec::new()),
        };
        let template = shared.clone();
        // Earlier candidates stay usable only while producing on the same head (§6.8).
        let on_the_same_head = producer
            .last_shared
            .as_ref()
            .is_some_and(|last_shared| last_shared.parent_hash == head.hash);
        if template.is_none() || !on_the_same_head {
            producer.candidates.clear();
        }
        match &template {
            None if producer.template.is_some() => {
                info!(target: "producer::chain", "block production paused: no template");
            }
            Some(template) if producer.template.is_none() && producer.last_shared.is_some() => {
                info!(target: "producer::chain", height = %template.height, "block production resumed");
            }
            Some(template) => debug!(
                target: "producer::chain",
                height = %template.height,
                txs = template.tx_list.len(),
                "new template"
            ),
            None => {}
        }
        if shared.is_some() {
            producer.last_shared = shared;
        }
        producer.template = template;
        producer.forget_unlisted_candidate_txs();
        producer.last_rebuild = now;
        for failed_tx in failed {
            if self.remove_from_pool(failed_tx) {
                self.metrics.txs_dropped_in_template += 1;
            }
        }
    }

    /// The next block on the head at Unix time `now`, up to whom it pays, and the pool
    /// transactions that failed in it ([`Executor::build_block`]). `None` while production
    /// waits, or where no block of this time is valid on the head.
    ///
    /// [`Executor::build_block`]: crate::executor::Executor::build_block
    fn build_template(
        &self,
        maturity_secs: u64,
        now: u64,
    ) -> Option<(SharedTemplate, Vec<TxHash>)> {
        let head = self.chain.head();
        // A head stamped ahead of this node's clock moves the block ahead with it; past the
        // bound no node would take the block yet, this one included, so none is built until
        // the clock catches up.
        let timestamp = self.chain.next_block_timestamp(now);
        if !self.may_produce() || self.config.is_too_new(timestamp, now) {
            return None;
        }
        let head_header = self.chain.get(head.hash).expect("head is stored");
        // Every ancestor of the head is in the chain, so only a rule that reads further than
        // genesis gives no target here. There is then no block to build.
        let target = self
            .rules
            .next_target(self.config.genesis, head_header, &|hash| {
                self.chain.get(hash).copied()
            })?;
        let mature_before = now.saturating_sub(maturity_secs);
        let candidates = self
            .pool
            .in_block_order()
            .filter(|(_, entry)| entry.first_seen <= mature_before)
            .map(|(tx_hash, entry)| {
                let transaction = &entry.transaction;
                let keys = transaction.authorization.signers();
                (&transaction.body, TxListEntry { tx_hash, keys })
            });
        // A failure is the state's, which breaks a rule of its own: nothing is built on it.
        // Each build that fails logs it: one for each mining call, while there is no template.
        let BuiltBlock {
            gas_used,
            release_commitment,
            fees,
            tx_list,
            failed,
        } = self
            .executor
            .build_block(
                &self.storage,
                &self.next_block_params(),
                self.config.block_gas_limit,
                self.config.max_txs_per_block,
                timestamp,
                candidates,
            )
            .inspect_err(|failure| {
                error!(
                    target: "producer::chain",
                    ?failure,
                    "no block can be built on the node's state"
                );
            })
            .ok()?;
        let content = BlockContent {
            gas_used,
            tx_list_commitment: tx_list_root(&tx_list),
            release_commitment,
            fees,
        };
        let shared = SharedTemplate::new(
            head,
            self.config.upgrades,
            target,
            timestamp,
            tx_list,
            content,
        );
        Some((shared, failed))
    }

    /// A block or header the chain index holds, with its height and work.
    pub(super) fn block_view(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.chain.get(block_hash).copied()
    }
}
