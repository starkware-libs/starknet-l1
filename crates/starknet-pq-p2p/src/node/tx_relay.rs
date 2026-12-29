//! Relaying transactions between peers (design §4.4): announces, requests with their delays and
//! timeouts, the replies, a wallet's submissions, and fetching the copies a pending block lists.

use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::mem::take;

use crate::hash::{BlockHash, TxHash};
use crate::message::{BodiesReply, MAX_TX_HASHES_PER_REQUEST, Message, TxsReply};
use crate::peer::{ConnectionKind, Direction, InFlightRequest};
use crate::pending::BlockOrigin;
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::transaction::Transaction;
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};

use crate::node::{Action, DisconnectReason, Node, NotAdmitted, Offer, Refusal, SubmitOutcome};

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// The signed copies listed by `block_hash`, in order. Returns `None` for an unknown
    /// block or one with a proven entry in place of signatures (design §8.7).
    pub fn block_transactions(&self, block_hash: BlockHash) -> Option<Vec<Transaction>> {
        self.storage.block_copies(block_hash)
    }

    /// A transaction handed to the node locally (a wallet's entry point, a test): verified and
    /// placed like one fetched from a peer, and announced if it enters the pool, then once more
    /// at the next head change.
    pub fn submit_transaction(&mut self, transaction: Transaction, now: u64) -> SubmitOutcome {
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        let outcome = self.submit(transaction, true, now);
        if outcome == SubmitOutcome::Pool {
            self.submitted_since_head_change.insert(tx_hash);
        }
        outcome
    }

    /// [`Self::submit_transaction`] for an originator that chooses who hears of the
    /// transaction first: if it is in the pool after the call, it is announced to `peer` alone
    /// (when `peer` is a connected pool peer), also if `peer` was told before. The other peers
    /// learn it from `peer`. Calling it again repeats the announcement.
    pub fn submit_transaction_to(
        &mut self,
        transaction: Transaction,
        peer: PeerId,
        now: u64,
    ) -> SubmitOutcome {
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        let outcome = self.submit(transaction, false, now);
        if outcome == SubmitOutcome::Pool
            && self
                .peers
                .get(&peer)
                .is_some_and(|peer| peer.is_pool_peer())
        {
            self.send(peer, Message::TxAnnounce(vec![tx_hash]));
        }
        outcome
    }

    /// The connected peers that keep a pool, in ID order.
    pub fn pool_peer_ids(&self) -> Vec<PeerId> {
        let mut peers: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.is_pool_peer())
            .map(|(id, _)| *id)
            .collect();
        peers.sort();
        peers
    }

    fn submit(&mut self, transaction: Transaction, announce: bool, now: u64) -> SubmitOutcome {
        let outcome = self.admit_submitted(transaction, announce, now);
        self.forget_past_held_cap(now);
        outcome
    }

    /// Announces a transaction of this node's pool again, to every pool peer, whether or not
    /// they were told before: a peer that holds it ignores the announcement, one that lost or
    /// refused it fetches it again. For the transaction's originator (a wallet) when it is not
    /// included after a while, and for submissions at the next head change (design §5.3 E6).
    /// Returns whether the transaction is in the pool.
    pub fn rebroadcast_transaction(&mut self, tx_hash: TxHash) -> bool {
        if !self.pool.contains(tx_hash) {
            return false;
        }
        for peer in self.pool_peer_ids() {
            self.send(peer, Message::TxAnnounce(vec![tx_hash]));
        }
        true
    }

    /// Offers held copies of announced transactions to the pool and requests missing copies.
    /// Delays inbound requests so another announcer can supply the transaction first.
    /// The announcements of a peer the node dialed for blocks alone are dropped: the node told
    /// it that it wants none.
    pub(super) fn on_tx_announce(&mut self, peer: PeerId, tx_hashes: &[TxHash], now: u64) {
        if self
            .peers
            .get(&peer)
            .is_some_and(|state| state.kind == ConnectionKind::BlocksOnly)
        {
            return;
        }
        if self.is_new(peer, now) {
            // Keep a new peer's announcements separate so they cannot delay other peers (§2.2).
            self.hold_tx_announce(peer, tx_hashes);
            return;
        }
        let is_delayed = self.config.inbound_tx_request_delay_millis > 0
            && self
                .peers
                .get(&peer)
                .is_some_and(|state| state.direction == Direction::Inbound);
        let stage = if is_delayed {
            AnnounceStage::ToDelay
        } else {
            AnnounceStage::ToAsk
        };
        self.handle_tx_announce(peer, tx_hashes, stage, now);
    }

    /// Keeps up to [`NodeConfig::max_tx_announces_tracked_per_peer`] of the transactions a new
    /// `peer` announced, the most the node would track once it handles them; those past it are
    /// dropped.
    fn hold_tx_announce(&mut self, peer: PeerId, tx_hashes: &[TxHash]) {
        for tx_hash in tx_hashes {
            self.mark_known(peer, tx_hash.0);
        }
        if let Some(state) = self.peers.get_mut(&peer) {
            // A local bound on a queue: holding less is the safe side.
            let room = self
                .config
                .max_tx_announces_tracked_per_peer
                .saturating_sub(state.held_announces.len());
            state.held_announces.extend(tx_hashes.iter().take(room));
        }
    }

    /// Handles what the peers whose wait ended by `now` announced during it, as if they
    /// announced it now, in the order of the peer IDs.
    pub(super) fn handle_held_announces(&mut self, now: u64) {
        let wait_secs = self.config.inbound_tx_wait_secs;
        let mut due: Vec<(PeerId, Vec<TxHash>)> = self
            .peers
            .iter_mut()
            .filter(|(_, state)| !state.held_announces.is_empty() && !state.is_new(now, wait_secs))
            .map(|(peer, state)| (*peer, take(&mut state.held_announces)))
            .collect();
        due.sort_unstable_by_key(|(peer, _)| *peer);
        for (peer, tx_hashes) in due {
            self.on_tx_announce(peer, &tx_hashes, now);
        }
    }

    /// The delay of `batch` ended ([`Action::DelayTxRequests`]): each of its transactions is
    /// handled as if its inbound announcers, those still connected, announced it now, in the
    /// order they did, each under its limit on requests in flight. So unless the transaction
    /// arrived or was requested meanwhile, the first announcer with room for a request is
    /// asked, those before it have the transaction wait for their turn, and those after it
    /// are its fallbacks.
    pub fn delayed_tx_requests_due(&mut self, batch: u64, now: u64) {
        let Some(tx_hashes) = self.delayed_batches.remove(&batch) else {
            return;
        };
        for tx_hash in tx_hashes {
            let Some(announcers) = self.delayed_requests.remove(&tx_hash) else {
                continue;
            };
            // Each announcer was counted for the entry when it made or joined it.
            for announcer in &announcers {
                let state = self
                    .peers
                    .get_mut(announcer)
                    .expect("a peer that left is no announcer of a delayed request");
                state.num_delayed_tx_announces = state
                    .num_delayed_tx_announces
                    .checked_sub(1)
                    .expect("the peer was counted when it made or joined the entry");
            }
            // An announcer that the handling of an earlier one disconnected is skipped there.
            for announcer in announcers {
                self.handle_tx_announce(announcer, &[tx_hash], AnnounceStage::Admitted, now);
            }
        }
    }

    /// [`Self::on_tx_announce`], for an announcement at `stage`.
    fn handle_tx_announce(
        &mut self,
        peer: PeerId,
        tx_hashes: &[TxHash],
        stage: AnnounceStage,
        now: u64,
    ) {
        let is_delayed = stage == AnnounceStage::ToDelay;
        if !self.peers.contains_key(&peer) {
            return;
        }
        // Those a pending block misses, which are fetched whatever the limits, and the others
        // to fetch, which are held to them, each in the order announced.
        let mut missed_tx_hashes: Vec<TxHash> = Vec::new();
        let mut limited_tx_hashes: Vec<TxHash> = Vec::new();
        // One named twice in the message is announced once: nothing below sees the first
        // until the loop ends, so a second would take a second place under the limits.
        let mut announced_tx_hashes: HashSet<TxHash> = HashSet::new();
        for tx_hash in tx_hashes {
            let tx_hash = *tx_hash;
            let is_repeated = !announced_tx_hashes.insert(tx_hash);
            if is_repeated {
                continue;
            }
            self.mark_known(peer, tx_hash.0);
            // A pending block that misses a copy of it makes the announcer a source of that
            // copy (design §4.5 step 1), whatever copy the node holds. A copy held out of the
            // pool is offered to it all the same, as below: the fetched copy may be the one the
            // block misses, which leaves this one out.
            if self.pending.misses(tx_hash) {
                missed_tx_hashes.push(tx_hash);
                if !self.has_settled_copy(tx_hash)
                    && let Some(held_transaction) = self.held_tx(tx_hash)
                {
                    let offer = Offer {
                        from: Some(peer),
                        announce: true,
                        seen: now,
                    };
                    let _ = self.offer_held_copy(held_transaction, offer);
                }
                continue;
            }
            if self.pool.contains(tx_hash) {
                continue;
            }
            if let Some(request) = self.in_flight.get_mut(&tx_hash) {
                request.add_fallback(peer);
                continue;
            }
            // Announced again while it waits for a request with this peer to end: it keeps
            // its place, and takes no second one.
            if self.waits_for_request(peer, tx_hash) {
                continue;
            }
            if is_delayed && let Some(announcers) = self.delayed_requests.get(&tx_hash) {
                // An announcer more of a request already held: remembered of this peer too,
                // so held to the same limit as one it is the first to announce.
                if !announcers.contains(&peer) {
                    limited_tx_hashes.push(tx_hash);
                }
                continue;
            }
            if !self.is_stored_or_held(tx_hash) {
                limited_tx_hashes.push(tx_hash);
                continue;
            }
            // Held and not in the pool: in a block of the current chain, which leaves nothing
            // to do, or held only with a block that left the chain or for a pending block.
            // The data of such a transaction is here and its signatures verified when it was
            // held, so it is offered to the pool as it is: it could never return to the pool
            // from the network otherwise (design §5.4: "the wallet sends them again in turn").
            let held_transaction = if let Some(held) = self.pending.held(tx_hash) {
                Some(held.clone())
            } else if self.is_included(tx_hash) {
                continue;
            } else {
                self.storage.tx(tx_hash)
            };
            if let Some(held_transaction) = held_transaction {
                let offer = Offer {
                    from: Some(peer),
                    announce: true,
                    seen: now,
                };
                // A block's copy may be signed by keys that are not the account's: refused
                // for a rule, it gives way to the announced copy, which is fetched (E1 step
                // 3). A refusal of the body alone would refuse that copy too, before its
                // signatures are verified.
                if let Err(Refusal::RuleNotMet(_)) = self.offer_held_copy(held_transaction, offer) {
                    limited_tx_hashes.push(tx_hash);
                }
            } else if !self.pending.lists(tx_hash) {
                // Every stored entry is proven (§8.7). Outside the current chain and
                // pending blocks, fetch a signed copy to offer to the pool.
                limited_tx_hashes.push(tx_hash);
            }
        }
        // Those a pending block misses first: the others are then held to what the limits
        // leave with these counted as they are, as requests in flight or delayed.
        if is_delayed {
            // The delay lets an outbound announcer be asked first. One this peer is asked
            // for already has nothing to wait for, and would be remembered of it twice.
            let (asked_tx_hashes, delayed_tx_hashes): (Vec<TxHash>, Vec<TxHash>) =
                missed_tx_hashes.into_iter().partition(|tx_hash| {
                    self.in_flight
                        .get(tx_hash)
                        .is_some_and(|request| request.asked() == peer)
                });
            self.request_txs_not_held(peer, asked_tx_hashes, now);
            self.delay_tx_requests(peer, delayed_tx_hashes);
        } else {
            self.request_txs_not_held(peer, missed_tx_hashes, now);
        }
        let Some(state) = self.peers.get(&peer) else {
            return;
        };
        let num_asked = self.in_flight.num_asked_of(peer);
        let num_tracked = num_asked
            .saturating_add(state.waiting_tx_announces.len())
            .saturating_add(state.num_delayed_tx_announces);
        // The limits per peer (design §4.3). A peer over a limit has nothing left under it.
        let mut not_held_tx_hashes = limited_tx_hashes;
        if stage != AnnounceStage::Admitted {
            // Those past what the node remembers of the peer are dropped: another announcer
            // supplies them.
            let num_tracked_left = self
                .config
                .max_tx_announces_tracked_per_peer
                .saturating_sub(num_tracked);
            not_held_tx_hashes.truncate(num_tracked_left);
        }
        if is_delayed {
            // The limit on the requests in flight applies when the delay ends.
            self.delay_tx_requests(peer, not_held_tx_hashes);
        } else {
            let num_requests_left = self
                .config
                .max_tx_requests_in_flight_per_peer
                .saturating_sub(num_asked);
            let num_to_ask = num_requests_left.min(not_held_tx_hashes.len());
            if let Some(state) = self.peers.get_mut(&peer) {
                for tx_hash in not_held_tx_hashes.drain(num_to_ask..) {
                    state.waiting_tx_announces.push(tx_hash);
                }
            }
            self.request_txs_not_held(peer, not_held_tx_hashes, now);
        }
        for tx_hash in tx_hashes {
            if let Some(request) = self.in_flight.get_mut(tx_hash) {
                request.add_announcer(peer);
            }
        }
    }

    /// Whether `tx_hash` waits for a request with `peer` to end.
    fn waits_for_request(&self, peer: PeerId, tx_hash: TxHash) -> bool {
        self.peers
            .get(&peer)
            .is_some_and(|state| state.waiting_tx_announces.contains(&tx_hash))
    }

    /// Asks `peer` for the transactions it announced that waited for a request with it to
    /// end, as many as its requests in flight leave room for, the first announced first. Each
    /// is handled as if announced now, so one that arrived meanwhile is not asked for, but is
    /// not held again to the limit on what the node remembers of the peer, which it passed.
    pub(super) fn request_waiting_tx_announces(&mut self, peer: PeerId, now: u64) {
        // Every pass takes at least one transaction off the queue, and puts none back: it
        // takes no more than there is room to ask for.
        loop {
            let Some(state) = self.peers.get_mut(&peer) else {
                return;
            };
            let num_requests_left = self
                .config
                .max_tx_requests_in_flight_per_peer
                .saturating_sub(self.in_flight.num_asked_of(peer));
            let tx_hashes = state.waiting_tx_announces.take_first(num_requests_left);
            if tx_hashes.is_empty() {
                return;
            }
            self.handle_tx_announce(peer, &tx_hashes, AnnounceStage::Admitted, now);
        }
    }

    /// Holds the requests for `tx_hashes`, which the inbound `peer` announced, in one batch, and
    /// has the transport end its delay. One whose request is held already stays in its batch:
    /// a peer that repeats its announcement does not put the request off.
    fn delay_tx_requests(&mut self, peer: PeerId, tx_hashes: Vec<TxHash>) {
        let mut batch_tx_hashes = Vec::new();
        let mut num_delayed_tx_announces: usize = 0;
        for tx_hash in tx_hashes {
            match self.delayed_requests.entry(tx_hash) {
                Entry::Occupied(mut delayed) => {
                    if delayed.get().contains(&peer) {
                        continue;
                    }
                    delayed.get_mut().push(peer);
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(vec![peer]);
                    batch_tx_hashes.push(tx_hash);
                }
            }
            // Counted as delayed from here on, not as waiting too.
            num_delayed_tx_announces += 1;
            if let Some(state) = self.peers.get_mut(&peer) {
                state.stop_waiting(tx_hash);
            }
        }
        if let Some(state) = self.peers.get_mut(&peer) {
            state.num_delayed_tx_announces += num_delayed_tx_announces;
        }
        if batch_tx_hashes.is_empty() {
            return;
        }
        let batch = self.next_delayed_batch;
        self.next_delayed_batch += 1;
        self.delayed_batches.insert(batch, batch_tx_hashes);
        self.actions.push(Action::DelayTxRequests {
            batch,
            delay_millis: self.config.inbound_tx_request_delay_millis,
        });
    }

    /// `peer` became the asked peer of the request for `tx_hash`: its announcement waits no
    /// longer and is an announcer of the delayed request no longer, so the transaction is
    /// remembered of it once.
    fn remember_as_asked(&mut self, peer: PeerId, tx_hash: TxHash) {
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        state.stop_waiting(tx_hash);
        if state.num_delayed_tx_announces == 0 {
            return;
        }
        let Some(announcers) = self.delayed_requests.get_mut(&tx_hash) else {
            return;
        };
        let Some(index) = announcers.iter().position(|announcer| *announcer == peer) else {
            return;
        };
        announcers.remove(index);
        state.num_delayed_tx_announces = state
            .num_delayed_tx_announces
            .checked_sub(1)
            .expect("the peer was counted when it made or joined the entry");
    }

    /// Serves signed transactions from the pool, pending blocks and storage (§2.3).
    pub(super) fn on_get_txs(&mut self, peer: PeerId, tx_hashes: &[TxHash]) {
        let mut reply = TxsReply::default();
        for tx_hash in tx_hashes {
            match self.held_tx(*tx_hash) {
                Some(transaction) => reply.txs.push(transaction),
                None => reply.not_found.push(*tx_hash),
            }
        }
        self.send(peer, Message::Txs(reply));
    }

    /// Serves only copies signed by the requested keys (§2.3).
    pub(super) fn on_get_listed_txs(&mut self, peer: PeerId, entries: &[TxListEntry]) {
        let mut reply = TxsReply::default();
        for entry in entries {
            match self.held_copy(entry) {
                Some(transaction) => reply.txs.push(transaction),
                None => reply.not_found.push(entry.tx_hash),
            }
        }
        self.send(peer, Message::Txs(reply));
    }

    /// Serves bodies with or without a known authorization (§8.7).
    pub(super) fn on_get_bodies(&mut self, peer: PeerId, tx_hashes: &[TxHash]) {
        let mut reply = BodiesReply::default();
        for tx_hash in tx_hashes {
            match self.held_body(*tx_hash) {
                Some(body) => reply.bodies.push(body),
                None => reply.not_found.push(*tx_hash),
            }
        }
        self.send(peer, Message::Bodies(reply));
    }

    /// Processes a peer's transaction reply in order and retries requests for missing copies.
    pub(super) fn on_txs(&mut self, peer: PeerId, reply: TxsReply, now: u64) {
        let mut restorations = Vec::new();
        let result = reply.txs.into_iter().try_for_each(|transaction| {
            if self.on_interval_transaction(peer, &transaction, now, &mut restorations) {
                return Ok(());
            }
            self.on_tx_received(peer, transaction, now, &mut restorations)
        });
        // Save verified copies before a disconnect records the penalty and retries open requests.
        self.flush_restorations(&mut restorations);
        if let Err(reason) = result {
            self.disconnect(peer, reason, now);
            return;
        }
        // A hash named twice counts once: each `NotFound` of the asked peer declines the entry
        // asked for, and moves the request on (design §4.5 step 5).
        let mut not_found_seen: HashSet<TxHash> = HashSet::new();
        let mut lacks_an_announced_tx = false;
        for tx_hash in reply.not_found {
            if !not_found_seen.insert(tx_hash) {
                continue;
            }
            self.on_interval_transaction_not_found(peer, tx_hash, now);
            if let Some(request) = self
                .in_flight
                .get(&tx_hash)
                .filter(|request| request.asked() == peer)
            {
                lacks_an_announced_tx |= request.is_for_an_announcement();
                self.on_asked_copy_not_found(tx_hash, now);
            }
        }
        // One fault for the reply, however many of its hashes are missing.
        if lacks_an_announced_tx {
            self.minor_fault(peer, now);
        }
        // The reply ended requests with the peer, which leaves room for what it announced
        // since.
        self.request_waiting_tx_announces(peer, now);
    }

    /// Makes earlier verified signatures visible before the head can change or a peer is penalized.
    pub(super) fn flush_restorations(&mut self, restorations: &mut Vec<WriteOp>) {
        if !restorations.is_empty() {
            self.storage.write(take(restorations));
        }
    }

    /// Asks the same peer for another copy needed by a pending block, or tries the next peer.
    fn on_asked_copy_not_found(&mut self, tx_hash: TxHash, now: u64) {
        let Some(request) = self.in_flight.get_mut(&tx_hash) else {
            return;
        };
        if let Some(declined_entry) = request.entry.take() {
            // NotFound covers only the requested keys. Another block may list the same
            // transaction under different keys, and this peer may have that copy (§4.5 step 5).
            request.declined.push(declined_entry);
            if let Some(next_entry) = self.pending.awaited_entry(tx_hash, &request.declined) {
                request.entry = Some(next_entry.clone());
                request.deadline = now.saturating_add(self.config.request_timeout_secs);
                let peer = request.asked();
                self.send(peer, Message::GetListedTxs(vec![next_entry]));
                return;
            }
        }
        self.retry_from_fallback(tx_hash, now);
    }

    /// Verifies a requested transaction and offers it to pending blocks and the pool.
    /// Returns a disconnect reason if the peer sent an invalid transaction.
    fn on_tx_received(
        &mut self,
        peer: PeerId,
        transaction: Transaction,
        now: u64,
        restorations: &mut Vec<WriteOp>,
    ) -> Result<(), DisconnectReason> {
        let tx_hash = transaction.tx_hash(self.config.chain_id);
        let Some(request) = self
            .in_flight
            .get(&tx_hash)
            .filter(|request| request.asked() == peer)
        else {
            return Ok(());
        };
        let entry = TxListEntry::of_transaction(&transaction, self.config.chain_id);
        // Other keys may answer an earlier request for any copy. Keep waiting for the
        // requested keys without penalizing the peer (§4.4).
        if request.entry.as_ref().is_some_and(|asked| asked != &entry) {
            return Ok(());
        }
        self.mark_known(peer, tx_hash.0);
        // A pending block needs its exact signer keys even if we hold another copy (§4.4).
        let is_awaited = self.pending.awaits(&entry);
        if !is_awaited && self.has_settled_copy(tx_hash) {
            self.end_request(tx_hash, now);
            return Ok(());
        }
        let outcome = match self.check_offered_tx(&transaction) {
            // Cancel this request before the disconnect retries the others (§4.4).
            Err(NotAdmitted::NeverIncludable(_)) => {
                self.in_flight.remove(&tx_hash);
                return Err(DisconnectReason::NeverIncludableTx);
            }
            // Leave the request in flight so another peer can supply a valid signature.
            Err(NotAdmitted::InvalidSignature) => {
                return Err(DisconnectReason::InvalidAuthorization);
            }
            // A local policy refusal carries no peer penalty.
            Err(NotAdmitted::Refused(refusal)) => SubmitOutcome::Refused(refusal),
            // The state can still refuse a copy that a pending block lists.
            Ok(()) => {
                let offer = Offer {
                    from: Some(peer),
                    announce: true,
                    seen: now,
                };
                self.accept_verified(transaction, offer, now, restorations)
            }
        };
        if let SubmitOutcome::Refused(refusal) = outcome
            && refusal.is_for_signing_keys()
        {
            // The hash does not cover the signers. The next announcer may have a copy by the
            // right keys, and each of the others may have this one.
            self.forget_who_knows(tx_hash);
            self.retry_from_fallback(tx_hash, now);
        } else {
            self.end_request(tx_hash, now);
        }
        Ok(())
    }

    /// Closes the request or tries the next peer if a pending block still needs another copy.
    fn end_request(&mut self, tx_hash: TxHash, now: u64) {
        if self.pending.misses(tx_hash) {
            self.retry_from_fallback(tx_hash, now);
        } else {
            self.in_flight.remove(&tx_hash);
        }
    }

    /// Asks `peer` for `tx_hashes`, transactions of which the caller knows the node lacks the copy
    /// it wants, such as the missing set of a pending block, whose hashes the node may hold signed
    /// by other keys, registering each in `in_flight`. A transaction already in flight gets
    /// `peer` as a fallback instead. One a pending block misses is asked for by its entry, with
    /// `GetListedTxs`, so that the peer answers with the copy the block lists or not at all;
    /// any other with `GetTxs` (design §4.5 step 5). It reads memory only, so a peer that
    /// repeats a message cannot make the node read its storage once for every transaction of
    /// a block.
    pub(super) fn request_txs_not_held(&mut self, peer: PeerId, tx_hashes: Vec<TxHash>, now: u64) {
        let mut fresh_tx_hashes: Vec<TxHash> = Vec::new();
        let mut fresh_entries: Vec<TxListEntry> = Vec::new();
        let deadline = now.saturating_add(self.config.request_timeout_secs);
        for tx_hash in tx_hashes {
            if let Some(request) = self.in_flight.get_mut(&tx_hash) {
                request.add_fallback(peer);
                continue;
            }
            let entry = self.pending.awaited_entry(tx_hash, &[]);
            self.in_flight
                .insert(tx_hash, InFlightRequest::new(peer, deadline, entry.clone()));
            self.remember_as_asked(peer, tx_hash);
            match entry {
                Some(entry) => fresh_entries.push(entry),
                None => fresh_tx_hashes.push(tx_hash),
            }
        }
        for chunk in fresh_tx_hashes.chunks(MAX_TX_HASHES_PER_REQUEST) {
            self.send(peer, Message::GetTxs(chunk.to_vec()));
        }
        for chunk in fresh_entries.chunks(MAX_TX_HASHES_PER_REQUEST) {
            self.send(peer, Message::GetListedTxs(chunk.to_vec()));
        }
    }

    /// `peer` showed that it has a block that is pending here, by announcing it or by listing
    /// its header in a sync: it is another source of the block's transactions (design §4.5
    /// step 1). The transactions still missing are asked of it; for one whose request is in
    /// flight it becomes a fallback instead. Without the request, a block whose first request
    /// was given up (`NotFound`, a timeout, a disconnect) would stay pending until forgotten.
    pub(super) fn fetch_missing_from(&mut self, peer: PeerId, block_hash: BlockHash, now: u64) {
        let Some(pending) = self.pending.get_mut(block_hash) else {
            return;
        };
        if !pending.announcers.contains(&peer) {
            pending.announcers.push(peer);
        }
        // `txs_asked_at` stays: a peer that repeats its announcement would otherwise put off,
        // for as long as it likes, the time the other announcers are asked again.
        // A transaction is missing until a copy signed by the keys the block lists arrives,
        // whatever other copy the node holds.
        let missing_tx_hashes: Vec<TxHash> = pending.missing.iter().copied().collect();
        self.request_txs_not_held(peer, missing_tx_hashes, now);
    }

    /// Asks the announcers of the announced blocks that still lack transactions for them
    /// again, each block once `request_timeout_secs` have passed since it arrived or since
    /// this last asked for it (design §4.5 step 5). A peer forwards a block before it holds the
    /// block's transactions (§2.5 step 6) and answers `NotFound` until it has fetched them,
    /// and nothing tells the node when that is: the transaction that completes the block
    /// there joins the chain with it and is not announced on its own. With no other announcer
    /// the request was given up, and the block stayed pending until it was forgotten.
    ///
    /// The earliest announcer still connected is asked and the later ones are its fallbacks;
    /// a transaction with a request in flight only gets them as fallbacks. A block that came
    /// by a header sync is left to its sync, which asks within its window.
    ///
    /// One call asks for at most `max_sync_txs_per_pass` transactions, in the order of the
    /// blocks' heights, so that a chain of pending blocks does not fill a peer's send queue;
    /// the first block is asked for whatever it lacks, and the rest wait for the next tick.
    pub(super) fn ask_announcers_again(&mut self, now: u64) {
        let mut due: Vec<(Height, BlockHash)> = self
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.origin == BlockOrigin::Announce
                    && !pending.missing.is_empty()
                    && now.saturating_sub(pending.txs_asked_at) >= self.config.request_timeout_secs
            })
            .map(|(block_hash, pending)| (pending.height, *block_hash))
            .collect();
        due.sort_unstable();
        let mut num_requested = 0;
        for (_, block_hash) in due {
            let Some(pending) = self.pending.get_mut(block_hash) else {
                continue;
            };
            if num_requested > 0
                && num_requested + pending.missing.len() > self.config.max_sync_txs_per_pass
            {
                break;
            }
            num_requested += pending.missing.len();
            pending.txs_asked_at = now;
            let missing_tx_hashes: Vec<TxHash> = pending.missing.iter().copied().collect();
            let announcers = pending.announcers.clone();
            for announcer in announcers {
                if self.peers.contains_key(&announcer) {
                    self.request_txs_not_held(announcer, missing_tx_hashes.clone(), now);
                }
            }
        }
    }

    /// `peer` listed, in a header sync, a block that is pending here: it is another source of
    /// the block's transactions (design §4.5 step 1). The block joins the peer's sync window,
    /// so what it lacks is asked of the peer as the window allows, `max_blocks_in_flight_per_peer`
    /// blocks at a time ([`Self::advance_sync`]), like a block the sync brought itself.
    /// `num_asked_again` counts the blocks one listing has put back at the head of the queue.
    ///
    /// A peer's headers can cover every pending block at once, a thousand of them on a devnet
    /// node that catches up. Asking for all they lack in one go queued more messages than a
    /// peer's send queue holds: the service dropped the peer, at every redial.
    pub(super) fn sync_pending_from(
        &mut self,
        peer: PeerId,
        block_hash: BlockHash,
        num_asked_again: &mut usize,
    ) {
        let Some(pending) = self.pending.get_mut(block_hash) else {
            return;
        };
        if !pending.announcers.contains(&peer) {
            pending.announcers.push(peer);
        }
        if pending.missing.is_empty() {
            return;
        }
        let is_requested = pending
            .missing
            .iter()
            .any(|tx_hash| self.in_flight.contains_key(tx_hash));
        let Some(state) = self.peers.get_mut(&peer) else {
            return;
        };
        if state.sync_in_flight.contains(&block_hash) {
            // In the peer's window already. If no request is left for what it lacks, every one
            // was given up (`NotFound`, a timeout, a disconnect of the peer asked): the block
            // goes back to the head of the queue, behind those this listing put there before
            // it, so that the peer is asked again first for it, in chain order, and within
            // the caps of a pass like any other block.
            if !is_requested {
                state.sync_in_flight.remove(&block_hash);
                let position = (*num_asked_again).min(state.sync_queue.len());
                state.sync_queue.insert(position, block_hash);
                *num_asked_again += 1;
            }
        } else if !state.sync_queue.contains(&block_hash) {
            state.sync_queue.push_back(block_hash);
        }
    }

    /// Moves a request to its next connected fallback or retires it (design §5.3
    /// E10). The fallback is asked for the copy a pending block misses now, if one does, or
    /// for any copy, as [`Self::request_txs_not_held`] asks.
    pub(super) fn retry_from_fallback(&mut self, tx_hash: TxHash, now: u64) {
        let Some(request) = self.in_flight.get_mut(&tx_hash) else {
            return;
        };
        while let Some(next) = request.fallbacks.pop_front() {
            if self.peers.contains_key(&next) {
                request.deadline = now.saturating_add(self.config.request_timeout_secs);
                request.declined.clear();
                request.entry = self.pending.awaited_entry(tx_hash, &[]);
                let message = match request.entry.clone() {
                    Some(entry) => Message::GetListedTxs(vec![entry]),
                    None => Message::GetTxs(vec![tx_hash]),
                };
                self.in_flight.ask_instead(&tx_hash, next);
                self.remember_as_asked(next, tx_hash);
                self.send(next, message);
                return;
            }
        }
        self.in_flight.remove(&tx_hash);
    }
}

/// Where the transactions handed to [`Node::handle_tx_announce`] are on their way to being
/// asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnnounceStage {
    /// Just announced by an inbound peer: their requests are held back in `delayed_requests`.
    ToDelay,
    /// Just announced, to ask for now.
    ToAsk,
    /// Announced earlier and remembered since, in `delayed_requests` or among the peer's
    /// `waiting_tx_announces`: to ask for now, and already within what the node remembers of
    /// the peer.
    Admitted,
}
