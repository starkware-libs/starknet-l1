//! What one connection carries (design §1.4): a [`Preamble`] that names the network, in the clear,
//! then, once keys are exchanged ([`crate::encrypted_stream`]), the messages, encrypted. Each is in
//! a frame: a `u32` little-endian length, then the message's encoding. A message is written whole,
//! so the messages of a connection arrive in the order they were queued.

use core::fmt;
use std::io;

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Reader, decode_exact};
use starknet_pq_p2p::message::{MAX_MESSAGE_BYTES, Message};
use starknet_pq_p2p::units::ChainId;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Identifies the protocol before either peer reads a message.
pub const MAGIC: [u8; 4] = *b"SNPQ";

/// Why a frame could not be read.
#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    /// A frame longer than [`MAX_MESSAGE_BYTES`]: the connection is dropped before reading it.
    TooLong {
        len: usize,
        max: usize,
    },
    /// The preamble did not start with [`MAGIC`].
    BadMagic,
    Decode(DecodeError),
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "i/o: {error}"),
            Self::TooLong { len, max } => write!(formatter, "frame of {len} bytes, at most {max}"),
            Self::BadMagic => write!(formatter, "not a Starknet L1 connection"),
            Self::Decode(error) => write!(formatter, "undecodable message: {error}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<DecodeError> for FrameError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

/// The first bytes on a connection, from the side that dialed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preamble {
    pub chain_id: ChainId,
}

impl Preamble {
    /// Encoded size, in bytes.
    pub const ENCODED_BYTES: usize = 4 + ChainId::ENCODED_BYTES;
}

impl Encode for Preamble {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&MAGIC);
        self.chain_id.encode_to(out);
    }
}

impl Decode for Preamble {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let magic = reader.take_array::<4>()?;
        if magic != MAGIC {
            return Err(DecodeError::UnknownTag {
                type_name: "Preamble.magic",
                tag: magic[0],
            });
        }
        Ok(Self {
            chain_id: ChainId::decode_from(reader)?,
        })
    }
}

/// Reads the preamble. The magic is checked as soon as it arrives, so another protocol on the
/// port is refused without waiting for the rest.
pub async fn read_preamble<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Preamble, FrameError> {
    let mut bytes = [0u8; Preamble::ENCODED_BYTES];
    reader.read_exact(&mut bytes[..MAGIC.len()]).await?;
    if bytes[..MAGIC.len()] != MAGIC {
        return Err(FrameError::BadMagic);
    }
    reader.read_exact(&mut bytes[MAGIC.len()..]).await?;
    Ok(decode_exact::<Preamble>(&bytes)?)
}

/// Writes the preamble.
pub async fn write_preamble<W: AsyncWrite + Unpin>(
    writer: &mut W,
    preamble: &Preamble,
) -> io::Result<()> {
    writer.write_all(&preamble.encode()).await?;
    writer.flush().await
}

/// Bytes of the length that opens a frame.
pub const FRAME_LEN_BYTES: usize = 4;

/// The frame of `message`: the length of its encoding, then the encoding.
///
/// # Panics
///
/// If the encoding is longer than a `u32` counts, which no message is: each kind's longest is
/// at most [`MAX_MESSAGE_BYTES`].
pub fn encode_frame(message: &Message) -> Vec<u8> {
    let mut frame = vec![0u8; FRAME_LEN_BYTES];
    message.encode_to(&mut frame);
    let len = u32::try_from(frame.len() - FRAME_LEN_BYTES)
        .expect("a message is at most MAX_MESSAGE_BYTES");
    frame[..FRAME_LEN_BYTES].copy_from_slice(&len.to_le_bytes());
    frame
}

/// Writes a message's frame. When it returns, all of the frame is out of the writer's own
/// buffer: an encrypted stream takes bytes before it can send them, and would keep the end of a
/// message until the next one.
pub(crate) async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &[u8],
) -> io::Result<()> {
    writer.write_all(frame).await?;
    writer.flush().await
}

/// Writes one message as a frame. Returns the bytes of the frame, the length included.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> io::Result<usize> {
    let frame = encode_frame(message);
    write_frame(writer, &frame).await?;
    Ok(frame.len())
}

/// Reads one message. Returns it with the bytes of its frame, the length included. A frame
/// longer than [`MAX_MESSAGE_BYTES`] is refused before any of it is read, and the buffer of one
/// within it grows as its bytes arrive, so a peer does not make the node hold more than it has
/// sent. Not cancel-safe: a read that is dropped half done loses the frame it was in.
pub async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(Message, usize), FrameError> {
    let wire_len = reader.read_u32_le().await?;
    let len = usize::try_from(wire_len).unwrap_or(usize::MAX);
    if len > MAX_MESSAGE_BYTES {
        return Err(FrameError::TooLong {
            len,
            max: MAX_MESSAGE_BYTES,
        });
    }
    let mut bytes = Vec::new();
    // `len` is at most `MAX_MESSAGE_BYTES`.
    let num_read = reader
        .take(u64::from(wire_len))
        .read_to_end(&mut bytes)
        .await?;
    if num_read < len {
        return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Ok((decode_exact::<Message>(&bytes)?, FRAME_LEN_BYTES + len))
}

#[cfg(test)]
#[path = "framing_test.rs"]
mod framing_test;
