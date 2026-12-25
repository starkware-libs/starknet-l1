use super::*;
use crate::hash::{BlockHash, Digest};
use crate::merkle::tx_list_root;
use crate::tx_list_entry::test_support::entry_of_hash;
use crate::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

fn candidate(byte: u8, gas: u64, price: u128, first_seen: u64) -> TemplateCandidate {
    TemplateCandidate {
        tx_hash: TxHash::from([byte; 32]),
        gas: GasAmount(gas),
        price: GasPrice(price),
        first_seen,
    }
}

const REWARD_ADDRESS: [u8; 32] = [5; 32];
const TIMESTAMP: u64 = 1_700_000_123;
/// A commitment to the outcomes of a release phase: any digest, the template carries it.
const RELEASE_COMMITMENT: Digest = Digest([8; 32]);

fn parent_head() -> ChainHead {
    ChainHead {
        hash: BlockHash::from([1; 32]),
        height: Height(41),
        total_work: Work::from(100),
    }
}

fn shared(tx_list: Vec<TxListEntry>, gas: u64) -> SharedTemplate {
    shared_on(parent_head(), tx_list, gas)
}

fn shared_on(parent: ChainHead, tx_list: Vec<TxListEntry>, gas: u64) -> SharedTemplate {
    let content = BlockContent {
        gas_used: GasAmount(gas),
        tx_list_commitment: tx_list_root(&tx_list),
        release_commitment: RELEASE_COMMITMENT,
        fees: Amount(110),
    };
    SharedTemplate::new(
        parent,
        Upgrades::LAUNCH_ALONE,
        CompactTarget::from_bits(0x1d00_ffff).unwrap(),
        TIMESTAMP,
        tx_list,
        content,
    )
}

fn tx_hashes(bytes: &[u8]) -> Vec<TxHash> {
    bytes.iter().map(|byte| TxHash::from([*byte; 32])).collect()
}

/// The entries of [`tx_hashes`] of `bytes`, each signed by one key alone.
fn entries(bytes: &[u8]) -> Vec<TxListEntry> {
    tx_hashes(bytes).into_iter().map(entry_of_hash).collect()
}

#[test]
fn selection_follows_price_then_age_and_respects_gas_and_count() {
    let candidates = vec![
        candidate(1, 40, 5, 10),
        candidate(2, 40, 9, 10),
        candidate(3, 40, 9, 5),
        candidate(4, 10, 1, 0),
    ];
    // Fee 9 first, the older of the two before the newer; the third 40 does not fit in 100,
    // the 10 does.
    let (selected, gas) = select_transactions(candidates.clone(), GasAmount(100), 8);
    assert_eq!(selected, tx_hashes(&[3, 2, 4]));
    assert_eq!(gas, GasAmount(90));
    // The count cap stops the selection.
    let (selected, gas) = select_transactions(candidates, GasAmount(1_000), 2);
    assert_eq!(selected, tx_hashes(&[3, 2]));
    assert_eq!(gas, GasAmount(80));
}

#[test]
fn selection_breaks_ties_by_hash_and_skips_gas_overflow() {
    let candidates = vec![
        candidate(2, 1, 5, 0),
        candidate(1, 1, 5, 0),
        candidate(3, u64::MAX, 5, 0),
    ];
    let (selected, gas) = select_transactions(candidates, GasAmount(u64::MAX), 8);
    assert_eq!(selected, tx_hashes(&[1, 2]));
    assert_eq!(gas, GasAmount(2));
    assert_eq!(
        select_transactions(vec![], GasAmount(100), 8),
        (vec![], GasAmount(0))
    );
}

#[test]
#[should_panic(expected = "a head's height is at most its timestamp")]
fn no_template_extends_a_head_of_the_highest_height() {
    let highest_head = ChainHead {
        height: Height(u64::MAX),
        ..parent_head()
    };
    shared_on(highest_head, vec![], 0);
}

#[test]
fn template_header_fields_come_from_the_shared_part_and_the_address() {
    // The gas and the release commitment are the caller's: the selection executed in order,
    // not the candidates' sum.
    let template = shared(entries(&[2, 1]), 55).into_template(Address::from(REWARD_ADDRESS));
    assert_eq!(template.height, Height(42));
    assert_eq!(template.tx_list, entries(&[2, 1]));
    let header = template.header;
    assert_eq!(header.parent_hash, BlockHash::from([1; 32]));
    assert_eq!(header.tx_list_commitment, tx_list_root(&template.tx_list));
    assert_eq!(header.gas_used, GasAmount(55));
    assert_eq!(header.release_commitment, RELEASE_COMMITMENT);
    assert_eq!(header.reward_address, Address::from([5; 32]));
    assert_eq!(header.timestamp, TIMESTAMP);
    assert_eq!(
        header.difficulty_target,
        CompactTarget::from_bits(0x1d00_ffff).unwrap()
    );
    let empty = shared(vec![], 0).into_template(Address::from(REWARD_ADDRESS));
    assert_eq!(empty.header.gas_used, GasAmount(0));
    assert_eq!(empty.header.tx_list_commitment, tx_list_root(&[]));
}

#[test]
fn test_a_built_block_is_given_only_for_its_parent_its_selection_and_its_timestamp() {
    let parent = BlockHash::from([1; 32]);
    let content = BlockContent {
        gas_used: GasAmount(55),
        tx_list_commitment: tx_list_root(&entries(&[2, 1])),
        release_commitment: RELEASE_COMMITMENT,
        fees: Amount(110),
    };
    // Transaction 3 was selected and did not fit the block.
    let built = BuiltBlock {
        parent,
        selection: tx_hashes(&[2, 1, 3]),
        timestamp: 7,
        tx_list: entries(&[2, 1]),
        content,
    };
    assert_eq!(
        built.block_for(parent, &tx_hashes(&[2, 1, 3]), 7),
        Some((entries(&[2, 1]).as_slice(), content))
    );
    // Another order, another selection or another parent is another block: the list the
    // block holds is not the selection it came from.
    assert_eq!(built.block_for(parent, &tx_hashes(&[1, 2, 3]), 7), None);
    assert_eq!(built.block_for(parent, &tx_hashes(&[2, 1]), 7), None);
    assert_eq!(
        built.block_for(BlockHash::from([9; 32]), &tx_hashes(&[2, 1, 3]), 7),
        None
    );
    // So is the cell before and the cell after: what a block releases depends on it.
    assert_eq!(built.block_for(parent, &tx_hashes(&[2, 1, 3]), 6), None);
    assert_eq!(built.block_for(parent, &tx_hashes(&[2, 1, 3]), 8), None);
}

#[test]
fn headers_of_one_shared_part_differ_only_in_what_the_caller_names() {
    let shared_template = shared(entries(&[2, 1]), 55);
    let first_address = Address::from([5; 32]);
    let second_address = Address::from([6; 32]);
    let first = shared_template.header(first_address);
    assert_eq!(
        first,
        BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash::from([1; 32]),
            height: Height(42),
            tx_list_commitment: tx_list_root(&entries(&[2, 1])),
            release_commitment: RELEASE_COMMITMENT,
            gas_used: GasAmount(55),
            reward_address: first_address,
            timestamp: TIMESTAMP,
            difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
        }
    );
    // Another address: the reward address differs, and with it the hash; nothing else does.
    let second = shared_template.header(second_address);
    assert_eq!(
        second,
        BlockHeader {
            reward_address: second_address,
            ..first
        }
    );
    assert_ne!(second.hash(), first.hash());
    // The same address gives the same header, so the same hash.
    assert_eq!(shared_template.header(first_address).hash(), first.hash());
    // The template of a candidate is its header with the shared height and transactions.
    assert_eq!(
        shared_template.into_template(second_address),
        Template {
            height: Height(42),
            header: second,
            tx_list: entries(&[2, 1]),
        }
    );
}
