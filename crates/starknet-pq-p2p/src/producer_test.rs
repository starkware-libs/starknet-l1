use super::*;
use crate::hash::{BlockHash, Digest, TxHash};
use crate::merkle::tx_list_root;
use crate::tx_list_entry::test_support::entry_of_hash;
use crate::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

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

/// An entry for each of `bytes`, whose hash repeats it, signed by one key alone.
fn entries(bytes: &[u8]) -> Vec<TxListEntry> {
    bytes
        .iter()
        .map(|byte| entry_of_hash(TxHash::from([*byte; 32])))
        .collect()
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
