use super::*;
use crate::block::test_support::header;
use starknet_pq_pow::work::Work;

/// Extends `index` with `count` stored blocks on top of `parent`, each with `work_each`
/// more work and nonces starting at `first_nonce`, connecting them if `connect`.
pub(crate) fn extend(
    index: &mut ChainIndex,
    parent: BlockHash,
    count: u64,
    first_nonce: u64,
    work_each: u128,
    connect: bool,
) -> Vec<BlockHash> {
    let mut hashes = Vec::new();
    let mut parent = parent;
    for offset in 0..count {
        let parent_stored = *index.get(parent).unwrap();
        let block = BlockHeader {
            height: parent_stored.height + 1,
            ..header(parent, first_nonce + offset)
        };
        let hash = block.hash();
        index.insert(
            hash,
            StoredHeader {
                header: block,
                height: parent_stored.height + 1,
                total_work: parent_stored.total_work.plus(Work::from(work_each)),
                status: BlockStatus::Stored,
                arrival: Arrival::GENESIS,
                validated_secs: Some(0),
            },
        );
        if connect {
            index.connect(hash);
        }
        hashes.push(hash);
        parent = hash;
    }
    hashes
}
