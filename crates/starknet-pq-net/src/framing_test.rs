use starknet_pq_ledger_core::{PublicKey, RoleLists, SignatureScheme};
use starknet_pq_p2p::hash::{BlockHash, TxHash};
use starknet_pq_p2p::message::{BlockTxHashes, BlockTxHashesReply};
use starknet_pq_p2p::tx_list_entry::TxListEntry;

use super::*;

fn preamble() -> Preamble {
    Preamble {
        chain_id: ChainId::from_static("DEV_5"),
    }
}

fn announce(num_hashes: usize) -> Message {
    Message::TxAnnounce(
        (0..=u8::MAX)
            .cycle()
            .take(num_hashes)
            .map(|i| TxHash::from([i; 32]))
            .collect(),
    )
}

/// A message of a few hundred kilobytes: the transaction list of a block of 8,192
/// transactions.
fn big_reply() -> Message {
    Message::BlockTxHashes(BlockTxHashesReply {
        blocks: vec![BlockTxHashes {
            block_hash: BlockHash::from([1; 32]),
            tx_list: (0..=u8::MAX)
                .cycle()
                .take(8_192)
                .map(|i| TxListEntry {
                    tx_hash: TxHash::from([i; 32]),
                    keys: RoleLists::from_single_signers(
                        Some(PublicKey::new(SignatureScheme::SlhBlake2s128s, &[0; 32]).unwrap()),
                        None,
                    ),
                })
                .collect(),
        }],
        not_found: vec![],
    })
}

#[test]
fn preamble_encoding_round_trips_and_checks_magic() {
    let bytes = preamble().encode();
    assert_eq!(bytes.len(), Preamble::ENCODED_BYTES);
    assert_eq!(&bytes[..4], &MAGIC);
    assert_eq!(decode_exact::<Preamble>(&bytes), Ok(preamble()));
    let mut wrong_magic = bytes;
    wrong_magic[0] = b'X';
    assert_eq!(
        decode_exact::<Preamble>(&wrong_magic),
        Err(DecodeError::UnknownTag {
            type_name: "Preamble.magic",
            tag: b'X'
        })
    );
}

#[test]
fn a_frame_is_the_length_of_the_encoding_and_then_the_encoding() {
    for message in [announce(0), announce(3), big_reply()] {
        let encoded = message.encode();
        let frame = encode_frame(&message);
        assert_eq!(frame.len(), FRAME_LEN_BYTES + encoded.len());
        assert_eq!(
            frame[..FRAME_LEN_BYTES],
            (u32::try_from(encoded.len()).unwrap()).to_le_bytes()
        );
        assert_eq!(frame[FRAME_LEN_BYTES..], encoded);
    }
}

#[tokio::test]
async fn preamble_and_messages_round_trip_over_a_duplex() {
    let (mut client, mut server) = tokio::io::duplex(1 << 20);
    write_preamble(&mut client, &preamble()).await.unwrap();
    assert_eq!(read_preamble(&mut server).await.unwrap(), preamble());
    for message in [announce(1), big_reply(), announce(2)] {
        let frame_bytes = FRAME_LEN_BYTES + message.encode().len();
        assert_eq!(
            write_message(&mut client, &message).await.unwrap(),
            frame_bytes
        );
        assert_eq!(
            read_message(&mut server).await.unwrap(),
            (message, frame_bytes)
        );
    }
}

#[tokio::test]
async fn bad_frames_are_refused() {
    // A frame at the limit is read in full before its invalid tag is rejected.
    let len = u32::try_from(MAX_MESSAGE_BYTES).unwrap();
    let prefix = len.to_le_bytes();
    let mut payload = tokio::io::repeat(0xff).take(u64::from(len));
    let mut frame = prefix.as_slice().chain(&mut payload);
    assert!(matches!(
        read_message(&mut frame).await,
        Err(FrameError::Decode(DecodeError::UnknownTag {
            type_name: "Message",
            tag: 0xff,
        }))
    ));
    assert_eq!(payload.limit(), 0);

    // One byte longer than a message may be: refused before any of it is read. Nothing
    // follows the length here, so a reader that tried to read the frame would not return.
    let (mut client, mut server) = tokio::io::duplex(64);
    let too_long = MAX_MESSAGE_BYTES + 1;
    client
        .write_all(&(u32::try_from(too_long).unwrap()).to_le_bytes())
        .await
        .unwrap();
    match read_message(&mut server).await {
        Err(FrameError::TooLong { len, max }) => {
            assert_eq!(len, too_long);
            assert_eq!(max, MAX_MESSAGE_BYTES);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Cut short.
    let (mut client, mut server) = tokio::io::duplex(64);
    client.write_all(&5u32.to_le_bytes()).await.unwrap();
    client.write_all(&[1, 2]).await.unwrap();
    drop(client);
    assert!(matches!(
        read_message(&mut server).await,
        Err(FrameError::Io(_))
    ));

    // Complete frames that are no message: an unknown kind, and nothing at all.
    let mut garbage: &[u8] = &[1, 0, 0, 0, 99];
    assert!(matches!(
        read_message(&mut garbage).await,
        Err(FrameError::Decode(_))
    ));
    let mut empty: &[u8] = &[0, 0, 0, 0];
    assert!(matches!(
        read_message(&mut empty).await,
        Err(FrameError::Decode(_))
    ));
}

#[tokio::test]
async fn bad_magic_is_refused_before_the_rest_of_the_preamble_arrives() {
    let (mut client, mut server) = tokio::io::duplex(64);
    client.write_all(b"HTTP").await.unwrap();
    assert!(matches!(
        read_preamble(&mut server).await,
        Err(FrameError::BadMagic)
    ));
}

#[test]
fn errors_display() {
    assert_eq!(
        FrameError::TooLong { len: 5, max: 4 }.to_string(),
        "frame of 5 bytes, at most 4"
    );
    assert_eq!(
        FrameError::BadMagic.to_string(),
        "not a Starknet L1 connection"
    );
}
