//! What a prover and its proving workers say to each other (design §8.9, "proving on several
//! machines"): one TCP connection per worker, which the worker opens, carrying frames of a
//! `u32` little-endian length and one message.
//!
//! The worker speaks first, with [`WorkerMessage::Hello`]. The prover then gives it one range at
//! a time with [`ProverMessage::Prove`], and the worker answers each with
//! [`WorkerMessage::Proven`] or [`WorkerMessage::NotProven`], whatever happened to the range
//! meanwhile. Nothing here is authenticated: whoever takes a worker's proof verifies it before
//! it relies on it, so a worker can waste a prover's time and nothing else.

use core::fmt;

use starknet_pq_authorization_proof::{MAX_AUTHORIZATION_PROOF_BYTES, ProofBytes};
use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_ledger_core::{DIGEST_BYTES, MAX_AUTHORIZATION_BYTES, encode_list};
use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader, decode_exact, decode_list};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::range_policy::MAX_RANGE_SIGNATURES;

/// Bytes of a frame's length prefix.
const FRAME_LEN_BYTES: usize = 4;
/// The longest message a worker reads: a range of the most signatures, each a transaction hash
/// and an authorization at its longest.
pub const MAX_PROVER_MESSAGE_BYTES: usize =
    16 + MAX_RANGE_SIGNATURES * (DIGEST_BYTES + MAX_AUTHORIZATION_BYTES);
const _: () = assert!(MAX_PROVER_MESSAGE_BYTES as u64 <= u32::MAX as u64);
// The two proofs to combine, each with its length and its output, fit a message.
const _: () =
    assert!(MAX_PROVER_MESSAGE_BYTES >= 16 + 2 * (4 + MAX_AUTHORIZATION_PROOF_BYTES + 32));
/// The longest message a prover reads: a proof of the most bytes the peer protocol carries.
pub const MAX_WORKER_MESSAGE_BYTES: usize = 32 + MAX_AUTHORIZATION_PROOF_BYTES;

/// A range a prover gave a worker, numbered by the prover; a worker repeats the number in its
/// answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

/// What a prover sends a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProverMessage {
    /// Prove `signatures`, in this order: the signatures on the transactions of a range's
    /// blocks, at least one. Sent only once the job before is answered.
    Prove {
        job: JobId,
        signatures: Vec<TxSignature>,
    },
    /// The proof of `job` is no longer wanted. The worker still answers the job, with
    /// [`NotProvenReason::Cancelled`] if it stopped in time.
    Cancel { job: JobId },
    /// Combine two proofs into one (design §8.4): `next` folded onto `first`. Sent only once
    /// the job before is answered, as [`Self::Prove`] is.
    Combine {
        job: JobId,
        first: ProofToCombine,
        next: ProofToCombine,
    },
}

impl ProverMessage {
    const PROVE_TAG: u8 = 0;
    const CANCEL_TAG: u8 = 1;
    const COMBINE_TAG: u8 = 2;
}

impl Encode for ProverMessage {
    fn encode_to(&self, out: &mut Vec<u8>) {
        match self {
            Self::Prove { job, signatures } => {
                out.push(Self::PROVE_TAG);
                job.0.encode_to(out);
                encode_list(signatures, out);
            }
            Self::Cancel { job } => {
                out.push(Self::CANCEL_TAG);
                job.0.encode_to(out);
            }
            Self::Combine { job, first, next } => {
                out.push(Self::COMBINE_TAG);
                job.0.encode_to(out);
                first.encode_to(out);
                next.encode_to(out);
            }
        }
    }
}

impl Decode for ProverMessage {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.read_u8()? {
            Self::PROVE_TAG => {
                let job = JobId(reader.read_u64()?);
                let signatures =
                    decode_list(reader, "ProverMessage.signatures", MAX_RANGE_SIGNATURES)?;
                if signatures.is_empty() {
                    return Err(DecodeError::Empty {
                        type_name: "ProverMessage.signatures",
                    });
                }
                Ok(Self::Prove { job, signatures })
            }
            Self::CANCEL_TAG => Ok(Self::Cancel {
                job: JobId(reader.read_u64()?),
            }),
            Self::COMBINE_TAG => Ok(Self::Combine {
                job: JobId(reader.read_u64()?),
                first: ProofToCombine::decode_from(reader)?,
                next: ProofToCombine::decode_from(reader)?,
            }),
            tag => Err(DecodeError::UnknownTag {
                type_name: "ProverMessage",
                tag,
            }),
        }
    }
}

/// A proof given to combine, with the public output it is a proof of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofToCombine {
    pub proof_bytes: ProofBytes,
    pub output: [u8; 32],
}

impl Encode for ProofToCombine {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.proof_bytes.encode_to(out);
        out.extend_from_slice(&self.output);
    }
}

impl Decode for ProofToCombine {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let proof_bytes = ProofBytes::decode_named(reader, "ProofToCombine.proof_bytes")?;
        let mut output = [0; 32];
        output.copy_from_slice(reader.take(32)?);
        Ok(Self {
            proof_bytes,
            output,
        })
    }
}

/// Why a worker made no proof of a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotProvenReason {
    /// The prover cancelled the job.
    Cancelled,
    /// A signature of the range is not of the scheme the circuit verifies, or does not verify:
    /// no proof of this list exists. For proofs to combine: one of them is not a
    /// proof of the output given for it.
    CannotBeProven,
    /// A circuit did not hold or the proving backend failed: a fault of the worker's build.
    ProvingFailed,
}

impl NotProvenReason {
    const fn tag(self) -> u8 {
        match self {
            Self::Cancelled => 0,
            Self::CannotBeProven => 1,
            Self::ProvingFailed => 2,
        }
    }
}

/// What a worker sends a prover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerMessage {
    /// The first message: the tag of the proof format the worker proves in. A prover closes
    /// the connection of a worker of another format.
    Hello {
        format: u8,
    },
    /// The proof of `job`'s range or fold, and the milliseconds the worker spent on it.
    Proven {
        job: JobId,
        proof_bytes: ProofBytes,
        proving_ms: u64,
    },
    NotProven {
        job: JobId,
        reason: NotProvenReason,
    },
}

impl WorkerMessage {
    const HELLO_TAG: u8 = 0;
    const PROVEN_TAG: u8 = 1;
    const NOT_PROVEN_TAG: u8 = 2;
}

impl Encode for WorkerMessage {
    fn encode_to(&self, out: &mut Vec<u8>) {
        match self {
            Self::Hello { format } => {
                out.push(Self::HELLO_TAG);
                out.push(*format);
            }
            Self::Proven {
                job,
                proof_bytes,
                proving_ms,
            } => {
                out.push(Self::PROVEN_TAG);
                job.0.encode_to(out);
                proving_ms.encode_to(out);
                proof_bytes.encode_to(out);
            }
            Self::NotProven { job, reason } => {
                out.push(Self::NOT_PROVEN_TAG);
                job.0.encode_to(out);
                out.push(reason.tag());
            }
        }
    }
}

impl Decode for WorkerMessage {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.read_u8()? {
            Self::HELLO_TAG => Ok(Self::Hello {
                format: reader.read_u8()?,
            }),
            Self::PROVEN_TAG => Ok(Self::Proven {
                job: JobId(reader.read_u64()?),
                proving_ms: reader.read_u64()?,
                proof_bytes: ProofBytes::decode_named(reader, "WorkerMessage.proof_bytes")?,
            }),
            Self::NOT_PROVEN_TAG => {
                let job = JobId(reader.read_u64()?);
                let reason = match reader.read_u8()? {
                    0 => NotProvenReason::Cancelled,
                    1 => NotProvenReason::CannotBeProven,
                    2 => NotProvenReason::ProvingFailed,
                    tag => {
                        return Err(DecodeError::UnknownTag {
                            type_name: "NotProvenReason",
                            tag,
                        });
                    }
                };
                Ok(Self::NotProven { job, reason })
            }
            tag => Err(DecodeError::UnknownTag {
                type_name: "WorkerMessage",
                tag,
            }),
        }
    }
}

/// Why a message was not read or written.
#[derive(Debug)]
pub enum ProtocolError {
    /// The connection failed or ended, also in the middle of a frame.
    Io(std::io::Error),
    /// A frame's length prefix says more than the reader takes.
    FrameTooLong { num_bytes: usize, cap: usize },
    /// A frame that is not exactly one message.
    Malformed(DecodeError),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::FrameTooLong { num_bytes, cap } => {
                write!(
                    formatter,
                    "a frame of {num_bytes} bytes, over the {cap} read"
                )
            }
            Self::Malformed(error) => write!(formatter, "a malformed message: {error}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Writes `message` as one frame.
///
/// # Errors
///
/// [`ProtocolError::Io`] if the connection fails.
///
/// # Panics
///
/// If the message is longer than a `u32` counts, which neither side's messages are.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &impl Encode,
) -> Result<(), ProtocolError> {
    let mut frame = vec![0; FRAME_LEN_BYTES];
    message.encode_to(&mut frame);
    let num_bytes = u32::try_from(frame.len() - FRAME_LEN_BYTES)
        .expect("messages are capped far below u32::MAX");
    frame[..FRAME_LEN_BYTES].copy_from_slice(&num_bytes.to_le_bytes());
    writer.write_all(&frame).await.map_err(ProtocolError::Io)?;
    writer.flush().await.map_err(ProtocolError::Io)
}

/// Reads one frame of at most `max_message_bytes` and the message it holds. The length is
/// checked before the frame is read, so a peer cannot make the reader allocate more.
///
/// # Errors
///
/// [`ProtocolError::Io`] if the connection fails or ends; [`ProtocolError::FrameTooLong`] for a
/// longer frame; [`ProtocolError::Malformed`] for a frame that is not exactly one message.
pub async fn read_message<R: AsyncRead + Unpin, Message: Decode>(
    reader: &mut R,
    max_message_bytes: usize,
) -> Result<Message, ProtocolError> {
    let mut prefix = [0; FRAME_LEN_BYTES];
    reader
        .read_exact(&mut prefix)
        .await
        .map_err(ProtocolError::Io)?;
    let num_bytes = usize::try_from(u32::from_le_bytes(prefix)).unwrap_or(usize::MAX);
    if num_bytes > max_message_bytes {
        return Err(ProtocolError::FrameTooLong {
            num_bytes,
            cap: max_message_bytes,
        });
    }
    let mut frame = vec![0; num_bytes];
    reader
        .read_exact(&mut frame)
        .await
        .map_err(ProtocolError::Io)?;
    decode_exact(&frame).map_err(ProtocolError::Malformed)
}

#[cfg(test)]
#[path = "worker_protocol_test.rs"]
mod worker_protocol_test;
