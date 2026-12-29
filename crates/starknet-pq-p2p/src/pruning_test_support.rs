//! A chain written straight into a [`MemoryStorage`], as a node writes one, for the tests of
//! the pruning pass and of the node's pruners. The pass reads no header field and no body, so
//! the transactions are made-up hashes, each held as a body with the mark of a proof.

use starknet_pq_authorization_proof::ProofOutput;
use starknet_pq_pow::work::Work;

use crate::block::BlockHeader;
use crate::block::test_support::header;
use crate::hash::{BlockHash, Digest, TxHash};
use crate::proven_range::ProvenRange;
use crate::retention::{BlocksKept, Retention};
use crate::storage::{
    Arrival, BlockStatus, BlockTx, BlockUndo, ChainHead, MemoryStorage, Storage, StoredHeader,
    WriteOp,
};
use crate::transaction::test_support::body;
use crate::tx_list_entry::test_support::entry_of_hash;
use crate::units::Height;

/// The salt of the headers of side blocks, which no block of a current chain uses.
const SIDE_BLOCK_SALT: u64 = 1 << 32;

/// A retention that keeps every body and the undo records of `num_undo_blocks` blocks: an
/// archive's, with fewer undo records than the preset keeps.
pub(crate) fn keeping_every_body(num_undo_blocks: u64) -> Retention {
    let undo = BlocksKept::Newest(num_undo_blocks);
    Retention::new(undo, undo, BlocksKept::All, num_undo_blocks).unwrap()
}

/// The hash of the transaction at `position` of the current chain's block at `height`.
pub(crate) fn tx_hash_at(height: u64, position: usize) -> TxHash {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&height.to_be_bytes());
    bytes[8..16].copy_from_slice(&u64::try_from(position).unwrap().to_be_bytes());
    TxHash(Digest(bytes))
}

/// The write of the range of the proven chain over the blocks of `storage`'s current chain above
/// `after`, through `last`, with a made-up digest.
pub(crate) fn put_proven_range(storage: &impl Storage, after: Height, last: Height) -> WriteOp {
    let block_hash_at = |height| storage.main_chain_at(Height(height)).unwrap();
    let num_txs = (after.0 + 1..=last.0)
        .map(|height| storage.block_txs(block_hash_at(height)).unwrap().len())
        .sum::<usize>();
    let num_txs = u64::try_from(num_txs).unwrap();
    WriteOp::PutProvenRange {
        range: ProvenRange {
            after: block_hash_at(after.0),
            last: block_hash_at(last.0),
            last_height: last,
            num_txs,
            num_entries: num_txs,
            digest: ProofOutput([0; 32]),
        },
    }
}

/// A storage that holds a current chain, and what the tests ask of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoredChain {
    pub(crate) storage: MemoryStorage,
    /// The blocks of the current chain by height, genesis first.
    pub(crate) blocks: Vec<BlockHash>,
    /// The transactions of each of those blocks, in block order.
    pub(crate) txs: Vec<Vec<TxHash>>,
}

impl StoredChain {
    /// The chain of [`Self::unproven`], with a range of the proven chain for each block.
    pub(crate) fn new(num_txs: &[usize]) -> Self {
        let mut chain = Self::unproven(num_txs);
        chain.prove(1..=chain.head_height().0);
        chain
    }

    /// Genesis, and above it one block for each entry of `num_txs`, with that many
    /// transactions ([`tx_hash_at`]), their rows, and an undo record.
    pub(crate) fn unproven(num_txs: &[usize]) -> Self {
        let genesis = BlockHeader {
            height: Height::GENESIS,
            ..header(BlockHash::default(), 0)
        };
        let mut chain = Self {
            storage: MemoryStorage::new(),
            blocks: Vec::new(),
            txs: Vec::new(),
        };
        chain.connect(genesis, &[]);
        for (height, num_block_txs) in (1u64..).zip(num_txs) {
            let tx_hashes: Vec<TxHash> = (0..*num_block_txs)
                .map(|position| tx_hash_at(height, position))
                .collect();
            let parent_hash = chain.blocks[chain.blocks.len() - 1];
            chain.connect(
                BlockHeader {
                    height: Height(height),
                    ..header(parent_hash, height)
                },
                &tx_hashes,
            );
        }
        chain
    }

    /// Stores the ranges of the proven chain that end at the heights `range_ends`, the first of
    /// which starts after genesis.
    pub(crate) fn prove(&mut self, range_ends: impl IntoIterator<Item = u64>) {
        let mut after = Height::GENESIS;
        for range_end in range_ends {
            let last = Height(range_end);
            let range = put_proven_range(&self.storage, after, last);
            self.storage.write(vec![range]);
            after = last;
        }
    }

    /// Stores `header` with `tx_hashes` and their rows, and makes it the head. Every block but
    /// genesis gets an undo record.
    fn connect(&mut self, header: BlockHeader, tx_hashes: &[TxHash]) {
        let block_hash = header.hash();
        let genesis_hash = self.blocks.first().copied().unwrap_or(block_hash);
        let total_work = Work::from(u128::from(header.height.0) + 1);
        let transactions = tx_hashes
            .iter()
            .map(|tx_hash| BlockTx::Proven {
                entry: entry_of_hash(*tx_hash),
                body: body(1, 0, 5, 2, 10),
                after: genesis_hash,
            })
            .collect();
        let mut ops = vec![
            put_block(header, total_work, transactions),
            WriteOp::ConnectHead {
                head: ChainHead {
                    hash: block_hash,
                    height: header.height,
                    total_work,
                },
            },
        ];
        if header.height != Height::GENESIS {
            ops.push(WriteOp::PutBlockUndo {
                block_hash,
                undo: BlockUndo::default(),
            });
        }
        self.storage.write(ops);
        self.blocks.push(block_hash);
        self.txs.push(tx_hashes.to_vec());
    }

    /// Stores a block off the current chain, a child of genesis, that lists `tx_hashes` with
    /// the keys the current chain lists them with, whose rows the storage holds already.
    /// `salt` tells such blocks apart.
    pub(crate) fn put_side_block(&mut self, tx_hashes: &[TxHash], salt: u64) -> BlockHash {
        self.put_side_block_at(Height(1), tx_hashes, salt)
    }

    /// Stores the block of [`Self::put_side_block`] at `height`, a child of the current chain's
    /// block below it.
    pub(crate) fn put_side_block_at(
        &mut self,
        height: Height,
        tx_hashes: &[TxHash],
        salt: u64,
    ) -> BlockHash {
        let transactions = tx_hashes
            .iter()
            .map(|tx_hash| BlockTx::Stored(entry_of_hash(*tx_hash)))
            .collect();
        self.put_side_block_of(height, transactions, salt)
    }

    /// Stores a block off the current chain at `height`, a child of the current chain's block
    /// below it, of `transactions`. `salt` tells such blocks apart.
    pub(crate) fn put_side_block_of(
        &mut self,
        height: Height,
        transactions: Vec<BlockTx>,
        salt: u64,
    ) -> BlockHash {
        let parent_hash = self.storage.main_chain_at(Height(height.0 - 1)).unwrap();
        let side = BlockHeader {
            height,
            ..header(parent_hash, SIDE_BLOCK_SALT + salt)
        };
        self.storage
            .write(vec![put_block(side, Work::from(2), transactions)]);
        side.hash()
    }

    pub(crate) fn head_height(&self) -> Height {
        self.storage.head().unwrap().height
    }

    /// The heights above genesis whose block of the current chain holds its undo record.
    pub(crate) fn heights_with_undo(&self) -> Vec<u64> {
        self.heights_where(|block_hash| self.storage.block_undo(block_hash).is_some())
    }

    /// The heights above genesis whose block of the current chain holds its transaction list.
    pub(crate) fn heights_with_list(&self) -> Vec<u64> {
        self.heights_where(|block_hash| self.storage.block_txs(block_hash).is_some())
    }

    fn heights_where(&self, holds: impl Fn(BlockHash) -> bool) -> Vec<u64> {
        (1u64..)
            .zip(&self.blocks[1..])
            .filter(|(_, block_hash)| holds(**block_hash))
            .map(|(height, _)| height)
            .collect()
    }

    /// The transactions of the current chain's blocks that have a row, in chain order.
    pub(crate) fn txs_with_row(&self) -> Vec<TxHash> {
        self.chain_txs()
            .filter(|tx_hash| self.storage.has_tx(*tx_hash))
            .collect()
    }

    /// The transactions of the current chain's blocks that the index of the blocks that
    /// include a transaction still places in their block, at their position, in chain order.
    pub(crate) fn txs_indexed_in_their_block(&self) -> Vec<TxHash> {
        self.blocks
            .iter()
            .zip(&self.txs)
            .flat_map(|(block_hash, tx_hashes)| {
                (0u32..)
                    .zip(tx_hashes)
                    .filter(|(position, tx_hash)| {
                        self.storage
                            .blocks_including(**tx_hash)
                            .contains(&(*block_hash, *position))
                    })
                    .map(|(_, tx_hash)| *tx_hash)
            })
            .collect()
    }

    /// The transactions of the blocks of the current chain at `heights`, in chain order.
    pub(crate) fn txs_at(&self, heights: impl IntoIterator<Item = u64>) -> Vec<TxHash> {
        heights
            .into_iter()
            .flat_map(|height| self.txs[usize::try_from(height).unwrap()].iter().copied())
            .collect()
    }

    fn chain_txs(&self) -> impl Iterator<Item = TxHash> + '_ {
        self.txs.iter().flatten().copied()
    }
}

/// The write that stores `header` as a block of `transactions` with `total_work` behind it.
fn put_block(header: BlockHeader, total_work: Work, transactions: Vec<BlockTx>) -> WriteOp {
    WriteOp::PutBlock {
        block_hash: header.hash(),
        stored: StoredHeader {
            header,
            height: header.height,
            total_work,
            status: BlockStatus::Stored,
            arrival: Arrival::GENESIS,
            validated_secs: Some(0),
        },
        aux_pow: None,
        transactions,
    }
}
