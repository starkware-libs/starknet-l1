use starknet_pq_ledger_core::Encode;
use starknet_pq_p2p::hash::TxHash;
use starknet_pq_p2p::message::Message;
use tokio::io::AsyncWriteExt;
use tokio::time::{Instant, sleep};

use super::*;
use crate::framing::{MAGIC, read_message, write_message};

const NETWORK: ChainId = ChainId::DEVNET;
const TIMEOUT: Duration = Duration::from_secs(2);

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn accept(listener: &TcpListener, timeout: Duration) -> Result<PeerLink, TransportError> {
    let (stream, addr) = accept_stream(listener).await;
    accept_peer(stream, addr, NETWORK, timeout).await
}

#[tokio::test]
async fn dial_and_accept_make_one_connection_that_carries_both_ways() {
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();
    let (dialed, accepted) = tokio::join!(dial(addr, NETWORK, TIMEOUT), accept(&listener, TIMEOUT));
    let mut dialed = dialed.unwrap();
    let mut accepted = accepted.unwrap();
    assert_eq!(dialed.direction, Direction::Outbound);
    assert_eq!(accepted.direction, Direction::Inbound);
    assert_eq!(dialed.addr, addr);
    assert_eq!(accepted.addr.ip(), addr.ip());
    assert_eq!(
        accepted.addr,
        dialed.stream.get_ref().0.local_addr().unwrap()
    );

    assert_eq!(dialed.session_value, accepted.session_value);

    let there = Message::TxAnnounce(vec![TxHash::from([1; 32])]);
    let back = Message::TxAnnounce(vec![TxHash::from([2; 32])]);
    write_message(&mut dialed.stream, &there).await.unwrap();
    write_message(&mut accepted.stream, &back).await.unwrap();
    assert_eq!(read_message(&mut accepted.stream).await.unwrap().0, there);
    assert_eq!(read_message(&mut dialed.stream).await.unwrap().0, back);
}

#[tokio::test]
async fn test_the_preamble_rejects_the_wrong_magic_on_the_same_network() {
    assert_eq!(MAGIC, *b"SNPQ");
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut preamble = b"SNP0".to_vec();
    preamble.extend_from_slice(&NETWORK.encode());
    stream.write_all(&preamble).await.unwrap();
    assert!(matches!(
        accept(&listener, TIMEOUT).await,
        Err(TransportError::Frame(FrameError::BadMagic))
    ));
}

#[tokio::test]
async fn another_network_and_silence_are_refused() {
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();

    let (other, accepted) = tokio::join!(
        dial(addr, ChainId::TESTNET, TIMEOUT),
        accept(&listener, TIMEOUT)
    );
    // The acceptor closes the connection in place of its half of the key exchange.
    assert!(matches!(other, Err(TransportError::KeyExchange(_))));
    assert!(matches!(
        accepted,
        Err(TransportError::OtherNetwork(ChainId::TESTNET))
    ));

    let _silent = TcpStream::connect(addr).await.unwrap();
    assert!(matches!(
        accept(&listener, Duration::from_millis(100)).await,
        Err(TransportError::Timeout)
    ));
}

/// A node that sends its messages in the clear after the preamble, as nodes did before
/// connections were encrypted.
#[tokio::test]
async fn a_peer_that_does_not_encrypt_is_refused_by_either_end() {
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();
    let message = Message::TxAnnounce(vec![TxHash::from([1; 32])]);

    let mut plain_dialer = TcpStream::connect(addr).await.unwrap();
    write_preamble(&mut plain_dialer, &Preamble { chain_id: NETWORK })
        .await
        .unwrap();
    write_message(&mut plain_dialer, &message).await.unwrap();
    assert!(matches!(
        accept(&listener, TIMEOUT).await,
        Err(TransportError::KeyExchange(error)) if error.kind() == io::ErrorKind::InvalidData
    ));

    let plain_acceptor = async {
        let (mut stream, _) = accept_stream(&listener).await;
        read_preamble(&mut stream).await.unwrap();
        write_message(&mut stream, &message).await.unwrap();
        stream
    };
    let (dialed, _open) = tokio::join!(dial(addr, NETWORK, TIMEOUT), plain_acceptor);
    assert!(matches!(
        dialed,
        Err(TransportError::KeyExchange(error)) if error.kind() == io::ErrorKind::InvalidData
    ));
}

/// The timeouts cover the key exchange, not the preamble alone.
#[tokio::test]
async fn a_peer_silent_after_the_preamble_times_out_at_either_end() {
    let short = Duration::from_millis(100);
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();

    let mut silent_dialer = TcpStream::connect(addr).await.unwrap();
    write_preamble(&mut silent_dialer, &Preamble { chain_id: NETWORK })
        .await
        .unwrap();
    assert!(matches!(
        accept(&listener, short).await,
        Err(TransportError::Timeout)
    ));

    // The kernel completes the connection, and nobody answers on it.
    assert!(matches!(
        dial(addr, NETWORK, short).await,
        Err(TransportError::Timeout)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_stalled_dial_times_out_at_the_deadline() {
    let start = Instant::now();
    let result = dial_with(
        async {
            sleep(TIMEOUT * 2).await;
            panic!("the dial missed its deadline")
        },
        SocketAddr::from(([127, 0, 0, 1], 1)),
        NETWORK,
        TIMEOUT,
    )
    .await;
    assert!(matches!(result, Err(TransportError::Timeout)));
    assert_eq!(start.elapsed(), TIMEOUT);
}

/// The kernel holds little unsent data on either end, which is what lets a control message
/// overtake bulk data that the writer has not yet handed over.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn both_ends_limit_the_unsent_data_in_the_kernel() {
    let listener = listener().await;
    let addr = listener.local_addr().unwrap();
    let (dialed, accepted) = tokio::join!(dial(addr, NETWORK, TIMEOUT), accept(&listener, TIMEOUT));
    for link in [dialed.unwrap(), accepted.unwrap()] {
        assert_eq!(
            socket2::SockRef::from(link.stream.get_ref().0)
                .tcp_notsent_lowat()
                .unwrap(),
            SEND_QUEUE_LOW_WATER
        );
        assert!(link.stream.get_ref().0.nodelay().unwrap());
    }
}
