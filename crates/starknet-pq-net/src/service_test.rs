use starknet_pq_discovery::GoodOutcome;
use starknet_pq_ledger_core::{Amount, GasAmount, PublicKey, RoleLists, SignatureScheme};
use starknet_pq_p2p::merkle::tx_list_root;
use starknet_pq_p2p::message::{BlockTxHashes, BlockTxHashesReply, TxsReply};
use starknet_pq_p2p::peer_score::INVALID_DATA_POINTS;
use starknet_pq_p2p::release_outcome::release_commitment;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{
    Arrival, BlockStatus, MemoryStorage, PruneFloors, PruneLeftover, WriteOp,
};
use starknet_pq_p2p::transfer_status::{DelayedState, TransferStatusEntry};
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;
use tokio::io::AsyncWriteExt;

use super::*;
use crate::framing::write_message;

#[path = "../tests/common/test_config.rs"]
mod test_config;

const PEER: PeerId = PeerId(1);
const OTHER_PEER: PeerId = PeerId(2);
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
    // Genesis is never pruned, the pass has not reached the second block, and it never
    // touches a block off the current chain: a list missing there is a broken invariant.
    for block_hash in [genesis_hash, second_hash, side_hash] {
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

    let mut wire_bytes = 0;
    for expected in &messages {
        let (message, bytes) = read_message(&mut far).await.unwrap();
        assert_eq!(&message, expected);
        wire_bytes += bytes;
    }
    assert_eq!(wire_bytes, queued_bytes);
    // Counted when a message is out, which can be after it is read.
    tokio::time::timeout(WAIT, async {
        loop {
            let sent: u64 = stats.snapshot().iter().map(|kind| kind.sent_bytes).sum();
            if sent == u64::try_from(wire_bytes).unwrap() {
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
    let rules = FixedTargetRules {
        target: CompactTarget::EASIEST,
        reward: Amount(1),
    };
    let config = test_config::default_node_config();
    let node = Node::new(config, storage, rules, now_secs()).unwrap();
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
        block_hash: test_config::default_node_config().genesis_header().hash(),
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

/// An inbound connection is as old as when the node accepted it, not as when its preamble
/// came: the wait for the preamble makes no connection younger to the choice of the one to
/// close for a new one.
#[tokio::test]
async fn inbound_peer_is_as_old_as_when_its_connection_was_accepted() {
    let (mut service, _handle) = service_on(MemoryStorage::new()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _dialing_end = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    assert!(service.manager.accept_inbound(addr));
    let accepted_at = Instant::now() - Duration::from_secs(60);
    service.awaited_inbound.insert(
        addr,
        AwaitedInbound {
            accepted_at,
            task: tokio::spawn(async {}),
        },
    );

    service.handle_link_event(LinkEvent::Ready(PeerLink {
        stream,
        addr,
        direction: Direction::Inbound,
    }));
    let connected_ats: Vec<Instant> = service
        .peers
        .values()
        .map(|connected| connected.connected_at)
        .collect();
    assert_eq!(connected_ats, [accepted_at]);
}
