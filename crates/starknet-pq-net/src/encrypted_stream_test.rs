use rustls::crypto::aws_lc_rs::kx_group::X25519;
use rustls::{ClientConnection, HandshakeKind, NamedGroup, ProtocolVersion};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::framing::{FrameError, read_message};

/// Bytes of an ML-KEM-768 encapsulation key (FIPS 203, table 3).
const ENCAPSULATION_KEY_BYTES: usize = 1184;
/// Bytes of the dialer's key share: the encapsulation key, then an X25519 public key.
const DIALER_SHARE_BYTES: usize = ENCAPSULATION_KEY_BYTES + 32;

/// The two ends of a TCP connection on localhost: the one that dialed, then the other.
async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (dialed, accepted) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    (dialed.unwrap(), accepted.unwrap().0)
}

/// Both ends of a session.
async fn session() -> (EncryptedStream, EncryptedStream) {
    let (dialed, accepted) = tcp_pair().await;
    let addr = dialed.peer_addr().unwrap();
    let (dialed, accepted) = tokio::join!(encrypt_dialed(dialed, addr), encrypt_accepted(accepted));
    (dialed.unwrap(), accepted.unwrap())
}

/// The first bytes a dialer sends: its `ClientHello`, in one record.
fn client_hello() -> Vec<u8> {
    let config = Arc::new(client_config().unwrap());
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let mut connection = ClientConnection::new(config, name).unwrap();
    let mut hello = Vec::new();
    connection.write_tls(&mut hello).unwrap();
    hello
}

/// What an acceptor makes of a dialer that sends `sent` and closes its side.
async fn answer_to(sent: &[u8]) -> io::Result<EncryptedStream> {
    let (mut dialed, accepted) = tcp_pair().await;
    dialed.write_all(sent).await.unwrap();
    dialed.shutdown().await.unwrap();
    encrypt_accepted(accepted).await
}

/// The TLS error under an i/o error of the key exchange.
fn tls_error(result: io::Result<EncryptedStream>) -> rustls::Error {
    let error = result.expect_err("the key exchange succeeded");
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .unwrap_or_else(|| panic!("not a TLS error: {error:?}"))
        .clone()
}

#[tokio::test]
async fn both_ends_agree_on_the_hybrid_key_exchange_and_never_resume() {
    let mut keys_shown = Vec::new();
    let mut session_values = Vec::new();
    for _ in 0..2 {
        let (dialed, accepted) = session().await;
        for stream in [&dialed, &accepted] {
            let (_, state) = stream.get_ref();
            assert_eq!(
                state
                    .negotiated_key_exchange_group()
                    .map(|group| group.name()),
                Some(NamedGroup::X25519MLKEM768)
            );
            assert_eq!(state.protocol_version(), Some(ProtocolVersion::TLSv1_3));
            assert_eq!(
                state.negotiated_cipher_suite(),
                Some(TLS13_AES_256_GCM_SHA384)
            );
            assert_eq!(state.handshake_kind(), Some(HandshakeKind::Full));
        }
        let [key] = dialed.get_ref().1.peer_certificates().unwrap() else {
            panic!("the acceptor sent more than one key");
        };
        keys_shown.push(key.clone());
        let session_value = SessionValue::of(&dialed).unwrap();
        assert_eq!(SessionValue::of(&accepted).unwrap(), session_value);
        session_values.push(session_value);
    }
    // Two sessions with someone in the middle show two values.
    assert_ne!(session_values[0], session_values[1]);
    // A connection's key says nothing about the node.
    assert_ne!(keys_shown[0], keys_shown[1]);
}

#[test]
fn a_session_value_prints_as_32_hex_digits_with_its_leading_zeros() {
    let mut bytes = [0; 16];
    bytes[1] = 0xab;
    bytes[15] = 0x01;
    assert_eq!(
        SessionValue(bytes).to_string(),
        "00ab0000000000000000000000000001"
    );
}

/// A dialer or an acceptor that offers X25519 alone would leave the session open to a quantum
/// computer: neither end agrees to it.
#[tokio::test]
async fn a_peer_without_the_post_quantum_half_is_refused_by_either_end() {
    let classical = || CryptoProvider {
        kx_groups: vec![X25519],
        ..crypto_provider()
    };

    let (dialed, accepted) = tcp_pair().await;
    let name = ServerName::from(dialed.peer_addr().unwrap().ip());
    let dialer = TlsConnector::from(Arc::new(client_config_with(classical()).unwrap()));
    let (_, refused) = tokio::join!(dialer.connect(name, dialed), encrypt_accepted(accepted));
    assert!(matches!(
        tls_error(refused),
        rustls::Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon)
    ));

    let (dialed, accepted) = tcp_pair().await;
    let addr = dialed.peer_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_config_with(classical()).unwrap()));
    let (refused, _) = tokio::join!(encrypt_dialed(dialed, addr), acceptor.accept(accepted));
    assert!(matches!(
        tls_error(refused),
        rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure)
    ));
}

#[tokio::test]
async fn a_key_exchange_cut_short_at_any_part_is_refused() {
    let hello = client_hello();
    for num_sent in [0, 1, 5, hello.len() / 2, hello.len() - 1] {
        let error = answer_to(&hello[..num_sent]).await.unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::UnexpectedEof,
            "{num_sent} bytes"
        );
    }
}

/// The encapsulation key is checked before it is used (FIPS 203, section 7.2): one whose
/// coefficients are not reduced is refused.
#[tokio::test]
async fn a_malformed_encapsulation_key_is_refused() {
    let mut hello = client_hello();
    let mut share_header = u16::from(NamedGroup::X25519MLKEM768).to_be_bytes().to_vec();
    share_header.extend_from_slice(&u16::try_from(DIALER_SHARE_BYTES).unwrap().to_be_bytes());
    let header_at = hello
        .windows(share_header.len())
        .position(|window| window == share_header)
        .expect("the dialer sends a key share of the hybrid group");
    let key_at = header_at + share_header.len();
    hello[key_at..key_at + ENCAPSULATION_KEY_BYTES].fill(0xff);
    assert!(matches!(
        tls_error(answer_to(&hello).await),
        rustls::Error::PeerMisbehaved(rustls::PeerMisbehaved::InvalidKeyShare)
    ));
}

/// A message that says it is larger than the bound is refused at its header, before the rest
/// is sent.
#[tokio::test]
async fn a_handshake_message_over_the_bound_is_refused_at_its_header() {
    let (mut dialed, accepted) = tcp_pair().await;
    // A record of 4 bytes: the header of a `ClientHello` of 2^24 - 1 bytes.
    dialed
        .write_all(&[0x16, 3, 1, 0, 4, 1, 0xff, 0xff, 0xff])
        .await
        .unwrap();
    assert!(matches!(
        tls_error(encrypt_accepted(accepted).await),
        rustls::Error::InvalidMessage(rustls::InvalidMessage::HandshakePayloadTooLarge)
    ));
}

/// It is an I/O error and not a malformed message, for which the peer would be scored: whoever
/// is on the path can change a record (design §4.8).
#[tokio::test]
async fn a_record_that_was_changed_on_the_way_ends_the_session_without_blame() {
    let (near, relay_near) = tcp_pair().await;
    let (relay_far, far) = tcp_pair().await;
    let addr = near.peer_addr().unwrap();
    let mut relay_near = relay_near;
    let mut relay_far = relay_far;
    // The relay passes the key exchange on unchanged, and then stops.
    let exchange = async { tokio::join!(encrypt_dialed(near, addr), encrypt_accepted(far)) };
    let (dialed, accepted) = tokio::select! {
        ends = exchange => ends,
        _ = tokio::io::copy_bidirectional(&mut relay_near, &mut relay_far) => {
            panic!("the relay ended before the key exchange")
        }
    };
    let (mut dialed, mut accepted) = (dialed.unwrap(), accepted.unwrap());

    dialed.write_all(b"message").await.unwrap();
    dialed.flush().await.unwrap();
    let mut record = [0; 256];
    let num_read = relay_near.read(&mut record).await.unwrap();
    record[num_read - 1] ^= 1;
    relay_far.write_all(&record[..num_read]).await.unwrap();
    let result = read_message(&mut accepted).await;
    assert!(
        matches!(&result, Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::InvalidData),
        "{result:?}"
    );
}
