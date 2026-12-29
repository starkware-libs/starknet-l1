//! The task that drives a [`Wallet`] against a running node: it reads the accounts from the
//! node's state, sends orders at a steady rate, and announces again what is not
//! included.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{Address, Nonce, TxHash};
use starknet_pq_net::service::{AccountAtHead, NodeHandle, ServiceStopped, TxStatus};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::node::SubmitOutcome;
use starknet_pq_p2p::units::PeerId;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::wallet::{
    Order, OrderError, SignedOrder, TransferEnd, Wallet, WalletStats, WalletTimings,
};

/// What the wallet sends next from an account.
pub trait OrderSource: Send + 'static {
    /// The order of account `account` at `nonce`, the nonce its transaction will carry.
    fn next_order(&mut self, account: usize, nonce: Nonce) -> Order;

    /// Whether the order of account `account` at `nonce` is sent as soon as the account may
    /// send one, ahead of the accounts whose turn comes first: one that must reach a block soon
    /// after the account's previous transaction, such as a change that cancels the delayed
    /// transfer before it. None is, unless the source says so. An urgent order that was not
    /// sent at its nonce waits its turn there like any other.
    fn is_urgent(&self, _account: usize, _nonce: Nonce) -> bool {
        false
    }
}

impl<F, O> OrderSource for F
where
    F: FnMut(usize, Nonce) -> O + Send + 'static,
    O: Into<Order>,
{
    fn next_order(&mut self, account: usize, nonce: Nonce) -> Order {
        self(account, nonce).into()
    }
}

/// Which peers the wallet announces a transaction to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routing {
    /// Every peer that keeps a pool.
    AllPeers,
    /// One peer per account: the accounts are dealt out over the connected pool peers, in
    /// address order, and an account's transactions are announced to its peer alone. The other
    /// peers learn them from that one. When a peer connects or goes away the accounts are
    /// dealt out again over the peers that are there.
    OnePeerPerAccount,
}

/// A wallet shared between its loop and whoever reads its figures.
pub type SharedWallet = Arc<Mutex<Wallet>>;

/// The figures of `wallet` now.
pub fn stats(wallet: &SharedWallet) -> WalletStats {
    lock(wallet).stats()
}

/// How long the transactions of `wallet` took so far.
pub fn timings(wallet: &SharedWallet) -> WalletTimings {
    lock(wallet).timings().clone()
}

/// Signing never mutates the wallet. Only the loop can submit a completed order.
pub struct SigningResult {
    account: usize,
    nonce: Nonce,
    order: Order,
    signed_order: SignedOrder,
    elapsed: Duration,
}

/// Drives wallet reconciliation independently of the pace of new orders.
pub struct WalletLoop {
    wallet: SharedWallet,
    routing: Routing,
    next_account: usize,
    signing: JoinSet<SigningResult>,
    reserved: HashSet<usize>,
    failed_at: Vec<Option<Nonce>>,
    num_peers: usize,
    refreshed_at_head: Option<BlockHash>,
}

impl WalletLoop {
    pub fn new(wallet: SharedWallet, routing: Routing) -> Self {
        Self {
            wallet,
            routing,
            next_account: 0,
            signing: JoinSet::new(),
            reserved: HashSet::new(),
            failed_at: Vec::new(),
            num_peers: 0,
            refreshed_at_head: None,
        }
    }

    /// Refresh all accounts and reannounce outstanding transactions, even when paused.
    /// Returns the observed head when connected and ready to submit.
    pub async fn refresh(
        &mut self,
        handle: &NodeHandle,
    ) -> Result<Option<BlockHash>, ServiceStopped> {
        let num_accounts = lock(&self.wallet).num_accounts();
        if self.failed_at.len() != num_accounts {
            self.failed_at.resize(num_accounts, None);
            self.refreshed_at_head = None;
        }
        if !refresh(handle, &self.wallet, &mut self.refreshed_at_head).await? {
            return Ok(None);
        }
        let sync = handle.sync_state().await?;
        let num_peers_now = sync.num_peers;
        let more_peers = num_peers_now > self.num_peers;
        if num_peers_now == 0 && self.num_peers > 0 {
            warn!(target: "wallet", "no peer: payments paused");
        } else if num_peers_now > 0 && self.num_peers == 0 {
            info!(target: "wallet", peers = num_peers_now, "connected: payments running");
        }
        self.num_peers = num_peers_now;
        if more_peers {
            lock(&self.wallet).make_rebroadcasts_due();
        }
        if self.num_peers == 0 || !sync.synced || !sync.head_is_best_stored_block {
            return Ok(None);
        }
        let now = now_secs();
        let due = lock(&self.wallet).take_due_rebroadcasts(now);
        for (account, transaction) in due {
            let tx_hash = transaction.tx_hash(lock(&self.wallet).chain_id());
            announce(handle, self.routing, account, tx_hash, transaction).await?;
            info!(target: "wallet", tx_hash = %short(tx_hash), "transaction announced again");
        }

        Ok(self.refreshed_at_head)
    }

    /// Includes completed jobs until the loop collects them.
    pub fn num_signing(&self) -> usize {
        self.signing.len()
    }

    /// Reserve one eligible sender and sign off the async runtime and outside the wallet lock.
    pub fn start_signing(
        &mut self,
        orders: &mut impl OrderSource,
        num_active_accounts: usize,
    ) -> bool {
        let wallet = &self.wallet;
        let sender = next_sender(
            &lock(wallet),
            orders,
            self.next_account,
            &self.failed_at[..num_active_accounts],
            &self.reserved,
        );
        let Some(sender) = sender else {
            return false;
        };
        let account = sender.account;
        if !sender.urgent {
            self.next_account = account
                .checked_add(1)
                .expect("account is below the active count")
                % num_active_accounts;
        }
        let nonce = lock(wallet).record(account).nonce;
        let order = orders.next_order(account, nonce);
        let unsigned = match lock(wallet).prepare(account, order.clone()) {
            Ok(unsigned) => unsigned,
            Err(OrderError::Busy) => return false,
            Err(error) => {
                self.failed_at[account] = Some(nonce);
                warn!(target: "wallet", account, %error, "order not sent");
                return false;
            }
        };
        self.reserved.insert(account);
        self.signing.spawn_blocking(move || {
            let started = Instant::now();
            let signed_order = unsigned.sign();
            SigningResult {
                account,
                nonce,
                order,
                signed_order,
                elapsed: started.elapsed(),
            }
        });
        true
    }

    /// Returns `Ok(None)` when no signing job is in flight or awaiting collection.
    /// Cancel-safe. Collecting releases the sender even on a pause or disconnect.
    pub async fn next_signature(&mut self) -> Result<Option<SigningResult>, ServiceStopped> {
        let Some(job) = self.signing.join_next().await else {
            return Ok(None);
        };
        let completion = job.map_err(|_| ServiceStopped)?;
        self.reserved.remove(&completion.account);
        lock(&self.wallet).record_signing(completion.elapsed);
        Ok(Some(completion))
    }

    /// After refresh, discard work invalidated by a new head or a smaller active set.
    fn revalidate(
        &self,
        completion: SigningResult,
        num_ready_accounts: usize,
    ) -> Option<SignedOrder> {
        let SigningResult {
            account,
            nonce,
            order,
            signed_order,
            ..
        } = completion;
        if num_ready_accounts < 2 || account >= num_ready_accounts {
            warn!(target: "wallet", account, num_ready_accounts, "discarding signing result: active accounts changed");
            return None;
        }
        let wallet = lock(&self.wallet);
        if !wallet.may_send(account) {
            warn!(target: "wallet", account, ?nonce, "discarding signing result: sender no longer eligible");
            return None;
        }
        let current_nonce = wallet.record(account).nonce;
        if current_nonce != nonce {
            warn!(target: "wallet", account, ?nonce, ?current_nonce, "discarding signing result: nonce changed");
            return None;
        }
        let current = match wallet.prepare(account, order) {
            Ok(current) => current,
            Err(error) => {
                warn!(target: "wallet", account, ?nonce, %error, "discarding signing result: cannot prepare order");
                return None;
            }
        };
        if !current.matches(&signed_order.transaction) {
            warn!(target: "wallet", account, ?nonce, "discarding signing result: transaction or signing keys changed");
            return None;
        }
        Some(signed_order)
    }

    /// Submit a collected result before selecting another sender.
    pub async fn submit(
        &mut self,
        handle: &NodeHandle,
        completion: SigningResult,
        num_ready_accounts: usize,
    ) -> Result<(), ServiceStopped> {
        let account = completion.account;
        let Some(signed_order) = self.revalidate(completion, num_ready_accounts) else {
            return Ok(());
        };
        let wallet = &self.wallet;
        let transaction = signed_order.transaction.clone();
        let tx_hash = transaction.tx_hash(lock(wallet).chain_id());
        let tx_nonce = signed_order.nonce;
        // Sent now, not at the start of the round: signing and the announcements before
        // it took time that is not this transaction's wait for a block.
        lock(wallet).record_sent(account, signed_order, now_secs());
        match announce(handle, self.routing, account, tx_hash, transaction).await? {
            outcome if node_holds(outcome) => {
                debug!(target: "wallet", account, %tx_hash, ?outcome, "transaction sent");
            }
            outcome => {
                self.failed_at[account] = Some(tx_nonce);
                lock(wallet).forget(account, tx_nonce);
                warn!(target: "wallet", account, %tx_hash, ?outcome, "the node did not take the transaction");
            }
        }
        Ok(())
    }
}

/// Hands `transaction` of account `account` to the node and has it announced as `routing`
/// says, also if the peers were told before.
async fn announce(
    handle: &NodeHandle,
    routing: Routing,
    account: usize,
    tx_hash: TxHash,
    transaction: Transaction,
) -> Result<SubmitOutcome, ServiceStopped> {
    if routing == Routing::OnePeerPerAccount
        && let Some(peer) = peer_of(account, &handle.pool_peers().await?)
    {
        return handle.submit_transaction_to(transaction, peer).await;
    }

    // The node may have dropped it; hand it over again, then announce it.
    let outcome = handle.submit_transaction(transaction).await?;
    handle.rebroadcast_transaction(tx_hash).await?;
    Ok(outcome)
}

/// The peer account `account` announces to among `peers`, the connected pool peers in address
/// order.
fn peer_of(account: usize, peers: &[(PeerId, SocketAddr)]) -> Option<PeerId> {
    (!peers.is_empty()).then(|| peers[account % peers.len()].0)
}

/// The account a round sends an order from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sender {
    account: usize,
    /// Whether its order is urgent ([`OrderSource::is_urgent`]): it does not take the turn of
    /// the round robin.
    urgent: bool,
}

/// Choose among senders that [`Wallet::may_send`] accepts and that no signing job
/// has reserved. Return `None` if no such sender exists. The lowest-numbered urgent
/// sender goes first. Otherwise take the first eligible sender from `next_account`,
/// wrapping around.
///
/// `failed_at[account]` is the nonce at which the last order of account `account` was not
/// sent, if one was not: the wallet or the node refused it. At that nonce its order is not
/// urgent and waits its turn, so an urgent order that keeps failing does not take every
/// round from the other accounts.
fn next_sender(
    wallet: &Wallet,
    orders: &dyn OrderSource,
    next_account: usize,
    failed_at: &[Option<Nonce>],
    reserved: &HashSet<usize>,
) -> Option<Sender> {
    let num_accounts = failed_at.len();
    let may_send = |account: &usize| !reserved.contains(account) && wallet.may_send(*account);
    let urgent = (0..num_accounts).filter(may_send).find(|account| {
        let nonce = wallet.record(*account).nonce;
        failed_at[*account] != Some(nonce) && orders.is_urgent(*account, nonce)
    });
    if let Some(account) = urgent {
        return Some(Sender {
            account,
            urgent: true,
        });
    }
    (0..num_accounts)
        .map(|offset| (next_account + offset) % num_accounts)
        .find(may_send)
        .map(|account| Sender {
            account,
            urgent: false,
        })
}

/// Whether the wallet should keep tracking the transaction until its nonce is used.
fn node_holds(outcome: SubmitOutcome) -> bool {
    matches!(
        outcome,
        SubmitOutcome::Pool | SubmitOutcome::AlreadyIncluded
    )
}

/// The first 12 hex digits of a transaction hash.
fn short(tx_hash: impl core::fmt::Display) -> String {
    let mut text = tx_hash.to_string();
    text.truncate(12);
    text
}

fn lock(wallet: &SharedWallet) -> std::sync::MutexGuard<'_, Wallet> {
    wallet.lock().expect("the wallet lock is never poisoned")
}

/// Apply one consistent head. If it changed between reads, skip this round.
async fn refresh(
    node: &impl NodeReads,
    wallet: &SharedWallet,
    refreshed_at_head: &mut Option<BlockHash>,
) -> Result<bool, ServiceStopped> {
    let head = node.head_hash().await?;
    if *refreshed_at_head == Some(head) {
        return Ok(true);
    }
    let addresses: Vec<_> = {
        let wallet = lock(wallet);
        (0..wallet.num_accounts())
            .map(|account| wallet.address(account))
            .collect()
    };
    let mut readings = Vec::with_capacity(addresses.len());
    for address in addresses {
        let reading = node.account(address).await?;
        if reading.head.hash != head {
            return Ok(false);
        }
        readings.push(reading);
    }
    let followed = lock(wallet).transactions_before(|account| readings[account].record.nonce);
    let statuses = if followed.is_empty() {
        Vec::new()
    } else {
        let tx_hashes = followed.iter().map(|(_, _, tx_hash)| *tx_hash).collect();
        node.tx_statuses(tx_hashes).await?
    };
    assert_eq!(
        statuses.len(),
        followed.len(),
        "the node answers for every transaction"
    );
    if statuses.iter().any(|status| status.head.hash != head) {
        return Ok(false);
    }
    let mut wallet = lock(wallet);
    // A node that prunes stops reporting the inclusion of a transaction below the height it
    // keeps. No reorg took it out: a node keeps no undo record of a block it pruned.
    let displaced: HashSet<_> = followed
        .iter()
        .zip(&statuses)
        .filter(|&(&(account, nonce, _), status)| {
            status.inclusion.is_none()
                && !wallet.confirmed_below(account, nonce, status.txs_kept_from_height)
        })
        .map(|(&(account, nonce, _), _)| (account, nonce))
        .collect();
    let now = now_secs();
    for (account, reading) in readings.into_iter().enumerate() {
        wallet.observe_account(account, reading.record, now, |nonce| {
            !displaced.contains(&(account, nonce))
        });
        wallet.observe_policy_state(account, reading.policy_state);
    }
    for ((account, nonce, tx_hash), status) in followed.into_iter().zip(statuses) {
        if let Some(inclusion) = status.inclusion {
            wallet.observe_inclusion(account, nonce, inclusion.height);
        }
        let status = match status.delayed {
            Ok(status) => status,
            Err(error) => {
                warn!(target: "wallet", account, tx = %tx_hash, %error, "no status of a delayed transfer");
                continue;
            }
        };
        match wallet.observe_release(account, nonce, status) {
            Some(TransferEnd::Released) => {
                debug!(target: "wallet", account, tx = %tx_hash, "delayed transfer released");
            }
            Some(TransferEnd::Dropped) => {
                let state = status.map(|status| status.state);
                info!(target: "wallet", account, tx = %tx_hash, state = ?state, "delayed transfer dropped");
            }
            None => {}
        }
    }
    *refreshed_at_head = Some(head);
    Ok(true)
}

/// Each account or status batch belongs to the single head returned with it.
/// Batch results follow request order, including hashes missing from the chain.
trait NodeReads {
    async fn head_hash(&self) -> Result<BlockHash, ServiceStopped>;
    async fn account(&self, address: Address) -> Result<AccountAtHead, ServiceStopped>;
    async fn tx_statuses(&self, tx_hashes: Vec<TxHash>) -> Result<Vec<TxStatus>, ServiceStopped>;
}

impl NodeReads for NodeHandle {
    async fn head_hash(&self) -> Result<BlockHash, ServiceStopped> {
        Ok(self.head().await?.hash)
    }

    async fn account(&self, address: Address) -> Result<AccountAtHead, ServiceStopped> {
        self.account_at_head(address, false).await
    }

    async fn tx_statuses(&self, tx_hashes: Vec<TxHash>) -> Result<Vec<TxStatus>, ServiceStopped> {
        self.tx_statuses(tx_hashes).await
    }
}

#[cfg(test)]
#[path = "wallet_loop_test.rs"]
mod wallet_loop_test;
