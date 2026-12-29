//! The stored blocks and headers and the current chain (design §4.0: tables `headers`,
//! `main_chain`, `chain_meta`, mirrored in memory), the block locator (§3.2), serving
//! `GetHeaders` (§3.3) and fork choice by most work among the chains of stored blocks with no
//! invalid block (§4.5 step 10, §4.6).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Bound::{Excluded, Unbounded};

use crate::block::BlockHeader;
use crate::hash::{BlockHash, DIGEST_BYTES};
use crate::storage::{
    Arrival, ArrivalSource, BlockStatus, ChainHead, PruneFloors, Storage, StoredHeader,
};
use crate::units::Height;
use crate::upgrades::{UpgradeId, Upgrades};

/// Dense entries at the start of a locator before the step starts doubling (design §3.2).
pub const LOCATOR_DENSE_ENTRIES: usize = 10;

/// How the current chain changes when the node moves to another block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reorg {
    /// Blocks leaving the chain, newest first; empty when the new block extends the head.
    pub disconnect: Vec<BlockHash>,
    /// Blocks joining the chain, oldest first; empty when the target is an ancestor of the head.
    pub connect: Vec<BlockHash>,
}

/// Why a node cannot start from the chain it has stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainRecoveryError {
    MissingHead,
    MissingHeight(Height),
    InvalidHeader(Height),
    HeadMismatch(Height),
    /// The stored chain belongs to a different network.
    OtherGenesis {
        stored: BlockHash,
        expected: BlockHash,
    },
    /// The stored block at `height` follows another upgrade than this release has there, and
    /// none below it does. The node, or the release it runs, missed an upgrade.
    OtherUpgrade {
        height: Height,
        stored_id: UpgradeId,
        expected_id: UpgradeId,
    },
    /// The stored chain does not pass through the block the stored finality windows decided
    /// last (design §4.10): the node ran without `finality` since and left it.
    LeftDecidedBlock(BlockHash),
}

impl fmt::Display for ChainRecoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !matches!(
            self,
            Self::OtherGenesis { .. } | Self::OtherUpgrade { .. } | Self::LeftDecidedBlock(_)
        ) {
            formatter.write_str("inconsistent stored chain: ")?;
        }
        match self {
            Self::MissingHead => formatter.write_str("missing head"),
            Self::MissingHeight(height) => write!(formatter, "missing main_chain height {height}"),
            Self::InvalidHeader(height) => write!(
                formatter,
                "missing or inconsistent header at height {height}"
            ),
            Self::HeadMismatch(height) => write!(
                formatter,
                "main_chain does not match the stored head at height {height}"
            ),
            Self::OtherGenesis { stored, expected } => write!(
                formatter,
                "the stored chain has genesis {stored}, this network expects {expected}"
            ),
            Self::OtherUpgrade {
                height,
                stored_id,
                expected_id,
            } => write!(
                formatter,
                "the stored block at height {height} follows upgrade {stored_id}, and this release \
                 has {expected_id} there: read \"Upgrading a network\" in docs/DEVNET.md before \
                 deleting any data"
            ),
            Self::LeftDecidedBlock(decided) => write!(
                formatter,
                "the stored chain left block {decided:?}, which the finality windows decided: \
                 the node ran without finality since. Run it without finality, or on new data"
            ),
        }
    }
}

impl std::error::Error for ChainRecoveryError {}

/// Heights of the current chain covered by the explorer, including the head.
const FORK_WINDOW: u64 = 20;
/// Maximum number of side blocks returned in a single snapshot.
const MAX_FORK_BLOCKS: usize = 64;

/// Maximum number of consecutive heights in an explicit query.
const MAX_FORK_HEIGHTS: u64 = 256;

/// Inclusive bounds for a single read of the explorer index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForkRange {
    first: Height,
    last: Height,
}

impl ForkRange {
    /// Returns `None` for reversed bounds or more than 256 heights.
    pub fn new(first: Height, last: Height) -> Option<Self> {
        (first <= last && last - first < MAX_FORK_HEIGHTS).then_some(Self { first, last })
    }
}

/// A stored block and the parent link that identifies its branch.
#[derive(Debug, PartialEq, Eq)]
pub struct ForkBlock {
    pub height: Height,
    pub hash: BlockHash,
    pub parent_hash: BlockHash,
}

/// The current chain and its competitors at one head. Side blocks may still await state validation.
#[derive(Debug, PartialEq, Eq)]
pub struct Forks {
    pub head: ChainHead,
    pub current: Vec<ForkBlock>,
    pub blocks: Vec<ForkBlock>,
    /// Nearest heights with competing blocks strictly outside the requested interval.
    pub older_height: Option<Height>,
    pub newer_height: Option<Height>,
    pub truncated: bool,
}

/// Every stored block (stateless validation passed) and every header held without its block,
/// and which of the blocks form the current chain.
#[derive(Debug)]
pub struct ChainIndex {
    blocks: HashMap<BlockHash, StoredHeader>,
    /// Eligible side blocks in height order so explorer reads never scan history.
    side_blocks: BTreeSet<(Height, BlockHash)>,
    /// The blocks off the current chain, by height, whose list of transactions the pruning pass
    /// has not been over since the start: every one stored after its stateless validation, one
    /// marked invalid since included. One whose list an earlier run deleted is among them until
    /// the pass finds that out.
    unpruned_side_blocks: BTreeSet<(Height, BlockHash)>,
    /// `main_chain[height]`, genesis first.
    main_chain: Vec<BlockHash>,
    head: ChainHead,
    /// The headers held on each header that has one, in no order a rule depends on.
    children: HashMap<BlockHash, Vec<BlockHash>>,
    /// The height of the block of the current chain that every chain the node follows passes
    /// through: the last block its finality windows decided (design §4.10). Genesis while
    /// none is.
    decided_floor: Height,
    /// The height of the highest block of the current chain that the node can no longer
    /// revert, since it pruned what that reads (design §5.6). Genesis while there is none. It
    /// can be above `decided_floor`.
    pruned_floor: Height,
    /// The height of the block of the current chain that every header the node takes hangs
    /// from: the last block its finality windows left final (design §3.8). Genesis while
    /// none is. At or below `decided_floor`: a block is decided before it is final, and a
    /// locked one is decided and never final.
    header_floor: Height,
}

impl ChainIndex {
    /// A chain holding only `genesis`, whose total work is its own target's.
    pub fn new(genesis: BlockHeader) -> Self {
        let hash = genesis.hash();
        let total_work = genesis.difficulty_target.work();
        let stored = StoredHeader {
            header: genesis,
            height: Height::GENESIS,
            total_work,
            status: BlockStatus::Stored,
            arrival: Arrival::GENESIS,
            validated_secs: Some(Arrival::GENESIS.time_secs),
        };
        Self {
            blocks: HashMap::from([(hash, stored)]),
            children: HashMap::new(),
            decided_floor: Height::GENESIS,
            pruned_floor: Height::GENESIS,
            header_floor: Height::GENESIS,
            side_blocks: BTreeSet::new(),
            unpruned_side_blocks: BTreeSet::new(),
            main_chain: vec![hash],
            head: ChainHead {
                hash,
                height: Height::GENESIS,
                total_work,
            },
        }
    }

    /// Recovers the current chain (design §5.3 E9). Returns `None` only before the first block.
    ///
    /// # Errors
    ///
    /// The stored heights or headers have no recorded head, or do not form a chain matching it.
    pub fn from_storage(store: &impl Storage) -> Result<Option<Self>, ChainRecoveryError> {
        let headers = store.headers();
        let mut rows = store.main_chain();
        let Some(head) = store.head() else {
            if !headers.is_empty() || rows.next().is_some() {
                return Err(ChainRecoveryError::MissingHead);
            }
            return Ok(None);
        };
        let blocks: HashMap<BlockHash, StoredHeader> = headers.into_iter().collect();
        let mut main_chain = Vec::new();
        for height in (0..=head.height.0).map(Height) {
            let (_, hash) = rows
                .next()
                .filter(|(found, _)| *found == height)
                .ok_or(ChainRecoveryError::MissingHeight(height))?;
            let stored = blocks
                .get(&hash)
                .ok_or(ChainRecoveryError::InvalidHeader(height))?;
            if stored.height != height
                || stored.header.height != height
                || stored.status != BlockStatus::Stored
                || main_chain
                    .last()
                    .is_some_and(|parent| *parent != stored.header.parent_hash)
            {
                return Err(ChainRecoveryError::InvalidHeader(height));
            }
            if height == head.height
                && (hash != head.hash
                    || stored.total_work != head.total_work
                    || rows.next().is_some())
            {
                return Err(ChainRecoveryError::HeadMismatch(height));
            }
            main_chain.push(hash);
        }
        let pruned_floor = highest_block_past_revert(store.prune_floors());
        if pruned_floor > head.height {
            return Err(ChainRecoveryError::MissingHeight(pruned_floor));
        }
        let mut index = Self {
            blocks,
            main_chain,
            head,
            side_blocks: BTreeSet::new(),
            unpruned_side_blocks: BTreeSet::new(),
            children: HashMap::new(),
            decided_floor: Height::GENESIS,
            pruned_floor,
            header_floor: Height::GENESIS,
        };
        for (&hash, stored) in &index.blocks {
            if !index.is_on_main_chain(hash) {
                if stored.status == BlockStatus::Stored {
                    index.side_blocks.insert((stored.height, hash));
                }
                if stored.validated_secs.is_some() {
                    index.unpruned_side_blocks.insert((stored.height, hash));
                }
            }
            if stored.height != Height::GENESIS {
                index
                    .children
                    .entry(stored.header.parent_hash)
                    .or_default()
                    .push(hash);
            }
        }
        Ok(Some(index))
    }

    /// Checks that every stored block, on a side branch too, follows the upgrade that
    /// `upgrades` has at its height.
    ///
    /// # Errors
    ///
    /// [`ChainRecoveryError::OtherUpgrade`] for a lowest block that does not.
    pub(crate) fn check_upgrades(&self, upgrades: Upgrades) -> Result<(), ChainRecoveryError> {
        let lowest_other_block = self
            .blocks
            .values()
            .filter(|block| block.header.upgrade_id != upgrades.at(block.height).id)
            .min_by_key(|block| block.height);
        match lowest_other_block {
            Some(block) => Err(ChainRecoveryError::OtherUpgrade {
                height: block.height,
                stored_id: block.header.upgrade_id,
                expected_id: upgrades.at(block.height).id,
            }),
            None => Ok(()),
        }
    }

    pub fn genesis_hash(&self) -> BlockHash {
        self.main_chain[0]
    }

    pub const fn head(&self) -> ChainHead {
        self.head
    }

    /// The head's timestamp, in seconds since the Unix epoch: the time admission judges a
    /// transaction at.
    pub(crate) fn head_timestamp(&self) -> u64 {
        self.get(self.head().hash)
            .expect("head is stored")
            .header
            .timestamp
    }

    /// The timestamp of a block this node would build on the head at `now`, both in seconds
    /// since the Unix epoch: `now`, or one second after the head's where the head is stamped at
    /// `now` or ahead of it, since every header is stamped after its parent.
    pub(crate) fn next_block_timestamp(&self, now: u64) -> u64 {
        // One second after a head stamped `MAX_BLOCK_TIMESTAMP` is past what a block may be
        // stamped: execution refuses it, so nothing is built on that head.
        now.max(self.head_timestamp().checked_add(1).expect(
            "a stored header's timestamp is at most MAX_BLOCK_TIMESTAMP, which is below u64::MAX",
        ))
    }

    pub fn get(&self, block_hash: BlockHash) -> Option<&StoredHeader> {
        self.blocks.get(&block_hash)
    }

    pub fn contains(&self, block_hash: BlockHash) -> bool {
        self.blocks.contains_key(&block_hash)
    }

    pub fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        usize::try_from(height.0)
            .ok()
            .and_then(|index| self.main_chain.get(index).copied())
    }

    pub fn is_on_main_chain(&self, block_hash: BlockHash) -> bool {
        self.main_chain_height(block_hash).is_some()
    }

    /// The block's height only if this fork is current at that height.
    pub(crate) fn main_chain_height(&self, block_hash: BlockHash) -> Option<Height> {
        let height = self.blocks.get(&block_hash)?.height;
        (self.main_chain_at(height) == Some(block_hash)).then_some(height)
    }

    /// Records a stored block (design §5.3 E3) or a header held without its block. A block
    /// joins the chain only through [`Self::connect`].
    pub fn insert(&mut self, block_hash: BlockHash, stored: StoredHeader) {
        if self.blocks.insert(block_hash, stored).is_none() {
            self.children
                .entry(stored.header.parent_hash)
                .or_default()
                .push(block_hash);
        }
        if !self.is_on_main_chain(block_hash) {
            if stored.status == BlockStatus::Stored {
                self.side_blocks.insert((stored.height, block_hash));
            }
            if stored.validated_secs.is_some() {
                self.unpruned_side_blocks
                    .insert((stored.height, block_hash));
            }
        }
    }

    /// Makes every live header on top of `root` a synced one, on side branches too, and
    /// returns them. Their arrival times stay.
    pub(crate) fn make_synced_above(&mut self, root: BlockHash) -> Vec<BlockHash> {
        let mut made_synced = Vec::new();
        let mut to_visit = self.children(root).to_vec();
        while let Some(block_hash) = to_visit.pop() {
            to_visit.extend_from_slice(self.children(block_hash));
            let stored = self
                .blocks
                .get_mut(&block_hash)
                .expect("a child is a header held");
            if stored.arrival.source == ArrivalSource::Live {
                stored.arrival.source = ArrivalSource::Synced;
                made_synced.push(block_hash);
            }
        }
        made_synced
    }

    /// With no range, return the most recent 20 heights including taller competing
    /// branches. Explicit ranges restrict both chains, even above the current head.
    pub fn forks(&self, range: Option<ForkRange>) -> Forks {
        let (first, last) = match range {
            Some(range) => (range.first, range.last),
            None => (
                self.head
                    .height
                    .minus(FORK_WINDOW - 1)
                    .unwrap_or(Height::GENESIS),
                Height(u64::MAX),
            ),
        };
        let start = (first, BlockHash::default());
        let end = (last, BlockHash::from([u8::MAX; DIGEST_BYTES]));
        let mut entries = self.side_blocks.range(start..=end);
        let block = |hash| {
            let header = &self.blocks[&hash].header;
            ForkBlock {
                height: header.height,
                hash,
                parent_hash: header.parent_hash,
            }
        };
        let current = (first.0..=last.min(self.head.height).0)
            .map(|height| {
                block(
                    self.main_chain_at(Height(height))
                        .expect("each current height is indexed"),
                )
            })
            .collect();
        let blocks = entries
            .by_ref()
            .take(MAX_FORK_BLOCKS)
            .map(|&(_, hash)| block(hash))
            .collect();
        Forks {
            head: self.head,
            current,
            blocks,
            older_height: self
                .side_blocks
                .range(..start)
                .next_back()
                .map(|entry| entry.0),
            newer_height: self
                .side_blocks
                .range((Excluded(end), Unbounded))
                .next()
                .map(|entry| entry.0),
            truncated: entries.next().is_some(),
        }
    }

    /// Whether the block is marked as failing state validation (itself or an ancestor).
    pub fn is_invalid(&self, block_hash: BlockHash) -> bool {
        self.blocks
            .get(&block_hash)
            .is_some_and(|stored| stored.status == BlockStatus::StateInvalid)
    }

    /// Marks `block_hash` and every stored descendant as failing state validation (design
    /// §5.3 E8). Returns the blocks newly marked, `block_hash` first.
    ///
    /// # Panics
    ///
    /// If the block is on the current chain: its state was validated.
    pub fn mark_invalid(&mut self, block_hash: BlockHash) -> Vec<BlockHash> {
        assert!(
            !self.is_on_main_chain(block_hash),
            "mark_invalid: the block is on the current chain"
        );
        let mut marked = Vec::new();
        if let Some(stored) = self.blocks.get_mut(&block_hash)
            && stored.status != BlockStatus::StateInvalid
        {
            stored.status = BlockStatus::StateInvalid;
            marked.push(block_hash);
        }
        // Descendants: the headers held on top of a marked block. One already invalid has
        // none that is not: a header stored under an invalid parent is stored invalid.
        let mut next = 0;
        while let Some(&parent) = marked.get(next) {
            next += 1;
            for child in self.children(parent).to_vec() {
                let stored = self
                    .blocks
                    .get_mut(&child)
                    .expect("a child is a header held");
                if stored.status != BlockStatus::StateInvalid {
                    stored.status = BlockStatus::StateInvalid;
                    marked.push(child);
                }
            }
        }
        for &hash in &marked {
            self.side_blocks.remove(&(self.blocks[&hash].height, hash));
        }
        marked
    }

    /// The blocks off the current chain whose list of transactions the pruning pass has yet to
    /// look at, the lowest first.
    pub(crate) fn unpruned_side_blocks(&self) -> impl Iterator<Item = (Height, BlockHash)> + '_ {
        self.unpruned_side_blocks.iter().copied()
    }

    /// Takes note that the pruning pass was over the first `num_blocks` of
    /// [`Self::unpruned_side_blocks`].
    pub(crate) fn side_blocks_pruned(&mut self, num_blocks: usize) {
        for _ in 0..num_blocks {
            self.unpruned_side_blocks.pop_first();
        }
    }

    /// The headers held whose parent is `block_hash`.
    pub fn children(&self, block_hash: BlockHash) -> &[BlockHash] {
        self.children.get(&block_hash).map_or(&[], Vec::as_slice)
    }

    /// Makes `block_hash`, a block of the current chain, the last the finality windows decided:
    /// every chain the node follows passes through it (design §4.10).
    ///
    /// # Panics
    ///
    /// If the block is not on the current chain.
    pub fn set_decided_floor(&mut self, block_hash: BlockHash) {
        assert!(
            self.is_on_main_chain(block_hash),
            "set_decided_floor: the block is not on the current chain"
        );
        self.decided_floor = self.blocks[&block_hash].height;
    }

    /// Takes note that the pruning pass got to `floors`: the node follows no chain that leaves
    /// a block it can no longer revert (design §5.6). Returns whether that cuts off a chain the
    /// node could follow before: whether a header off the current chain hangs from one of the
    /// blocks it could still revert to and now cannot.
    ///
    /// # Panics
    ///
    /// If the current chain does not reach the highest block below the floors.
    pub(crate) fn set_prune_floors(&mut self, floors: PruneFloors) -> bool {
        let old_floor = self.follow_floor();
        self.pruned_floor = highest_block_past_revert(floors);
        assert!(
            self.pruned_floor <= self.head.height,
            "set_prune_floors: the head is pruned"
        );
        (old_floor.0..self.follow_floor().0).any(|height| {
            let next_on_chain = self.main_chain_at(Height(height).plus(1));
            let on_chain = self
                .main_chain_at(Height(height))
                .expect("the floor is a height of the current chain");
            self.children(on_chain)
                .iter()
                .any(|child| Some(*child) != next_on_chain)
        })
    }

    /// The height of the block of the current chain that every chain the node follows passes
    /// through: the last block its finality windows decided, or the highest it can no longer
    /// revert where that is higher.
    fn follow_floor(&self) -> Height {
        self.decided_floor.max(self.pruned_floor)
    }

    /// Makes `block_hash`, a block of the current chain, the block every header the node
    /// takes from now on hangs from (design §3.8).
    ///
    /// # Panics
    ///
    /// If the block is not on the current chain.
    pub fn set_header_floor(&mut self, block_hash: BlockHash) {
        assert!(
            self.is_on_main_chain(block_hash),
            "set_header_floor: the block is not on the current chain"
        );
        self.header_floor = self.blocks[&block_hash].height;
    }

    /// Whether a header on `parent_hash` passes the header floor
    /// ([`Self::set_header_floor`]): the walk down from its parent meets the current chain
    /// at the floor or above. It takes as many steps as the parent is off the current chain,
    /// which is at most the head's height less the floor's on a chain as high as the head,
    /// and none while the floor is genesis.
    pub fn passes_header_floor(&self, parent_hash: BlockHash) -> bool {
        self.joins_main_chain_from(parent_hash, self.header_floor)
    }

    /// Whether the node may follow the chain that ends at the header `block_hash`: whether it
    /// passes through the last decided block ([`Self::set_decided_floor`]) and through the
    /// highest block the node can no longer revert ([`Self::set_prune_floors`]). The walk down
    /// from it meets the current chain at the higher of the two or above. It takes as many
    /// steps as the header is off the current chain, and none while both are genesis, as they
    /// are on a node with no finality windows that pruned nothing.
    pub fn passes_follow_floor(&self, block_hash: BlockHash) -> bool {
        self.joins_main_chain_from(block_hash, self.follow_floor())
    }

    /// Whether the chain that ends at the header `block_hash` passes through the last decided
    /// block, whatever the node pruned.
    pub(crate) fn passes_decided_floor(&self, block_hash: BlockHash) -> bool {
        self.joins_main_chain_from(block_hash, self.decided_floor)
    }

    /// The headers at `lowest` and above of the chain that ends at the header `tip`.
    pub(crate) fn chain_down_to(&self, tip: BlockHash, lowest: Height) -> HashSet<BlockHash> {
        let mut chain = HashSet::new();
        let mut current = tip;
        while let Some(stored) = self.blocks.get(&current)
            && stored.height >= lowest
        {
            chain.insert(current);
            current = stored.header.parent_hash;
        }
        chain
    }

    /// The first header off the current chain on the way up from it to the header
    /// `block_hash`; `None` for a header on the current chain or one not held.
    pub(crate) fn branch_start(&self, block_hash: BlockHash) -> Option<BlockHash> {
        let mut start = None;
        let mut current = block_hash;
        while !self.is_on_main_chain(current) {
            start = Some(current);
            current = self.blocks.get(&current)?.header.parent_hash;
        }
        start
    }

    /// Whether the walk down from the header `block_hash` meets the current chain at
    /// `floor` or above: `false` at the first header below that height, `true` at the first
    /// on the current chain before one. With the floor at genesis every header held does,
    /// since each is held on top of its parent, down to genesis.
    fn joins_main_chain_from(&self, block_hash: BlockHash, floor: Height) -> bool {
        if floor == Height::GENESIS {
            return self.blocks.contains_key(&block_hash);
        }
        let mut current = block_hash;
        loop {
            let Some(stored) = self.blocks.get(&current) else {
                return false;
            };
            if stored.height < floor {
                return false;
            }
            if self.is_on_main_chain(current) {
                return true;
            }
            current = stored.header.parent_hash;
        }
    }

    /// Whether `block_hash` is a stored block, not marked invalid, on a chain the node may
    /// follow, with strictly more total work than the head (design §4.5 step 10: a tie stays).
    pub fn beats_head(&self, block_hash: BlockHash) -> bool {
        self.blocks.get(&block_hash).is_some_and(|stored| {
            stored.status == BlockStatus::Stored && stored.total_work > self.head.total_work
        }) && self.passes_follow_floor(block_hash)
    }

    /// The header with the most total work on a chain with no invalid block, whether or not the
    /// node may follow it. It looks at every header held.
    pub(crate) fn heaviest_header(&self) -> BlockHash {
        self.blocks
            .iter()
            .filter(|(_, stored)| stored.status != BlockStatus::StateInvalid)
            .max_by_key(|(hash, stored)| (stored.total_work, **hash))
            .map_or(self.head.hash, |(hash, _)| *hash)
    }

    /// The stored block with the most total work on a chain with no invalid block that the
    /// node may follow (design §4.5 step 10). It looks once at every header held on top of the
    /// floor's block ([`Self::passes_follow_floor`]), so fork choice calls it only at startup.
    /// Among equals: `prefer` if it is one of them, else the head if it is one of them, else
    /// the lowest hash. `prefer` is the block the node stood on when fork choice began: a
    /// switch that failed part of the way has moved the head, and only strictly more work keeps
    /// the node off the block it stood on.
    pub fn best_block(&self, prefer: Option<BlockHash>) -> BlockHash {
        let rank = |hash: BlockHash| {
            if Some(hash) == prefer {
                0u8
            } else if hash == self.head.hash {
                1
            } else {
                2
            }
        };
        // The chains the node may follow are the headers on top of the current chain's block
        // at the floor: one walk up from it finds them, where asking each stored block
        // (`passes_follow_floor`) would walk down from every one.
        let floor_block = self
            .main_chain_at(self.follow_floor())
            .expect("the floor is a height of the current chain");
        let mut candidates = Vec::new();
        let mut to_visit = vec![floor_block];
        while let Some(hash) = to_visit.pop() {
            let stored = &self.blocks[&hash];
            if stored.status == BlockStatus::Stored {
                candidates.push((hash, stored.total_work));
            }
            to_visit.extend_from_slice(self.children(hash));
        }
        candidates
            .into_iter()
            .min_by(|(hash_a, work_a), (hash_b, work_b)| {
                work_b
                    .cmp(work_a)
                    .then_with(|| rank(*hash_a).cmp(&rank(*hash_b)))
                    .then_with(|| hash_a.cmp(hash_b))
            })
            .map_or(self.head.hash, |(hash, _)| hash)
    }

    /// The block locator of design §3.2: the head and the 9 blocks below it, then a doubling
    /// walk, then genesis.
    pub fn locator(&self) -> Vec<BlockHash> {
        let mut locator = Vec::new();
        let mut step = 1u64;
        let mut height = self.head.height.0;
        while height > 0 {
            locator
                .push(self.main_chain[usize::try_from(height).expect("height fits a usize index")]);
            if locator.len() >= LOCATOR_DENSE_ENTRIES {
                step = step.saturating_mul(2);
            }
            if height < step {
                break;
            }
            height -= step;
        }
        locator.push(self.genesis_hash());
        locator
    }

    /// A locator that continues a header sync from `last_received` (design §3.5 step 3):
    /// that hash first, then our own locator, so the peer resumes after the last header it
    /// sent us.
    pub fn locator_from(&self, last_received: BlockHash) -> Vec<BlockHash> {
        let mut locator = vec![last_received];
        locator.extend(
            self.locator()
                .into_iter()
                .filter(|hash| *hash != last_received),
        );
        locator
    }

    /// The first locator entry on our current chain (design §3.3 step 1).
    pub fn fork_point(&self, locator: &[BlockHash]) -> Option<Height> {
        locator.iter().find_map(|hash| {
            self.blocks
                .get(hash)
                .filter(|_| self.is_on_main_chain(*hash))
                .map(|stored| stored.height)
        })
    }

    /// Up to `max` current-chain blocks after `fork_point`, stopping after `stop_hash`
    /// (design §3.3 step 2).
    pub fn main_chain_after(
        &self,
        fork_point: Height,
        stop_hash: Option<BlockHash>,
        max: usize,
    ) -> Vec<BlockHash> {
        let mut blocks = Vec::new();
        let mut height = fork_point + 1;
        while blocks.len() < max {
            let Some(hash) = self.main_chain_at(height) else {
                break;
            };
            blocks.push(hash);
            if stop_hash == Some(hash) {
                break;
            }
            height = height + 1;
        }
        blocks
    }

    /// Up to `max` headers on the way from the fork point of `locator` to `target`, a header
    /// held off the current chain, oldest first: those after the highest locator entry on the
    /// side branch, or else after the first that is a block of the current chain at or below
    /// the branch (design §3.3 step 3). `None` if no locator entry is one.
    ///
    /// It walks down from `target` no more than `max` headers: a request costs a page's work
    /// however long the branch. A branch that neither a locator entry nor the current chain
    /// meets within that gives no header.
    pub fn side_branch_after(
        &self,
        locator: &[BlockHash],
        target: BlockHash,
        max: usize,
    ) -> Option<Vec<BlockHash>> {
        let in_locator: HashSet<&BlockHash> = locator.iter().collect();
        let mut side_branch = Vec::new();
        let mut current = target;
        while !self.is_on_main_chain(current) {
            if in_locator.contains(&current) {
                side_branch.reverse();
                return Some(side_branch);
            }
            if side_branch.len() == max {
                return Some(Vec::new());
            }
            side_branch.push(current);
            current = self.blocks.get(&current)?.header.parent_hash;
        }
        side_branch.reverse();
        let branch_height = self.blocks.get(&current)?.height;
        locator.iter().find_map(|entry| {
            let height = self.blocks.get(entry)?.height;
            (self.is_on_main_chain(*entry) && height <= branch_height).then(|| {
                (height.0 + 1..=branch_height.0)
                    .filter_map(|main_height| self.main_chain_at(Height(main_height)))
                    .chain(side_branch.iter().copied())
                    .take(max)
                    .collect()
            })
        })
    }

    /// The path from the head to `target`: the current-chain blocks to disconnect and the
    /// blocks to connect. `None` if `target` is the head or unknown.
    pub fn path_to(&self, target: BlockHash) -> Option<Reorg> {
        if target == self.head.hash {
            return None;
        }
        self.blocks.get(&target)?;
        let mut connect = Vec::new();
        let mut current = target;
        while !self.is_on_main_chain(current) {
            connect.push(current);
            current = self
                .blocks
                .get(&current)
                .expect("a header is held on top of its parent, down to the current chain")
                .header
                .parent_hash;
        }
        connect.reverse();
        let fork_height = self.blocks[&current].height;
        let disconnect: Vec<BlockHash> = self.main_chain
            [usize::try_from(fork_height.0 + 1).expect("height fits a usize index")..]
            .iter()
            .rev()
            .copied()
            .collect();
        Some(Reorg {
            disconnect,
            connect,
        })
    }

    /// Makes `block_hash`, a stored child of the head, the new head (design §5.3 E4).
    pub fn connect(&mut self, block_hash: BlockHash) {
        let stored = self.blocks[&block_hash];
        assert_eq!(
            stored.header.parent_hash, self.head.hash,
            "connect: not a child of the head"
        );
        self.side_blocks.remove(&(stored.height, block_hash));
        self.unpruned_side_blocks
            .remove(&(stored.height, block_hash));
        self.main_chain.push(block_hash);
        self.head = ChainHead {
            hash: block_hash,
            height: stored.height,
            total_work: stored.total_work,
        };
    }

    /// Removes the head from the current chain, returning it (design §5.3 E5). Genesis stays.
    pub fn disconnect_head(&mut self) -> BlockHash {
        assert!(
            self.main_chain.len() > 1,
            "disconnect_head: genesis cannot leave the chain"
        );
        let removed = self.main_chain.pop().expect("checked above");
        self.side_blocks.insert((self.head.height, removed));
        self.unpruned_side_blocks
            .insert((self.head.height, removed));
        let parent = *self.main_chain.last().expect("genesis remains");
        let stored = self.blocks[&parent];
        self.head = ChainHead {
            hash: parent,
            height: stored.height,
            total_work: stored.total_work,
        };
        removed
    }
}

/// The highest block a node that pruned up to `floors` can no longer revert, if it is on the
/// current chain: the one just below the higher of the two. Reverting a block reads its undo
/// record and its list of transactions; and it drops the range of the proven chain that holds
/// the block, which the node could not derive again without the lists of all its blocks.
fn highest_block_past_revert(floors: PruneFloors) -> Height {
    floors
        .undo
        .max(floors.bodies_end)
        .minus(1)
        .expect("the floors start at height 1")
}

#[cfg(test)]
#[path = "chain_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "chain_test.rs"]
mod chain_test;
