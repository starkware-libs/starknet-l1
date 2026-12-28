//! The messages peers exchange (design §2.0), and their encoding.
//!
//! `NotFound` travels inside the `Txs` and `BlockTxHashes` replies. Each message is a tag byte
//! followed by its fields.

use crate::block::{BlockHeader, HeaderWithAuxPow, MAX_TXS_PER_BLOCK_WIRE, RelayedBlock};
use crate::hash::{BlockHash, TxHash};
use crate::proven_ranges_reply::{MAX_PROVEN_RANGES_PER_REPLY, ProvenRangesReply};
use crate::range_digests_reply::{MAX_RANGE_DIGESTS_PER_REPLY, RangeDigestsReply};
use crate::transaction::{MAX_TX_BODY_BYTES, Transaction, TxBody};
use crate::tx_list_entry::TxListEntry;
use crate::units::{ChainId, ConnectionNonce, PingNonce, ProtocolVersion};
use starknet_pq_authorization_proof::MAX_AUTHORIZATION_PROOF_BYTES;
use starknet_pq_discovery::{PeerAddress, SeenAddress};
use starknet_pq_ledger_core::{
    Decode, DecodeError, Encode, Reader, decode_list, decode_option, encode_list, encode_option,
};
use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::work::Work;

/// Most transaction hashes in one `TxAnnounce`.
pub const MAX_TX_HASHES_PER_ANNOUNCE: usize = 1_024;
/// Most transaction hashes in one `GetTxs`, and most entries in one `GetListedTxs`, and so most
/// transactions in one `Txs` reply. A block with more transactions is fetched in several
/// requests.
pub const MAX_TX_HASHES_PER_REQUEST: usize = 32;
/// Most block hashes in one `GetBlockTxHashes`.
pub const MAX_BLOCKS_PER_TX_HASHES_REQUEST: usize = 8;
/// Most hashes in a block locator: 10 dense entries plus a doubling walk (design §3.2) stay far
/// below this for any reachable height.
pub const MAX_LOCATOR_HASHES: usize = 128;
/// Most headers in one `Headers` reply on the wire (Bitcoin's 2,000 carry no AuxPoW). A network's
/// `max_headers_per_reply` is at most this.
pub const MAX_HEADERS_PER_MESSAGE: usize = 500;
/// Most addresses in one `Addr` (Bitcoin's 1,000).
pub const MAX_ADDRESSES_PER_MESSAGE: usize = 1_000;
/// Longest encoded message, in bytes. Every message's worst case fits (checked below).
pub const MAX_MESSAGE_BYTES: usize = 40 << 20;

/// The class of a message (design §1.4). Both classes go on the peer's one connection, in the
/// order queued. A bulk message is a reply that carries transactions, transaction lists or
/// proofs: a node handles one before it reads on. A control message may be a request: a node
/// handles one only while what it has queued to the peer is under a limit, so that the replies
/// a peer asked for do not pile up ahead of a block announcement to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Control,
    Bulk,
}

/// The first message on a connection, from each side (design §2.0, §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handshake {
    /// The protocol version the sender speaks, which tells the upgrades it knows (design item 38).
    pub version: ProtocolVersion,
    pub chain_id: ChainId,
    /// Whether the sender wants transaction announcements: it keeps a transaction pool (a pool
    /// peer). Not a permission: any peer may send transactions.
    pub relay_txs: bool,
    /// The hash of the sender's best block.
    pub head: BlockHash,
    /// Total work of the sender's chain up to `head`, unverified until its headers are checked.
    pub work: Work,
    /// A random number of this connection, by which the sender knows a connection to itself.
    pub nonce: ConnectionNonce,
    /// The receiver's address as the sender sees it: the other end of this connection. A node
    /// learns from it the address others have for it (design §1.5), and trusts it no further
    /// than the peer that sent it.
    pub observed_address: PeerAddress,
}

impl Encode for Handshake {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self {
            version,
            chain_id,
            relay_txs,
            head,
            work,
            nonce,
            observed_address,
        } = self;
        version.encode_to(out);
        chain_id.encode_to(out);
        out.push(u8::from(*relay_txs));
        head.encode_to(out);
        work.encode_to(out);
        nonce.encode_to(out);
        observed_address.encode_to(out);
    }
}

impl Decode for Handshake {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: ProtocolVersion::decode_from(reader)?,
            chain_id: ChainId::decode_from(reader)?,
            relay_txs: decode_flag(reader, "Handshake.relay_txs")?,
            head: BlockHash::decode_from(reader)?,
            work: Work::decode_from(reader)?,
            nonce: ConnectionNonce::decode_from(reader)?,
            observed_address: PeerAddress::decode_from(reader)?,
        })
    }
}

/// Reads a flag named `type_name`: one byte, 0 or 1.
fn decode_flag(reader: &mut Reader<'_>, type_name: &'static str) -> Result<bool, DecodeError> {
    match reader.read_u8()? {
        0 => Ok(false),
        1 => Ok(true),
        tag => Err(DecodeError::UnknownTag { type_name, tag }),
    }
}

/// The reply to `GetTxs` or `GetListedTxs`: the requested transactions the sender holds
/// verified, and the hashes of those it does not hold (for `GetListedTxs`, of the entries whose copy
/// it does not hold).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TxsReply {
    pub txs: Vec<Transaction>,
    pub not_found: Vec<TxHash>,
}

impl Encode for TxsReply {
    fn encode_to(&self, out: &mut Vec<u8>) {
        encode_list(&self.txs, out);
        encode_list(&self.not_found, out);
    }
}

impl Decode for TxsReply {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            txs: decode_list(reader, "TxsReply.txs", MAX_TX_HASHES_PER_REQUEST)?,
            not_found: decode_list(reader, "TxsReply.not_found", MAX_TX_HASHES_PER_REQUEST)?,
        })
    }
}

/// The reply to `GetBodies`: the bodies of the requested transactions the sender holds, without
/// their authorizations, and the hashes it does not hold (design §8.7). A body is checked by its
/// hash, which must be one of the hashes `GetBodies` asked for.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BodiesReply {
    pub bodies: Vec<TxBody>,
    pub not_found: Vec<TxHash>,
}

impl Encode for BodiesReply {
    fn encode_to(&self, out: &mut Vec<u8>) {
        encode_list(&self.bodies, out);
        encode_list(&self.not_found, out);
    }
}

impl Decode for BodiesReply {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            bodies: decode_list(reader, "BodiesReply.bodies", MAX_TX_HASHES_PER_REQUEST)?,
            not_found: decode_list(reader, "BodiesReply.not_found", MAX_TX_HASHES_PER_REQUEST)?,
        })
    }
}

/// The reply to `GetBlockTxHashes`: the ordered transaction list of each requested block the
/// sender holds, each transaction's hash with the public keys that signed the block's copy,
/// and the hashes of the blocks it does not hold. The receiver checks each list against the
/// header's commitment.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BlockTxHashesReply {
    pub blocks: Vec<BlockTxHashes>,
    pub not_found: Vec<BlockHash>,
}

impl Encode for BlockTxHashesReply {
    fn encode_to(&self, out: &mut Vec<u8>) {
        encode_list(&self.blocks, out);
        encode_list(&self.not_found, out);
    }
}

impl Decode for BlockTxHashesReply {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            blocks: decode_list(
                reader,
                "BlockTxHashesReply.blocks",
                MAX_BLOCKS_PER_TX_HASHES_REQUEST,
            )?,
            not_found: decode_list(
                reader,
                "BlockTxHashesReply.not_found",
                MAX_BLOCKS_PER_TX_HASHES_REQUEST,
            )?,
        })
    }
}

/// One block's transaction list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockTxHashes {
    pub block_hash: BlockHash,
    pub tx_list: Vec<TxListEntry>,
}

impl Encode for BlockTxHashes {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.block_hash.encode_to(out);
        encode_list(&self.tx_list, out);
    }
}

impl Decode for BlockTxHashes {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            block_hash: BlockHash::decode_from(reader)?,
            tx_list: decode_list(reader, "BlockTxHashes.tx_list", MAX_TXS_PER_BLOCK_WIRE)?,
        })
    }
}

/// A request for the headers after the sender's chain (design §3.1–3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetHeaders {
    /// Hashes the sender has, head first (design §3.2); the receiver's first match is the fork
    /// point.
    pub locator: Vec<BlockHash>,
    /// The last header wanted, inclusive; `None` means up to the reply cap.
    pub stop_hash: Option<BlockHash>,
}

impl Encode for GetHeaders {
    fn encode_to(&self, out: &mut Vec<u8>) {
        encode_list(&self.locator, out);
        encode_option(self.stop_hash.as_ref(), out);
    }
}

impl Decode for GetHeaders {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let locator = decode_list(reader, "GetHeaders.locator", MAX_LOCATOR_HASHES)?;
        let stop_hash = decode_option(reader, "GetHeaders.stop_hash")?;
        Ok(Self { locator, stop_hash })
    }
}

/// A peer-protocol message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Handshake(Handshake),
    /// The sender holds these transactions, verified. At most [`MAX_TX_HASHES_PER_ANNOUNCE`].
    TxAnnounce(Vec<TxHash>),
    /// At most [`MAX_TX_HASHES_PER_REQUEST`] hashes.
    GetTxs(Vec<TxHash>),
    Txs(TxsReply),
    BlockAnnounce(RelayedBlock),
    GetHeaders(GetHeaders),
    /// At most [`MAX_HEADERS_PER_MESSAGE`] headers, each with its AuxPoW, without their
    /// transaction lists.
    Headers(Vec<HeaderWithAuxPow>),
    /// At most [`MAX_BLOCKS_PER_TX_HASHES_REQUEST`] block hashes.
    GetBlockTxHashes(Vec<BlockHash>),
    BlockTxHashes(BlockTxHashesReply),
    /// The bodies of these transactions, without their authorizations (design §8.7). At most
    /// [`MAX_TX_HASHES_PER_REQUEST`] hashes.
    GetBodies(Vec<TxHash>),
    Bodies(BodiesReply),
    /// The ranges of the replier's proven chain that start after this block, up to the
    /// end of its chain proof, with that proof (design §8.5).
    GetProvenRanges(BlockHash),
    ProvenRanges(ProvenRangesReply),
    /// The copies of these transactions signed by the keys each entry names, as a block lists
    /// them (design §2.3): a peer answers with each such copy it holds, in a `Txs` reply, or
    /// with its hash in `not_found`, and with no copy of other keys. At most
    /// [`MAX_TX_HASHES_PER_REQUEST`] entries.
    GetListedTxs(Vec<TxListEntry>),
    /// The digest of each range of the replier's proven chain that starts after this block, up
    /// to the end of its chain proof, with that proof (design §8.5): for a
    /// node whose `ProvenRanges` reply came without a proof.
    GetRangeDigests(BlockHash),
    RangeDigests(RangeDigestsReply),
    /// Asks whether the peer is still there (design §1.4): it answers with a `Pong` of the same
    /// number.
    Ping(PingNonce),
    /// The answer to a `Ping`, with its number.
    Pong(PingNonce),
    /// Asks for addresses of other nodes (design §1.5): a peer may answer with an `Addr`.
    GetAddr,
    /// Addresses of nodes, each with the time it was last seen, in answer to a `GetAddr` or
    /// unasked. At most [`MAX_ADDRESSES_PER_MESSAGE`].
    Addr(Vec<SeenAddress>),
    /// A header with its AuxPoW, pushed without its block's transaction list (design §2.5
    /// step 6): the sender does not fetch that block's transactions, since its chain has less
    /// work than the sender's or the sender lacks the blocks under it. Boxed: an AuxPoW is
    /// larger than any other variant.
    HeaderAnnounce(Box<HeaderWithAuxPow>),
}

impl Message {
    const HANDSHAKE_TAG: u8 = 0;
    const TX_ANNOUNCE_TAG: u8 = 1;
    const GET_TXS_TAG: u8 = 2;
    const TXS_TAG: u8 = 3;
    const BLOCK_ANNOUNCE_TAG: u8 = 4;
    const GET_HEADERS_TAG: u8 = 5;
    const HEADERS_TAG: u8 = 6;
    const GET_BLOCK_TX_HASHES_TAG: u8 = 7;
    const BLOCK_TX_HASHES_TAG: u8 = 8;
    const GET_BODIES_TAG: u8 = 9;
    const BODIES_TAG: u8 = 10;
    const GET_PROVEN_RANGES_TAG: u8 = 11;
    const PROVEN_RANGES_TAG: u8 = 12;
    const GET_LISTED_TXS_TAG: u8 = 13;
    const GET_RANGE_DIGESTS_TAG: u8 = 14;
    const RANGE_DIGESTS_TAG: u8 = 15;
    const PING_TAG: u8 = 16;
    const PONG_TAG: u8 = 17;
    const GET_ADDR_TAG: u8 = 18;
    const ADDR_TAG: u8 = 19;
    const HEADER_ANNOUNCE_TAG: u8 = 20;

    /// The connection this message travels on.
    pub const fn channel(&self) -> Channel {
        match self {
            Self::Txs(_)
            | Self::BlockTxHashes(_)
            | Self::Bodies(_)
            | Self::ProvenRanges(_)
            | Self::RangeDigests(_) => Channel::Bulk,
            _ => Channel::Control,
        }
    }

    /// The names of the kinds of message, at each kind's [`Self::kind`].
    pub const KIND_NAMES: [&'static str; 21] = [
        "Handshake",
        "TxAnnounce",
        "GetTxs",
        "Txs",
        "BlockAnnounce",
        "GetHeaders",
        "Headers",
        "GetBlockTxHashes",
        "BlockTxHashes",
        "GetBodies",
        "Bodies",
        "GetProvenRanges",
        "ProvenRanges",
        "GetListedTxs",
        "GetRangeDigests",
        "RangeDigests",
        "Ping",
        "Pong",
        "GetAddr",
        "Addr",
        "HeaderAnnounce",
    ];

    /// The message's kind as an index into [`Self::KIND_NAMES`]: its tag on the wire.
    pub const fn kind(&self) -> usize {
        (match self {
            Self::Handshake(_) => Self::HANDSHAKE_TAG,
            Self::TxAnnounce(_) => Self::TX_ANNOUNCE_TAG,
            Self::GetTxs(_) => Self::GET_TXS_TAG,
            Self::Txs(_) => Self::TXS_TAG,
            Self::BlockAnnounce(_) => Self::BLOCK_ANNOUNCE_TAG,
            Self::GetHeaders(_) => Self::GET_HEADERS_TAG,
            Self::Headers(_) => Self::HEADERS_TAG,
            Self::GetBlockTxHashes(_) => Self::GET_BLOCK_TX_HASHES_TAG,
            Self::BlockTxHashes(_) => Self::BLOCK_TX_HASHES_TAG,
            Self::GetBodies(_) => Self::GET_BODIES_TAG,
            Self::Bodies(_) => Self::BODIES_TAG,
            Self::GetProvenRanges(_) => Self::GET_PROVEN_RANGES_TAG,
            Self::ProvenRanges(_) => Self::PROVEN_RANGES_TAG,
            Self::GetListedTxs(_) => Self::GET_LISTED_TXS_TAG,
            Self::GetRangeDigests(_) => Self::GET_RANGE_DIGESTS_TAG,
            Self::RangeDigests(_) => Self::RANGE_DIGESTS_TAG,
            Self::Ping(_) => Self::PING_TAG,
            Self::Pong(_) => Self::PONG_TAG,
            Self::GetAddr => Self::GET_ADDR_TAG,
            Self::Addr(_) => Self::ADDR_TAG,
            Self::HeaderAnnounce(_) => Self::HEADER_ANNOUNCE_TAG,
        }) as usize
    }

    /// The message's name, for logs and metrics.
    pub const fn name(&self) -> &'static str {
        Self::KIND_NAMES[self.kind()]
    }
}

impl Encode for Message {
    fn encode_to(&self, out: &mut Vec<u8>) {
        match self {
            Self::Handshake(handshake) => {
                out.push(Self::HANDSHAKE_TAG);
                handshake.encode_to(out);
            }
            Self::TxAnnounce(tx_hashes) => {
                out.push(Self::TX_ANNOUNCE_TAG);
                encode_list(tx_hashes, out);
            }
            Self::GetTxs(tx_hashes) => {
                out.push(Self::GET_TXS_TAG);
                encode_list(tx_hashes, out);
            }
            Self::Txs(reply) => {
                out.push(Self::TXS_TAG);
                reply.encode_to(out);
            }
            Self::BlockAnnounce(block) => {
                out.push(Self::BLOCK_ANNOUNCE_TAG);
                block.encode_to(out);
            }
            Self::GetHeaders(request) => {
                out.push(Self::GET_HEADERS_TAG);
                request.encode_to(out);
            }
            Self::Headers(headers) => {
                out.push(Self::HEADERS_TAG);
                encode_list(headers, out);
            }
            Self::GetBlockTxHashes(block_hashes) => {
                out.push(Self::GET_BLOCK_TX_HASHES_TAG);
                encode_list(block_hashes, out);
            }
            Self::BlockTxHashes(reply) => {
                out.push(Self::BLOCK_TX_HASHES_TAG);
                reply.encode_to(out);
            }
            Self::GetBodies(tx_hashes) => {
                out.push(Self::GET_BODIES_TAG);
                encode_list(tx_hashes, out);
            }
            Self::Bodies(reply) => {
                out.push(Self::BODIES_TAG);
                reply.encode_to(out);
            }
            Self::GetProvenRanges(after) => {
                out.push(Self::GET_PROVEN_RANGES_TAG);
                after.encode_to(out);
            }
            Self::ProvenRanges(reply) => {
                out.push(Self::PROVEN_RANGES_TAG);
                reply.encode_to(out);
            }
            Self::GetListedTxs(entries) => {
                out.push(Self::GET_LISTED_TXS_TAG);
                encode_list(entries, out);
            }
            Self::GetRangeDigests(after) => {
                out.push(Self::GET_RANGE_DIGESTS_TAG);
                after.encode_to(out);
            }
            Self::RangeDigests(reply) => {
                out.push(Self::RANGE_DIGESTS_TAG);
                reply.encode_to(out);
            }
            Self::Ping(nonce) => {
                out.push(Self::PING_TAG);
                nonce.encode_to(out);
            }
            Self::Pong(nonce) => {
                out.push(Self::PONG_TAG);
                nonce.encode_to(out);
            }
            Self::GetAddr => out.push(Self::GET_ADDR_TAG),
            Self::Addr(addresses) => {
                out.push(Self::ADDR_TAG);
                encode_list(addresses, out);
            }
            Self::HeaderAnnounce(header) => {
                out.push(Self::HEADER_ANNOUNCE_TAG);
                header.encode_to(out);
            }
        }
    }
}

impl Decode for Message {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(match reader.read_u8()? {
            Self::HANDSHAKE_TAG => Self::Handshake(Handshake::decode_from(reader)?),
            Self::TX_ANNOUNCE_TAG => Self::TxAnnounce(decode_list(
                reader,
                "TxAnnounce",
                MAX_TX_HASHES_PER_ANNOUNCE,
            )?),
            Self::GET_TXS_TAG => {
                Self::GetTxs(decode_list(reader, "GetTxs", MAX_TX_HASHES_PER_REQUEST)?)
            }
            Self::TXS_TAG => Self::Txs(TxsReply::decode_from(reader)?),
            Self::BLOCK_ANNOUNCE_TAG => Self::BlockAnnounce(RelayedBlock::decode_from(reader)?),
            Self::GET_HEADERS_TAG => Self::GetHeaders(GetHeaders::decode_from(reader)?),
            Self::HEADERS_TAG => {
                Self::Headers(decode_list(reader, "Headers", MAX_HEADERS_PER_MESSAGE)?)
            }
            Self::GET_BLOCK_TX_HASHES_TAG => Self::GetBlockTxHashes(decode_list(
                reader,
                "GetBlockTxHashes",
                MAX_BLOCKS_PER_TX_HASHES_REQUEST,
            )?),
            Self::BLOCK_TX_HASHES_TAG => {
                Self::BlockTxHashes(BlockTxHashesReply::decode_from(reader)?)
            }
            Self::GET_BODIES_TAG => {
                Self::GetBodies(decode_list(reader, "GetBodies", MAX_TX_HASHES_PER_REQUEST)?)
            }
            Self::BODIES_TAG => Self::Bodies(BodiesReply::decode_from(reader)?),
            Self::GET_PROVEN_RANGES_TAG => Self::GetProvenRanges(BlockHash::decode_from(reader)?),
            Self::PROVEN_RANGES_TAG => Self::ProvenRanges(ProvenRangesReply::decode_from(reader)?),
            Self::GET_LISTED_TXS_TAG => Self::GetListedTxs(decode_list(
                reader,
                "GetListedTxs",
                MAX_TX_HASHES_PER_REQUEST,
            )?),
            Self::GET_RANGE_DIGESTS_TAG => Self::GetRangeDigests(BlockHash::decode_from(reader)?),
            Self::RANGE_DIGESTS_TAG => Self::RangeDigests(RangeDigestsReply::decode_from(reader)?),
            Self::PING_TAG => Self::Ping(PingNonce::decode_from(reader)?),
            Self::PONG_TAG => Self::Pong(PingNonce::decode_from(reader)?),
            Self::GET_ADDR_TAG => Self::GetAddr,
            Self::ADDR_TAG => Self::Addr(decode_list(reader, "Addr", MAX_ADDRESSES_PER_MESSAGE)?),
            Self::HEADER_ANNOUNCE_TAG => {
                Self::HeaderAnnounce(Box::new(HeaderWithAuxPow::decode_from(reader)?))
            }
            tag => {
                return Err(DecodeError::UnknownTag {
                    type_name: "Message",
                    tag,
                });
            }
        })
    }
}

/// Longest encoded `Txs` reply, in bytes.
pub const MAX_TXS_REPLY_BYTES: usize = 1
    + 4
    + MAX_TX_HASHES_PER_REQUEST * Transaction::MAX_ENCODED_BYTES
    + 4
    + MAX_TX_HASHES_PER_REQUEST * 32;
/// Longest encoded `Headers` reply, in bytes: every AuxPoW at its largest, about 9.3 MB. An AuxPoW a
/// simulated miner makes is under 250 bytes.
pub const MAX_HEADERS_REPLY_BYTES: usize =
    1 + 4 + MAX_HEADERS_PER_MESSAGE * HeaderWithAuxPow::MAX_ENCODED_BYTES;
/// Longest encoded `BlockTxHashes` reply, in bytes.
pub const MAX_BLOCK_TX_HASHES_REPLY_BYTES: usize = 1
    + 4
    + MAX_BLOCKS_PER_TX_HASHES_REQUEST
        * (32 + 4 + MAX_TXS_PER_BLOCK_WIRE * TxListEntry::MAX_ENCODED_BYTES)
    + 4
    + MAX_BLOCKS_PER_TX_HASHES_REQUEST * 32;
/// Longest encoded `BlockAnnounce`, in bytes.
pub const MAX_BLOCK_ANNOUNCE_BYTES: usize = 1
    + BlockHeader::ENCODED_BYTES
    + AuxPow::MAX_ENCODED_BYTES
    + 4
    + MAX_TXS_PER_BLOCK_WIRE * TxListEntry::MAX_ENCODED_BYTES;

/// Longest encoded `Bodies` reply, in bytes.
pub const MAX_BODIES_REPLY_BYTES: usize =
    1 + 4 + MAX_TX_HASHES_PER_REQUEST * MAX_TX_BODY_BYTES + 4 + MAX_TX_HASHES_PER_REQUEST * 32;

/// Longest encoded `ProvenRanges` reply, in bytes: every range's hash, the byte that says a
/// proof follows, and a proof at the most bytes.
pub const MAX_PROVEN_RANGES_REPLY_BYTES: usize =
    1 + 4 + MAX_PROVEN_RANGES_PER_REPLY * 32 + 1 + 1 + 4 + MAX_AUTHORIZATION_PROOF_BYTES;

/// Longest encoded `RangeDigests` reply, in bytes: every digest, and a proof at the most
/// bytes; about 34 MB.
pub const MAX_RANGE_DIGESTS_REPLY_BYTES: usize =
    1 + 4 + MAX_RANGE_DIGESTS_PER_REPLY * 32 + 1 + 4 + MAX_AUTHORIZATION_PROOF_BYTES;

// Every message's worst case fits one frame.
const _: () = assert!(MAX_TXS_REPLY_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_HEADERS_REPLY_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_BLOCK_TX_HASHES_REPLY_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_BLOCK_ANNOUNCE_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_BODIES_REPLY_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_PROVEN_RANGES_REPLY_BYTES <= MAX_MESSAGE_BYTES);
const _: () = assert!(MAX_RANGE_DIGESTS_REPLY_BYTES <= MAX_MESSAGE_BYTES);

#[cfg(test)]
#[path = "message_test.rs"]
mod message_test;
