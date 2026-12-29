//! A node started with a proof verifier asks a peer with more work for its proven ranges
//! first (design §8.5), however soon that peer's handshake arrives.

use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_devnet::chain_params::{ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_discovery::PeerAddress;
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::transport::accept_peer;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::message::{Handshake, Message};
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::{ChainId, ConnectionNonce, ProtocolVersion};
use starknet_pq_pow::work::Work;
use starknet_pq_proof_verifier::ProofFormat;
use tokio::net::TcpListener;

const NETWORK: ChainId = ChainId::from_static("DEV_48");
const WAIT: Duration = Duration::from_secs(60);

fn config(peers: Vec<SocketAddr>) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params: ChainParams {
            chain_id: NETWORK,
            difficulty: 100_000,
            fee_params: DEFAULT_FEE_PARAMS,
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: false,
        produce_blocks: false,
        data_dir: None,
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
        verbose: false,
        proof_format: ProofFormat::InsecureTest,
        replace_proven_signatures: false,
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        finality: FINALITY,
        retention: Retention::full_archive(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_started_with_a_verifier_asks_a_peer_with_more_work_for_its_proven_ranges_first() {
    let peer = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    // The peer answers while the node may still be starting.
    let node_config = config(vec![peer.local_addr().unwrap()]);
    let launching = tokio::spawn(async move { launch(&node_config).await });
    let (stream, addr) = match tokio::time::timeout(WAIT, peer.accept()).await {
        Ok(accepted) => accepted.expect("the peer's listener is up"),
        Err(_) => match launching.await.expect("launch does not panic") {
            Ok(_) => panic!("the node started and did not dial its peer"),
            Err(error) => panic!("the node did not start: {error}"),
        },
    };
    let mut stream = accept_peer(stream, addr, NETWORK, WAIT)
        .await
        .expect("the node opens its connection with the network's preamble")
        .stream;
    let peer_handshake = Handshake {
        version: ProtocolVersion::V1,
        chain_id: NETWORK,
        relay_txs: false,
        head: BlockHash::from([7; 32]),
        work: Work::from(u128::MAX),
        nonce: ConnectionNonce(1),
        observed_address: PeerAddress::new(addr),
    };
    write_message(&mut stream, &Message::Handshake(peer_handshake))
        .await
        .unwrap();

    let (Message::Handshake(node_handshake), _) =
        tokio::time::timeout(WAIT, read_message(&mut stream))
            .await
            .expect("the node greets its peer")
            .unwrap()
    else {
        panic!("a node's first message is its handshake");
    };
    let (first_request, _) = tokio::time::timeout(WAIT, read_message(&mut stream))
        .await
        .expect("the node asks the peer that claims more work")
        .unwrap();
    assert_eq!(first_request, Message::GetProvenRanges(node_handshake.head));

    let node = launching.await.unwrap().expect("the node started");
    node.shutdown().await;
}
