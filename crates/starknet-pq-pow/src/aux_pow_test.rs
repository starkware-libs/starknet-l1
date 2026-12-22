use crate::compact_target::{CompactTarget, FullTarget};
use proptest::prelude::*;
use starknet_pq_ledger_core::decode_exact;

use super::*;

const TEST_CHAIN_ID: ChainId = ChainId(0x5350);

pub(crate) fn hex(digits: &str) -> Vec<u8> {
    assert_eq!(digits.len() % 2, 0, "an even number of hex digits");
    (0..digits.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&digits[offset..offset + 2], 16).expect("hex digits"))
        .collect()
}

/// A hash as a block explorer prints it: the reverse of the bytes Bitcoin hashes.
pub(crate) fn hash_from_display(digits: &str) -> Sha256dHash {
    let mut bytes: [u8; 32] = hex(digits).try_into().expect("32 bytes");
    bytes.reverse();
    Sha256dHash(bytes)
}

fn block_hash() -> BlockHash {
    BlockHash::from([0x11; 32])
}

/// A coinbase transaction whose input script is `input_script`, with one output.
pub(crate) fn coinbase_with_script(input_script: &[u8]) -> Vec<u8> {
    let mut coinbase_tx = Vec::new();
    coinbase_tx.extend_from_slice(&1u32.to_le_bytes());
    coinbase_tx.push(1);
    coinbase_tx.extend_from_slice(&[0u8; 32]);
    coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
    coinbase_tx.push(u8::try_from(input_script.len()).expect("a short script"));
    coinbase_tx.extend_from_slice(input_script);
    coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
    coinbase_tx.push(1);
    coinbase_tx.extend_from_slice(&5_000_000_000u64.to_le_bytes());
    coinbase_tx.push(3);
    coinbase_tx.extend_from_slice(&[0x51, 0x52, 0x53]);
    coinbase_tx.extend_from_slice(&0u32.to_le_bytes());
    coinbase_tx
}

/// The input script that commits to `aux_root` in a tree of `tree_size` leaves.
fn commitment_script(aux_root: &Sha256dHash, tree_size: u32, slot_nonce: u32) -> Vec<u8> {
    let mut input_script = vec![0x03, 0x01, 0x02, 0x03];
    input_script.extend_from_slice(&MERGED_MINING_MAGIC);
    input_script.extend_from_slice(&aux_root.reversed());
    input_script.extend_from_slice(&tree_size.to_le_bytes());
    input_script.extend_from_slice(&slot_nonce.to_le_bytes());
    input_script
}

/// A Bitcoin header whose Merkle root is `merkle_root`.
fn header_with_merkle_root(merkle_root: &Sha256dHash) -> [u8; BITCOIN_HEADER_BYTES] {
    let mut bitcoin_header = [0u8; BITCOIN_HEADER_BYTES];
    bitcoin_header[..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
    bitcoin_header[MERKLE_ROOT_OFFSET..MERKLE_ROOT_OFFSET + 32].copy_from_slice(&merkle_root.0);
    bitcoin_header
}

/// An AuxPoW of [`block_hash`] whose coinbase has the input script
/// `input_script`, under the transaction-tree siblings `coinbase_branch`. It names slot 0.
fn aux_pow_from_parts(
    input_script: &[u8],
    coinbase_branch: Vec<Sha256dHash>,
    aux_branch: Vec<Sha256dHash>,
) -> AuxPow {
    let coinbase_tx = CoinbaseTx::new(coinbase_with_script(input_script)).expect("a coinbase");
    let merkle_root = merkle_root_from_branch(&coinbase_tx.txid(), &coinbase_branch, 0);
    AuxPow {
        coinbase_tx,
        coinbase_branch: BoundedVec::new(coinbase_branch).expect("under the cap"),
        aux_branch: BoundedVec::new(aux_branch).expect("under the cap"),
        chain_index: 0,
        bitcoin_header: header_with_merkle_root(&merkle_root),
    }
}

/// A valid AuxPoW of [`block_hash`] in a tree with the siblings
/// `aux_branch`, in the slot of `chain_id`.
fn aux_pow_in_tree(chain_id: ChainId, aux_branch: Vec<Sha256dHash>, slot_nonce: u32) -> AuxPow {
    let leaf = Sha256dHash(*block_hash().as_bytes());
    let slot = expected_slot(slot_nonce, chain_id, aux_branch.len());
    let aux_root = merkle_root_from_branch(&leaf, &aux_branch, slot);
    let tree_size = 1u32 << aux_branch.len();
    AuxPow {
        chain_index: slot,
        ..aux_pow_from_parts(
            &commitment_script(&aux_root, tree_size, slot_nonce),
            vec![Sha256dHash([0xa1; 32]), Sha256dHash([0xa2; 32])],
            aux_branch,
        )
    }
}

fn valid_aux_pow() -> AuxPow {
    aux_pow_in_tree(
        TEST_CHAIN_ID,
        vec![Sha256dHash([0xb1; 32]), Sha256dHash([0xb2; 32])],
        7,
    )
}

fn check(aux_pow: &AuxPow) -> Result<(), AuxPowError> {
    aux_pow.check_commitment(&block_hash(), TEST_CHAIN_ID)
}

// Dogecoin block 5,000,000 (hash 5ae6eadf…e469), merge-mined on a Litecoin block: the `auxpow`
// object of Dogecoin Core's `getblock <hash> 2`, fetched on 2026-11-19 from
// https://api.blockchair.com/dogecoin/raw/block/5000000. Dogecoin's AuxPoW check is Namecoin's
// code, with chain ID 0x62. Hashes are in display order, as the RPC prints them.
pub(crate) const DOGECOIN_CHAIN_ID: ChainId = ChainId(0x62);
const DOGECOIN_BLOCK_HASH: &str =
    "5ae6eadfe5fd98fa7f388b671c4863db4b62e46eecc054465a276d419500e469";
pub(crate) const DOGECOIN_CHAIN_INDEX: u32 = 56;
pub(crate) const DOGECOIN_COINBASE_TX: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff44037c972704657554cc2cfabe6d6d4c1f71474784c58c3cfaa6bd5ee373cf9367ae2c018fdc6d2af6848dfb3f1fde4000000000000000042f4c502f0822ef79d7c5f90100ffffffff02793e8d25000000001976a91457757edb1eb11d4421090ef539cd4952a249dfee88ac0000000000000000266a24aa21a9ed2d82841cf60d0f5bd0af260c12fbe6286cdf583ce762a019c01f7fd328b908dc00000000";
const DOGECOIN_COINBASE_TXID: &str =
    "e169b94d2633949614bd716b0a48b03d3a8a31b72a2bab29715c80d5ec193c25";
pub(crate) const DOGECOIN_PARENT_HEADER: &str = "00000020bfe9ea9267ca035645d478c0873acd7c7eb739441fc0dc29612698880c3f315f7646e8126d5c42c5447987a441ffa3ac2548bbd3077af749cf8e65a22b880b58c75475651696001a56d90b1e";
pub(crate) const DOGECOIN_MERKLE_BRANCH: [&str; 9] = [
    "735f53fa627a18264a42374cf9e5feb28f2fefba6c6de38cc40fe9ea4c9d7c2b",
    "5f9762a3a9d8610b9c3a3877205f5c84ad55eeaad805c5a1c55551a4547cda20",
    "c25fe635b085dc0fe385ee1e668c35206f11103e9cb72288c73e9d8f620eebe5",
    "4999ba8d94cc89c7ced99adbe2a3656ff9ec9a74fec4212a7cfc18016f926cf3",
    "c602e3c1a8a379ebe5832ed6a4c47ff1d867f54ed2b59390a5da9fa5bf668976",
    "d967d291a7dc79c45cd14551ea9725128a741596f3f8ac5681662d90dac73b4a",
    "e7342a0427b4dfc05e7c0845ebf64924a33c8ef45a794a2bae8d8d5c69d8f110",
    "178e0cea6dee9ef27ee5b8aa67b473648a67529b9ef458e76efef07953fc551d",
    "218fd95addd253bcbf0d73920ea4f0235b8629dffdacb873cb3ca1c5036ffb48",
];
pub(crate) const DOGECOIN_CHAIN_MERKLE_BRANCH: [&str; 6] = [
    "0000000000000000000000000000000000000000000000000000000000000000",
    "f98c4e9736d8eb8bb46299798906695c755369a3df99a93ffdded1713f1cf6e2",
    "48e55233b9707330def98c80a2105eaa5fac8f687d872ffb4b4741fa2bdb247d",
    "c77d206e2f3cc38e18b85aaa89a8f142a9bf0f4106925d39708f91083e7d8594",
    "6d3c9a3825beb83cca9c135e1f0c7eb098ee2a84c38816abb35034a087715f2e",
    "f818926d996189fd6e2417caee768ef684c4097dba07f55245f130b600b38e28",
];

/// The Dogecoin block's hash as the leaf its miner committed to: the bytes Dogecoin hashes,
/// the reverse of the display order.
pub(crate) fn dogecoin_block_hash() -> BlockHash {
    BlockHash::from(hash_from_display(DOGECOIN_BLOCK_HASH).0)
}

pub(crate) fn dogecoin_aux_pow() -> AuxPow {
    AuxPow {
        coinbase_tx: CoinbaseTx::new(hex(DOGECOIN_COINBASE_TX)).expect("a coinbase"),
        coinbase_branch: BoundedVec::new(DOGECOIN_MERKLE_BRANCH.map(hash_from_display).to_vec())
            .expect("under the cap"),
        aux_branch: BoundedVec::new(DOGECOIN_CHAIN_MERKLE_BRANCH.map(hash_from_display).to_vec())
            .expect("under the cap"),
        chain_index: DOGECOIN_CHAIN_INDEX,
        bitcoin_header: hex(DOGECOIN_PARENT_HEADER).try_into().expect("80 bytes"),
    }
}

#[test]
fn a_real_dogecoin_auxpow_commits_to_its_block() {
    let aux_pow = dogecoin_aux_pow();
    assert_eq!(
        Sha256dHash::of(aux_pow.coinbase_tx.as_slice()),
        hash_from_display(DOGECOIN_COINBASE_TXID)
    );
    assert_eq!(
        expected_slot(0, DOGECOIN_CHAIN_ID, DOGECOIN_CHAIN_MERKLE_BRANCH.len()),
        DOGECOIN_CHAIN_INDEX
    );
    assert_eq!(
        aux_pow.check_commitment(&dogecoin_block_hash(), DOGECOIN_CHAIN_ID),
        Ok(())
    );
}

#[test]
fn a_real_dogecoin_auxpow_commits_to_no_other_block_or_chain() {
    let aux_pow = dogecoin_aux_pow();
    let next_block_hash = BlockHash::from(
        hash_from_display("f0fdd1e4234f28fa81e3550785c5f6a15b879949fceae8677d1d523dbff3eb2e").0,
    );
    assert_eq!(
        aux_pow.check_commitment(&next_block_hash, DOGECOIN_CHAIN_ID),
        Err(AuxPowError::WrongAuxRoot)
    );
    // Namecoin's chain ID: another slot of the same tree.
    assert_eq!(
        aux_pow.check_commitment(&dogecoin_block_hash(), ChainId(1)),
        Err(AuxPowError::WrongAuxRoot)
    );
}

#[test]
fn sha256d_is_two_rounds_of_sha256() {
    // The Bitcoin genesis block header and its hash, in display order.
    let genesis_header = hex(
        "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c",
    );
    assert_eq!(
        Sha256dHash::of(&genesis_header),
        hash_from_display("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f")
    );
}

#[test]
fn pow_digest_is_the_header_hash_as_bitcoin_compares_it() {
    let mut aux_pow = valid_aux_pow();
    aux_pow.bitcoin_header = hex(
        "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c",
    )
    .try_into()
    .expect("80 bytes");
    let display: [u8; 32] = hex("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f")
        .try_into()
        .expect("32 bytes");
    assert_eq!(aux_pow.pow_digest(), Digest(display));
    // Bitcoin's genesis block: its hash meets its own target, 0x1d00ffff, and not the
    // compact target of the hash itself rounded down, which is just below the hash.
    let genesis_target = CompactTarget::from_bits(0x1d00_ffff).unwrap();
    assert!(genesis_target.full().is_met_by(&aux_pow.pow_digest()));
    let below_the_hash = FullTarget::from_be_bytes(display)
        .to_compact_rounded_down()
        .unwrap();
    assert_eq!(below_the_hash.bits(), 0x1b19_d668);
    assert!(!below_the_hash.full().is_met_by(&aux_pow.pow_digest()));
}

#[test]
fn a_valid_aux_pow_passes() {
    assert_eq!(check(&valid_aux_pow()), Ok(()));
}

#[test]
fn an_aux_pow_alone_in_its_tree_passes() {
    assert_eq!(
        check(&aux_pow_in_tree(TEST_CHAIN_ID, Vec::new(), 0)),
        Ok(())
    );
}

#[test]
fn work_above_the_target_is_refused_first() {
    // The Bitcoin header's nonce is free: the first one whose hash meets the easiest target.
    let mut aux_pow = valid_aux_pow();
    let nonce = (0u32..)
        .find(|nonce| {
            aux_pow.bitcoin_header[76..].copy_from_slice(&nonce.to_le_bytes());
            CompactTarget::EASIEST
                .full()
                .is_met_by(&aux_pow.pow_digest())
        })
        .expect("about half of all nonces meet the easiest target");
    aux_pow.bitcoin_header[76..].copy_from_slice(&nonce.to_le_bytes());
    assert_eq!(
        aux_pow.check(&block_hash(), TEST_CHAIN_ID, CompactTarget::EASIEST),
        Ok(())
    );
    // The same AuxPoW against a target its hash is above: the work is what is refused, and
    // before the commitment is read.
    assert_eq!(
        aux_pow.check(&block_hash(), TEST_CHAIN_ID, CompactTarget::HARDEST),
        Err(AuxPowError::WorkNotMet)
    );
    assert_eq!(
        aux_pow.check(
            &BlockHash::from([0x12; 32]),
            TEST_CHAIN_ID,
            CompactTarget::HARDEST
        ),
        Err(AuxPowError::WorkNotMet)
    );
    assert_eq!(
        aux_pow.check_commitment(&BlockHash::from([0x12; 32]), TEST_CHAIN_ID),
        Err(AuxPowError::WrongAuxRoot)
    );
}

#[test]
fn an_aux_pow_is_for_one_block_and_one_chain() {
    let aux_pow = valid_aux_pow();
    assert_eq!(
        aux_pow.check_commitment(&BlockHash::from([0x12; 32]), TEST_CHAIN_ID),
        Err(AuxPowError::WrongAuxRoot)
    );
    assert_eq!(
        aux_pow.check_commitment(&block_hash(), ChainId(TEST_CHAIN_ID.0 + 1)),
        Err(AuxPowError::WrongAuxRoot)
    );
}

#[test]
fn a_coinbase_outside_the_header_is_refused() {
    let mut aux_pow = valid_aux_pow();
    aux_pow.bitcoin_header[MERKLE_ROOT_OFFSET] ^= 1;
    assert_eq!(check(&aux_pow), Err(AuxPowError::CoinbaseNotInHeader));
}

#[test]
fn a_coinbase_that_is_not_the_first_leaf_is_refused() {
    // The header's root is computed with the coinbase as the second leaf.
    let mut aux_pow = valid_aux_pow();
    let coinbase_txid = Sha256dHash::of(aux_pow.coinbase_tx.as_slice());
    let root_at_index_one =
        merkle_root_from_branch(&coinbase_txid, aux_pow.coinbase_branch.as_slice(), 1);
    aux_pow.bitcoin_header = header_with_merkle_root(&root_at_index_one);
    assert_eq!(check(&aux_pow), Err(AuxPowError::CoinbaseNotInHeader));
}

#[test]
fn a_script_without_the_magic_is_refused() {
    let aux_pow = aux_pow_from_parts(&[0x03, 0x01, 0x02, 0x03, 0xfa, 0xbe, 0x6d], vec![], vec![]);
    assert_eq!(check(&aux_pow), Err(AuxPowError::NoMagic));
}

#[test]
fn a_script_with_the_magic_twice_is_refused() {
    let leaf = Sha256dHash(*block_hash().as_bytes());
    let mut input_script = commitment_script(&leaf, 1, 0);
    assert_eq!(
        check(&aux_pow_from_parts(&input_script, vec![], vec![])),
        Ok(())
    );
    input_script.extend_from_slice(&MERGED_MINING_MAGIC);
    assert_eq!(
        check(&aux_pow_from_parts(&input_script, vec![], vec![])),
        Err(AuxPowError::RepeatedMagic)
    );
}

#[test]
fn a_commitment_cut_short_is_refused() {
    let leaf = Sha256dHash(*block_hash().as_bytes());
    let input_script = commitment_script(&leaf, 1, 0);
    assert_eq!(
        check(&aux_pow_from_parts(&input_script, vec![], vec![])),
        Ok(())
    );
    // Every cut after the magic: in the aux root, the tree size or the slot nonce.
    let after_magic = 4 + MERGED_MINING_MAGIC.len();
    for script_len in after_magic..input_script.len() {
        assert_eq!(
            check(&aux_pow_from_parts(
                &input_script[..script_len],
                vec![],
                vec![]
            )),
            Err(AuxPowError::CommitmentTruncated),
            "script of {script_len} bytes"
        );
    }
}

#[test]
fn a_tree_size_that_disagrees_with_the_branch_is_refused() {
    let leaf = Sha256dHash(*block_hash().as_bytes());
    // A tree of two leaves, with no sibling given.
    let aux_pow = aux_pow_from_parts(&commitment_script(&leaf, 2, 0), vec![], vec![]);
    assert_eq!(check(&aux_pow), Err(AuxPowError::TreeSizeMismatch));
}

#[test]
fn a_leaf_in_another_slot_is_refused() {
    let aux_branch = vec![Sha256dHash([0xb1; 32]), Sha256dHash([0xb2; 32])];
    let slot_nonce = 7;
    let slot = expected_slot(slot_nonce, TEST_CHAIN_ID, aux_branch.len());
    let other_slot = (slot + 1) % 4;
    let leaf = Sha256dHash(*block_hash().as_bytes());
    let aux_root = merkle_root_from_branch(&leaf, &aux_branch, other_slot);
    let aux_pow = aux_pow_from_parts(
        &commitment_script(&aux_root, 4, slot_nonce),
        vec![],
        aux_branch,
    );
    assert_eq!(check(&aux_pow), Err(AuxPowError::WrongAuxRoot));
}

#[test]
fn an_aux_pow_names_the_slot_of_its_chain_and_no_other() {
    // A tree of four slots: the slot nonce 7 puts this chain in one of them.
    let aux_pow = valid_aux_pow();
    assert_eq!(expected_slot(7, TEST_CHAIN_ID, 2), 1);
    assert_eq!(aux_pow.chain_index, 1);
    assert_eq!(check(&aux_pow), Ok(()));
    for other in [0, 2, 3, 4, 5, u32::MAX] {
        let named_elsewhere = AuxPow {
            chain_index: other,
            ..aux_pow.clone()
        };
        assert_eq!(
            check(&named_elsewhere),
            Err(AuxPowError::WrongChainIndex),
            "{other}"
        );
    }
    // A tree of one leaf has the slot 0 alone.
    let alone = aux_pow_in_tree(TEST_CHAIN_ID, vec![], 7);
    assert_eq!(alone.chain_index, 0);
    assert_eq!(check(&alone), Ok(()));
    let alone_elsewhere = AuxPow {
        chain_index: 1,
        ..alone
    };
    assert_eq!(check(&alone_elsewhere), Err(AuxPowError::WrongChainIndex));
}

#[test]
fn the_real_dogecoin_auxpow_names_the_slot_of_its_chain() {
    let aux_pow = dogecoin_aux_pow();
    assert_eq!(
        aux_pow.check_commitment(&dogecoin_block_hash(), DOGECOIN_CHAIN_ID),
        Ok(())
    );
    let named_elsewhere = AuxPow {
        chain_index: DOGECOIN_CHAIN_INDEX + 1,
        ..aux_pow
    };
    assert_eq!(
        named_elsewhere.check_commitment(&dogecoin_block_hash(), DOGECOIN_CHAIN_ID),
        Err(AuxPowError::WrongChainIndex)
    );
}

#[test]
fn a_commitment_to_another_block_is_refused_before_the_chain_index() {
    let named_elsewhere = AuxPow {
        chain_index: 0,
        ..valid_aux_pow()
    };
    assert_eq!(
        named_elsewhere.check_commitment(&BlockHash::from([0x12; 32]), TEST_CHAIN_ID),
        Err(AuxPowError::WrongAuxRoot)
    );
}

#[test]
fn expected_slot_follows_namecoin() {
    // rand = 12345; rand += 1; rand = rand * 1103515245 + 12345 (mod 2^32).
    let after_chain_id = 12_345u32 + 1;
    let slot = after_chain_id
        .wrapping_mul(1_103_515_245)
        .wrapping_add(12_345);
    assert_eq!(expected_slot(0, ChainId(1), 30), slot % (1 << 30));
    assert_eq!(expected_slot(0, ChainId(1), 0), 0);
    assert_eq!(expected_slot(u32::MAX, ChainId(u32::MAX), 3) >> 3, 0);
}

#[test]
fn merkle_root_from_branch_orders_nodes_by_the_leaf_index() {
    let leaf = Sha256dHash([1; 32]);
    let sibling = Sha256dHash([2; 32]);
    let mut left_then_right = [1u8; 64];
    left_then_right[32..].fill(2);
    let mut right_then_left = [2u8; 64];
    right_then_left[32..].fill(1);
    assert_eq!(
        merkle_root_from_branch(&leaf, &[sibling], 0),
        Sha256dHash::of(&left_then_right)
    );
    assert_eq!(
        merkle_root_from_branch(&leaf, &[sibling], 1),
        Sha256dHash::of(&right_then_left)
    );
    assert_eq!(merkle_root_from_branch(&leaf, &[], 0), leaf);
}

/// The input script of the coinbase transaction that `bytes` are.
fn input_script_of(bytes: &[u8]) -> Result<Vec<u8>, CoinbaseError> {
    CoinbaseTx::new(bytes.to_vec()).map(|coinbase_tx| coinbase_tx.input_script().to_vec())
}

/// A coinbase transaction of `num_bytes` bytes, at least 300: its input script takes what
/// the rest does not.
fn coinbase_of_len(num_bytes: usize) -> Vec<u8> {
    // The version, the count of inputs, the outpoint, the 3-byte script length, the sequence,
    // the count of outputs and the lock time.
    let num_script_bytes = num_bytes - (4 + 1 + 36 + 3 + 4 + 1 + 4);
    let mut coinbase_tx = Vec::with_capacity(num_bytes);
    coinbase_tx.extend_from_slice(&1u32.to_le_bytes());
    coinbase_tx.push(1);
    coinbase_tx.extend_from_slice(&[0u8; 32]);
    coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
    coinbase_tx.push(0xfd);
    coinbase_tx.extend_from_slice(&u16::try_from(num_script_bytes).expect("fits").to_le_bytes());
    coinbase_tx.extend(std::iter::repeat_n(0x51, num_script_bytes));
    coinbase_tx.extend_from_slice(&u32::MAX.to_le_bytes());
    coinbase_tx.push(0);
    coinbase_tx.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(coinbase_tx.len(), num_bytes);
    coinbase_tx
}

#[test]
fn a_coinbase_gives_its_bytes_its_input_script_and_its_id() {
    let input_script = [0xaa; 70];
    let bytes = coinbase_with_script(&input_script);
    let coinbase_tx = CoinbaseTx::new(bytes.clone()).unwrap();
    assert_eq!(coinbase_tx.as_slice(), &bytes[..]);
    assert_eq!(coinbase_tx.len(), bytes.len());
    assert_eq!(coinbase_tx.input_script(), &input_script[..]);
    assert_eq!(coinbase_tx.txid(), Sha256dHash::of(&bytes));
}

#[test]
fn a_coinbase_no_longer_than_a_merkle_node_is_refused() {
    // A well-formed coinbase of exactly 64 bytes: a 1-byte input script and a 3-byte output
    // script.
    let coinbase_tx = coinbase_with_script(&[0x01]);
    assert_eq!(coinbase_tx.len(), 64);
    assert_eq!(
        input_script_of(&coinbase_tx),
        Err(CoinbaseError::NotLongerThanAMerkleNode)
    );
    let one_byte_longer = coinbase_with_script(&[0x01, 0x02]);
    assert_eq!(input_script_of(&one_byte_longer), Ok(vec![0x01, 0x02]));
}

#[test]
fn a_coinbase_is_at_most_its_cap() {
    let largest = coinbase_of_len(MAX_COINBASE_TX_BYTES);
    assert_eq!(
        CoinbaseTx::new(largest.clone()).map(|coinbase_tx| coinbase_tx.len()),
        Ok(MAX_COINBASE_TX_BYTES)
    );
    assert_eq!(
        input_script_of(&coinbase_of_len(MAX_COINBASE_TX_BYTES + 1)),
        Err(CoinbaseError::TooLong)
    );
    // Bytes after a coinbase at the cap are not its own.
    let mut trailing = largest;
    trailing.push(0);
    assert_eq!(
        input_script_of(&trailing),
        Err(CoinbaseError::TrailingBytes)
    );
}

#[test]
fn malformed_coinbases_are_refused() {
    let coinbase_tx = coinbase_with_script(&[0xaa; 70]);

    for len in 0..coinbase_tx.len() {
        assert_eq!(
            input_script_of(&coinbase_tx[..len]),
            Err(CoinbaseError::Truncated),
            "cut to {len} bytes"
        );
    }

    let mut trailing = coinbase_tx.clone();
    trailing.push(0);
    assert_eq!(
        input_script_of(&trailing),
        Err(CoinbaseError::TrailingBytes)
    );

    // Offset 4 is the input count.
    let mut two_inputs = coinbase_tx.clone();
    two_inputs[4] = 2;
    assert_eq!(
        input_script_of(&two_inputs),
        Err(CoinbaseError::NotOneInput)
    );
    // A zero there with no flag after it is no input.
    let mut no_input = coinbase_tx.clone();
    no_input[4] = 0;
    assert_eq!(input_script_of(&no_input), Err(CoinbaseError::NotOneInput));
    // A serialization with witness puts a zero marker there and a flag of 1 after it.
    let mut with_witness = coinbase_tx[..4].to_vec();
    with_witness.extend_from_slice(&[0, 1]);
    with_witness.extend_from_slice(&coinbase_tx[4..coinbase_tx.len() - 4]);
    // One witness item of 32 bytes for the one input, then the lock time.
    with_witness.extend_from_slice(&[1, 32]);
    with_witness.extend_from_slice(&[0; 32]);
    with_witness.extend_from_slice(&coinbase_tx[coinbase_tx.len() - 4..]);
    assert_eq!(
        input_script_of(&with_witness),
        Err(CoinbaseError::SerializedWithWitness)
    );

    // Offsets 5..37 are the previous transaction, 37..41 the previous output index.
    let mut spends_a_tx = coinbase_tx.clone();
    spends_a_tx[5] = 1;
    assert_eq!(
        input_script_of(&spends_a_tx),
        Err(CoinbaseError::PreviousOutputNotNull)
    );
    let mut spends_an_output = coinbase_tx.clone();
    spends_an_output[37] = 0;
    assert_eq!(
        input_script_of(&spends_an_output),
        Err(CoinbaseError::PreviousOutputNotNull)
    );

    // Offset 41 is the script length, 70: written in three bytes it is not canonical.
    let mut long_length = coinbase_tx[..41].to_vec();
    long_length.extend_from_slice(&[0xfd, 70, 0]);
    long_length.extend_from_slice(&coinbase_tx[42..]);
    assert_eq!(
        input_script_of(&long_length),
        Err(CoinbaseError::NonCanonicalLength)
    );
}

#[test]
fn compact_sizes_are_read_at_every_width_and_only_when_canonical() {
    let read = |bytes: &[u8]| read_compact_size(&mut Reader::new(bytes));
    assert_eq!(read(&[0xfc]), Ok(0xfc));
    assert_eq!(read(&[0xfd, 0xfd, 0x00]), Ok(0xfd));
    assert_eq!(
        read(&[0xfd, 0xfc, 0x00]),
        Err(CompactSizeError::NonCanonical)
    );
    assert_eq!(read(&[0xfe, 0x00, 0x00, 0x01, 0x00]), Ok(0x1_0000));
    assert_eq!(
        read(&[0xfe, 0xff, 0xff, 0x00, 0x00]),
        Err(CompactSizeError::NonCanonical)
    );
    assert_eq!(read(&[0xff, 0, 0, 0, 0, 1, 0, 0, 0]), Ok(0x1_0000_0000));
    assert_eq!(
        read(&[0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]),
        Err(CompactSizeError::NonCanonical)
    );
    assert_eq!(
        read(&[0xfd, 0xfd]),
        Err(CompactSizeError::Truncated(DecodeError::UnexpectedEnd {
            needed: 2,
            remaining: 1
        }))
    );
    assert_eq!(
        read(&[]),
        Err(CompactSizeError::Truncated(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        }))
    );
}

/// An AuxPoW's refusal by its decoding, for `reason`.
fn invalid(reason: &'static str) -> Result<AuxPow, DecodeError> {
    Err(DecodeError::Invalid {
        type_name: "AuxPow",
        reason,
    })
}

#[test]
fn an_aux_pow_is_encoded_in_the_layout_of_an_auxpow() {
    let aux_pow = valid_aux_pow();
    let mut expected = aux_pow.coinbase_tx.as_slice().to_vec();
    expected.extend_from_slice(&Sha256dHash::of(&aux_pow.bitcoin_header).0);
    expected.push(2);
    expected.extend_from_slice(&[0xa1; 32]);
    expected.extend_from_slice(&[0xa2; 32]);
    expected.extend_from_slice(&[0, 0, 0, 0]);
    expected.push(2);
    expected.extend_from_slice(&[0xb1; 32]);
    expected.extend_from_slice(&[0xb2; 32]);
    expected.extend_from_slice(&[1, 0, 0, 0]);
    expected.extend_from_slice(&aux_pow.bitcoin_header);
    assert_eq!(aux_pow.encode(), expected);
    assert_eq!(decode_exact::<AuxPow>(&expected), Ok(aux_pow));
}

/// Offsets into the encoding of [`valid_aux_pow`]: of the parent block hash, of the count of
/// the coinbase branch, of the coinbase index, of the count of the aux branch, of the chain
/// index and of the header.
struct Offsets {
    parent_block_hash: usize,
    coinbase_branch: usize,
    coinbase_index: usize,
    aux_branch: usize,
    chain_index: usize,
    bitcoin_header: usize,
}

fn offsets_of_valid_aux_pow() -> Offsets {
    let parent_block_hash = valid_aux_pow().coinbase_tx.len();
    let coinbase_branch = parent_block_hash + 32;
    let coinbase_index = coinbase_branch + 1 + 2 * 32;
    let aux_branch = coinbase_index + 4;
    let chain_index = aux_branch + 1 + 2 * 32;
    Offsets {
        parent_block_hash,
        coinbase_branch,
        coinbase_index,
        aux_branch,
        chain_index,
        bitcoin_header: chain_index + 4,
    }
}

#[test]
fn decoding_refuses_a_parent_block_hash_that_is_not_the_headers() {
    let encoded = valid_aux_pow().encode();
    let offsets = offsets_of_valid_aux_pow();
    // Zeros, as Namecoin writes the field.
    let mut zeros = encoded.clone();
    zeros[offsets.parent_block_hash..offsets.coinbase_branch].fill(0);
    assert_eq!(
        decode_exact::<AuxPow>(&zeros),
        invalid(WRONG_PARENT_BLOCK_HASH)
    );
    // The hash in the order explorers print it.
    let mut reversed = encoded.clone();
    reversed[offsets.parent_block_hash..offsets.coinbase_branch].reverse();
    assert_eq!(
        decode_exact::<AuxPow>(&reversed),
        invalid(WRONG_PARENT_BLOCK_HASH)
    );
    // Any one bit of the field, and any one bit of the header it is the hash of.
    for byte_offset in (offsets.parent_block_hash..offsets.coinbase_branch)
        .chain(offsets.bitcoin_header..encoded.len())
    {
        let mut flipped = encoded.clone();
        flipped[byte_offset] ^= 1;
        assert_eq!(
            decode_exact::<AuxPow>(&flipped),
            invalid(WRONG_PARENT_BLOCK_HASH),
            "byte {byte_offset}"
        );
    }
}

#[test]
fn decoding_refuses_a_coinbase_index_other_than_zero() {
    let encoded = valid_aux_pow().encode();
    let offsets = offsets_of_valid_aux_pow();
    for byte_offset in offsets.coinbase_index..offsets.aux_branch {
        let mut elsewhere = encoded.clone();
        elsewhere[byte_offset] = 1;
        assert_eq!(
            decode_exact::<AuxPow>(&elsewhere),
            invalid(COINBASE_NOT_FIRST),
            "byte {byte_offset}"
        );
    }
}

#[test]
fn decoding_keeps_any_chain_index_for_the_check_to_judge() {
    let aux_pow = valid_aux_pow();
    let offsets = offsets_of_valid_aux_pow();
    let mut encoded = aux_pow.encode();
    encoded[offsets.chain_index..offsets.bitcoin_header].copy_from_slice(&[0xfe, 0xff, 0xff, 0xff]);
    let decoded = decode_exact::<AuxPow>(&encoded).unwrap();
    assert_eq!(
        decoded,
        AuxPow {
            chain_index: u32::MAX - 1,
            ..aux_pow
        }
    );
    assert_eq!(check(&decoded), Err(AuxPowError::WrongChainIndex));
    assert_eq!(decoded.encode(), encoded);
}

#[test]
fn decoding_refuses_a_coinbase_that_is_not_one_an_aux_pow_holds() {
    let aux_pow = valid_aux_pow();
    let encoded = aux_pow.encode();
    let coinbase_len = aux_pow.coinbase_tx.len();
    let with_coinbase = |coinbase_tx: &[u8]| {
        let mut bytes = coinbase_tx.to_vec();
        bytes.extend_from_slice(&encoded[coinbase_len..]);
        bytes
    };
    let coinbase_tx = aux_pow.coinbase_tx.as_slice();

    // Serialized with its witness: a marker and a flag, and one item before the lock time.
    let mut with_witness = coinbase_tx[..4].to_vec();
    with_witness.extend_from_slice(&[0, 1]);
    with_witness.extend_from_slice(&coinbase_tx[4..coinbase_len - 4]);
    with_witness.extend_from_slice(&[1, 32]);
    with_witness.extend_from_slice(&[0; 32]);
    with_witness.extend_from_slice(&coinbase_tx[coinbase_len - 4..]);
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&with_witness)),
        invalid("the coinbase transaction is serialized with a witness")
    );

    let mut two_inputs = coinbase_tx.to_vec();
    two_inputs[4] = 2;
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&two_inputs)),
        invalid("the coinbase transaction has not exactly one input")
    );

    let mut spends_an_output = coinbase_tx.to_vec();
    spends_an_output[37] = 0;
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&spends_an_output)),
        invalid("the coinbase transaction spends an output")
    );

    // Offset 41 is the script length, written here in three bytes.
    let script_len = coinbase_tx[41];
    let mut long_length = coinbase_tx[..41].to_vec();
    long_length.extend_from_slice(&[0xfd, script_len, 0]);
    long_length.extend_from_slice(&coinbase_tx[42..]);
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&long_length)),
        invalid("a length in the coinbase transaction is not in its shortest encoding")
    );

    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&coinbase_with_script(&[0x01]))),
        invalid("the coinbase transaction is no longer than a Merkle node")
    );

    // The largest coinbase is read, and one a byte longer is over the cap, whatever follows.
    let largest = coinbase_of_len(MAX_COINBASE_TX_BYTES);
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&largest)).map(|aux_pow| aux_pow.coinbase_tx.len()),
        Ok(MAX_COINBASE_TX_BYTES)
    );
    assert_eq!(
        decode_exact::<AuxPow>(&with_coinbase(&coinbase_of_len(MAX_COINBASE_TX_BYTES + 1))),
        invalid("the coinbase transaction is over its cap")
    );

    // Cut inside the coinbase, the bytes end before it does.
    for len in 0..coinbase_len {
        assert_eq!(
            decode_exact::<AuxPow>(&encoded[..len]),
            invalid("the bytes end before the coinbase transaction does"),
            "cut to {len} bytes"
        );
    }
}

#[test]
fn decoding_refuses_a_count_that_is_not_in_its_shortest_encoding() {
    let encoded = valid_aux_pow().encode();
    let offsets = offsets_of_valid_aux_pow();
    let wider_counts: [&[u8]; 3] = [
        &[0xfd, 2, 0],
        &[0xfe, 2, 0, 0, 0],
        &[0xff, 2, 0, 0, 0, 0, 0, 0, 0],
    ];
    for count_offset in [offsets.coinbase_branch, offsets.aux_branch] {
        for wider_count in wider_counts {
            let mut bytes = encoded[..count_offset].to_vec();
            bytes.extend_from_slice(wider_count);
            bytes.extend_from_slice(&encoded[count_offset + 1..]);
            assert_eq!(
                decode_exact::<AuxPow>(&bytes),
                invalid(NON_CANONICAL_COUNT),
                "count at {count_offset} as {wider_count:?}"
            );
        }
    }
}

#[test]
fn decoding_refuses_a_branch_over_its_cap_before_reading_it() {
    let encoded = valid_aux_pow().encode();
    let offsets = offsets_of_valid_aux_pow();
    let over_cap = |count_offset: usize, count: &[u8]| {
        let mut bytes = encoded[..count_offset].to_vec();
        bytes.extend_from_slice(count);
        decode_exact::<AuxPow>(&bytes)
    };
    assert_eq!(
        over_cap(offsets.coinbase_branch, &[33]),
        Err(DecodeError::LengthOverCap {
            type_name: "AuxPow.coinbase_branch",
            len: 33,
            cap: MAX_COINBASE_BRANCH_LEN,
        })
    );
    assert_eq!(
        over_cap(offsets.aux_branch, &[31]),
        Err(DecodeError::LengthOverCap {
            type_name: "AuxPow.aux_branch",
            len: 31,
            cap: MAX_AUX_BRANCH_LEN,
        })
    );
    // The least count that takes three bytes, in its shortest encoding.
    assert_eq!(
        over_cap(offsets.aux_branch, &[0xfd, 0xfd, 0x00]),
        Err(DecodeError::LengthOverCap {
            type_name: "AuxPow.aux_branch",
            len: 0xfd,
            cap: MAX_AUX_BRANCH_LEN,
        })
    );
    assert_eq!(
        over_cap(offsets.aux_branch, &[0xff; 9]),
        Err(DecodeError::LengthOverCap {
            type_name: "AuxPow.aux_branch",
            len: u64::MAX,
            cap: MAX_AUX_BRANCH_LEN,
        })
    );
}

#[test]
fn decoding_refuses_an_aux_pow_cut_short_or_followed_by_bytes() {
    let aux_pow = valid_aux_pow();
    let encoded = aux_pow.encode();
    for len in aux_pow.coinbase_tx.len()..encoded.len() {
        assert!(
            matches!(
                decode_exact::<AuxPow>(&encoded[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "cut to {len} bytes"
        );
    }
    let mut trailing = encoded;
    trailing.push(0);
    assert_eq!(
        decode_exact::<AuxPow>(&trailing),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn the_largest_aux_pow_encodes_to_the_largest_size() {
    let largest = AuxPow {
        coinbase_tx: CoinbaseTx::new(coinbase_of_len(MAX_COINBASE_TX_BYTES)).expect("at the cap"),
        coinbase_branch: BoundedVec::new(vec![Sha256dHash([0xff; 32]); MAX_COINBASE_BRANCH_LEN])
            .expect("at the cap"),
        aux_branch: BoundedVec::new(vec![Sha256dHash([0xff; 32]); MAX_AUX_BRANCH_LEN])
            .expect("at the cap"),
        chain_index: u32::MAX,
        bitcoin_header: [0xff; BITCOIN_HEADER_BYTES],
    };
    let encoded = largest.encode();
    assert_eq!(encoded.len(), AuxPow::MAX_ENCODED_BYTES);
    assert_eq!(AuxPow::MAX_ENCODED_BYTES, 18_490);
    assert_eq!(decode_exact::<AuxPow>(&encoded), Ok(largest));
}

pub(crate) fn arbitrary_hashes(max_len: usize) -> impl Strategy<Value = Vec<Sha256dHash>> {
    prop::collection::vec(any::<[u8; 32]>().prop_map(Sha256dHash), 0..=max_len)
}

/// A coinbase transaction with any input script and any outputs, longer than a Merkle node.
pub(crate) fn arbitrary_coinbase() -> impl Strategy<Value = CoinbaseTx> {
    let script = |max_len: usize| prop::collection::vec(any::<u8>(), 0..=max_len);
    (
        any::<u32>(),
        prop::collection::vec(any::<u8>(), 14..=300),
        any::<u32>(),
        prop::collection::vec((any::<u64>(), script(40)), 0..4),
        any::<u32>(),
    )
        .prop_map(|(version, input_script, sequence, outputs, lock_time)| {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&version.to_le_bytes());
            bytes.push(1);
            bytes.extend_from_slice(&[0u8; 32]);
            bytes.extend_from_slice(&u32::MAX.to_le_bytes());
            write_compact_size(&mut bytes, u64::try_from(input_script.len()).unwrap());
            bytes.extend_from_slice(&input_script);
            bytes.extend_from_slice(&sequence.to_le_bytes());
            write_compact_size(&mut bytes, u64::try_from(outputs.len()).unwrap());
            for (value, output_script) in outputs {
                bytes.extend_from_slice(&value.to_le_bytes());
                write_compact_size(&mut bytes, u64::try_from(output_script.len()).unwrap());
                bytes.extend_from_slice(&output_script);
            }
            bytes.extend_from_slice(&lock_time.to_le_bytes());
            CoinbaseTx::new(bytes).expect("a coinbase longer than a Merkle node")
        })
}

/// Any AuxPoW: whether it passes a check is not asked.
pub(crate) fn arbitrary_aux_pow() -> impl Strategy<Value = AuxPow> {
    (
        arbitrary_coinbase(),
        arbitrary_hashes(MAX_COINBASE_BRANCH_LEN),
        arbitrary_hashes(MAX_AUX_BRANCH_LEN),
        any::<u32>(),
        any::<[u8; 32]>(),
    )
        .prop_map(
            |(coinbase_tx, coinbase_branch, aux_branch, chain_index, header_seed)| {
                let mut bitcoin_header = [0u8; BITCOIN_HEADER_BYTES];
                bitcoin_header[..32].copy_from_slice(&header_seed);
                bitcoin_header[48..].copy_from_slice(&header_seed);
                AuxPow {
                    coinbase_tx,
                    coinbase_branch: BoundedVec::new(coinbase_branch).expect("under the cap"),
                    aux_branch: BoundedVec::new(aux_branch).expect("under the cap"),
                    chain_index,
                    bitcoin_header,
                }
            },
        )
}

proptest! {
    #[test]
    fn aux_pow_encoding_round_trips(aux_pow in arbitrary_aux_pow()) {
        let encoded = aux_pow.encode();
        prop_assert!(encoded.len() <= AuxPow::MAX_ENCODED_BYTES);
        prop_assert_eq!(decode_exact::<AuxPow>(&encoded), Ok(aux_pow));
    }

    /// An AuxPoW has one encoding: bytes that decode are the encoding of what they decode to.
    /// The bytes are an AuxPoW's encoding with one byte changed, or cut, or with a byte put in,
    /// so that many of them still decode.
    #[test]
    fn bytes_that_decode_to_an_aux_pow_are_its_encoding(
        aux_pow in arbitrary_aux_pow(),
        position in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        change in 0..3u8,
    ) {
        let mut bytes = aux_pow.encode();
        let position = position.index(bytes.len());
        match change {
            0 => bytes[position] = byte,
            1 => bytes.truncate(position),
            _ => bytes.insert(position, byte),
        }
        if let Ok(decoded) = decode_exact::<AuxPow>(&bytes) {
            prop_assert_eq!(decoded.encode(), bytes);
        }
    }

    #[test]
    fn an_aux_pow_in_any_tree_passes(
        aux_branch in arbitrary_hashes(8),
        slot_nonce in any::<u32>(),
        chain_id in any::<u32>(),
    ) {
        let aux_pow = aux_pow_in_tree(ChainId(chain_id), aux_branch, slot_nonce);
        prop_assert_eq!(aux_pow.check_commitment(&block_hash(), ChainId(chain_id)), Ok(()));
    }
}

#[test]
fn a_compact_size_is_written_in_its_shortest_encoding_and_reads_back() {
    let cases: [(u64, &[u8]); 9] = [
        (0, &[0x00]),
        (0xfc, &[0xfc]),
        (0xfd, &[0xfd, 0xfd, 0x00]),
        (0xffff, &[0xfd, 0xff, 0xff]),
        (0x1_0000, &[0xfe, 0x00, 0x00, 0x01, 0x00]),
        (0xffff_ffff, &[0xfe, 0xff, 0xff, 0xff, 0xff]),
        (
            0x1_0000_0000,
            &[0xff, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
        ),
        (
            0x0102_0304_0506_0708,
            &[0xff, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01],
        ),
        (u64::MAX, &[0xff; 9]),
    ];
    for (value, encoding) in cases {
        let mut written = Vec::new();
        write_compact_size(&mut written, value);
        assert_eq!(written, encoding, "{value:#x}");
        let mut reader = Reader::new(&written);
        assert_eq!(read_compact_size(&mut reader), Ok(value));
        assert_eq!(reader.remaining_len(), 0);
    }
}

proptest! {
    #[test]
    fn any_compact_size_reads_back(value in any::<u64>()) {
        let mut written = Vec::new();
        write_compact_size(&mut written, value);
        let mut reader = Reader::new(&written);
        prop_assert_eq!(read_compact_size(&mut reader), Ok(value));
        prop_assert_eq!(reader.remaining_len(), 0);
    }
}
