//! The messages' exact bytes, their round trips, and what a reader refuses.

use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_ledger_core::{DecodeError, Encode, SignatureScheme, decode_exact};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};

use starknet_pq_authorization_proof::{MAX_AUTHORIZATION_PROOF_BYTES, ProofBytes};

use crate::range_policy::MAX_RANGE_SIGNATURES;
use crate::worker_protocol::{
    JobId, MAX_PROVER_MESSAGE_BYTES, MAX_WORKER_MESSAGE_BYTES, NotProvenReason, ProofToCombine,
    ProtocolError, ProverMessage, WorkerMessage, read_message, write_message,
};

fn signatures(count: usize) -> Vec<TxSignature> {
    // The protocol carries any signature.
    let mut generator = FakeTxGenerator::with_scheme(7, SignatureScheme::SlhBlake2s128s);
    (0..count)
        .map(|_| {
            TxSignature::of_transaction(
                FAKE_NETWORK,
                &generator
                    .action_transaction()
                    .expect("a fake signs")
                    .transaction,
            )
            .expect("the owner signs alone")
        })
        .collect()
}

#[test]
fn test_the_longest_messages_fit_a_frame() {
    assert!(u32::try_from(MAX_PROVER_MESSAGE_BYTES).is_ok());
    assert!(u32::try_from(MAX_WORKER_MESSAGE_BYTES).is_ok());
}

#[test]
fn test_every_message_round_trips() {
    let prover_messages = [
        ProverMessage::Prove {
            job: JobId(u64::MAX),
            signatures: signatures(3),
        },
        ProverMessage::Cancel { job: JobId(7) },
        ProverMessage::Combine {
            job: JobId(9),
            first: ProofToCombine {
                proof_bytes: ProofBytes::new(vec![1, 2, 3]).unwrap(),
                output: [4; 32],
            },
            next: ProofToCombine {
                proof_bytes: ProofBytes::new(vec![5; MAX_AUTHORIZATION_PROOF_BYTES]).unwrap(),
                output: [6; 32],
            },
        },
    ];
    for message in prover_messages {
        assert_eq!(
            decode_exact::<ProverMessage>(&message.encode()),
            Ok(message)
        );
    }
    let worker_messages = [
        WorkerMessage::Hello { format: 255 },
        WorkerMessage::Proven {
            job: JobId(9),
            proof_bytes: ProofBytes::new(vec![1; MAX_AUTHORIZATION_PROOF_BYTES]).unwrap(),
            proving_ms: 1_601_055,
        },
        WorkerMessage::NotProven {
            job: JobId(0),
            reason: NotProvenReason::Cancelled,
        },
        WorkerMessage::NotProven {
            job: JobId(1),
            reason: NotProvenReason::CannotBeProven,
        },
        WorkerMessage::NotProven {
            job: JobId(2),
            reason: NotProvenReason::ProvingFailed,
        },
    ];
    for message in worker_messages {
        assert_eq!(
            decode_exact::<WorkerMessage>(&message.encode()),
            Ok(message)
        );
    }
}

#[test]
fn test_the_small_messages_have_these_bytes() {
    assert_eq!(
        ProverMessage::Cancel { job: JobId(0x0102) }.encode(),
        [1, 2, 1, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(WorkerMessage::Hello { format: 2 }.encode(), [0, 2]);
    assert_eq!(
        WorkerMessage::Proven {
            job: JobId(1),
            proof_bytes: ProofBytes::new(vec![0xaa, 0xbb]).unwrap(),
            proving_ms: 3,
        }
        .encode(),
        [
            1, 1, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0xaa, 0xbb
        ]
    );
    assert_eq!(
        WorkerMessage::NotProven {
            job: JobId(1),
            reason: NotProvenReason::ProvingFailed,
        }
        .encode(),
        [2, 1, 0, 0, 0, 0, 0, 0, 0, 2]
    );
}

#[test]
fn test_malformed_messages_are_refused() {
    assert_eq!(
        decode_exact::<ProverMessage>(&[9]),
        Err(DecodeError::UnknownTag {
            type_name: "ProverMessage",
            tag: 9
        })
    );
    assert_eq!(
        decode_exact::<WorkerMessage>(&[3]),
        Err(DecodeError::UnknownTag {
            type_name: "WorkerMessage",
            tag: 3
        })
    );
    // A range without signatures, which a prover never sends.
    assert_eq!(
        decode_exact::<ProverMessage>(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        Err(DecodeError::Empty {
            type_name: "ProverMessage.signatures"
        })
    );
    // More signatures than a proof covers, refused at the count.
    assert_eq!(
        decode_exact::<ProverMessage>(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]),
        Err(DecodeError::LengthOverCap {
            type_name: "ProverMessage.signatures",
            len: u64::from(u32::MAX),
            cap: MAX_RANGE_SIGNATURES,
        })
    );
    // A proof of no bytes, and one cut short.
    assert_eq!(
        decode_exact::<WorkerMessage>(&[
            1, 1, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]),
        Err(DecodeError::Empty {
            type_name: "WorkerMessage.proof_bytes"
        })
    );
    assert_eq!(
        decode_exact::<WorkerMessage>(&[
            1, 1, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0xaa
        ]),
        Err(DecodeError::UnexpectedEnd {
            needed: 2,
            remaining: 1
        })
    );
    assert_eq!(
        decode_exact::<WorkerMessage>(&[2, 1, 0, 0, 0, 0, 0, 0, 0, 3]),
        Err(DecodeError::UnknownTag {
            type_name: "NotProvenReason",
            tag: 3
        })
    );
    // Bytes after a whole message.
    assert_eq!(
        decode_exact::<WorkerMessage>(&[0, 2, 0]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn oversized_proofs_are_refused_at_the_length() {
    let len = u32::try_from(MAX_AUTHORIZATION_PROOF_BYTES + 1).unwrap();
    let mut combine = vec![2];
    combine.extend(3u64.to_le_bytes());
    combine.extend(len.to_le_bytes());
    assert_eq!(
        decode_exact::<ProverMessage>(&combine),
        Err(DecodeError::LengthOverCap {
            type_name: "ProofToCombine.proof_bytes",
            len: u64::from(len),
            cap: MAX_AUTHORIZATION_PROOF_BYTES,
        })
    );
    let mut proven = vec![1];
    proven.extend(3u64.to_le_bytes());
    proven.extend(0u64.to_le_bytes());
    proven.extend(len.to_le_bytes());
    assert_eq!(
        decode_exact::<WorkerMessage>(&proven),
        Err(DecodeError::LengthOverCap {
            type_name: "WorkerMessage.proof_bytes",
            len: u64::from(len),
            cap: MAX_AUTHORIZATION_PROOF_BYTES,
        })
    );
}

#[test]
fn test_a_combine_message_is_its_job_then_each_proof_with_its_output_and_refuses_bad_proofs() {
    let message = ProverMessage::Combine {
        job: JobId(3),
        first: ProofToCombine {
            proof_bytes: ProofBytes::new(vec![0xaa, 0xbb]).unwrap(),
            output: [1; 32],
        },
        next: ProofToCombine {
            proof_bytes: ProofBytes::new(vec![0xcc]).unwrap(),
            output: [2; 32],
        },
    };
    let mut expected = vec![2];
    expected.extend(3u64.to_le_bytes());
    expected.extend(2u32.to_le_bytes());
    expected.extend([0xaa, 0xbb]);
    expected.extend([1; 32]);
    expected.extend(1u32.to_le_bytes());
    expected.extend([0xcc]);
    expected.extend([2; 32]);
    assert_eq!(message.encode(), expected);
    assert_eq!(decode_exact::<ProverMessage>(&expected), Ok(message));

    // A proof without bytes is refused.
    let mut empty = vec![2];
    empty.extend(3u64.to_le_bytes());
    empty.extend(0u32.to_le_bytes());
    assert_eq!(
        decode_exact::<ProverMessage>(&empty),
        Err(DecodeError::Empty {
            type_name: "ProofToCombine.proof_bytes"
        })
    );
    // At 47 bytes the message is cut after the first proof, with nothing to combine onto it.
    for num_bytes in [1, 9, 13, 15, 47, 51, 52, expected.len() - 1] {
        assert!(
            decode_exact::<ProverMessage>(&expected[..num_bytes]).is_err(),
            "{num_bytes} bytes"
        );
    }
}

#[tokio::test]
async fn test_frames_carry_one_message_each_and_are_capped_before_they_are_read() {
    let (mut near, mut far) = tokio::io::duplex(1 << 16);
    let first = WorkerMessage::Hello { format: 2 };
    let second = WorkerMessage::Proven {
        job: JobId(4),
        proof_bytes: ProofBytes::new(vec![7; 100]).unwrap(),
        proving_ms: 12,
    };
    write_message(&mut near, &first).await.expect("written");
    write_message(&mut near, &second).await.expect("written");
    let read: WorkerMessage = read_message(&mut far, 1_000).await.expect("read");
    assert_eq!(read, first);
    let read: WorkerMessage = read_message(&mut far, 1_000).await.expect("read");
    assert_eq!(read, second);

    // A frame longer than the reader takes: refused at its length, 121 bytes here.
    write_message(&mut near, &second).await.expect("written");
    let refused = read_message::<_, WorkerMessage>(&mut far, 120).await;
    assert!(
        matches!(
            refused,
            Err(ProtocolError::FrameTooLong {
                num_bytes: 121,
                cap: 120
            })
        ),
        "{refused:?}"
    );

    // A connection that ends inside a frame.
    let (mut near, mut far) = tokio::io::duplex(64);
    tokio::io::AsyncWriteExt::write_all(&mut near, &[10, 0, 0, 0, 1, 2])
        .await
        .expect("written");
    drop(near);
    let cut = read_message::<_, WorkerMessage>(&mut far, 1_000).await;
    assert!(matches!(cut, Err(ProtocolError::Io(_))), "{cut:?}");
}
