//! End to end over localhost (design §2.8): a signed transaction reaches the nodes that keep a pool
//! but not an observer, a producer's block reaches everyone and changes the state the same way
//! everywhere, and a late joiner syncs the chain headers-first.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_p2p::peer::PeerCounts;
use starknet_pq_pow::compact_target::CompactTarget;
use std::net::SocketAddr;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{AuthorizationEntry, ProofBytes, ProofOutput};
use starknet_pq_ledger_core::{
    BLOCK_GAS_LIMIT, DelayParams, FeeParams, GasAmount, GasPrice, RoleLists, SigningKey,
    TransactionVersion, TripletIndex,
    inclusion_gas::{self, InclusionGasContext},
};
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::service::{
    AccountAtHead, BlockContents, BlockParts, BlockReadError, BlockSelector, HeadWithHeader,
    NodeEvent, NodeHandle, ServiceConfig, SyncState, TxStatus, start,
};
use starknet_pq_net::transport::{NoSessionAuth, dial};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::candidate_book::{CandidateCap, CandidateRefreshSecs};
use starknet_pq_p2p::config::{GenesisParams, NodeConfig, ProducerConfig};
use starknet_pq_p2p::hash::{Address, BlockHash, Digest};
use starknet_pq_p2p::interval_size::IntervalSize;
use starknet_pq_p2p::message::{Channel, Handshake, MAX_TX_HASHES_PER_REQUEST, Message, TxsReply};
use starknet_pq_p2p::node::{
    AuxProofRefusal, CandidateRefusal, ExtendProvenChainError, Node, PolicyStateAtHead,
    ProvenEndProof, ProvenHead, Refusal, SubmitOutcome,
};
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::proven_ranges_reply::{ListedRange, RangeListing};
use starknet_pq_p2p::release_outcome::ReleaseListEntry;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::{AccountRecord, MemoryStorage, Storage, WriteOp};
use starknet_pq_p2p::transaction::{
    Action, Amount, Nonce, SignatureScheme, Transaction, Transfer, Transfers, TxBody,
};
use starknet_pq_p2p::tx_list_entry::listed_tx_hashes;
use starknet_pq_p2p::units::{Height, NetworkId, ProtocolVersion};
use starknet_pq_pow::aux_pow::{AuxPow, AuxPowError, ChainId};
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::work::Work;

const NETWORK: NetworkId = NetworkId(7);
const WAIT: Duration = Duration::from_secs(20);
/// The key of the account the genesis state funds.
static PAYER: LazyLock<SigningKey> = LazyLock::new(|| SigningKey::slh_blake2s_128s(&[1; 48]));
const PAYER_FUNDS: Amount = Amount(1_000_000_000);

fn payer_address() -> Address {
    PAYER.address()
}
const REWARD: u128 = 1_000_000;

/// The genesis header every node of the test's network stores: what a node picks for itself
/// does not change it.
fn genesis() -> BlockHeader {
    node_config(true, false).genesis_header()
}

fn genesis_params() -> GenesisParams {
    GenesisParams {
        timestamp: 1_700_000_000,
        difficulty_target: CompactTarget::EASIEST,
    }
}

fn delay_params() -> DelayParams {
    DelayParams::new(BLOCK_GAS_LIMIT).expect("a full block covers the heaviest delayed transfer")
}

fn node_config(relay_txs: bool, producer: bool) -> NodeConfig {
    NodeConfig {
        network: NETWORK,
        relay_txs,
        min_version: ProtocolVersion::V1,
        max_version: ProtocolVersion::V1,
        genesis: genesis_params(),
        genesis_accounts: vec![(payer_address(), PAYER_FUNDS)],
        signature_schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        block_gas_limit: BLOCK_GAS_LIMIT,
        fee_params: FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap(),
        delay_params: delay_params(),
        max_txs_per_block: 64,
        max_headers_per_reply: 100,
        max_pending_headers_per_peer: 200,
        max_blocks_in_flight_per_peer: 4,
        max_sync_txs_per_pass: 4_096,
        max_pending_blocks_per_peer: 64,
        max_held_bytes: 1 << 24,
        block_interval_secs: 10,
        max_future_timestamp_secs: 60,
        pending_forget_intervals: 6,
        pool_limits: PoolLimits {
            max_txs: 100,
            max_bytes: 1 << 24,
        },
        pool_tx_ttl_secs: 3_600,
        replace_bump_percent: 10,
        account_cache_size: 1_024,
        ban_duration_secs: 3_600,
        request_timeout_secs: 5,
        inbound_tx_request_delay_millis: 300,
        invalid_cache_size: 64,
        known_inventory_size: 256,
        producer: producer.then_some(ProducerConfig {
            maturity_secs: 0,
            rebuild_interval_secs: 1,
            candidate_refresh: CandidateRefreshSecs::new(30).unwrap(),
            candidate_cap: CandidateCap::DEFAULT,
        }),
        replace_proven_signatures: false,
        checkpoint_cap: None,
    }
}

fn rules() -> FixedTargetRules {
    FixedTargetRules {
        chain_id: ChainId(0x5350),
        target: CompactTarget::EASIEST,
        reward: Amount(REWARD),
    }
}

async fn spawn_node(relay_txs: bool, producer: bool) -> NodeHandle {
    let node = Node::new(
        node_config(relay_txs, producer),
        MemoryStorage::new(),
        rules(),
        now_secs(),
    )
    .unwrap();
    serve(node).await
}

/// The clock, in seconds since the Unix epoch.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Starts the service of `node`, listening on a free port of localhost.
async fn serve(node: Node<MemoryStorage, FixedTargetRules>) -> NodeHandle {
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut config = ServiceConfig::new(NETWORK, Some(listen));
    config.tick_interval = Duration::from_millis(50);
    let (handle, _task) = start(node, config, NoSessionAuth).await.unwrap();
    handle
}

fn payment_body(nonce: u64, price: u128, to: Address, amount: u128) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: payer_address(),
        nonce: Nonce(nonce),
        price: GasPrice(price),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            transfers: Transfers::new(vec![Transfer {
                recipient: to,
                amount: Amount(amount),
            }])
            .unwrap(),
        },
        metadata: None,
    }
}

/// `body` signed by the funded account.
fn signed(body: TxBody) -> Transaction {
    let owner = PAYER.authorize_tx(&body.tx_hash(NETWORK)).unwrap();
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

/// The gas of `transaction`, a payment of the funded account, where its recipient has no
/// record yet.
fn gas_creating_a_record(transaction: &Transaction) -> GasAmount {
    let body = &transaction.body;
    let Action::Transfer { transfers, .. } = &body.action else {
        panic!("a payment");
    };
    inclusion_gas::calculate(
        body,
        &transaction.authorization,
        InclusionGasContext {
            num_new_recipients: transfers.len(),
            ..InclusionGasContext::INITIAL
        },
    )
    .unwrap()
}

/// The funded account pays `amount` to `to` at a price of 2 per unit of gas.
fn payment(nonce: u64, to: Address, amount: u128) -> Transaction {
    signed(payment_body(nonce, 2, to, amount))
}

/// Polls `check` until it returns `true`, failing after [`WAIT`].
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An AuxPoW of `header` that meets the easiest target, which half of all hashes do.
fn easiest_aux_pow(header: &BlockHeader) -> AuxPow {
    easiest_aux_pow_of(&header.hash())
}

/// An AuxPoW of the block of `block_hash` that meets the easiest target.
fn easiest_aux_pow_of(block_hash: &BlockHash) -> AuxPow {
    BitcoinJob::new(block_hash, 0)
        .expect("a hash without the magic bytes")
        .grind(CompactTarget::EASIEST, 0, u32::MAX)
        .aux_pow
        .expect("a nonce in 2^32 meets the easiest target")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transactions_and_blocks_relay_and_a_late_joiner_syncs() {
    let producer = spawn_node(true, true).await;
    let pool_node = spawn_node(true, false).await;
    let observer = spawn_node(false, false).await;
    let producer_addr = producer.local_addr().unwrap();

    pool_node.add_candidate(producer_addr).await.unwrap();
    observer.add_candidate(producer_addr).await.unwrap();
    wait_for("connections", || async {
        producer.num_peers().await.unwrap() == 2
            && pool_node.num_peers().await.unwrap() == 1
            && observer.num_peers().await.unwrap() == 1
    })
    .await;
    // The producer was dialed by both, and each of them dialed it.
    assert_eq!(
        producer.peer_counts().await.unwrap(),
        PeerCounts {
            num_inbound: 2,
            num_outbound: 0
        }
    );
    assert_eq!(
        observer.peer_counts().await.unwrap(),
        PeerCounts {
            num_inbound: 0,
            num_outbound: 1
        }
    );

    // A transaction: announced to the node with a pool, which fetches and verifies it; the
    // observer never hears of it.
    let payee = Address::from([9; 32]);
    let tx = payment(0, payee, 100);
    // The payee has no record: the transfer creates it.
    let gas = u128::from(gas_creating_a_record(&tx).0);
    let tx_hash = tx.tx_hash(NETWORK);
    assert_eq!(
        producer.submit_transaction(tx.clone()).await.unwrap(),
        SubmitOutcome::Pool
    );
    wait_for("transaction relay", || async {
        pool_node.has_tx(tx_hash).await.unwrap()
    })
    .await;
    assert_eq!(pool_node.pool_size().await.unwrap(), 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!observer.has_tx(tx_hash).await.unwrap());

    // An account has a single live transaction: the sender's next one is refused until the
    // first is included, and so is a cheaper one with the same nonce.
    let next = payment(1, payee, 5);
    let next_hash = next.tx_hash(NETWORK);
    assert_eq!(
        producer.submit_transaction(next.clone()).await.unwrap(),
        SubmitOutcome::Refused(Refusal::NonceTooHigh {
            expected_nonce: Nonce(0)
        })
    );
    let cheaper = signed(payment_body(0, 1, payee, 7));
    assert_eq!(
        producer.submit_transaction(cheaper).await.unwrap(),
        SubmitOutcome::Refused(Refusal::ReplacementUnderpriced {
            pool_tx_hash: tx_hash
        })
    );

    wait_for("a template containing the payment", || async {
        producer
            .template()
            .await
            .unwrap()
            .is_some_and(|template| listed_tx_hashes(&template.tx_list) == [tx_hash])
    })
    .await;
    let template = producer.template().await.unwrap().unwrap();
    assert_eq!(listed_tx_hashes(&template.tx_list), vec![tx_hash]);

    // The candidate that pays an address is the template's block for that address, as the
    // template stands when the call is answered: a later second may have stamped it anew.
    let reward_address = Address::from([1; 32]);
    let candidate = producer
        .candidate_for(reward_address)
        .await
        .unwrap()
        .unwrap();
    let mined = candidate.header;
    assert_eq!(
        mined,
        BlockHeader {
            timestamp: mined.timestamp,
            ..template.header(reward_address)
        }
    );
    let aux_pow = easiest_aux_pow(&mined);
    let block_hash = producer
        .aux_proof_submitted(candidate.block_hash, aux_pow_bytes(&aux_pow))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(block_hash, candidate.block_hash);
    assert_eq!(producer.head().await.unwrap().hash, block_hash);
    let stored = producer.header(block_hash).await.unwrap().unwrap();
    assert_eq!(stored.height, Height(1));
    assert_eq!(stored.header, mined);
    // What a process built on the node reads of the chain.
    assert_eq!(
        producer.main_chain_at(Height(1)).await.unwrap(),
        Some(block_hash)
    );
    assert_eq!(producer.main_chain_at(Height(2)).await.unwrap(), None);
    assert_eq!(
        producer.block_transactions(block_hash).await.unwrap(),
        Some(vec![tx.clone()])
    );
    assert_eq!(
        producer
            .block_transactions(BlockHash(Digest([9; 32])))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        producer.header(BlockHash(Digest([9; 32]))).await.unwrap(),
        None
    );
    wait_for("block relay", || async {
        pool_node.head().await.unwrap().hash == block_hash
            && observer.head().await.unwrap().hash == block_hash
    })
    .await;
    // The observer fetched the transaction to validate the block (design §2.8, "a node
    // without a pool"). Every node reached the same state by applying the block.
    assert!(observer.has_tx(tx_hash).await.unwrap());
    for node in [&producer, &pool_node, &observer] {
        assert_eq!(*node.account(payee).await.unwrap().balance, 100);
        let payer = node.account(payer_address()).await.unwrap();
        assert_eq!(*payer.balance, *PAYER_FUNDS - 100 - 2 * gas);
        assert_eq!(*payer.nonce, 1);
        let producer_account = node.account(Address::from([1; 32])).await.unwrap();
        assert_eq!(*producer_account.balance, REWARD + 2 * gas);
        // Every node keeps the block with the AuxPoW it travelled with.
        assert_eq!(
            node.aux_pow(block_hash).await.unwrap(),
            Some(aux_pow.clone())
        );
    }
    // The block took the transaction out of the pools and used its nonce. Now the wallet sends
    // the next nonce, which is relayed like the first.
    assert_eq!(producer.pool_size().await.unwrap(), 0);
    assert_eq!(
        producer.submit_transaction(next).await.unwrap(),
        SubmitOutcome::Pool
    );
    wait_for("the next nonce in the pools", || async {
        pool_node.has_tx(next_hash).await.unwrap()
    })
    .await;
    assert_eq!(producer.pool_size().await.unwrap(), 1);
    assert_eq!(pool_node.pool_size().await.unwrap(), 1);

    // A node joining later learns the chain from the producer: headers first, then the
    // transaction lists, then the transactions.
    let late = spawn_node(true, false).await;
    late.add_candidate(producer_addr).await.unwrap();
    wait_for("late sync", || async {
        late.head().await.unwrap().hash == block_hash
    })
    .await;
    assert!(late.has_tx(tx_hash).await.unwrap());
    assert_eq!(*late.account(payee).await.unwrap().balance, 100);

    let metrics = producer.metrics().await.unwrap();
    assert_eq!(metrics.txs_pooled, 2);
    assert_eq!(metrics.invalid_signatures, 0);
    assert_eq!(pool_node.metrics().await.unwrap().signatures_verified, 2);
    assert_eq!(producer.num_peers().await.unwrap(), 3);

    // What the connections carried, per kind of message. The pool node has one peer, the
    // producer: one handshake each way, and the two transactions fetched from it.
    let kind = |name: &str| {
        Message::KIND_NAMES
            .iter()
            .position(|kind_name| *kind_name == name)
            .unwrap()
    };
    let pool_node_stats = pool_node.message_stats();
    let handshake = pool_node_stats[kind("Handshake")];
    assert_eq!((handshake.num_sent, handshake.num_received), (1, 1));
    // Both sides encode a handshake in the same number of bytes.
    assert_eq!(handshake.sent_bytes, handshake.received_bytes);
    assert!(handshake.sent_bytes > 4, "{handshake:?}");
    let txs = pool_node_stats[kind("Txs")];
    assert_eq!((txs.num_received, txs.num_sent), (2, 0));
    // Handling a payload verifies its signature, which takes time.
    assert!(txs.handling_nanos > 0, "{txs:?}");
    // Every byte the pool node read of a kind, the producer wrote, to it or to another peer.
    let producer_stats = producer.message_stats();
    for (received, sent) in pool_node_stats.iter().zip(&producer_stats) {
        assert!(received.num_received <= sent.num_sent);
        assert!(received.received_bytes <= sent.sent_bytes);
    }
    // The observer has no pool: the one payload it read is the block's transaction.
    let observer_txs = observer.message_stats()[kind("Txs")];
    assert_eq!((observer_txs.num_received, observer_txs.num_sent), (1, 0));
    assert!(observer_txs.received_bytes < txs.received_bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_network_peers_are_dropped_after_the_handshake() {
    let node = spawn_node(true, false).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut stranger_config = node_config(true, false);
    stranger_config.network = NetworkId(8);
    let stranger = Node::new(stranger_config, MemoryStorage::new(), rules(), now).unwrap();
    // The stranger speaks on our transport network id but claims another in its handshake.
    let (stranger_handle, _task) =
        start(stranger, ServiceConfig::new(NETWORK, None), NoSessionAuth)
            .await
            .unwrap();
    let mut events = node.subscribe();
    stranger_handle
        .add_candidate(node.local_addr().unwrap())
        .await
        .unwrap();
    let mut connected = false;
    let started = Instant::now();
    loop {
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for the handshake to be refused"
        );
        match tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            NodeEvent::PeerConnected { .. } => connected = true,
            NodeEvent::PeerDisconnected { .. } => break,
            _ => {}
        }
    }
    assert!(connected);
    wait_for("disconnect", || async {
        node.num_peers().await.unwrap() == 0
    })
    .await;
}

/// A peer that asks for more replies at once than the node queues to it, and reads none of
/// them until the queue is busy, is answered in full and stays connected (design §2, "Replies
/// wait for the peer to read").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_requests_larger_than_the_send_queue_is_answered_in_full() {
    // Replies of far more bytes together than the megabyte from which the service stops
    // handling a peer's requests, and than the socket buffers absorb.
    const NUM_REQUESTS: u64 = 300;
    let node = spawn_node(true, false).await;
    let tx = payment(0, Address::from([9; 32]), 100);
    let tx_hash = tx.tx_hash(NETWORK);
    assert_eq!(
        node.submit_transaction(tx.clone()).await.unwrap(),
        SubmitOutcome::Pool
    );

    let link = dial(node.local_addr().unwrap(), NETWORK, WAIT)
        .await
        .unwrap();
    let (mut replies, mut control) = link.stream.into_split();
    let genesis_hash = genesis().hash();
    let handshake = Message::Handshake(Handshake {
        version: ProtocolVersion::V1,
        network: NETWORK,
        relay_txs: false,
        head: genesis_hash,
        work: Work::default(),
    });
    write_message(&mut control, &handshake).await.unwrap();
    // Each reply carries the transaction as many times as a request can name it, so the
    // replies together are far more than the sockets buffer.
    let request = Message::GetTxs(vec![tx_hash; MAX_TX_HASHES_PER_REQUEST]);
    let requests = tokio::spawn(async move {
        for _ in 0..NUM_REQUESTS {
            write_message(&mut control, &request).await.unwrap();
        }
        // Kept open: closing it would end the peer.
        control
    });

    let kind = |name: &str| {
        Message::KIND_NAMES
            .iter()
            .position(|kind_name| *kind_name == name)
            .unwrap()
    };
    // The node reads every request while we read no reply, though it answers them only as we
    // read: its reader does not wait for the send queue, since the connection is also how it
    // would read our replies to it.
    wait_for("every request read", || async {
        node.message_stats()[kind("GetTxs")].num_received == NUM_REQUESTS
    })
    .await;

    let expected_reply = Message::Txs(TxsReply {
        txs: vec![tx; MAX_TX_HASHES_PER_REQUEST],
        not_found: vec![],
    });
    for num_read in 0..NUM_REQUESTS {
        // The node's own messages to us, its handshake first, share the connection.
        let reply = loop {
            let (message, _) = tokio::time::timeout(WAIT, read_message(&mut replies))
                .await
                .unwrap_or_else(|_| panic!("timed out after {num_read} replies"))
                .unwrap_or_else(|error| {
                    panic!("the node dropped us after {num_read} replies: {error}")
                });
            if message.channel() == Channel::Bulk {
                break message;
            }
        };
        // Not `assert_eq!`, which would print a reply of several kilobytes on a mismatch.
        assert!(reply == expected_reply, "reply {num_read} differs");
    }
    let _control = requests.await.unwrap();
    assert_eq!(node.num_peers().await.unwrap(), 1);
    // The writer counts a reply once it is written, which can be after we read it.
    wait_for("every reply counted as sent", || async {
        node.message_stats()[kind("Txs")].num_sent == NUM_REQUESTS
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_submissions_and_reads_use_the_canonical_head() {
    let node = spawn_node(true, false).await;
    let payer = payer_address();
    let recipient = Address(Digest([7; 32]));
    let genesis_head = node.head().await.unwrap();
    assert_eq!(genesis_head.height, Height::GENESIS);

    // Before submission the account is funded and the node is caught up.
    let funded = AccountAtHead {
        head: genesis_head,
        record: AccountRecord {
            balance: PAYER_FUNDS,
            ..AccountRecord::default()
        },
        policy_state: PolicyStateAtHead::default(),
    };
    assert_eq!(node.account_at_head(payer).await.unwrap(), funded);
    assert_eq!(
        node.sync_state().await.unwrap(),
        SyncState {
            head_height: Height::GENESIS,
            synced: true,
            head_is_best_stored_block: true,
            has_pool_peer: false,
            num_peers: 0,
        }
    );
    assert_eq!(
        node.head_with_header().await.unwrap(),
        Some(HeadWithHeader {
            head: genesis_head,
            header: genesis(),
        })
    );

    // The submission sees the local pool. The canonical account stays unchanged.
    let first = payment(0, recipient, 100);
    let first_hash = first.tx_hash(NETWORK);
    assert_eq!(
        node.submit_transaction(first).await.unwrap(),
        SubmitOutcome::Pool
    );
    assert_eq!(
        node.tx_status(first_hash).await.unwrap(),
        TxStatus {
            head: genesis_head,
            inclusion: None,
            delayed: Ok(None),
        }
    );

    assert_eq!(node.account_at_head(payer).await.unwrap(), funded);

    let rival = payment(0, recipient, 101);
    let rival_hash = rival.tx_hash(NETWORK);
    assert_eq!(
        node.outcome_before_authorization(rival.clone())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        node.submit_transaction(rival).await.unwrap(),
        SubmitOutcome::Refused(Refusal::ReplacementUnderpriced {
            pool_tx_hash: first_hash
        })
    );
    assert_eq!(
        node.outcome_before_authorization(payment(1, recipient, 100))
            .await
            .unwrap(),
        Some(SubmitOutcome::Refused(Refusal::NonceTooHigh {
            expected_nonce: Nonce(0)
        }))
    );
    assert_eq!(node.tx_status(rival_hash).await.unwrap().inclusion, None);

    // Blocks: the genesis block by each way of naming it, with and without its bodies and its
    // list of releases, which is empty: genesis has no release phase. Nothing above the head
    // or under an unknown hash.
    let genesis_block = BlockContents {
        hash: genesis_head.hash,
        stored: node.header(genesis_head.hash).await.unwrap().unwrap(),
        tx_list: vec![],
        bodies: None,
        releases: None,
    };
    for selector in [
        BlockSelector::Head,
        BlockSelector::Hash(genesis_head.hash),
        BlockSelector::Height(Height::GENESIS),
    ] {
        assert_eq!(
            node.block_contents(selector, BlockParts::default())
                .await
                .unwrap(),
            Some(genesis_block.clone()),
            "{selector:?}"
        );
        assert_eq!(
            node.block_contents(
                selector,
                BlockParts {
                    bodies: true,
                    raw: false,
                    releases: false,
                }
            )
            .await
            .unwrap(),
            Some(BlockContents {
                bodies: Some(vec![]),
                ..genesis_block.clone()
            }),
            "{selector:?} with bodies"
        );
        assert_eq!(
            node.block_contents(
                selector,
                BlockParts {
                    bodies: false,
                    raw: false,
                    releases: true,
                }
            )
            .await
            .unwrap(),
            Some(BlockContents {
                releases: Some(vec![]),
                ..genesis_block.clone()
            }),
            "{selector:?} with releases"
        );
    }
    for selector in [
        BlockSelector::Height(Height(1)),
        BlockSelector::Hash(BlockHash(Digest([9; 32]))),
    ] {
        assert_eq!(
            node.block_contents(
                selector,
                BlockParts {
                    bodies: true,
                    raw: false,
                    releases: true,
                }
            )
            .await
            .unwrap(),
            None,
            "{selector:?}"
        );
    }
}

/// A verifier of format 9 that accepts no proof: enough to tell a node that has a verifier
/// from one that has none.
struct RefusingVerifier;

impl ProofVerifier for RefusingVerifier {
    fn format(&self) -> u8 {
        9
    }

    fn range_digest(&self, _entries: &[AuthorizationEntry]) -> Option<ProofOutput> {
        None
    }

    fn fold_output(&self, chain_output: &ProofOutput, _range_digest: &ProofOutput) -> ProofOutput {
        *chain_output
    }

    fn verifies(&self, _proof: &ProofBytes, _output: &ProofOutput) -> bool {
        false
    }
}

/// A prover's entry points on the handle (design §8.4): the proven chain's end, the latest
/// chain proof, and a listing, which reaches the node's own check once it has a verifier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_given_to_the_handle_is_the_node_s_to_check_once_it_has_a_verifier() {
    let node = spawn_node(false, false).await;
    let genesis_hash = genesis().hash();
    let at_genesis = ProvenHead {
        end: genesis_hash,
        end_height: Height(0),
        since_checkpoint: IntervalSize::EMPTY,
    };
    assert_eq!(node.proven_head().await.unwrap(), at_genesis);
    assert_eq!(node.chain_proof().await.unwrap(), None);

    let unknown_block = BlockHash::from([9; 32]);
    let listing = |format: u8| {
        RangeListing::new(
            vec![ListedRange {
                last: unknown_block,
                records: vec![],
            }],
            format,
            ProofBytes::new(vec![1; 8]).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        node.extend_proven_chain(genesis_hash, listing(9))
            .await
            .unwrap(),
        Err(ExtendProvenChainError::NoVerifier)
    );
    node.set_proof_verifier(Box::new(RefusingVerifier))
        .await
        .unwrap();
    // Now each refusal is the node's own: of the format, of where the listing starts, and
    // of the block its range ends at.
    assert_eq!(
        node.extend_proven_chain(genesis_hash, listing(0))
            .await
            .unwrap(),
        Err(ExtendProvenChainError::WrongFormat { found: 0 })
    );
    assert_eq!(
        node.extend_proven_chain(unknown_block, listing(9))
            .await
            .unwrap(),
        Err(ExtendProvenChainError::NotAtProvenEnd {
            proven_end: genesis_hash
        })
    );
    assert_eq!(
        node.extend_proven_chain(genesis_hash, listing(9))
            .await
            .unwrap(),
        Err(ExtendProvenChainError::RangeNotOnChain { index: 0 })
    );
    assert_eq!(node.proven_head().await.unwrap(), at_genesis);
    assert_eq!(node.chain_proof().await.unwrap(), None);
    // At genesis there is no chain proof to fold onto, and nothing to go back from.
    assert_eq!(
        node.proven_end_proof().await.unwrap(),
        ProvenEndProof::NotHeld
    );
    assert_eq!(
        node.rewind_proven_chain_to_last_checkpoint().await.unwrap(),
        at_genesis
    );
}

/// A verifier of format 9 whose every range has the same digest, and that says a proof was
/// handed to it and then waits to be told whether the proof verifies: verifying takes as long
/// as the test lets it.
struct GatedVerifier {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    verdicts: std::sync::Mutex<std::sync::mpsc::Receiver<bool>>,
}

impl ProofVerifier for GatedVerifier {
    fn format(&self) -> u8 {
        9
    }

    fn range_digest(&self, _entries: &[AuthorizationEntry]) -> Option<ProofOutput> {
        Some(ProofOutput([7; 32]))
    }

    fn fold_output(&self, _chain_output: &ProofOutput, range_digest: &ProofOutput) -> ProofOutput {
        *range_digest
    }

    fn verifies(&self, _proof: &ProofBytes, _output: &ProofOutput) -> bool {
        self.started.send(()).unwrap();
        self.verdicts
            .lock()
            .unwrap()
            .recv_timeout(WAIT)
            .expect("the test gives a verdict")
    }
}

/// The service verifies a proof off its own task (design §8.5): while one is being verified
/// it answers its callers, and the listing's result comes with the verdict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_service_goes_on_while_a_proof_is_verified_and_the_listing_s_result_follows() {
    let node = spawn_node(true, true).await;
    let genesis_hash = genesis().hash();
    // One block on genesis, with no transaction, for a listing to end at.
    let block_hash = mine_a_block(&node, Address::from([7; 32])).await;

    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let (verdicts_tx, verdicts_rx) = std::sync::mpsc::channel();
    node.set_proof_verifier(Box::new(GatedVerifier {
        started: started_tx,
        verdicts: std::sync::Mutex::new(verdicts_rx),
    }))
    .await
    .unwrap();
    let listing = RangeListing::new(
        vec![ListedRange {
            last: block_hash,
            records: vec![],
        }],
        9,
        ProofBytes::new(vec![1; 8]).unwrap(),
    )
    .unwrap();

    for (verifies, result, proven_end) in [
        (
            false,
            Err(ExtendProvenChainError::ProofRejected),
            genesis_hash,
        ),
        (true, Ok(()), block_hash),
    ] {
        let extending = tokio::spawn({
            let (node, listing) = (node.clone(), listing.clone());
            async move { node.extend_proven_chain(genesis_hash, listing).await }
        });
        tokio::time::timeout(WAIT, started_rx.recv())
            .await
            .expect("the proof reaches the verifier in time")
            .expect("the verifier is alive");
        // The verifier holds the proof and has not answered: the service answers meanwhile,
        // and nothing is written.
        assert_eq!(node.proven_head().await.unwrap().end, genesis_hash);
        assert_eq!(node.head().await.unwrap().hash, block_hash);
        assert!(!extending.is_finished());

        verdicts_tx.send(verifies).unwrap();
        assert_eq!(extending.await.unwrap().unwrap(), result);
        assert_eq!(node.proven_head().await.unwrap().end, proven_end);
    }
    let counts = node.proof_check_counts();
    assert_eq!((counts.num_verified, counts.num_rejected), (1, 1));
}

/// `aux_pow` in Namecoin's `CAuxPow` serialization, as pool software sends a proof: the parent
/// block's hash as zeros, the coinbase at index 0, and this chain at index 0 of the aux tree.
/// Each branch has fewer than 0xfd hashes.
fn aux_pow_bytes(aux_pow: &AuxPow) -> Vec<u8> {
    let mut bytes = aux_pow.coinbase_tx.as_slice().to_vec();
    bytes.extend_from_slice(&[0; 32]);
    for branch in [
        aux_pow.coinbase_branch.as_slice(),
        aux_pow.aux_branch.as_slice(),
    ] {
        bytes.push(u8::try_from(branch.len()).expect("a count under 0xfd"));
        for hash in branch {
            bytes.extend_from_slice(&hash.0);
        }
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }
    bytes.extend_from_slice(&aux_pow.bitcoin_header);
    bytes
}

/// The two calls of a pool, on the handle (design §6.8): a candidate for the pool's address,
/// a proof for it, and a block that a second node takes and that pays the address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_for_an_address_and_its_proof_make_a_block_that_pays_the_address() {
    let producer = spawn_node(true, true).await;
    let other = spawn_node(true, false).await;
    other
        .add_candidate(producer.local_addr().unwrap())
        .await
        .unwrap();
    wait_for("the connection", || async {
        producer.num_peers().await.unwrap() == 1 && other.num_peers().await.unwrap() == 1
    })
    .await;
    wait_for("a template", || async {
        producer.template().await.unwrap().is_some()
    })
    .await;
    let genesis_hash = genesis().hash();
    let pool_address = Address::from([7; 32]);

    // A node that produces no blocks has no candidate to give, and holds none.
    assert_eq!(
        other.candidate_for(pool_address).await.unwrap(),
        Err(CandidateRefusal::NoTemplate)
    );

    let candidate = producer.candidate_for(pool_address).await.unwrap().unwrap();
    assert_eq!(candidate.block_hash, candidate.header.hash());
    assert_eq!(candidate.header.reward_address, pool_address);
    assert_eq!(candidate.header.parent_hash, genesis_hash);
    assert_eq!(candidate.height, Height(1));
    assert_eq!(*candidate.credit, REWARD);
    assert_eq!(candidate.forgotten, None);
    // The address is answered with the same candidate again.
    assert_eq!(
        producer.candidate_for(pool_address).await.unwrap(),
        Ok(candidate)
    );

    let aux_pow = easiest_aux_pow_of(&candidate.block_hash);
    let proof = aux_pow_bytes(&aux_pow);
    // The refusals are the node's: an unknown hash, and a proof of another block.
    assert_eq!(
        producer
            .aux_proof_submitted(BlockHash(Digest([9; 32])), proof.clone())
            .await
            .unwrap(),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    assert_eq!(
        other
            .aux_proof_submitted(candidate.block_hash, proof.clone())
            .await
            .unwrap(),
        Err(AuxProofRefusal::UnknownCandidate)
    );
    let of_another_block = easiest_aux_pow_of(&genesis_hash);
    assert_eq!(
        producer
            .aux_proof_submitted(candidate.block_hash, aux_pow_bytes(&of_another_block))
            .await
            .unwrap(),
        Err(AuxProofRefusal::ProofFails(AuxPowError::WrongAuxRoot))
    );
    assert_eq!(producer.head().await.unwrap().hash, genesis_hash);

    // The proof makes the block: it is the producer's head, stored with the proof's AuxPoW.
    assert_eq!(
        producer
            .aux_proof_submitted(candidate.block_hash, proof.clone())
            .await
            .unwrap(),
        Ok(candidate.block_hash)
    );
    assert_eq!(producer.head().await.unwrap().hash, candidate.block_hash);
    assert_eq!(
        producer.aux_pow(candidate.block_hash).await.unwrap(),
        Some(aux_pow)
    );
    // The second node takes it, and both credit the pool's address what the call said.
    wait_for("block relay", || async {
        other.head().await.unwrap().hash == candidate.block_hash
    })
    .await;
    for node in [&producer, &other] {
        assert_eq!(
            node.account(pool_address).await.unwrap().balance,
            candidate.credit
        );
        assert_eq!(
            *node.account(Address::from([1; 32])).await.unwrap().balance,
            0
        );
    }
    // The candidate went with its head: the proof again is of no candidate.
    assert_eq!(
        producer
            .aux_proof_submitted(candidate.block_hash, proof)
            .await
            .unwrap(),
        Err(AuxProofRefusal::UnknownCandidate)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_block_of_the_current_chain_without_its_list_of_releases_is_a_broken_state() {
    // A producer makes a block on genesis without its service, and stores the block's list
    // of releases, which is empty.
    let now = now_secs();
    let mut node = Node::new(node_config(true, true), MemoryStorage::new(), rules(), now).unwrap();
    let candidate = node
        .candidate_for(Address::from([7; 32]), now)
        .expect("a synced producer has a template");
    let aux_pow = easiest_aux_pow_of(&candidate.block_hash);
    let block_hash = node
        .aux_proof_submitted(candidate.block_hash, &aux_pow_bytes(&aux_pow), now)
        .unwrap();
    assert_eq!(node.storage().block_releases(block_hash), Some(vec![]));

    // The seeded break: the list's row goes, and the block stays the head of a node restarted
    // on the storage.
    let mut storage = node.into_storage();
    storage.write(vec![WriteOp::DeleteBlockReleases { block_hash }]);
    let node = serve(Node::new(node_config(true, true), storage, rules(), now).unwrap()).await;
    assert_eq!(node.head().await.unwrap().hash, block_hash);

    // Not asked for, the list is not read; asked for, its absence is the typed error.
    let without = node
        .block_contents(BlockSelector::Head, BlockParts::default())
        .await
        .unwrap()
        .expect("the head is stored");
    assert_eq!(without.releases, None);
    assert_eq!(
        releases_of(&node, block_hash).await,
        Err(BlockReadError::MissingReleaseList(block_hash))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_a_block_that_leaves_the_current_chain_lists_no_releases() {
    // Two producers that do not know each other make rival chains: one block, and two.
    let loser = spawn_node(true, true).await;
    let winner = spawn_node(true, true).await;
    let left_block = mine_a_block(&loser, Address::from([1; 32])).await;
    let first_block = mine_a_block(&winner, Address::from([2; 32])).await;
    let second_block = mine_a_block(&winner, Address::from([2; 32])).await;
    assert_eq!(releases_of(&loser, left_block).await, Ok(Some(vec![])));

    // The loser takes the chain with more work, and keeps its own block off it.
    loser
        .add_candidate(winner.local_addr().unwrap())
        .await
        .unwrap();
    wait_for("the reorg to the winner's chain", || async {
        loser.head().await.unwrap().hash == second_block
    })
    .await;
    for block_hash in [first_block, second_block] {
        assert_eq!(
            releases_of(&loser, block_hash).await,
            Ok(Some(vec![])),
            "{block_hash}"
        );
    }
    assert_eq!(releases_of(&loser, left_block).await, Ok(None));
}

/// Makes a block on `node`'s head that pays `reward_address`, as a pool does: a candidate for
/// the address, and its proof of work.
async fn mine_a_block(node: &NodeHandle, reward_address: Address) -> BlockHash {
    let head_hash = node.head().await.unwrap().hash;
    wait_for("a template on the head", || async {
        node.template()
            .await
            .unwrap()
            .is_some_and(|template| template.parent_hash == head_hash)
    })
    .await;
    let candidate = node.candidate_for(reward_address).await.unwrap().unwrap();
    let aux_pow = easiest_aux_pow_of(&candidate.block_hash);
    node.aux_proof_submitted(candidate.block_hash, aux_pow_bytes(&aux_pow))
        .await
        .unwrap()
        .unwrap()
}

/// The list of releases `node` gives for its stored block `block_hash`.
async fn releases_of(
    node: &NodeHandle,
    block_hash: BlockHash,
) -> Result<Option<Vec<ReleaseListEntry>>, BlockReadError> {
    node.block_contents(
        BlockSelector::Hash(block_hash),
        BlockParts {
            bodies: false,
            raw: false,
            releases: true,
        },
    )
    .await
    .map(|block| block.expect("a stored block").releases)
}
