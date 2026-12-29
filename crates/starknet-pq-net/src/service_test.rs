use starknet_pq_authorization_proof::{ProofBytes, ProofOutput, TaggedAuthorizationEntry};
use starknet_pq_discovery::GoodOutcome;
use starknet_pq_ledger_core::{Amount, GasAmount, PublicKey, RoleLists, SignatureScheme};
use starknet_pq_p2p::block::HeaderWithAuxPow;
use starknet_pq_p2p::merkle::tx_list_root;
use starknet_pq_p2p::message::{BlockTxHashes, BlockTxHashesReply, Handshake, TxsReply};
use starknet_pq_p2p::peer_score::INVALID_DATA_POINTS;
use starknet_pq_p2p::release_outcome::release_commitment;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{
    Arrival, BlockStatus, MemoryStorage, PruneFloors, PruneLeftover, WriteOp,
};
use starknet_pq_p2p::transfer_status::{DelayedState, TransferStatusEntry};
use starknet_pq_p2p::units::ProtocolVersion;
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;
use tokio::io::{AsyncWriteExt, BufWriter};

use super::*;
use crate::framing::write_message;

#[path = "../tests/common/test_config.rs"]
mod test_config;

const PEER: PeerId = PeerId(1);
const OTHER_PEER: PeerId = PeerId(2);
const RULES: FixedTargetRules = FixedTargetRules { reward: Amount(1) };
const WAIT: Duration = Duration::from_secs(5);
/// Long enough for a task that could run to have run.
const SETTLE: Duration = Duration::from_millis(100);

/// An empty block at `height` on `parent_hash`, stamped `timestamp`.
fn empty_block(parent_hash: BlockHash, height: Height, timestamp: u64) -> BlockHeader {
    BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash,
        height,
        tx_list_commitment: tx_list_root(&[]),
        release_commitment: release_commitment(&[]),
        gas_used: GasAmount(0),
        reward_address: Address::default(),
        timestamp,
        difficulty_target: CompactTarget::EASIEST,
    }
}

/// Stores an empty block at `height` on `parent_hash` in `chain`, off the current chain, and
/// returns its hash.
fn insert_empty_block(
    chain: &mut ChainIndex,
    parent_hash: BlockHash,
    height: Height,
    timestamp: u64,
) -> BlockHash {
    let header = empty_block(parent_hash, height, timestamp);
    let block_hash = header.hash();
    let parent = *chain.get(parent_hash).unwrap();
    chain.insert(
        block_hash,
        StoredHeader {
            header,
            height,
            total_work: parent.total_work.plus(header.difficulty_target.work()),
            status: BlockStatus::Stored,
            arrival: Arrival::GENESIS,
            validated_secs: Some(0),
        },
    );
    block_hash
}

#[test]
fn a_list_the_node_pruned_is_told_apart_from_one_that_is_missing() {
    let mut chain = ChainIndex::new(empty_block(BlockHash::default(), Height::GENESIS, 1));
    let genesis_hash = chain.head().hash;
    let first_hash = insert_empty_block(&mut chain, genesis_hash, Height(1), 2);
    chain.connect(first_hash);
    let second_hash = insert_empty_block(&mut chain, first_hash, Height(2), 3);
    chain.connect(second_hash);
    // A block at the first block's height that is not on the current chain.
    let side_hash = insert_empty_block(&mut chain, genesis_hash, Height(1), 4);
    let header_only_hash = insert_empty_block(&mut chain, genesis_hash, Height(1), 5);
    let header_only = StoredHeader {
        status: BlockStatus::HeaderOnly,
        validated_secs: None,
        ..*chain.get(header_only_hash).unwrap()
    };
    chain.insert(header_only_hash, header_only);
    let read = |storage: &MemoryStorage, block_hash| {
        BlockContents::read(
            &chain,
            storage,
            BlockSelector::Hash(block_hash),
            BlockParts::default(),
        )
    };

    // The storage holds no list at all. With the pass at its start, none was pruned.
    let mut storage = MemoryStorage::new();
    for block_hash in [genesis_hash, first_hash, second_hash, side_hash] {
        assert_eq!(
            read(&storage, block_hash),
            Err(BlockReadError::MissingTxList(block_hash))
        );
    }

    // A pass that was over the undo record of height 1 and over no body: the list of a block off
    // the current chain may go there, and that of the chain's block may not.
    storage.write(vec![WriteOp::SetPruneFloors {
        floors: PruneFloors {
            undo: Height(2),
            ..PruneFloors::default()
        },
    }]);
    assert_eq!(
        read(&storage, side_hash),
        Err(BlockReadError::PrunedTxList(side_hash))
    );
    for block_hash in [genesis_hash, first_hash, second_hash, header_only_hash] {
        assert_eq!(
            read(&storage, block_hash),
            Err(BlockReadError::MissingTxList(block_hash))
        );
    }

    // The first piece of the pass over the first block, which leaves one of its transactions
    // for the next batch: the list is pruned from that write on, and no other is.
    storage.write(vec![
        WriteOp::PruneBlock {
            block_hash: first_hash,
            undo: true,
            list: true,
        },
        WriteOp::PruneTxs {
            block_hash: first_hash,
            first_position: 0,
            listed: vec![tx_hash(1)],
            entries: vec![list_entry(1)],
            bodies: vec![tx_hash(1)],
        },
        WriteOp::SetPruneFloors {
            floors: PruneFloors {
                undo: Height(2),
                bodies: Height(2),
                bodies_end: Height(2),
            },
        },
        WriteOp::SetPruneLeftover {
            leftover: Some(PruneLeftover {
                block_hash: first_hash,
                first_position: 1,
                listed: vec![list_entry(2)],
            }),
        },
    ]);
    assert_eq!(
        storage.prune_leftover().map(|leftover| leftover.listed),
        Some(vec![list_entry(2)])
    );
    assert_eq!(
        read(&storage, first_hash),
        Err(BlockReadError::PrunedTxList(first_hash))
    );
    // And once the pass is done with the block.
    storage.write(vec![
        WriteOp::PruneTxs {
            block_hash: first_hash,
            first_position: 1,
            listed: vec![tx_hash(2)],
            entries: vec![list_entry(2)],
            bodies: vec![tx_hash(2)],
        },
        WriteOp::SetPruneLeftover { leftover: None },
    ]);
    assert_eq!(storage.prune_leftover(), None);
    assert_eq!(
        read(&storage, first_hash),
        Err(BlockReadError::PrunedTxList(first_hash))
    );
    assert_eq!(
        BlockContents::read(
            &chain,
            &storage,
            BlockSelector::Height(Height(1)),
            BlockParts::default()
        ),
        Err(BlockReadError::PrunedTxList(first_hash))
    );
    // So is a block off the current chain at its height, and a header held without its block,
    // which never had a list, is not.
    assert_eq!(
        read(&storage, side_hash),
        Err(BlockReadError::PrunedTxList(side_hash))
    );
    // Genesis is never pruned, and the pass has not reached the second block: a list missing
    // there is a broken invariant.
    for block_hash in [genesis_hash, second_hash, header_only_hash] {
        assert_eq!(
            read(&storage, block_hash),
            Err(BlockReadError::MissingTxList(block_hash))
        );
    }
}

#[test]
fn a_known_header_without_its_transaction_list_fails_even_for_an_empty_block() {
    let chain = ChainIndex::new(empty_block(BlockHash::default(), Height::GENESIS, 1));
    let hash = chain.head().hash;
    let storage = MemoryStorage::new();
    for selector in [
        BlockSelector::Head,
        BlockSelector::Height(Height::GENESIS),
        BlockSelector::Hash(hash),
    ] {
        assert_eq!(
            BlockContents::read(&chain, &storage, selector, BlockParts::default()),
            Err(BlockReadError::MissingTxList(hash)),
            "{selector:?}"
        );
    }
}

fn tx_hash(byte: u8) -> TxHash {
    TxHash::from([byte; 32])
}

/// The entry of a block's list for the transaction `tx_hash(byte)`, signed by one owner key.
fn list_entry(byte: u8) -> TxListEntry {
    TxListEntry {
        tx_hash: tx_hash(byte),
        keys: RoleLists::from_single_signers(
            Some(PublicKey::new(SignatureScheme::SlhBlake2s128s, &[0; 32]).unwrap()),
            None,
        ),
    }
}

/// A control message, which a node may answer with a bulk one.
fn request() -> Message {
    Message::GetTxs(vec![tx_hash(1)])
}

fn small_reply() -> Message {
    Message::Txs(TxsReply {
        txs: vec![],
        not_found: vec![tx_hash(2)],
    })
}

/// A message of a few hundred kilobytes: the transaction list of a block of 8,192
/// transactions.
fn big_reply() -> Message {
    Message::BlockTxHashes(BlockTxHashesReply {
        blocks: vec![BlockTxHashes {
            block_hash: BlockHash::from([1; 32]),
            tx_list: (0..=u8::MAX).cycle().take(8_192).map(list_entry).collect(),
        }],
        not_found: vec![],
    })
}

async fn next<T>(receiver: &mut mpsc::Receiver<T>) -> T {
    tokio::time::timeout(WAIT, receiver.recv())
        .await
        .expect("timed out")
        .expect("closed")
}

#[tokio::test(start_paused = true)]
async fn delayed_batches_are_due_in_the_order_of_their_times_and_not_before() {
    let start = tokio::time::Instant::now();
    let mut delayed = BinaryHeap::new();
    delayed.push(Reverse((start + Duration::from_millis(300), 7)));
    delayed.push(Reverse((start + Duration::from_millis(100), 8)));

    assert_eq!(next_due(&mut delayed).await, 8);
    assert_eq!(start.elapsed(), Duration::from_millis(100));
    assert_eq!(next_due(&mut delayed).await, 7);
    assert_eq!(start.elapsed(), Duration::from_millis(300));
    // With no batch it never completes.
    assert!(
        tokio::time::timeout(WAIT, next_due(&mut delayed))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_writer_keeps_the_order_queued_frees_the_load_and_counts_what_it_wrote() {
    let (near, mut far) = tokio::io::duplex(1 << 20);
    let (send_queue, queued) = mpsc::channel(8);
    let (gate_tx, _gate_rx) = mpsc::unbounded_channel();
    let send_load = Arc::new(SendLoad::default());
    let stats = Arc::new(MessageStats::default());
    let messages = [
        request(),
        big_reply(),
        Message::TxAnnounce(vec![tx_hash(3)]),
        small_reply(),
        request(),
    ];
    let mut queued_bytes = 0;
    for message in &messages {
        let outgoing = Outgoing::new(message);
        queued_bytes += outgoing.frame.len();
        send_load.add(outgoing.frame.len());
        send_queue.send(outgoing).await.unwrap();
    }
    assert_eq!(send_load.num_messages.load(Ordering::Relaxed), 5);
    assert_eq!(send_load.num_bytes.load(Ordering::Relaxed), queued_bytes);
    let writer = tokio::spawn(writer_task(
        PEER,
        near,
        queued,
        Arc::clone(&send_load),
        gate_tx,
        Arc::clone(&stats),
    ));

    let mut frame_bytes = 0;
    for expected in &messages {
        let (message, bytes) = read_message(&mut far).await.unwrap();
        assert_eq!(&message, expected);
        frame_bytes += bytes;
    }
    assert_eq!(frame_bytes, queued_bytes);
    // Counted when a message is out, which can be after it is read.
    tokio::time::timeout(WAIT, async {
        loop {
            let sent: u64 = stats.snapshot().iter().map(|kind| kind.sent_bytes).sum();
            if sent == u64::try_from(frame_bytes).unwrap() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the writer counted the bytes it wrote");
    assert_eq!(send_load.num_messages.load(Ordering::Relaxed), 0);
    assert_eq!(send_load.num_bytes.load(Ordering::Relaxed), 0);
    let snapshot = stats.snapshot();
    assert_eq!(snapshot[request().kind()].num_sent, 2);
    // Every message written is in one bucket of its kind's waits.
    for kind in snapshot {
        assert_eq!(kind.send_wait_counts.iter().sum::<u64>(), kind.num_sent);
    }
    writer.abort();
}

#[tokio::test]
async fn a_message_waits_for_the_whole_of_the_one_queued_before_it() {
    // A connection that holds less than the big message, so the writer is in the middle of
    // it when the announcement is queued.
    let (near, mut far) = tokio::io::duplex(16 << 10);
    let (send_queue, queued) = mpsc::channel(8);
    let (gate_tx, _gate_rx) = mpsc::unbounded_channel();
    let writer = tokio::spawn(writer_task(
        PEER,
        near,
        queued,
        Arc::new(SendLoad::default()),
        gate_tx,
        Arc::new(MessageStats::default()),
    ));
    let announce = Message::TxAnnounce(vec![tx_hash(7)]);
    send_queue.send(Outgoing::new(&big_reply())).await.unwrap();
    send_queue.send(Outgoing::new(&announce)).await.unwrap();
    assert_eq!(read_message(&mut far).await.unwrap().0, big_reply());
    assert_eq!(read_message(&mut far).await.unwrap().0, announce);
    writer.abort();
}

/// An encrypted connection may hold bytes it was given until it is flushed, as the buffer here
/// does: a message is sent whole though nothing is queued after it.
#[tokio::test]
async fn the_writer_flushes_a_message_that_nothing_follows() {
    let (near, mut far) = tokio::io::duplex(1 << 20);
    let (send_queue, queued) = mpsc::channel(8);
    let (gate_tx, _gate_rx) = mpsc::unbounded_channel();
    let writer = tokio::spawn(writer_task(
        PEER,
        BufWriter::new(near),
        queued,
        Arc::new(SendLoad::default()),
        gate_tx,
        Arc::new(MessageStats::default()),
    ));
    send_queue.send(Outgoing::new(&request())).await.unwrap();
    let (received, _) = tokio::time::timeout(WAIT, read_message(&mut far))
        .await
        .expect("the writer kept the message in its buffer")
        .unwrap();
    assert_eq!(received, request());
    writer.abort();
}

#[test]
fn the_send_queue_is_busy_from_its_limit_of_bytes_or_of_messages() {
    let send_load = SendLoad::default();
    assert!(!send_load.is_busy());
    send_load.add(SEND_QUEUE_BUSY_BYTES - 1);
    assert!(!send_load.is_busy());
    send_load.add(1);
    assert!(send_load.is_busy());
    send_load.remove(1);
    assert!(!send_load.is_busy());
    send_load.remove(SEND_QUEUE_BUSY_BYTES - 1);

    // One message of any size is queued, and then the queue is busy until it is out.
    send_load.add(SEND_QUEUE_BUSY_BYTES * 40);
    assert!(send_load.is_busy());
    send_load.remove(SEND_QUEUE_BUSY_BYTES * 40);
    assert!(!send_load.is_busy());

    for _ in 0..SEND_QUEUE_BUSY_MESSAGES - 1 {
        send_load.add(1);
    }
    assert!(!send_load.is_busy());
    send_load.add(1);
    assert!(send_load.is_busy());
    send_load.remove(1);
    assert!(!send_load.is_busy());
}

/// The pieces of a peer's receive side, over a connection the test writes to: its reader
/// and gate tasks, the service's inbound queue, and the load of the peer's send queue,
/// which the test raises so that the gate has to wait.
struct ReceiveSide {
    peer_writes: tokio::io::DuplexStream,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound: mpsc::Receiver<Inbound>,
    send_load: Arc<SendLoad>,
    /// What a writer of this peer tells the gate through.
    gate: mpsc::UnboundedSender<Backlogged>,
    message_stats: Arc<MessageStats>,
    tasks: Vec<JoinHandle<()>>,
}

impl ReceiveSide {
    async fn peer_sends(&mut self, message: &Message) {
        write_message(&mut self.peer_writes, message).await.unwrap();
    }

    async fn next_inbound(&mut self) -> Inbound {
        next(&mut self.inbound).await
    }

    /// Nothing reaches the service within [`SETTLE`]: a fixed wait, to show that the gate or
    /// the reader holds back what comes next.
    async fn nothing_arrives(&mut self) {
        assert!(
            tokio::time::timeout(SETTLE, self.inbound.recv())
                .await
                .is_err(),
            "a message went through"
        );
    }
}

impl Drop for ReceiveSide {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn receive_side() -> ReceiveSide {
    let (peer_writes, reads) = tokio::io::duplex(1 << 20);
    let (inbound_tx, inbound) = mpsc::channel(64);
    let (gate_tx, gate_rx) = mpsc::unbounded_channel();
    let send_load = Arc::new(SendLoad::default());
    let backlog = Arc::new(Backlog::default());
    let message_stats = Arc::new(MessageStats::default());
    let tasks = vec![
        tokio::spawn(reader_task(
            PEER,
            reads,
            inbound_tx.clone(),
            gate_tx.clone(),
            Arc::clone(&backlog),
            Arc::clone(&send_load),
            Arc::clone(&message_stats),
        )),
        tokio::spawn(gate_task(
            PEER,
            gate_rx,
            backlog,
            inbound_tx.clone(),
            Arc::clone(&send_load),
        )),
    ];
    ReceiveSide {
        peer_writes,
        inbound_tx,
        inbound,
        send_load,
        gate: gate_tx,
        message_stats,
        tasks,
    }
}

/// The deadlock the shared connection would bring: a node whose send queue is busy must
/// still read what the peer sends it, its replies above all, since the peer may be waiting
/// to hand them over before it reads ours.
#[tokio::test]
async fn a_busy_send_queue_holds_up_control_messages_but_not_replies() {
    let mut side = receive_side();
    // A megabyte is queued to the peer, and nobody writes it.
    side.send_load.add(SEND_QUEUE_BUSY_BYTES);

    side.peer_sends(&request()).await;
    side.peer_sends(&small_reply()).await;
    side.peer_sends(&small_reply()).await;
    // The replies pass the request, which waits.
    for _ in 0..2 {
        match side.next_inbound().await {
            Inbound::Message(PEER, message, _) => assert_eq!(*message, small_reply()),
            _ => panic!("expected the replies first"),
        }
    }
    side.nothing_arrives().await;

    // One byte under the limit, and the request goes through.
    side.send_load.remove(1);
    match side.next_inbound().await {
        Inbound::Message(PEER, message, _) => {
            assert_eq!(*message, request());
        }
        _ => panic!("expected the request"),
    }
}

/// What keeps the queue near its limit: the reply to a request is queued, and counted,
/// before the gate looks at the load for the next request.
#[tokio::test]
async fn the_next_control_message_waits_until_the_one_before_is_handled() {
    let mut side = receive_side();
    let announce = Message::TxAnnounce(vec![tx_hash(5)]);
    side.peer_sends(&request()).await;
    side.peer_sends(&announce).await;
    let being_handled = match side.next_inbound().await {
        Inbound::Message(PEER, message, being_handled) => {
            assert_eq!(*message, request());
            being_handled
        }
        _ => panic!("expected the request"),
    };
    side.nothing_arrives().await;

    // The service queues a reply that makes the queue busy, and is done with the request.
    side.send_load.add(SEND_QUEUE_BUSY_BYTES);
    drop(being_handled);
    side.nothing_arrives().await;

    // The writer has written the reply.
    side.send_load.remove(SEND_QUEUE_BUSY_BYTES);
    match side.next_inbound().await {
        Inbound::Message(PEER, message, _) => assert_eq!(*message, announce),
        _ => panic!("expected the announcement"),
    }
}

#[tokio::test]
async fn nothing_more_is_read_from_a_peer_until_its_last_reply_is_handled() {
    let mut side = receive_side();
    side.peer_sends(&small_reply()).await;
    side.peer_sends(&small_reply()).await;
    let first_reply = side.next_inbound().await;
    assert!(matches!(first_reply, Inbound::Message(PEER, ..)));

    // Another peer's reply goes through meanwhile.
    let (mut other_peer_writes, reads) = tokio::io::duplex(1 << 20);
    side.tasks.push(tokio::spawn(reader_task(
        OTHER_PEER,
        reads,
        side.inbound_tx.clone(),
        side.gate.clone(),
        Arc::default(),
        Arc::default(),
        Arc::default(),
    )));
    write_message(&mut other_peer_writes, &small_reply())
        .await
        .unwrap();
    let other_reply = side.next_inbound().await;
    assert!(matches!(other_reply, Inbound::Message(OTHER_PEER, ..)));
    side.nothing_arrives().await;
    let num_read = |stats: &MessageStats| stats.snapshot()[small_reply().kind()].num_received;
    assert_eq!(num_read(&side.message_stats), 1);

    // The service is done with the first reply.
    drop(first_reply);
    let second_reply = side.next_inbound().await;
    assert!(matches!(second_reply, Inbound::Message(PEER, ..)));
    assert_eq!(num_read(&side.message_stats), 2);
}

#[tokio::test]
async fn a_connection_that_ends_while_a_reply_is_handled_is_reported_after_it() {
    let mut side = receive_side();
    side.peer_sends(&small_reply()).await;
    side.peer_writes.shutdown().await.unwrap();
    let reply = side.next_inbound().await;
    assert!(matches!(reply, Inbound::Message(PEER, ..)));
    side.nothing_arrives().await;
    drop(reply);
    assert!(matches!(side.next_inbound().await, Inbound::Gone(PEER)));
}

#[tokio::test]
async fn a_malformed_frame_behind_a_reply_is_a_fault_once_the_reply_is_handled() {
    let mut side = receive_side();
    side.peer_sends(&small_reply()).await;
    // A whole frame of one byte, which is the tag of no message.
    side.peer_writes
        .write_all(&[1, 0, 0, 0, 0xff])
        .await
        .unwrap();
    let reply = side.next_inbound().await;
    assert!(matches!(reply, Inbound::Message(PEER, ..)));
    side.nothing_arrives().await;
    drop(reply);
    assert!(matches!(
        side.next_inbound().await,
        Inbound::Faulted(PEER, DisconnectReason::MalformedMessage)
    ));
}

#[tokio::test]
async fn control_messages_reach_the_service_in_order_and_the_end_comes_after_them() {
    let mut side = receive_side();
    let announce = Message::TxAnnounce(vec![tx_hash(5)]);
    side.peer_sends(&request()).await;
    side.peer_sends(&announce).await;
    side.peer_sends(&request()).await;
    side.peer_writes.shutdown().await.unwrap();
    for expected in [request(), announce, request()] {
        match side.next_inbound().await {
            Inbound::Message(PEER, message, _) => assert_eq!(*message, expected),
            _ => panic!("expected a control message"),
        }
    }
    assert!(matches!(side.next_inbound().await, Inbound::Gone(PEER)));
}

/// A peer that asks for much, stops reading and closes its side never reads the queue
/// down: its end is not held back behind the request that waits for that.
#[tokio::test]
async fn the_end_of_a_connection_is_reported_at_once_when_its_send_queue_is_busy() {
    let mut side = receive_side();
    // A megabyte is queued to the peer, and nobody writes it.
    side.send_load.add(SEND_QUEUE_BUSY_BYTES);
    side.peer_sends(&request()).await;
    side.nothing_arrives().await;

    side.peer_writes.shutdown().await.unwrap();
    // The end, and not the request, which the peer cannot be answered.
    assert!(matches!(side.next_inbound().await, Inbound::Gone(PEER)));
    assert!(side.inbound.try_recv().is_err());
}

/// A frame no correct peer sends is a fault also when the request before it still waits for
/// a busy send queue, and so is never handled.
#[tokio::test]
async fn a_malformed_frame_behind_a_waiting_request_is_still_a_fault() {
    // A whole frame of one byte, which is the tag of no message, and a length past the limit.
    for frame in [[1, 0, 0, 0, 0xff].as_slice(), &[0xff; 4]] {
        let mut side = receive_side();
        side.send_load.add(SEND_QUEUE_BUSY_BYTES);
        side.peer_sends(&request()).await;
        side.nothing_arrives().await;

        side.peer_writes.write_all(frame).await.unwrap();
        assert!(
            matches!(
                side.next_inbound().await,
                Inbound::Faulted(PEER, DisconnectReason::MalformedMessage)
            ),
            "{frame:?}"
        );
    }
}

/// A marker queued behind the writer's end is still the peer's fault.
#[tokio::test]
async fn a_malformed_frame_queued_behind_the_writers_end_is_still_a_fault() {
    let mut side = receive_side();
    // Nothing is awaited between the two, so the gate sees them both.
    assert!(side.gate.send(Backlogged::Closed).is_ok());
    assert!(side.gate.send(Backlogged::Malformed).is_ok());
    assert!(matches!(
        side.next_inbound().await,
        Inbound::Faulted(PEER, DisconnectReason::MalformedMessage)
    ));
}

/// The largest load that is not busy lets a message through after the end; the first busy
/// one reports the end in its place.
#[tokio::test]
async fn after_the_end_a_message_goes_through_only_while_the_send_queue_is_not_busy() {
    let send_load = SendLoad::default();
    send_load.add(SEND_QUEUE_BUSY_BYTES - 1);
    send_load.end();
    assert!(send_load.wait_for_room().await);
    send_load.add(1);
    assert!(!send_load.wait_for_room().await);

    // A writer that ended drops what was queued; the node's answers from then on count,
    // so it answers a dead peer no more than a queue's worth.
    send_load.forget_queued();
    assert!(send_load.wait_for_room().await);
    for _ in 0..SEND_QUEUE_BUSY_MESSAGES {
        send_load.add(1);
    }
    assert!(!send_load.wait_for_room().await);
}

/// A write that fails does not overtake the control messages the reader has read: the
/// peer's last announcement before it closed is handled, and then the end is reported.
#[tokio::test]
async fn a_failed_write_is_reported_after_the_control_messages_already_read() {
    let mut side = receive_side();
    let announce = Message::TxAnnounce(vec![tx_hash(5)]);
    // The queue is busy when the write fails, as it is while a large reply goes out.
    side.send_load.add(SEND_QUEUE_BUSY_BYTES);
    side.peer_sends(&announce).await;
    side.peer_sends(&request()).await;
    side.nothing_arrives().await;

    // The peer's end of the connection we write to is gone, so the write fails.
    let (near, far) = tokio::io::duplex(64);
    drop(far);
    let (send_queue, queued) = mpsc::channel(8);
    send_queue.send(Outgoing::new(&big_reply())).await.unwrap();
    let writer = tokio::spawn(writer_task(
        PEER,
        near,
        queued,
        Arc::clone(&side.send_load),
        side.gate.clone(),
        Arc::new(MessageStats::default()),
    ));
    tokio::time::timeout(WAIT, writer)
        .await
        .expect("the writer ends on the failed write")
        .unwrap();

    for expected in [announce, request()] {
        match side.next_inbound().await {
            Inbound::Message(PEER, message, _) => assert_eq!(*message, expected),
            _ => panic!("expected the messages read before the write failed"),
        }
    }
    assert!(matches!(side.next_inbound().await, Inbound::Gone(PEER)));
}

/// An inbound peer at `addr` whose messages go to `send_queue`, with nothing recorded.
fn connected_peer(addr: SocketAddr, send_queue: mpsc::Sender<Outgoing>) -> ConnectedPeer {
    ConnectedPeer {
        addr,
        direction: Direction::Inbound,
        connected_at: Instant::now(),
        is_feeler: false,
        is_marked_good: false,
        send_queue,
        send_load: Arc::new(SendLoad::default()),
        tasks: Vec::new(),
        ping_in_flight: None,
        last_ping: Instant::now(),
        min_ping: None,
        last_novel_tx: None,
        last_novel_block: None,
        address_exchange: AddressExchange::new(Direction::Inbound, Instant::now()),
        observed_own_address: None,
    }
}

#[test]
fn shortest_time_a_ping_took_is_recorded() {
    let (send_queue, _queued) = mpsc::channel(1);
    let mut connected = connected_peer(SocketAddr::from(([127, 0, 0, 1], 1)), send_queue);

    connected.record_ping(Duration::from_millis(30));
    assert_eq!(connected.min_ping, Some(Duration::from_millis(30)));
    connected.record_ping(Duration::from_millis(40));
    assert_eq!(connected.min_ping, Some(Duration::from_millis(30)));
    connected.record_ping(Duration::from_millis(20));
    assert_eq!(connected.min_ping, Some(Duration::from_millis(20)));
}

/// The time of a message is recorded for what the node's counts say it brought: a
/// transaction taken into the pool, a block connected, both or neither.
#[test]
fn time_of_a_message_that_brought_a_transaction_or_a_block_is_recorded() {
    let (send_queue, _queued) = mpsc::channel(1);
    let mut connected = connected_peer(SocketAddr::from(([127, 0, 0, 1], 1)), send_queue);
    let before = NodeMetrics::default();
    let first = Instant::now();
    let second = first + Duration::from_secs(1);
    let third = first + Duration::from_secs(2);

    connected.record_novelty(before, before, first);
    assert_eq!(
        (connected.last_novel_tx, connected.last_novel_block),
        (None, None)
    );

    let with_tx = NodeMetrics {
        txs_pooled: 1,
        ..before
    };
    connected.record_novelty(before, with_tx, first);
    assert_eq!(
        (connected.last_novel_tx, connected.last_novel_block),
        (Some(first), None)
    );

    let with_block = NodeMetrics {
        blocks_connected: 1,
        ..with_tx
    };
    connected.record_novelty(with_tx, with_block, second);
    assert_eq!(
        (connected.last_novel_tx, connected.last_novel_block),
        (Some(first), Some(second))
    );

    let with_both = NodeMetrics {
        txs_pooled: 3,
        blocks_connected: 2,
        ..with_block
    };
    connected.record_novelty(with_block, with_both, third);
    assert_eq!(
        (connected.last_novel_tx, connected.last_novel_block),
        (Some(third), Some(third))
    );
}

#[tokio::test]
async fn a_peer_is_stalled_when_its_send_queue_is_full_not_when_its_writer_has_ended() {
    let connected = |send_queue| connected_peer(SocketAddr::from(([127, 0, 0, 1], 1)), send_queue);
    // A queue of one message, which nobody writes: the second does not fit.
    let (send_queue, _queued) = mpsc::channel(1);
    let full = connected(send_queue);
    assert!(full.queue(&request()));
    assert!(!full.queue(&request()));

    // The writer ended, and its end of the queue with it. The message goes nowhere, is
    // counted, and the peer is left to its gate.
    let (send_queue, queued) = mpsc::channel(1);
    drop(queued);
    let ended = connected(send_queue);
    assert!(ended.queue(&request()));
    assert_eq!(ended.send_load.num_messages.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn addresses_count_as_sent_only_when_they_are_queued() {
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (send_queue, _queued) = mpsc::channel(1);
    service
        .peers
        .insert(PeerId(1), connected_peer(addr, send_queue));
    let addresses = vec![SeenAddress {
        address: PeerAddress::new(addr),
        last_seen: now_secs(),
    }];

    service.tell_addresses(PeerId(1), addresses.clone());
    assert_eq!(service.discovery_stats.snapshot().num_addresses_sent, 1);
    // The queue holds one message, so the second is dropped, and its peer with it.
    service.tell_addresses(PeerId(1), addresses);
    assert_eq!(service.discovery_stats.snapshot().num_addresses_sent, 1);
    assert_eq!(peer_numbers(&service), []);
}

/// The service of a node started on `storage`, with no task running it.
async fn service_on(
    storage: MemoryStorage,
) -> (Service<MemoryStorage, FixedTargetRules>, NodeHandle) {
    service_with(storage, |_| {}).await
}

/// The service of a node started on `storage` with the configuration `configure` changes,
/// with no task running it.
async fn service_with(
    storage: MemoryStorage,
    configure: impl FnOnce(&mut ServiceConfig),
) -> (Service<MemoryStorage, FixedTargetRules>, NodeHandle) {
    let config = test_config::default_node_config();
    let node = Node::new(config, storage, RULES, now_secs()).unwrap();
    let mut config = ServiceConfig::new(test_config::NETWORK, None);
    // A private network's book takes the loopback addresses these tests use.
    config.address_policy = AddressPolicy::PrivateNetwork;
    configure(&mut config);
    build(node, config).await.unwrap()
}

/// A service with no outbound slot, so none is free, whose feeler connection is due.
async fn service_due_to_feel(
    storage: MemoryStorage,
) -> (Service<MemoryStorage, FixedTargetRules>, NodeHandle) {
    let (mut service, handle) = service_with(storage, |config| {
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 0;
    })
    .await;
    service.next_feeler_at = Instant::now();
    (service, handle)
}

/// With no free slot that carries everything, the book's address is dialed for blocks alone.
#[tokio::test]
async fn an_address_the_book_chooses_is_dialed_for_blocks_alone_when_only_such_a_slot_is_free() {
    let dialed = SocketAddr::from(([127, 0, 0, 1], 1));
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 1;
    })
    .await;
    report_to_book(&mut service, dialed);

    service.refill_dials();
    assert!(service.manager.is_blocks_only(dialed));
}

/// A free slot for blocks alone is filled from the book as one that carries everything is.
/// The feeler is asked for alone, so that no dial into the slot stands in its way: the
/// control is the same service without the slot.
#[tokio::test]
async fn no_feeler_is_opened_while_a_slot_for_blocks_alone_is_free() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    for (max_blocks_only, opens_feeler) in [(1, false), (0, true)] {
        let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
            config.peer_manager.max_outbound = 0;
            config.peer_manager.max_blocks_only = max_blocks_only;
        })
        .await;
        service.next_feeler_at = Instant::now();
        report_to_book(&mut service, addr);

        service.dial_feeler(now_secs());
        assert_eq!(service.manager.has_feeler(), opens_feeler);
        assert_eq!(service.manager.outbound_and_dialing().count(), 0);
    }
}

#[tokio::test]
async fn a_feeler_goes_to_an_address_of_the_new_table_and_holds_no_outbound_slot() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (mut service, _handle) = service_due_to_feel(MemoryStorage::new()).await;
    report_to_book(&mut service, addr);

    service.refill_dials();
    assert!(service.manager.is_feeler(addr));
    assert_eq!(service.manager.outbound_and_dialing().count(), 0);
}

#[tokio::test]
async fn no_feeler_is_opened_before_it_is_due() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (mut service, _handle) = service_due_to_feel(MemoryStorage::new()).await;
    service.next_feeler_at = Instant::now() + Duration::from_secs(3_600);
    report_to_book(&mut service, addr);

    service.refill_dials();
    assert!(!service.manager.has_feeler());
}

/// A free outbound slot is filled from the book, which tests the address as a feeler would.
/// The feeler is asked for alone, so that no dial into the slot stands in its way: the
/// control is the same service without the slot.
#[tokio::test]
async fn no_feeler_is_opened_while_an_outbound_slot_is_free() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    for (max_outbound, opens_feeler) in [(1, false), (0, true)] {
        let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
            config.peer_manager.max_outbound = max_outbound;
            config.peer_manager.max_blocks_only = 0;
        })
        .await;
        service.next_feeler_at = Instant::now();
        report_to_book(&mut service, addr);

        service.dial_feeler(now_secs());
        assert_eq!(service.manager.has_feeler(), opens_feeler);
        assert_eq!(service.manager.outbound_and_dialing().count(), 0);
    }
}

/// The occupant of a tried slot that another address waits for is a peer the node is
/// connected to: it needs no test, the book records that it answers, and the feeler goes to
/// an address of the new table. So it is with a free outbound slot, when no feeler is opened.
#[tokio::test]
async fn a_connected_occupant_of_a_tried_slot_is_recorded_as_answering_and_not_tested() {
    for max_outbound in [0, 1] {
        let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
            config.peer_manager.max_outbound = max_outbound;
        })
        .await;
        let now = now_secs();
        let occupant = occupant_of_a_tried_slot_that_an_address_waits_for(&mut service, now);
        assert!(service.manager.accept_inbound(occupant.socket_addr()));

        service.refill_dials();
        assert!(service.address_book.was_tried_recently(occupant, now));
        // The occupant answered now and keeps its slot: no address waits for it any more.
        assert_eq!(service.address_book.select_tried_collision(0), None);
    }
}

/// A dial of the occupant that is under way shows nothing of it yet: the address still waits
/// for the slot, and a failed dial is then the occupant's test.
#[tokio::test]
async fn an_occupant_of_a_tried_slot_that_is_being_dialed_is_not_recorded_as_answering() {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 0;
    })
    .await;
    let now = now_secs();
    let occupant = occupant_of_a_tried_slot_that_an_address_waits_for(&mut service, now);
    service.manager.add_static_peer(occupant.socket_addr());

    service.refill_dials();
    assert_eq!(
        service.manager.outbound_and_dialing().collect::<Vec<_>>(),
        [occupant.socket_addr()]
    );
    assert!(!service.address_book.was_tried_recently(occupant, now));
    assert_eq!(
        service.address_book.select_tried_collision(0),
        Some(occupant)
    );
}

/// The feeler passes over an occupant the node is connected to and goes to an address of the
/// new table.
#[tokio::test]
async fn a_feeler_passes_over_a_connected_occupant_of_a_tried_slot() {
    let (mut service, _handle) = service_due_to_feel(MemoryStorage::new()).await;
    let now = now_secs();
    let occupant = occupant_of_a_tried_slot_that_an_address_waits_for(&mut service, now);
    assert!(!service.address_book.was_tried_recently(occupant, now));
    // The node is connected with the occupant.
    assert!(service.manager.accept_inbound(occupant.socket_addr()));
    // An address of the new table that no connection was tried to, which the one that waits
    // was just now.
    let untried = SocketAddr::from(([127, 2, 0, 1], 1));
    report_to_book(&mut service, untried);

    service.dial_feeler(now);
    assert!(service.manager.is_feeler(untried));
}

#[tokio::test]
async fn no_feeler_goes_to_an_address_of_a_banned_ip() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let mut storage = MemoryStorage::new();
    storage.write(vec![WriteOp::PutScore {
        ip: addr.ip(),
        score: INVALID_DATA_POINTS,
    }]);
    let (mut service, _handle) = service_due_to_feel(storage).await;
    report_to_book(&mut service, addr);

    service.refill_dials();
    assert!(!service.manager.has_feeler());
}

/// Test before evict: while an address waits for a tried slot, the feeler goes to the slot's
/// occupant, not to the address of the new table that waits, which is the only one there.
#[tokio::test]
async fn a_feeler_goes_to_the_occupant_of_a_tried_slot_that_an_address_waits_for() {
    let (mut service, _handle) = service_due_to_feel(MemoryStorage::new()).await;
    let now = now_secs();
    let occupant = occupant_of_a_tried_slot_that_an_address_waits_for(&mut service, now);

    service.refill_dials();
    assert!(service.manager.is_feeler(occupant.socket_addr()));
}

/// Fills the book of `service` until an address that answered waits for a slot of the tried
/// table, and returns the slot's occupant, whose own answer is too old at `now` to keep it
/// the slot untested.
fn occupant_of_a_tried_slot_that_an_address_waits_for(
    service: &mut Service<MemoryStorage, FixedTargetRules>,
    now: u64,
) -> PeerAddress {
    // Long enough ago that an occupant's answer no longer keeps its slot untested.
    let five_hours_ago = now - 5 * 60 * 60;
    for (high, low) in (0..4u8).flat_map(|high| (1..=255u8).map(move |low| (high, low))) {
        let addr = SocketAddr::from(([127, 1, high, low], 1));
        report_to_book(service, addr);
        let address = PeerAddress::new(addr);
        if let GoodOutcome::TriedSlotTaken { occupant } =
            service.address_book.mark_good(address, five_hours_ago)
        {
            // The address answered just now, so it does not take the slot untested.
            service.address_book.mark_good(address, now);
            return occupant;
        }
    }
    panic!("of 1,020 addresses no two share one of 16,384 tried slots");
}

/// Puts `addr` in the book of `service` as an address a peer reported just now.
fn report_to_book(service: &mut Service<MemoryStorage, FixedTargetRules>, addr: SocketAddr) {
    let now = now_secs();
    let report = AddressReport {
        address: PeerAddress::new(addr),
        last_seen: now,
        source: PeerAddress::new(SocketAddr::from(([127, 0, 0, 9], 9))),
        time_penalty_secs: 0,
    };
    assert!(service.address_book.add(report, now, 0));
}

/// Makes `addr` an inbound peer of `service`, numbered `peer`, whose handshake the node
/// took, and returns the queue of what the service sends it.
fn connect_inbound_peer(
    service: &mut Service<MemoryStorage, FixedTargetRules>,
    peer: PeerId,
    addr: SocketAddr,
) -> mpsc::Receiver<Outgoing> {
    let (send_queue, queued) = mpsc::channel(4);
    service.peers.insert(peer, connected_peer(addr, send_queue));
    let now = now_secs();
    service
        .node
        .peer_connected(peer, addr, Direction::Inbound, ConnectionNonce(7), now);
    let head = service.node.head();
    let handshake = Handshake {
        version: ProtocolVersion::V1,
        chain_id: test_config::NETWORK,
        relay_txs: true,
        head: head.hash,
        work: head.total_work,
        nonce: ConnectionNonce(8),
        observed_address: PeerAddress::new(SocketAddr::from(([127, 0, 0, 9], 9))),
    };
    service
        .node
        .handle_message(peer, Message::Handshake(handshake), now);
    queued
}

/// The addresses of the `Addr` that is the one message queued to a peer.
async fn addresses_queued(queued: &mut mpsc::Receiver<Outgoing>) -> Vec<SeenAddress> {
    let outgoing = queued.try_recv().unwrap();
    assert!(queued.try_recv().is_err());
    match read_message(&mut outgoing.frame.as_slice()).await.unwrap() {
        (Message::Addr(addresses), _) => addresses,
        (message, _) => panic!("expected an `Addr`, not {message:?}"),
    }
}

/// A service whose book, of `policy`, has a key that is not random, so that which slots its
/// addresses take is no matter of chance, and holds the 10 addresses of [`routable`] from
/// 20 on.
async fn service_with_ten_addresses(
    policy: AddressPolicy,
) -> Service<MemoryStorage, FixedTargetRules> {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.address_policy = policy;
    })
    .await;
    service.address_book = AddressBook::new(BookKey::new([1; 32]), policy);
    for first_octet in 20..30 {
        report_to_book(&mut service, routable(first_octet));
    }
    service
}

/// An address the internet routes, in a network group of its own for each `first_octet`.
fn routable(first_octet: u8) -> SocketAddr {
    SocketAddr::from(([first_octet, 1, 1, 1], 1))
}

/// On the internet the answer to the first peer that asks for addresses is kept: a peer
/// that asks later, over another connection, is told the same addresses, whatever the book
/// has taken since. A new choice would be of 4 of its 20 addresses.
#[tokio::test]
async fn on_the_internet_a_peer_that_asks_for_addresses_is_told_those_the_first_was_told() {
    let mut service = service_with_ten_addresses(AddressPolicy::Internet).await;
    let mut first_queue = connect_inbound_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    assert!(service.handle_address_message(PeerId(1), &Message::GetAddr));
    let first_answer = addresses_queued(&mut first_queue).await;
    // 23% of 10 addresses.
    assert_eq!(first_answer.len(), 2);

    for first_octet in 30..40 {
        report_to_book(&mut service, routable(first_octet));
    }
    let mut second_queue = connect_inbound_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );
    assert!(service.handle_address_message(PeerId(2), &Message::GetAddr));
    assert_eq!(addresses_queued(&mut second_queue).await, first_answer);
}

/// On a private network no answer is kept: each peer that asks is told of the addresses the
/// book holds then, here all of them.
#[tokio::test]
async fn on_a_private_network_a_peer_that_asks_for_addresses_is_told_of_the_book_as_it_is() {
    let mut service = service_with_ten_addresses(AddressPolicy::PrivateNetwork).await;
    let mut first_queue = connect_inbound_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    assert!(service.handle_address_message(PeerId(1), &Message::GetAddr));
    assert_eq!(addresses_queued(&mut first_queue).await.len(), 10);

    for first_octet in 30..40 {
        report_to_book(&mut service, routable(first_octet));
    }
    let mut second_queue = connect_inbound_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );
    assert!(service.handle_address_message(PeerId(2), &Message::GetAddr));
    let mut second_answer: Vec<SocketAddr> = addresses_queued(&mut second_queue)
        .await
        .iter()
        .map(|seen| seen.address.socket_addr())
        .collect();
    second_answer.sort_unstable();
    assert_eq!(second_answer, (20..40).map(routable).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_address_the_book_chooses_is_dialed() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;
    report_to_book(&mut service, addr);

    service.refill_dials();
    assert_eq!(
        service.manager.outbound_and_dialing().collect::<Vec<_>>(),
        [addr]
    );
    // Into a slot that carries everything, while one is free.
    assert!(!service.manager.is_blocks_only(addr));
}

/// A failed dial counts against the address in the book, which then passes over it: the book
/// would choose its one address again at once.
#[tokio::test]
async fn an_address_whose_dial_failed_is_not_dialed_again_at_once() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;
    report_to_book(&mut service, addr);
    service.refill_dials();
    assert!(
        !service
            .address_book
            .was_tried_recently(PeerAddress::new(addr), now_secs())
    );

    service.handle_link_event(LinkEvent::DialFailed { addr, failures: 1 });
    assert!(
        service
            .address_book
            .was_tried_recently(PeerAddress::new(addr), now_secs())
    );
    assert_eq!(service.manager.outbound_and_dialing().count(), 0);
    service.refill_dials();
    assert_eq!(service.manager.outbound_and_dialing().count(), 0);
}

/// On the internet no address is dialed in the network group, here the /16, of an address
/// the node is dialing. The control is an address of another group. Each service's book
/// holds one address, so that the book's choice is no matter of chance.
#[tokio::test]
async fn an_address_in_the_group_of_an_address_being_dialed_is_not_dialed() {
    let dialing = SocketAddr::from(([8, 8, 1, 1], 1));
    let same_group = SocketAddr::from(([8, 8, 2, 2], 1));
    let other_group = SocketAddr::from(([9, 9, 1, 1], 1));
    for (reported, is_dialed) in [(same_group, false), (other_group, true)] {
        let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
            config.address_policy = AddressPolicy::Internet;
        })
        .await;
        assert!(
            service
                .manager
                .start_book_dial(dialing, OutboundSlot::FullRelay)
        );
        report_to_book(&mut service, reported);

        service.refill_dials();
        let mut expected = vec![dialing];
        if is_dialed {
            expected.push(reported);
        }
        assert_eq!(
            service.manager.outbound_and_dialing().collect::<Vec<_>>(),
            expected
        );
    }
}

/// On the internet a connection with an address's host stands for one to the address. The
/// connection manager holds an accepted connection before its preamble is read, when the
/// service has no peer for it yet.
#[tokio::test]
async fn an_address_of_a_host_the_node_accepted_a_connection_from_is_not_dialed() {
    let listening = SocketAddr::from(([8, 8, 8, 8], 1));
    let dialed_from = SocketAddr::from(([8, 8, 8, 8], 50_000));
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.address_policy = AddressPolicy::Internet;
    })
    .await;
    report_to_book(&mut service, listening);
    assert!(service.manager.accept_inbound(dialed_from));

    service.refill_dials();
    assert_eq!(service.manager.outbound_and_dialing().count(), 0);
}

#[tokio::test]
async fn an_address_of_a_banned_ip_that_the_book_chooses_is_not_dialed() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let mut storage = MemoryStorage::new();
    storage.write(vec![WriteOp::PutScore {
        ip: addr.ip(),
        score: INVALID_DATA_POINTS,
    }]);
    let (mut service, _handle) = service_on(storage).await;
    assert!(service.node.is_banned(addr.ip(), now_secs()));
    report_to_book(&mut service, addr);

    service.refill_dials();
    assert_eq!(service.manager.outbound_and_dialing().count(), 0);
}

#[tokio::test]
async fn a_delayed_transfer_keeps_its_status_when_the_block_of_its_request_is_pruned() {
    // Pruning leaves the entry in the status index, and nothing that says which block includes
    // the transaction. Genesis stands in for the pruned block.
    let release_time = 1_700_000_600;
    let mut storage = MemoryStorage::new();
    storage.write(vec![WriteOp::PutTransferStatus {
        tx_hash: tx_hash(1),
        block_hash: test_config::default_node_config()
            .genesis_header(&RULES)
            .hash(),
        entry: TransferStatusEntry::Requested { release_time },
    }]);
    let (service, _handle) = service_on(storage).await;

    let status = service.tx_status(tx_hash(1));
    assert_eq!(status.inclusion, None);
    assert_eq!(
        status.delayed,
        Ok(Some(DelayedStatus {
            state: DelayedState::Waiting,
            release_time,
        }))
    );
    assert_eq!(service.tx_status(tx_hash(2)).delayed, Ok(None));
}

#[tokio::test]
async fn an_offered_address_of_a_banned_ip_does_not_become_a_candidate() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let mut storage = MemoryStorage::new();
    storage.write(vec![WriteOp::PutScore {
        ip: addr.ip(),
        score: INVALID_DATA_POINTS,
    }]);
    let (mut service, _handle) = service_on(storage).await;
    assert!(service.node.is_banned(addr.ip(), now_secs()));

    service.handle_command(Command::AddCandidate(addr));
    assert_eq!(service.manager.num_candidates(), 0);
}

/// Dropping a stalled peer scores it while the node's actions are carried out, which comes
/// before the node is asked which candidates are banned.
#[tokio::test]
async fn a_ban_made_while_dispatching_is_known_before_the_next_dials() {
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;

    // A queue of one message, full already, so the node's handshake stalls it.
    let addr = SocketAddr::from(([127, 0, 0, 1], 1));
    let (send_queue, _queued) = mpsc::channel(1);
    let connected = connected_peer(addr, send_queue);
    assert!(connected.queue(&request()));
    service.peers.insert(PEER, connected);
    service.node.peer_connected(
        PEER,
        addr,
        Direction::Outbound,
        ConnectionNonce(1),
        now_secs(),
    );

    // Another address of that IP, due to be dialed now.
    service
        .manager
        .add_candidate(SocketAddr::from(([127, 0, 0, 1], 2)));

    service.refill_dials();
    assert!(service.node.is_banned(addr.ip(), now_secs()));
    // Not handed out to be dialed.
    assert_eq!(service.manager.num_candidates(), 1);
}

#[tokio::test]
async fn a_peer_far_ahead_of_what_it_reads_is_dropped() {
    let mut side = receive_side();
    side.send_load.add(SEND_QUEUE_BUSY_BYTES);
    // Every request waits for the busy queue, which nobody writes.
    for _ in 0..BACKLOG_MESSAGES + 2 {
        side.peer_sends(&request()).await;
    }
    assert!(matches!(
        side.next_inbound().await,
        Inbound::Faulted(PEER, DisconnectReason::SendQueueStalled)
    ));
    // Not one of them went through.
    assert!(side.inbound.try_recv().is_err());
}

#[test]
fn the_backlog_admits_one_message_of_any_size_and_then_stops_at_its_limits() {
    let backlog = Backlog::default();
    assert!(backlog.try_add(BACKLOG_BYTES * 2));
    assert!(!backlog.try_add(1));
    backlog.remove(BACKLOG_BYTES * 2);
    assert!(backlog.try_add(BACKLOG_BYTES - 1));
    assert!(backlog.try_add(1));
    assert!(!backlog.try_add(1));
    backlog.remove(BACKLOG_BYTES);
    backlog.remove(0);

    let backlog = Backlog::default();
    for _ in 0..BACKLOG_MESSAGES {
        assert!(backlog.try_add(1));
    }
    assert!(!backlog.try_add(1));
    backlog.remove(1);
    assert!(backlog.try_add(1));
}

/// The two ends of a connection made to `listener`: the one that dialed, then the other.
async fn connected_links(listener: &TcpListener) -> (PeerLink, PeerLink) {
    let accept = async {
        let (stream, addr) = accept_stream(listener).await;
        accept_peer(stream, addr, test_config::NETWORK, WAIT).await
    };
    let (dialed, accepted) = tokio::join!(
        dial(listener.local_addr().unwrap(), test_config::NETWORK, WAIT),
        accept
    );
    (dialed.unwrap(), accepted.unwrap())
}

/// An inbound connection is as old as when the node accepted it, not as when its preamble
/// came: the wait for the preamble makes no connection younger to the choice of the one to
/// close for a new one.
#[tokio::test]
async fn inbound_peer_is_as_old_as_when_its_connection_was_accepted() {
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_dialing_end, accepted) = connected_links(&listener).await;
    let addr = accepted.addr;
    assert!(service.manager.accept_inbound(addr));
    let accepted_at = Instant::now() - Duration::from_secs(60);
    service.awaited_inbound.insert(
        addr,
        AwaitedInbound {
            accepted_at,
            task: tokio::spawn(async {}),
        },
    );

    service.handle_link_event(LinkEvent::Ready(Box::new(accepted)));
    let connected_ats: Vec<Instant> = service
        .peers
        .values()
        .map(|connected| connected.connected_at)
        .collect();
    assert_eq!(connected_ats, [accepted_at]);
}

/// A service with one outbound slot that carries everything and none for blocks alone,
/// whose first check of its tip is due. Its tip is fresh now and stale [`long_after`].
async fn service_with_a_stale_tip() -> (Service<MemoryStorage, FixedTargetRules>, NodeHandle) {
    service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 0;
        config.extra_outbound_min_age = Duration::ZERO;
        config.stale_tip_check_interval = Duration::ZERO;
    })
    .await
}

/// A time by which the tip a service started on is stale: an hour from now, against 3
/// block intervals of 10 seconds.
fn long_after() -> Instant {
    Instant::now() + Duration::from_secs(3_600)
}

/// Makes `addr` an outbound peer of `service` that its book chose and whose handshake it
/// took, numbered `peer`, with no tasks.
fn connect_book_peer(
    service: &mut Service<MemoryStorage, FixedTargetRules>,
    peer: PeerId,
    addr: SocketAddr,
) {
    assert!(
        service
            .manager
            .start_book_dial(addr, OutboundSlot::FullRelay)
    );
    service.manager.dial_succeeded(addr);
    let (send_queue, _receiver) = mpsc::channel(1);
    let mut connected = connected_peer(addr, send_queue);
    connected.direction = Direction::Outbound;
    connected.is_marked_good = true;
    service.peers.insert(peer, connected);
}

/// Makes `addr` an outbound peer of `service` as [`connect_book_peer`] does, one the node
/// itself knows, whose handshake claims more work than the node has: the node starts a
/// sync on it.
fn connect_book_peer_with_more_work(
    service: &mut Service<MemoryStorage, FixedTargetRules>,
    peer: PeerId,
    addr: SocketAddr,
) {
    connect_book_peer_claiming(service, peer, addr, Work::from_be_bytes([0xff; 32]));
}

/// [`connect_book_peer`], with the node told of the connection and of a `Handshake` that
/// claims `work`.
fn connect_book_peer_claiming(
    service: &mut Service<MemoryStorage, FixedTargetRules>,
    peer: PeerId,
    addr: SocketAddr,
    work: Work,
) {
    connect_book_peer(service, peer, addr);
    let now = now_secs();
    service
        .node
        .peer_connected(peer, addr, Direction::Outbound, ConnectionNonce(7), now);
    let handshake = Handshake {
        version: ProtocolVersion::V1,
        chain_id: test_config::NETWORK,
        relay_txs: true,
        head: BlockHash::from([9; 32]),
        work,
        nonce: ConnectionNonce(8),
        observed_address: PeerAddress::new(SocketAddr::from(([127, 0, 0, 9], 9))),
    };
    service
        .node
        .handle_message(peer, Message::Handshake(handshake), now);
}

/// The numbers of the peers of `service`, ascending.
fn peer_numbers(service: &Service<MemoryStorage, FixedTargetRules>) -> Vec<PeerId> {
    let mut peers: Vec<PeerId> = service.peers.keys().copied().collect();
    peers.sort_unstable();
    peers
}

#[tokio::test]
async fn a_stale_tip_has_one_more_address_of_the_book_dialed_than_the_outbound_slots() {
    let (held, extra, beyond) = (
        SocketAddr::from(([127, 0, 0, 1], 1)),
        SocketAddr::from(([127, 0, 0, 2], 1)),
        SocketAddr::from(([127, 0, 0, 3], 1)),
    );
    let (mut service, _handle) = service_with_a_stale_tip().await;
    connect_book_peer(&mut service, PeerId(1), held);
    report_to_book(&mut service, extra);
    service.refill_dials();
    assert_eq!(
        service.manager.outbound_and_dialing().collect::<Vec<_>>(),
        [held]
    );

    service.watch_for_stale_tip(long_after());
    assert!(service.manager.allows_extra_full_relay());
    service.refill_dials();
    assert_eq!(
        service.manager.outbound_and_dialing().collect::<Vec<_>>(),
        [held, extra]
    );

    // One more, and no more.
    report_to_book(&mut service, beyond);
    service.refill_dials();
    assert_eq!(
        service.manager.outbound_and_dialing().collect::<Vec<_>>(),
        [held, extra]
    );
}

/// A tip younger than the time allowed is not stale: the same service as that of a stale
/// tip, checked now.
#[tokio::test]
async fn a_tip_that_is_not_stale_allows_no_more_dials_and_takes_the_extra_slot_back() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);

    service.watch_for_stale_tip(Instant::now());
    assert!(!service.manager.allows_extra_full_relay());
}

/// A peer that claims more work than the node has is asked for headers, and the tip is
/// stale all the same while the peer gives none: nothing has checked the claim, which any
/// peer can make, an inbound one too.
#[tokio::test]
async fn a_tip_is_stale_while_a_peer_that_claims_more_work_has_given_no_header() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    connect_book_peer_with_more_work(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    assert!(service.node.peer(PeerId(1)).unwrap().headers_in_flight);
    assert!(!service.node.is_synced());

    service.watch_for_stale_tip(long_after());
    assert!(service.manager.allows_extra_full_relay());
}

/// The same of the interval a node with a proof verifier asks such a peer for: the tip is
/// stale while the peer has listed none.
#[tokio::test]
async fn a_tip_is_stale_while_a_peer_asked_for_an_interval_has_given_no_header() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.node.set_proof_verifier(Box::new(RefusingVerifier));
    connect_book_peer_with_more_work(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    assert!(!service.node.peer(PeerId(1)).unwrap().is_syncing());
    assert!(service.node.is_syncing_with(PeerId(1)));

    service.watch_for_stale_tip(long_after());
    assert!(service.manager.allows_extra_full_relay());
}

/// A header that passed its checks, its proof of work among them, keeps an old tip from
/// being found stale while its block is not stored: the node knows of a longer chain.
#[tokio::test]
async fn a_tip_is_not_stale_while_the_block_of_a_checked_header_is_not_stored() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    let head = service.node.head();
    let header = empty_block(head.hash, Height(head.height.0 + 1), now_secs());
    // The peer claims the work its chain has: the node's and the header's.
    connect_book_peer_claiming(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
        head.total_work.plus(header.difficulty_target.work()),
    );
    let aux_pow = BitcoinJob::new(&header.hash(), 0)
        .unwrap()
        .grind(CompactTarget::EASIEST, 0, u32::MAX)
        .aux_pow
        .unwrap();
    service.node.handle_message(
        PeerId(1),
        Message::Headers(vec![HeaderWithAuxPow { header, aux_pow }]),
        now_secs(),
    );
    assert_eq!(service.node.head().hash, head.hash);
    assert!(service.node.has_header_backed_sync());

    service.watch_for_stale_tip(long_after());
    assert!(!service.manager.allows_extra_full_relay());
}

/// A tip that would be found stale is not checked before the check is due.
#[tokio::test]
async fn no_check_of_the_tip_before_it_is_due() {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.stale_tip_check_interval = Duration::from_secs(2 * 3_600);
    })
    .await;

    service.watch_for_stale_tip(long_after());
    assert!(!service.manager.allows_extra_full_relay());
}

/// With one outbound connection too many and no block brought by any, the one made last is
/// closed, and the extra slot is taken back.
#[tokio::test]
async fn the_outbound_connection_made_last_is_closed_when_there_is_one_too_many() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1)]);
    assert!(!service.manager.allows_extra_full_relay());
    assert_eq!(service.manager.num_outbound(), 1);
}

#[tokio::test]
async fn the_outbound_connection_that_brought_a_block_is_kept_over_an_older_one() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );
    service.peers.get_mut(&PeerId(2)).unwrap().last_novel_block = Some(Instant::now());

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(2)]);
    assert!(!service.manager.allows_extra_full_relay());
}

#[tokio::test]
async fn no_outbound_connection_is_closed_while_there_are_no_more_than_the_slots() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1)]);
    assert!(service.manager.allows_extra_full_relay());
}

/// A connection younger than `extra_outbound_min_age` is kept, with the extra slot still
/// allowed, so that it is looked at again.
#[tokio::test]
async fn a_young_outbound_connection_that_is_one_too_many_is_kept_for_now() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.config.extra_outbound_min_age = Duration::from_secs(3_600);
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1), PeerId(2)]);
    assert!(service.manager.allows_extra_full_relay());
}

/// A peer the caller named is not closed, though it was made last and brought no block: the
/// one of the book is.
#[tokio::test]
async fn no_connection_to_a_peer_the_caller_named_is_closed_as_one_too_many() {
    let named = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    service.peers.get_mut(&PeerId(1)).unwrap().last_novel_block = Some(Instant::now());
    connect_book_peer(&mut service, PeerId(2), named);
    service.manager.add_static_peer(named);

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(2)]);
}

/// A named peer that waits to be dialed holds a slot. The book's connection that took the
/// extra slot beside it is one too many once that slot is taken back: it is closed, and
/// the named peer is dialed again.
#[tokio::test]
async fn a_book_connection_is_closed_for_a_named_peer_that_waits_for_its_slot() {
    let named = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.add_static_peer(named);
    assert_eq!(service.manager.next_dials(|_| false, 0), [(named, 0)]);
    service.manager.dial_failed(named, 0, 1);
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    service.manager.allow_extra_full_relay(false);
    let retry_at = service.config.peer_manager.static_retry_secs;
    assert_eq!(service.manager.next_dials(|_| false, retry_at), []);

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), []);
    assert_eq!(
        service.manager.next_dials(|_| false, retry_at),
        [(named, 1)]
    );
}

/// A peer the node is given while its book's connections hold every slot waits as a
/// candidate, which holds a slot: a connection of the book is closed, and the peer is
/// dialed.
#[tokio::test]
async fn a_book_connection_is_closed_for_a_peer_given_while_the_book_holds_every_slot() {
    let given = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 0;
        config.extra_outbound_min_age = Duration::ZERO;
    })
    .await;
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    service.manager.add_candidate(given);
    assert_eq!(service.manager.next_dials(|_| false, 0), []);

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), []);
    assert_eq!(service.manager.next_dials(|_| false, 0), [(given, 0)]);
}

/// With as many slots as the book's connection and the named peer that waits hold between
/// them, nothing is closed.
#[tokio::test]
async fn no_connection_is_closed_while_a_named_peer_that_waits_has_a_slot() {
    let named = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 2;
        config.peer_manager.max_blocks_only = 0;
        config.extra_outbound_min_age = Duration::ZERO;
    })
    .await;
    service.manager.add_static_peer(named);
    assert_eq!(service.manager.next_dials(|_| false, 0), [(named, 0)]);
    service.manager.dial_failed(named, 0, 1);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1)]);
}

/// A connection for blocks alone and one whose handshake is not taken are not counted
/// among those that carry everything, so with one of each beside one full peer nothing
/// is closed.
#[tokio::test]
async fn connections_for_blocks_alone_and_without_a_handshake_do_not_count_as_too_many() {
    let (blocks_only, no_handshake) = (
        SocketAddr::from(([127, 0, 0, 2], 1)),
        SocketAddr::from(([127, 0, 0, 3], 1)),
    );
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 1;
        config.extra_outbound_min_age = Duration::ZERO;
    })
    .await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    assert!(
        service
            .manager
            .start_book_dial(blocks_only, OutboundSlot::BlocksOnly)
    );
    service.manager.dial_succeeded(blocks_only);
    let (send_queue, _receiver) = mpsc::channel(1);
    let mut connected = connected_peer(blocks_only, send_queue);
    connected.direction = Direction::Outbound;
    connected.is_marked_good = true;
    service.peers.insert(PeerId(2), connected);
    connect_book_peer(&mut service, PeerId(3), no_handshake);
    service.peers.get_mut(&PeerId(3)).unwrap().is_marked_good = false;

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1), PeerId(2), PeerId(3)]);
}

/// A connection a sync is under way on is kept, with the extra slot still allowed: the
/// peer made last, which would be the one closed, claims more work than the node has, so
/// the node asked it for headers.
#[tokio::test]
async fn an_outbound_connection_that_is_one_too_many_is_kept_while_a_sync_is_under_way_on_it() {
    let syncing = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer_with_more_work(&mut service, PeerId(2), syncing);
    assert!(service.node.peer(PeerId(2)).unwrap().is_syncing());

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1), PeerId(2)]);
    assert!(service.manager.allows_extra_full_relay());
}

/// The look for a connection to close comes every `extra_outbound_check_interval`: none
/// before its time, and one at it.
#[tokio::test]
async fn the_connection_that_is_one_too_many_is_closed_only_when_the_look_for_it_is_due() {
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );
    let now = Instant::now();
    service.next_extra_outbound_check_at = now + Duration::from_secs(3_600);

    service.watch_for_stale_tip(now);
    assert_eq!(peer_numbers(&service), [PeerId(1), PeerId(2)]);

    service.next_extra_outbound_check_at = now;
    service.watch_for_stale_tip(now);
    assert_eq!(peer_numbers(&service), [PeerId(1)]);
    assert!(service.next_extra_outbound_check_at > now);
}

/// A verifier of format 9 that accepts no proof: a node that has one asks a peer with more
/// work for its proven ranges, which starts the sync of an interval.
struct RefusingVerifier;

impl ProofVerifier for RefusingVerifier {
    fn format(&self) -> u8 {
        9
    }

    fn range_digest(&self, _entries: &[TaggedAuthorizationEntry]) -> Option<ProofOutput> {
        None
    }

    fn proves_scheme(&self, _scheme: SignatureScheme) -> bool {
        false
    }

    fn fold_output(&self, chain_output: &ProofOutput, _range_digest: &ProofOutput) -> ProofOutput {
        *chain_output
    }

    fn verifies(&self, _proof: &ProofBytes, _output: &ProofOutput) -> bool {
        false
    }
}

/// The sync of an interval from proofs is no sync of headers or blocks: the peer it is
/// with shows none of its own. Its connection is kept all the same, with the extra slot
/// still allowed.
#[tokio::test]
async fn an_outbound_connection_that_is_one_too_many_is_kept_while_an_interval_syncs_on_it() {
    let syncing = SocketAddr::from(([127, 0, 0, 2], 1));
    let (mut service, _handle) = service_with_a_stale_tip().await;
    service.node.set_proof_verifier(Box::new(RefusingVerifier));
    service.manager.allow_extra_full_relay(true);
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer_with_more_work(&mut service, PeerId(2), syncing);
    assert!(!service.node.peer(PeerId(2)).unwrap().is_syncing());
    assert!(service.node.is_syncing_with(PeerId(2)));

    service.close_extra_outbound();
    assert_eq!(peer_numbers(&service), [PeerId(1), PeerId(2)]);
    assert!(service.manager.allows_extra_full_relay());
}

/// The addresses `service` would tell a peer that asks, with their last-seen times: on a
/// private network, all its book holds.
fn book_addresses(service: &Service<MemoryStorage, FixedTargetRules>) -> Vec<SeenAddress> {
    let mut addresses =
        service
            .address_book
            .addresses_to_share(MAX_ADDRESSES_PER_MESSAGE, now_secs(), &mut || 0);
    addresses.sort_unstable_by_key(|seen| seen.address.socket_addr());
    addresses
}

/// What a seed has goes in the book as last seen 3 to 7 days ago, and is dialed like any
/// address of the book.
#[tokio::test]
async fn the_addresses_of_a_seed_s_answer_go_in_the_book_as_seen_days_ago() {
    let named = [
        SocketAddr::from(([127, 0, 0, 1], 1)),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    ];
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 0;
    })
    .await;
    let before = now_secs();

    service.handle_seed_answer(SeedAnswer {
        seed: "seed.example:1".to_string(),
        addresses: named.to_vec(),
    });
    let after = now_secs();
    let in_book = book_addresses(&service);
    assert_eq!(
        in_book
            .iter()
            .map(|seen| seen.address.socket_addr())
            .collect::<Vec<_>>(),
        named
    );
    for seen in in_book {
        assert!(
            (before - 7 * 86_400 + 1..=after - 3 * 86_400).contains(&seen.last_seen),
            "{seen:?} is not 3 to 7 days before {before}..={after}"
        );
    }
}

/// An address the policy refuses, here a loopback one on the internet, is not taken from a
/// seed either; the control is the address the internet routes.
#[tokio::test]
async fn an_address_of_a_seed_that_the_policy_refuses_is_not_taken() {
    let routed = SocketAddr::from(([8, 8, 8, 8], 1));
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.address_policy = AddressPolicy::Internet;
    })
    .await;

    service.handle_seed_answer(SeedAnswer {
        seed: "seed.example:1".to_string(),
        addresses: vec![SocketAddr::from(([127, 0, 0, 1], 1)), routed],
    });
    assert!(service.address_book.contains(PeerAddress::new(routed)));
    assert_eq!(
        service.address_book.num_new() + service.address_book.num_tried(),
        1
    );
}

/// A seed with no address, as one whose lookup failed, changes nothing, and counts as
/// answered: the next seed is asked.
#[tokio::test]
async fn a_seed_without_addresses_adds_none_and_lets_the_next_seed_be_asked() {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.seeds = (1..=4).map(|port| format!("127.0.0.1:{port}")).collect();
    })
    .await;
    service.ask_seeds();
    let mut asked = Vec::new();
    for _ in 0..3 {
        let answer = next(&mut service.seed_answers_rx).await;
        asked.push(answer.seed);
        // No more seeds while one of the three has not answered.
        service.ask_seeds();
        service.handle_seed_answer(SeedAnswer {
            seed: asked.last().unwrap().clone(),
            addresses: Vec::new(),
        });
    }
    assert_eq!(
        service.address_book.num_new() + service.address_book.num_tried(),
        0
    );

    service.ask_seeds();
    asked.push(next(&mut service.seed_answers_rx).await.seed);
    asked.sort_unstable();
    assert_eq!(
        asked,
        ["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3", "127.0.0.1:4"]
    );
}

/// A node with an empty book asks its seed at once, and the lookup of an `ip:port` seed
/// gives that address.
#[tokio::test]
async fn a_node_with_an_empty_book_asks_its_seed_at_once_and_gets_its_address() {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.seeds = vec!["127.0.0.1:7".to_string()];
    })
    .await;

    service.ask_seeds();
    let answer = next(&mut service.seed_answers_rx).await;
    assert_eq!(answer.seed, "127.0.0.1:7");
    assert_eq!(answer.addresses, [SocketAddr::from(([127, 0, 0, 1], 7))]);
}

/// A service with one seed and no wait, whose book holds an address, so that it asks the
/// seed only with fewer than 2 outbound peers of its book.
async fn service_with_a_seed_and_an_address() -> Service<MemoryStorage, FixedTargetRules> {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.seeds = vec!["127.0.0.1:7".to_string()];
        config.seed_wait = Duration::ZERO;
        config.peer_manager.max_blocks_only = 0;
    })
    .await;
    report_to_book(&mut service, SocketAddr::from(([127, 0, 0, 9], 1)));
    service
}

/// A node whose book holds an address gives it the wait before it asks a seed: the
/// schedule is as it was. The control is the same service with no wait.
#[tokio::test]
async fn a_node_whose_book_holds_an_address_asks_no_seed_before_the_wait_is_over() {
    let mut service = service_with_a_seed_and_an_address().await;
    let waiting = SeedSchedule::new(
        vec!["127.0.0.1:7".to_string()],
        0,
        Duration::from_secs(3_600),
        Instant::now(),
    );
    service.seed_schedule = waiting.clone();

    service.ask_seeds();
    assert_eq!(service.seed_schedule, waiting);

    service.seed_schedule = SeedSchedule::new(
        vec!["127.0.0.1:7".to_string()],
        0,
        Duration::ZERO,
        Instant::now(),
    );
    service.ask_seeds();
    assert_eq!(next(&mut service.seed_answers_rx).await.seed, "127.0.0.1:7");
}

/// With 2 outbound peers at addresses of its book a node asks no seed, then or later: its
/// schedule has none left, even for a node with an empty book.
#[tokio::test]
async fn a_node_with_two_peers_of_its_book_asks_no_seed() {
    let mut service = service_with_a_seed_and_an_address().await;
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(
        &mut service,
        PeerId(2),
        SocketAddr::from(([127, 0, 0, 2], 1)),
    );

    service.ask_seeds();
    assert_eq!(
        service.seed_schedule.next_seeds(Instant::now(), true, 0),
        Vec::<String>::new()
    );
}

/// A peer the caller named is not one the book led to: with one such peer beside one of
/// the book, the node asks its seed.
#[tokio::test]
async fn a_peer_the_node_was_given_does_not_count_toward_the_peers_that_spare_the_seeds() {
    let named = SocketAddr::from(([127, 0, 0, 2], 1));
    let mut service = service_with_a_seed_and_an_address().await;
    connect_book_peer(
        &mut service,
        PeerId(1),
        SocketAddr::from(([127, 0, 0, 1], 1)),
    );
    connect_book_peer(&mut service, PeerId(2), named);
    service.manager.add_static_peer(named);

    service.ask_seeds();
    assert_eq!(next(&mut service.seed_answers_rx).await.seed, "127.0.0.1:7");
}

/// Of a seed's answer the first 32 addresses are looked at, however many it has: an
/// address the policy takes, which is taken as the second of an answer in the test of the
/// policy above, is not taken as the 33rd.
#[tokio::test]
async fn an_address_past_the_32nd_of_a_seed_s_answer_is_not_taken() {
    let (mut service, _handle) = service_with(MemoryStorage::new(), |config| {
        config.address_policy = AddressPolicy::Internet;
    })
    .await;
    let mut addresses: Vec<SocketAddr> = (1..=32)
        .map(|last| SocketAddr::from(([127, 0, 0, last], 1)))
        .collect();
    addresses.push(SocketAddr::from(([8, 8, 8, 8], 1)));

    service.handle_seed_answer(SeedAnswer {
        seed: "seed.example:1".to_string(),
        addresses,
    });
    assert_eq!(
        service.address_book.num_new() + service.address_book.num_tried(),
        0
    );
}

/// A seed that is no name the resolver takes, here one without a port, has no addresses:
/// the lookup answers with none.
#[tokio::test]
async fn a_seed_that_does_not_resolve_has_no_addresses() {
    assert_eq!(look_up_seed("no-port", Duration::from_secs(30)).await, []);
}

/// A node gives its peers the longer wait from 1,000 addresses on, and not with one fewer.
#[test]
fn a_node_with_many_addresses_gives_its_peers_the_longer_wait_before_its_seeds() {
    let config = ServiceConfig::new(test_config::NETWORK, None);
    assert_eq!(
        seed_wait(&config, MANY_BOOK_ADDRESSES - 1),
        Duration::from_secs(11)
    );
    assert_eq!(
        seed_wait(&config, MANY_BOOK_ADDRESSES),
        Duration::from_secs(300)
    );
}

/// What is made with the system's random numbers is returned as it is, however many of them
/// it takes.
#[test]
fn what_is_made_with_the_system_s_random_numbers_is_returned() {
    let num_taken = with_system_random(|random| (0..3).map(|_| random()).count());
    assert_eq!(num_taken.ok(), Some(3));
    assert_eq!(
        with_system_random(|_| "no number taken").ok(),
        Some("no number taken")
    );
}
