use super::*;
use crate::merkle::tx_list_root;
use crate::release_outcome::release_commitment;
use crate::upgrades::Upgrade;
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

/// The height of each header a test mined ([`aux_pow_with_extra_nonce`]), by its hash, so
/// that [`header`] can stamp a child from its parent's hash alone. Shared by the tests of
/// a process: a hash has one height, so they cannot disagree.
static MINED_HEIGHTS: LazyLock<Mutex<HashMap<BlockHash, Height>>> = LazyLock::new(Mutex::default);

fn mined_heights() -> MutexGuard<'static, HashMap<BlockHash, Height>> {
    MINED_HEIGHTS
        .lock()
        .expect("no test panics while it holds the heights")
}

/// A header on `parent_hash` with an empty transaction list, no release and
/// the easiest target; `salt` tells siblings apart, through the reward address. Its height
/// is one above the parent's when a test mined the parent, and 1 otherwise, as on a genesis
/// block: a caller whose parent was never mined and is no genesis block sets the height.
pub(crate) fn header(parent_hash: BlockHash, salt: u64) -> BlockHeader {
    let mut reward_address = [0u8; 32];
    reward_address[..8].copy_from_slice(&salt.to_le_bytes());
    let parent_height = mined_heights()
        .get(&parent_hash)
        .copied()
        .unwrap_or(Height::GENESIS);
    BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash,
        height: parent_height + 1,
        tx_list_commitment: tx_list_root(&[]),
        release_commitment: release_commitment(&[]),
        gas_used: GasAmount(0),
        reward_address: Address::from(reward_address),
        timestamp: 1_700_000_000,
        difficulty_target: CompactTarget::EASIEST,
    }
}

/// An AuxPoW of `header` that meets the easiest target; `extra_nonce` tells AuxPoWs of one
/// header apart.
pub(crate) fn aux_pow_with_extra_nonce(header: &BlockHeader, extra_nonce: u64) -> AuxPow {
    mined_heights().insert(header.hash(), header.height);
    BitcoinJob::new(&header.hash(), extra_nonce)
        .expect("a block hash without the magic")
        .grind(CompactTarget::EASIEST, 0, u32::MAX)
        .aux_pow
        .expect("about half of all nonces meet the easiest target")
}

/// An AuxPoW of `header` that meets the easiest target.
pub(crate) fn aux_pow(header: &BlockHeader) -> AuxPow {
    aux_pow_with_extra_nonce(header, 0)
}

/// `header` with [`aux_pow`].
pub(crate) fn with_aux_pow(header: BlockHeader) -> HeaderWithAuxPow {
    HeaderWithAuxPow {
        header,
        aux_pow: aux_pow(&header),
    }
}

/// The block of `header` and `tx_list` as relayed, with [`aux_pow`].
pub(crate) fn relayed(header: BlockHeader, tx_list: Vec<TxListEntry>) -> RelayedBlock {
    RelayedBlock {
        header,
        aux_pow: Box::new(aux_pow(&header)),
        tx_list,
    }
}
