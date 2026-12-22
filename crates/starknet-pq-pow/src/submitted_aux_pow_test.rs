use proptest::prelude::*;
use starknet_pq_primitives::{BlockHash, BoundedVec, DecodeError, Encode, decode_exact};

use super::*;
use crate::aux_pow::aux_pow_test::{
    DOGECOIN_CHAIN_ID, DOGECOIN_CHAIN_INDEX, DOGECOIN_CHAIN_MERKLE_BRANCH, DOGECOIN_COINBASE_TX,
    DOGECOIN_MERKLE_BRANCH, DOGECOIN_PARENT_HEADER, arbitrary_aux_pow, arbitrary_hashes,
    coinbase_with_script, dogecoin_aux_pow, dogecoin_block_hash, hash_from_display, hex,
};
use crate::aux_pow::{
    AuxPowError, ChainId, MAX_AUX_BRANCH_LEN, MAX_COINBASE_BRANCH_LEN, MAX_COINBASE_TX_BYTES,
    WRONG_PARENT_BLOCK_HASH, aux_commitment, expected_slot,
};
use crate::bitcoin_job::BitcoinJob;
use crate::compact_target::CompactTarget;

/// The `blockhash` of the coinbase transaction in the Dogecoin block's `auxpow` object (see
/// the fixture in `aux_pow_test.rs`): the hash of the Litecoin block it was mined on, in display
/// order.
const DOGECOIN_PARENT_BLOCK_HASH: &str =
    "c1bcdc2fe2ad6aa3fae2d6dcdd063b571b11d2eda2e3cf66773b05f843f4e3ae";

/// The fields of a proof, each as it is serialized.
#[derive(Clone)]
struct AuxPowParts {
    coinbase_tx: Vec<u8>,
    parent_block_hash: [u8; 32],
    coinbase_branch: Vec<Sha256dHash>,
    coinbase_index: u32,
    aux_branch: Vec<Sha256dHash>,
    chain_index: u32,
    bitcoin_header: [u8; BITCOIN_HEADER_BYTES],
}

impl AuxPowParts {
    /// Namecoin's serialization of `CAuxPow`, with each branch behind a one-byte count.
    fn serialize(&self) -> Vec<u8> {
        let mut bytes = self.coinbase_tx.clone();
        bytes.extend_from_slice(&self.parent_block_hash);
        push_branch(&mut bytes, &self.coinbase_branch);
        bytes.extend_from_slice(&self.coinbase_index.to_le_bytes());
        push_branch(&mut bytes, &self.aux_branch);
        bytes.extend_from_slice(&self.chain_index.to_le_bytes());
        bytes.extend_from_slice(&self.bitcoin_header);
        bytes
    }

    /// The AuxPoW these fields are, when the coinbase is serialized without a witness.
    fn aux_pow(&self) -> AuxPow {
        AuxPow {
            coinbase_tx: CoinbaseTx::new(self.coinbase_tx.clone()).expect("a coinbase"),
            coinbase_branch: BoundedVec::new(self.coinbase_branch.clone()).expect("under the cap"),
            aux_branch: BoundedVec::new(self.aux_branch.clone()).expect("under the cap"),
            chain_index: self.chain_index,
            bitcoin_header: self.bitcoin_header,
        }
    }
}

fn push_branch(bytes: &mut Vec<u8>, branch: &[Sha256dHash]) {
    bytes.push(u8::try_from(branch.len()).expect("a count under 0xfd"));
    for hash in branch {
        bytes.extend_from_slice(&hash.0);
    }
}

/// A proof with two hashes in each branch.
fn parts() -> AuxPowParts {
    AuxPowParts {
        coinbase_tx: coinbase_with_script(&[0x51; 80]),
        parent_block_hash: [0u8; 32],
        coinbase_branch: vec![Sha256dHash([1; 32]), Sha256dHash([2; 32])],
        coinbase_index: 0,
        aux_branch: vec![Sha256dHash([3; 32]), Sha256dHash([4; 32])],
        chain_index: 3,
        bitcoin_header: [7; BITCOIN_HEADER_BYTES],
    }
}

/// The Dogecoin block's proof, from the fields of its `auxpow` object.
fn dogecoin_parts() -> AuxPowParts {
    AuxPowParts {
        coinbase_tx: hex(DOGECOIN_COINBASE_TX),
        parent_block_hash: hash_from_display(DOGECOIN_PARENT_BLOCK_HASH).0,
        coinbase_branch: DOGECOIN_MERKLE_BRANCH.map(hash_from_display).to_vec(),
        coinbase_index: 0,
        aux_branch: DOGECOIN_CHAIN_MERKLE_BRANCH.map(hash_from_display).to_vec(),
        chain_index: DOGECOIN_CHAIN_INDEX,
        bitcoin_header: hex(DOGECOIN_PARENT_HEADER).try_into().expect("80 bytes"),
    }
}

/// `coinbase_tx`, which has one input, serialized with a witness of one item, `witness_item`
/// (BIP 144). The item is shorter than 0x1_0000 bytes.
fn with_witness(coinbase_tx: &[u8], witness_item: &[u8]) -> Vec<u8> {
    let (version, rest) = coinbase_tx.split_at(4);
    let (inputs_and_outputs, lock_time) = rest.split_at(rest.len() - 4);
    let mut tx = version.to_vec();
    tx.extend_from_slice(&[0x00, 0x01]);
    tx.extend_from_slice(inputs_and_outputs);
    tx.push(1);
    match u8::try_from(witness_item.len()) {
        Ok(short) if short < 0xfd => tx.push(short),
        _ => {
            tx.push(0xfd);
            let len = u16::try_from(witness_item.len()).expect("under 0x1_0000 bytes");
            tx.extend_from_slice(&len.to_le_bytes());
        }
    }
    tx.extend_from_slice(witness_item);
    tx.extend_from_slice(lock_time);
    tx
}

/// A coinbase transaction of exactly `num_bytes` bytes, at least 395: below that its last
/// script is too short for the three-byte length it is written behind.
fn coinbase_of_len(num_bytes: usize) -> Vec<u8> {
    coinbase_of_len_with_script(num_bytes, &[0x51; 80])
}

/// A coinbase transaction of exactly `num_bytes` bytes whose input script is `input_script`;
/// `num_bytes` is at least 315 more than the script's length.
fn coinbase_of_len_with_script(num_bytes: usize, input_script: &[u8]) -> Vec<u8> {
    let mut coinbase_tx = coinbase_with_script(input_script);
    // The last output's script is 3 bytes behind a one-byte length. Replace it with one that
    // fills the transaction, behind a three-byte length.
    let lock_time = coinbase_tx.split_off(coinbase_tx.len() - 4);
    coinbase_tx.truncate(coinbase_tx.len() - 4);
    let script_len = num_bytes - coinbase_tx.len() - 3 - lock_time.len();
    coinbase_tx.push(0xfd);
    coinbase_tx.extend_from_slice(&u16::try_from(script_len).expect("fits").to_le_bytes());
    coinbase_tx.extend(std::iter::repeat_n(0x6a, script_len));
    coinbase_tx.extend_from_slice(&lock_time);
    assert_eq!(coinbase_tx.len(), num_bytes);
    coinbase_tx
}

#[test]
fn a_real_dogecoin_auxpow_reads_as_the_aux_pow_of_its_block() {
    let proof = dogecoin_parts().serialize();
    assert_eq!(read_submitted_aux_pow(&proof), Ok(dogecoin_aux_pow()));
    // The recorded proof is the one encoding of its AuxPoW: the parent block's hash is the
    // hash of the header.
    assert_eq!(decode_exact::<AuxPow>(&proof), Ok(dogecoin_aux_pow()));
    assert_eq!(dogecoin_aux_pow().encode(), proof);
    // The index the block's proof names is the one the check asks for.
    assert_eq!(dogecoin_aux_pow().chain_index, DOGECOIN_CHAIN_INDEX);
    // The target of the Dogecoin block, bits 1a010be6, is far above the parent's hash.
    assert_eq!(
        dogecoin_aux_pow().check_commitment(&dogecoin_block_hash(), DOGECOIN_CHAIN_ID),
        Ok(())
    );
}

// Known answers: proofs of real merge-mined Namecoin blocks, two of mainnet and one of
// testnet, whose parent header is in Bitcoin's format, so that its work is SHA-256d as this
// chain's is. The parent header of each of the two
// mainnet vectors is the header a Bitcoin miner hashed: it meets the
// Namecoin block's target and not the harder one of its own bits, so it is the header of no
// Bitcoin block, as with most merge-mined proofs. The parent header of the testnet vector is
// a placeholder no Bitcoin miner hashed: its time and its bits are zero. Each of the three
// constants that follow is a Namecoin block's 80-byte
// header followed by its proof, as Namecoin serializes a block header. They are the
// test vectors of Electrum-NMC, the Namecoin project's light wallet: the constants of the
// same names in `electrum_nmc/electrum/tests/test_auxpow.py` of
// https://github.com/namecoin/electrum-nmc at commit
// e72f8307eebcdecc806458922adc225ef086f1b9, fetched on 2026-12-10 from
// https://raw.githubusercontent.com/namecoin/electrum-nmc/e72f8307eebcdecc806458922adc225ef086f1b9/electrum_nmc/electrum/tests/test_auxpow.py
// (SHA-256 of the file db59a0227728b0ef1dcf13c600cf35cc2c8ca610ab423efc87188db69dac4daa). A
// Namecoin node gives a block's header with its proof with `getblockheader <hash> false`; a
// current one writes zeros for the parent block's hash, where the two mainnet vectors hold
// the hash of the parent header.
const NAMECOIN_CHAIN_ID: ChainId = ChainId(1);

/// Namecoin block 37,174 (hash 65ef89dc…8b39, bits 1a242a4a): a proof with the magic bytes,
/// in a tree of 16 slots.
const NAMECOIN_HEADER_37174: &str = "01010100d681bfa4acb5e0dc772a0099ce069ae4841ee2292ba731a63ac746bde66ddc8a79ad23ebbe11a144734b56d5bba0d0fb9ee68928112eb695a342e74899b3f78138950a4f4a2a241a0000000001000000010000000000000000000000000000000000000000000000000000000000000000ffffffff3907456c696769757303f8a7022cfabe6d6d2d27ea3a0cbe9d4edcecb32f6ed254b2bd017cb1f13258c9fd040b20519cbae41000000000000000ffffffff20abdd2a000000000043410400ffc6890975ea785b450af3d4d0908303969581b3bc9f2b32172312fdd0c2e0e92285856abfc6f5abf6f79572a9084cdaf1678905dc7c00b2aa24368d90454cac283ee709000000001976a9148eafb1970e427d4d6ebb213b737b7dcdc96791e988acf974b706000000001976a91432e9b63db5ade6c81433fc1f3386d2a9d61c5ca388ac31e8c406000000001976a914b8c835af5f431a5b29f02f27f34617fab43f869d88ac5c5c1905000000001976a91438eb0cfbf241ce393845eaab98b03509b1a4f4c988ac12a99406000000001976a914a9e01ae5f2e882d018ca6c9c0b62805f419f678488ac2eafeb0e000000001976a914e5673d0aaa04d7ef76cac33443c4d65f1f9d3abd88acab8c3b06000000001976a914890ee1d550411d3a56f90785f0b50d32422685e588ac2b83040e000000001976a914d6309a28ad26747380adee68c78a82afc2e380b088ac37d85708000000001976a914cac51e198e50f78b352b7543450d4adb19a1ecb588ac7024b209000000001976a9141ba5c1c3c0916014ee18f35b2c8972d974e0c2c688ac042c9e0f000000001976a9149bc7fd00183f8007edb836e54aaa43fa7093564b88ac11a3270d000000001976a914c784d5639cba9cac3ee83b8419d0df127f814dac88ac9e1a0904000000001976a914ad9d837dd996b6f09408c48fb021f47113893e1288acb2d8b804000000001976a914773e6c68a0a90c3fa8d724a8d956d391cb2e780588acfadfa30a000000001976a91465d2028ef9a711679dd0475ee8c063e03f283b9988ac2cc7de04000000001976a914634a731a7cac60d4009e02de89adeba55b9e7c6988acf4f83704000000001976a914432c607e716ce918f4025ecd34e22149a52d66ac88acd0b63904000000001976a91467cec2520fd4a12f815f6b69601a30ba95e4e1d888aceada260b000000001976a91476ea1118754fe1c7bd7e6e5a3bbf0a58bb50793e88acebc87810000000001976a9146284a45230cf59afc7014972809b33fcd697feae88ac4bd1800e000000001976a9141c0320b4b7d9f4462176b099412804a75ce1b0c288acf71ba505000000001976a914220b8d06c0954da6d4434aac55b6478b116f0d6b88ac795db109000000001976a914c3dd52845bfba22107c21501138a0c8b04a0347588ac84e7560e000000001976a9147ac2b007faf68d60460f26884f41630a0c84bb1f88acbb4ec312000000001976a91471556a3df90c4bfe9e3b0dc1d17b96bef721c15088ac5ed1c909000000001976a9142de17c20ad4acd2eb0a6113b16a296e91dbed2e088ac585e1b04000000001976a9145e141e1a4346cfdcf9059a8d53e12fe73d9fc96188ac1400ed09000000001976a9149465fdac29b5c47b99c8d17379d0fc6d99c1e4a688ac93f00f0b000000001976a914cc48bc094901e59d9f696b4d8b5c6045006bd33188ac76bbb70c000000001976a9149eb551c3924ed46408b3616242db21b7fcc7f9a288ac39186f0a000000001976a914959ccd483cd07cb7ab9c63ae088d36833e52a29388ac0000000084db572a0c547f2d33793a50525ff96d90d46ab361f57311112400000000000005e0dd9751b7164f0bd8da996fd31d1944dd28bbba422612ae65512a021473f2f8b0edec19fc4bd2b5e0df0feaf0c35b9eed377a4c17c04bb0e7de170e42dca9c82036c3370630069cc8b763dcc4dff4e8c45d4398927baae42725218eb9c5e90c3641e824664bb1f0c6011f45bdf646049f836104449a87cb47b0a522410c6d3bcb36e428be422a5de15c00b24f0352dd8fc0d9525edf1251218ba638be00854500000000040a0000000000000000000000000000000000000000000000000000000000000002837963a2278915e751bb7f197f196b39e559867e97076564a3e3c7b28ebd65e9720db28e9dc39e9b719e7bf8955c5397701fa07683b2ab05d78932b11b965f50eb6b2eb0dc8cd70c2e6d93a25b679b0cdcbd53670aa435610d1241ccfdb57c0b0000000100000055a7bc918827dbe7d8027781d803f4b418589b7b9fc03e718a03000000000000625a3d6dc4dfb0ab25f450cd202ff3bdb074f2edde1ddb4af5217e10c9dbafb9639a0a4fd7690d1a25aeaa97";

/// Namecoin block 19,414 (hash 5fb89c3b…f1ec): its coinbase holds the root without the magic
/// bytes before it.
const NAMECOIN_HEADER_19414: &str = "010101006100f86b5cc8089123e8c3eed1d5408661b97a9acc4da490aba5fa343b9e978b5831f525a853513807f9fd2e2704cb22960e626f29ade2399adc91e4d49af0cefe2d934e69b2001b0000000001000000010000000000000000000000000000000000000000000000000000000000000000ffffffff3907456c6967697573032f65012c4d4d3d3d5fb89c3b18c27bc38d351d516177cbd3504c95ca0494cbbbbd52f2fb5f2ff1ec0100000000000000ffffffff340100000000000000434104f3726baa8091a14d31dcd3749c7f0a63d0b61270072f69aec2a107ba4b68f2b034eae71aa6f3a365f5861b83c1f489fef67197df452a970d3c2faca2cb099a83acdc65d900000000001976a914672fa694c71dbc51487015cf2053b21ac5f371a288ac79bd4604000000001976a91445147ab00338133839291502266fe389be5b4b4888ac0c439404000000001976a9142fcf7d1c9670945ea5cc614219b67f823181403488acd9f5f10a000000001976a914cd907cd4eec2aa1a10896cc9e49d52eb343a4bd988acdd5a2f04000000001976a914e8ff106e7bc09d6a230e6c59438d601814e1062f88acdd11bb09000000001976a9147735208ec688d8c8cd30ae198097a21bf3e55a9c88ac22400b04000000001976a914313f5646306492ad76409c4e686ba17f6f7307a188ac29053507000000001976a914b9c34a731b497d78f878a29eff050c14426f1bcb88ac8c983804000000001976a914cd1c308cb400b4da883c694365db23d3cc94c9ca88acb3690d00000000001976a91445079084023041ac0642fd3cc5d31b8fe848981588acc5e41e04000000001976a914af652c623045da48c22e117616d8305d05982b0088ac30e6470a000000001976a91480d9db836764688c1317808e5c62fbbcaec662e788ace48ad20a000000001976a9146a50b12a735ba630509308d88b28061153b834c988acb30cbb04000000001976a9146f67318de52ca1d2082b9bf094d08b06492c435f88ac79791d05000000001976a91470d54ff105025d9b22c7a96b7d325d17631fd99788acbc73250a000000001976a914146a63cc1e6b63e33358aeae88fb3afaf4b9783e88acd88cc70b000000001976a914977038d30db5d45910c504978b2cae32c452cc0f88ac894aac06000000001976a9140e08d60695953dcc4446bebf04c8e86a6fba044b88ac10361604000000001976a9140ae2653f585cd8c4f9175b9e2385f0139535763e88acdaa10000000000001976a914ef588d372c1bf7ede570a1e38514b959902035f988ac1478ba04000000001976a9142fdc70416f2ecb42dfa9d03e46c0c3e5309866a088acfae0b30a000000001976a9141139dad1a13049a46f8fe561dc4b6ee3693785cb88ac2fae3904000000001976a914cf4870debb2bb91753a48d6474bb3568e779d90188ac68682304000000001976a91424874579edf133c19d44154aff5f5b26989dcd5588acae983604000000001976a914286c7d6a5cbdd61784d14f2283c2115411b0b0b388acfa102c04000000001976a9140de91da760129641f3dc0747a270007ec2d2e06688ac29c39704000000001976a914476e2f81fe2a2cf473bd357ad326e5ca7539cf2188ac0c878507000000001976a914bb097d8d5f6f5f8650d91ceb6a5ff0995c068c7a88acd1137104000000001976a914dada56f3d1eacb8ef36d00d4eb5bd06449759ac988ac4f237204000000001976a914dad596aa198f76150caf3c43ae0c922bf76e011788acb5e8ed09000000001976a9145ffb72262cfd9e5e11076246c4fe51655658946188ac08753a04000000001976a9141db2707b825dc79d3081e75ff53445d18a2df6ad88ac8f0b0000000000001976a9145ff6931e4f1bce9bfd37a3f0c976d5195a8e973a88ac7c22760a000000001976a9142777969c44603d882a064e693276be0b2a552b9088ac7c5d5104000000001976a91408d0de24e73fd813151ec02344d41ac0e9660e7d88ace8e0a70b000000001976a914fc31f9e640ff5aa7334fdc181bc0fb342f2fce2388acec314b06000000001976a914ec2b24ac3b6025fca946b79a16b317c575266e2588ac34d4280d000000001976a914b44ff1af7c613f6d2af30b5e31114345c783e3c388ac141d870a000000001976a9144e34245f793c687a2aa197ecd07cd35c82098c0488ac1f2b430c000000001976a914a346c220341b7f34aae308e4e38429b21f976dcc88ac31704104000000001976a914a10aeb0d9c1cb25413e65e14175f50dde148847e88ac0fe9bb04000000001976a91467cec2520fd4a12f815f6b69601a30ba95e4e1d888acf6cf9d04000000001976a91439eb449e3cdf858e054533de91c543fff76d2ae088acde3abb04000000001976a9142e62c5bdc366b30e74896527d772846fed7f463b88ac63081504000000001976a9141d71a68b2bfc1af6842744794a460a532e9112ed88ac2d7e3504000000001976a9142753bd08abbe9991dab8632d5645798aae203fcb88ac3a2de504000000001976a914ef443310486a974a02e11631590d64785a5e42e088ac12b35604000000001976a914d225030e127be48532677cb075a21584e421a40188acb39d0700000000001976a914a954a14818bcfd39358dc48999cf6a973fbed1a988ac3a762f04000000001976a9148301704b2598306633b2dccb22495e4560261ec488acc4f65504000000001976a91421d2189694170472479470e6c9b4d22cfedba22488ac00000000fab0ef6519ac3ede4ab81a892b81f622d6d7a39fe5b0a954ce30000000000000047f52d1ef8653d3f85a94566cef62624e9df0e26282da207d3cafcaf42ebdaae60db5421958e852c8317995bfafe823e71550ff4dee1cd623a4e28d37d23857abee534922e7c44c26aaa76ec0842283d0005296bc2f39f5f861fbb2a4848f089be095e6fa7cc786d6379e97ac40eb1bbbbb5b9b537c3162ccdae4b90334e6a46100000000000000000001000000c782884057fab9d47c4279e0dd45b48831b67eed216771c606070000000000006bfb72b3f23c72356557bdea5580a1a3b6378775a35c5708d620265f7bc8b212ca2e934e5dee091ae3215b05";

/// Namecoin testnet block 233,281 (hash 5ca6bad2…9acb): a parent coinbase with no outputs, no
/// magic bytes, and zeros for the parent block's hash, as Namecoin Core itself writes a proof.
const NAMECOIN_TESTNET_HEADER_233281: &str = "04010100917ef486bdc93073ae0cb87fcb099055458376bd40ffca2c960451f17fbc43ac69f594e5808d30c0e4c7fd4546596b77abb56cf03612355c3a2ed01419fae7e17d508a5effff0f1d0000000001000000010000000000000000000000000000000000000000000000000000000000000000ffffffff29285ca6bad276325045620eb532b4008bd4220d8d6a8384ac9b1b655fcf85649acb0100000000000000ffffffff0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000000000dcdf08e5d7361bfdc6e62ce08265fb5d7680a65e4bfc7cdf52e9638f57b2d4e4000000000000000094a40000";

/// A proof alone, with no block header before it and from no block: what Namecoin Core's
/// test helper makes for the block hash 2021…3e3f (as `createauxblock`
/// prints one): the output of `finishAuxpow(*constructAuxpow(hash))` of
/// `test/functional/test_framework/auxpow.py` at tag nc32.1 of
/// https://github.com/namecoin/namecoin-core (SHA-256 of the file
/// 46ea1d4201841c2f520b872663475c5c1214f040147f5763dad619a2ad2d79d6), run on 2026-12-10 with
/// the header as the helper leaves it, not mined.
const NAMECOIN_CORE_HELPER_PROOF: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff2cfabe6d6d202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f0100000000000000ffffffff0000000000e46eb0180354bcd04dfc15f3d035a03b4659fc4a5a90a84c26092a9b3bb1311c000000000000000000000100000000000000000000000000000000000000000000000000000000000000000000002fb0d5cd80fc9ebc433b7e366868d7bfaaaf3ee8bf0997c50a08fd75633314fd000000000000000000000000";

/// A serialized Namecoin block header with its proof, split into the block's hash, as the
/// leaf its miner committed to, and the proof's bytes.
fn namecoin_block(header_with_proof: &str) -> (BlockHash, Vec<u8>) {
    let bytes = hex(header_with_proof);
    let (header, proof) = bytes.split_at(BITCOIN_HEADER_BYTES);
    (BlockHash::from(Sha256dHash::of(header).0), proof.to_vec())
}

/// The offset of the parent block's hash in `proof`, whose AuxPoW is `aux_pow`: it follows the
/// coinbase.
fn parent_block_hash_range(aux_pow: &AuxPow) -> std::ops::Range<usize> {
    let start = aux_pow.coinbase_tx.as_slice().len();
    start..start + 32
}

#[test]
fn a_real_namecoin_proof_reads_passes_its_check_and_is_written_back_byte_for_byte() {
    let (block_hash, proof) = namecoin_block(NAMECOIN_HEADER_37174);
    assert_eq!(
        block_hash,
        BlockHash::from(
            hash_from_display("65ef89dc3da0c0df9b3d5309f89dd2eaceb81227605ead903d8ef6619d328b39").0
        )
    );
    assert_eq!(proof.len(), 1_648);
    let aux_pow = read_submitted_aux_pow(&proof).unwrap();
    assert_eq!(aux_pow.coinbase_tx.as_slice().len(), 1_238);
    assert_eq!(aux_pow.coinbase_tx.as_slice(), &proof[..1_238]);
    assert_eq!(aux_pow.coinbase_branch.len(), 5);
    assert_eq!(aux_pow.aux_branch.len(), 4);
    assert_eq!(aux_pow.chain_index, 11);
    assert_eq!(
        aux_pow.bitcoin_header[..],
        proof[proof.len() - BITCOIN_HEADER_BYTES..]
    );
    // The parent header's hash, 0000000000002411…db84.
    assert_eq!(
        Sha256dHash::of(&aux_pow.bitcoin_header),
        hash_from_display("00000000000024111173f561b36ad4906df95f52503a79332d7f540c2a57db84")
    );

    // The coinbase records a tree of 16 slots, the size of a branch of 4, and the slot nonce 0.
    let commitment = aux_commitment(aux_pow.coinbase_tx.input_script()).unwrap();
    assert_eq!((commitment.tree_size, commitment.slot_nonce), (16, 0));
    assert_eq!(expected_slot(0, NAMECOIN_CHAIN_ID, 4), 11);

    // The Namecoin block's own target, which the parent's hash is just under.
    let target = CompactTarget::from_bits(0x1a24_2a4a).unwrap();
    assert_eq!(
        aux_pow.check(&block_hash, NAMECOIN_CHAIN_ID, target),
        Ok(())
    );
    // The parent's hash starts 241111 73: the compact target 241112 is the hardest it meets,
    // and under the next, 241111, the same proof lacks the work.
    let hardest_met = CompactTarget::from_bits(0x1a24_1112).unwrap();
    assert_eq!(
        aux_pow.check(&block_hash, NAMECOIN_CHAIN_ID, hardest_met),
        Ok(())
    );
    let harder = CompactTarget::from_bits(0x1a24_1111).unwrap();
    assert_eq!(
        aux_pow.check(&block_hash, NAMECOIN_CHAIN_ID, harder),
        Err(AuxPowError::WorkNotMet)
    );
    // It is the proof of this block on this chain alone.
    assert_eq!(
        aux_pow.check(&block_hash, DOGECOIN_CHAIN_ID, target),
        Err(AuxPowError::WrongAuxRoot)
    );
    assert_eq!(
        aux_pow.check(&BlockHash::from([0x11; 32]), NAMECOIN_CHAIN_ID, target),
        Err(AuxPowError::WrongAuxRoot)
    );
    // The slot it names is Namecoin's alone in that tree.
    let named_elsewhere = AuxPow {
        chain_index: 10,
        ..aux_pow.clone()
    };
    assert_eq!(
        named_elsewhere.check(&block_hash, NAMECOIN_CHAIN_ID, target),
        Err(AuxPowError::WrongChainIndex)
    );

    // The block's proof, as its chain holds it, is the one encoding of its AuxPoW.
    assert_eq!(aux_pow.encode(), proof);
    assert_eq!(decode_exact::<AuxPow>(&proof), Ok(aux_pow));
}

#[test]
fn a_real_namecoin_proof_without_the_magic_bytes_reads_and_fails_the_check() {
    let (block_hash, proof) = namecoin_block(NAMECOIN_HEADER_19414);
    assert_eq!(
        block_hash,
        BlockHash::from(
            hash_from_display("5fb89c3b18c27bc38d351d516177cbd3504c95ca0494cbbbbd52f2fb5f2ff1ec").0
        )
    );
    assert_eq!(proof.len(), 2_168);
    let aux_pow = read_submitted_aux_pow(&proof).unwrap();
    assert_eq!(aux_pow.coinbase_tx.as_slice(), &proof[..1_918]);
    assert_eq!(aux_pow.coinbase_branch.len(), 4);
    assert_eq!(aux_pow.aux_branch.len(), 0);
    assert_eq!(aux_pow.chain_index, 0);
    // Namecoin accepts this proof, whose root is within the first 20 bytes of the script. An
    // AuxPoW requires the magic bytes (design 6.1).
    assert_eq!(
        aux_pow.check_commitment(&block_hash, NAMECOIN_CHAIN_ID),
        Err(AuxPowError::NoMagic)
    );
    // The encoding asks for no commitment: the block's proof is its AuxPoW's.
    assert_eq!(aux_pow.encode(), proof);
    assert_eq!(decode_exact::<AuxPow>(&proof), Ok(aux_pow));
}

#[test]
fn a_real_proof_with_a_zero_parent_block_hash_and_no_outputs_reads() {
    let (block_hash, proof) = namecoin_block(NAMECOIN_TESTNET_HEADER_233281);
    assert_eq!(
        block_hash,
        BlockHash::from(
            hash_from_display("5ca6bad276325045620eb532b4008bd4220d8d6a8384ac9b1b655fcf85649acb").0
        )
    );
    assert_eq!(proof.len(), 214);
    let aux_pow = read_submitted_aux_pow(&proof).unwrap();
    assert_eq!(aux_pow.coinbase_tx.as_slice(), &proof[..92]);
    assert_eq!(aux_pow.coinbase_branch.len(), 0);
    assert_eq!(aux_pow.aux_branch.len(), 0);
    assert_eq!(aux_pow.chain_index, 0);
    assert_eq!(
        aux_pow.check_commitment(&block_hash, NAMECOIN_CHAIN_ID),
        Err(AuxPowError::NoMagic)
    );
    // Zeros where the helper of Namecoin Core's tests writes a hash: the field is read and
    // dropped, whatever it is.
    let hash_range = parent_block_hash_range(&aux_pow);
    assert_eq!(proof[hash_range.clone()], [0; 32]);
    // An AuxPoW's own decoding refuses the zeros, and its encoding has the header's hash there
    // and differs in nothing else.
    assert_eq!(
        decode_exact::<AuxPow>(&proof),
        Err(DecodeError::Invalid {
            type_name: "AuxPow",
            reason: WRONG_PARENT_BLOCK_HASH,
        })
    );
    let mut with_the_header_hash = proof;
    with_the_header_hash[hash_range].copy_from_slice(&aux_pow.parent_block_hash().0);
    assert_eq!(aux_pow.encode(), with_the_header_hash);
}

#[test]
fn the_proof_of_namecoin_cores_test_helper_reads_and_commits_to_its_block() {
    let proof = hex(NAMECOIN_CORE_HELPER_PROOF);
    assert_eq!(proof.len(), 217);
    let aux_pow = read_submitted_aux_pow(&proof).unwrap();
    assert_eq!(aux_pow.coinbase_tx.as_slice(), &proof[..95]);
    assert_eq!(aux_pow.coinbase_branch.len(), 0);
    assert_eq!(aux_pow.aux_branch.len(), 0);
    assert_eq!(aux_pow.chain_index, 0);
    // The helper writes the hash in the coinbase as `createauxblock` prints it, which is
    // the reverse of the bytes that are hashed.
    let mut block_hash_bytes: [u8; 32] =
        std::array::from_fn(|index| 0x20 + u8::try_from(index).unwrap());
    block_hash_bytes.reverse();
    let block_hash = BlockHash::from(block_hash_bytes);
    // A tree of one leaf has the same slot for every chain.
    for chain_id in [NAMECOIN_CHAIN_ID, DOGECOIN_CHAIN_ID, ChainId(0x5350)] {
        assert_eq!(aux_pow.check_commitment(&block_hash, chain_id), Ok(()));
    }
    assert_eq!(
        aux_pow.check_commitment(&BlockHash::from([0x20; 32]), NAMECOIN_CHAIN_ID),
        Err(AuxPowError::WrongAuxRoot)
    );
    // The helper writes the parent block's hash in display order, the reverse of the header's
    // hash, and differs from a written proof in nothing else.
    let hash_range = parent_block_hash_range(&aux_pow);
    let header_hash = Sha256dHash::of(&aux_pow.bitcoin_header);
    let mut header_hash_reversed = header_hash.0;
    header_hash_reversed.reverse();
    assert_eq!(proof[hash_range.clone()], header_hash_reversed);
    let mut with_the_header_hash = proof.clone();
    with_the_header_hash[hash_range].copy_from_slice(&header_hash.0);
    assert_eq!(aux_pow.encode(), with_the_header_hash);
    assert_eq!(
        decode_exact::<AuxPow>(&proof),
        Err(DecodeError::Invalid {
            type_name: "AuxPow",
            reason: WRONG_PARENT_BLOCK_HASH,
        })
    );
}

#[test]
fn a_proof_reads_as_its_aux_pow() {
    assert_eq!(
        read_submitted_aux_pow(&parts().serialize()),
        Ok(parts().aux_pow())
    );
}

#[test]
fn empty_branches_are_read() {
    let alone = AuxPowParts {
        coinbase_branch: vec![],
        aux_branch: vec![],
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&alone.serialize()),
        Ok(alone.aux_pow())
    );
}

#[test]
fn a_coinbase_with_a_witness_is_kept_without_it() {
    let with_witness = AuxPowParts {
        coinbase_tx: with_witness(&parts().coinbase_tx, &[0u8; 32]),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&with_witness.serialize()),
        Ok(parts().aux_pow())
    );
}

#[test]
fn a_witness_marker_without_its_flag_is_refused() {
    let mut coinbase_tx = with_witness(&parts().coinbase_tx, &[0u8; 32]);
    assert_eq!(coinbase_tx[4..6], [0x00, 0x01]);
    for flag in [0x00, 0x02, 0xff] {
        coinbase_tx[5] = flag;
        let proof = AuxPowParts {
            coinbase_tx: coinbase_tx.clone(),
            ..parts()
        };
        assert_eq!(
            read_submitted_aux_pow(&proof.serialize()),
            Err(SubmittedAuxPowError::WitnessFlag)
        );
    }
}

#[test]
fn a_witness_in_which_no_input_has_an_item_is_refused() {
    // The marker and the flag, then no item for the coinbase's one input.
    let without_witness = parts().coinbase_tx;
    let (version, rest) = without_witness.split_at(4);
    let (inputs_and_outputs, lock_time) = rest.split_at(rest.len() - 4);
    let mut coinbase_tx = version.to_vec();
    coinbase_tx.extend_from_slice(&[0x00, 0x01]);
    coinbase_tx.extend_from_slice(inputs_and_outputs);
    coinbase_tx.push(0);
    coinbase_tx.extend_from_slice(lock_time);
    let no_item = AuxPowParts {
        coinbase_tx,
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&no_item.serialize()),
        Err(SubmittedAuxPowError::SuperfluousWitness)
    );

    // One item, though it is empty, is a witness.
    let empty_item = AuxPowParts {
        coinbase_tx: with_witness(&parts().coinbase_tx, &[]),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&empty_item.serialize()),
        Ok(parts().aux_pow())
    );
}

#[test]
fn the_parent_block_hash_is_dropped_and_the_chain_index_is_kept_as_written() {
    let other = AuxPowParts {
        parent_block_hash: [0xab; 32],
        chain_index: u32::MAX,
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&other.serialize()),
        Ok(AuxPow {
            chain_index: u32::MAX,
            ..parts().aux_pow()
        })
    );
    assert_eq!(
        read_submitted_aux_pow(&parts().serialize()),
        Ok(parts().aux_pow())
    );
    assert_eq!(parts().aux_pow().chain_index, 3);
    // The index is four bytes, little-endian, before the header.
    let low_byte = AuxPowParts {
        chain_index: 0x0403_0201,
        ..parts()
    };
    let bytes = low_byte.serialize();
    let index_offset = bytes.len() - BITCOIN_HEADER_BYTES - 4;
    assert_eq!(bytes[index_offset..index_offset + 4], [1, 2, 3, 4]);
    assert_eq!(
        read_submitted_aux_pow(&bytes).map(|aux_pow| aux_pow.chain_index),
        Ok(0x0403_0201)
    );
}

#[test]
fn a_proof_as_a_pool_sends_it_reads_as_the_aux_pow_whose_encoding_is_its_canonical_form() {
    // A hash that is not the header's, and a coinbase with its witness.
    let sent = AuxPowParts {
        parent_block_hash: [0xab; 32],
        coinbase_tx: with_witness(&parts().coinbase_tx, &[0u8; 32]),
        ..parts()
    };
    let aux_pow = read_submitted_aux_pow(&sent.serialize()).unwrap();
    assert_eq!(aux_pow, parts().aux_pow());
    let canonical = AuxPowParts {
        parent_block_hash: Sha256dHash::of(&parts().bitcoin_header).0,
        ..parts()
    }
    .serialize();
    assert_eq!(aux_pow.encode(), canonical);
    // An AuxPoW's own decoding takes the canonical form and not what was sent.
    assert_eq!(decode_exact::<AuxPow>(&canonical), Ok(aux_pow));
    assert_eq!(
        decode_exact::<AuxPow>(&sent.serialize()),
        Err(DecodeError::Invalid {
            type_name: "AuxPow",
            reason: "the coinbase transaction is serialized with a witness",
        })
    );
    // A proof that is sent in the canonical form is kept byte for byte.
    assert_eq!(
        read_submitted_aux_pow(&canonical).map(|aux_pow| aux_pow.encode()),
        Ok(canonical)
    );
}

#[test]
fn a_transaction_that_is_no_coinbase_is_refused() {
    let coinbase_tx = parts().coinbase_tx;
    // Offset 4 is the count of inputs; offsets 5..37 are the previous transaction.
    let mut spends_a_tx = coinbase_tx.clone();
    spends_a_tx[5] = 1;
    let spends = AuxPowParts {
        coinbase_tx: spends_a_tx.clone(),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&spends.serialize()),
        Err(SubmittedAuxPowError::NotACoinbase(
            CoinbaseError::PreviousOutputNotNull
        ))
    );
    // The same behind a witness.
    let spends_with_witness = AuxPowParts {
        coinbase_tx: with_witness(&spends_a_tx, &[0u8; 32]),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&spends_with_witness.serialize()),
        Err(SubmittedAuxPowError::NotACoinbase(
            CoinbaseError::PreviousOutputNotNull
        ))
    );
    // A second input, with the 41 bytes it takes: an outpoint, an empty script, a sequence.
    let mut two_inputs = coinbase_tx[..4].to_vec();
    two_inputs.push(2);
    two_inputs.extend_from_slice(&[0u8; 41]);
    two_inputs.extend_from_slice(&coinbase_tx[5..]);
    let two = AuxPowParts {
        coinbase_tx: two_inputs,
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&two.serialize()),
        Err(SubmittedAuxPowError::NotACoinbase(
            CoinbaseError::NotOneInput
        ))
    );
    // Bytes that are not one proof are that first, whatever their transaction.
    let mut cut = spends.serialize();
    cut.pop();
    assert_eq!(
        read_submitted_aux_pow(&cut),
        Err(SubmittedAuxPowError::Truncated)
    );
    let mut trailing = spends.serialize();
    trailing.push(0);
    assert_eq!(
        read_submitted_aux_pow(&trailing),
        Err(SubmittedAuxPowError::TrailingBytes)
    );
    let short = AuxPowParts {
        coinbase_tx: coinbase_with_script(&[0x01]),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&short.serialize()),
        Err(SubmittedAuxPowError::NotACoinbase(
            CoinbaseError::NotLongerThanAMerkleNode
        ))
    );
}

#[test]
fn a_coinbase_that_is_not_first_is_refused() {
    for coinbase_index in [1, 2, u32::MAX] {
        let proof = AuxPowParts {
            coinbase_index,
            ..parts()
        };
        assert_eq!(
            read_submitted_aux_pow(&proof.serialize()),
            Err(SubmittedAuxPowError::CoinbaseNotFirst)
        );
    }
}

#[test]
fn a_proof_cut_short_is_refused() {
    for proof in [
        parts().serialize(),
        AuxPowParts {
            coinbase_tx: with_witness(&parts().coinbase_tx, &[0u8; 32]),
            ..parts()
        }
        .serialize(),
    ] {
        for len in 0..proof.len() {
            assert_eq!(
                read_submitted_aux_pow(&proof[..len]),
                Err(SubmittedAuxPowError::Truncated),
                "cut to {len} bytes"
            );
        }
    }
}

#[test]
fn bytes_after_a_proof_are_refused() {
    let mut proof = parts().serialize();
    proof.push(0);
    assert_eq!(
        read_submitted_aux_pow(&proof),
        Err(SubmittedAuxPowError::TrailingBytes)
    );
}

#[test]
fn branches_are_read_up_to_their_caps() {
    let full = AuxPowParts {
        coinbase_branch: vec![Sha256dHash([1; 32]); MAX_COINBASE_BRANCH_LEN],
        aux_branch: vec![Sha256dHash([3; 32]); MAX_AUX_BRANCH_LEN],
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&full.serialize()),
        Ok(full.aux_pow())
    );

    let coinbase_branch_over = AuxPowParts {
        coinbase_branch: vec![Sha256dHash([1; 32]); MAX_COINBASE_BRANCH_LEN + 1],
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&coinbase_branch_over.serialize()),
        Err(SubmittedAuxPowError::CoinbaseBranchTooLong)
    );
    let aux_branch_over = AuxPowParts {
        aux_branch: vec![Sha256dHash([3; 32]); MAX_AUX_BRANCH_LEN + 1],
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&aux_branch_over.serialize()),
        Err(SubmittedAuxPowError::AuxBranchTooLong)
    );
}

#[test]
fn a_branch_count_is_refused_before_its_hashes_are_read() {
    // A count of 2^64 - 1 with no hash behind it: the cap answers, not the missing bytes.
    let mut proof = parts().coinbase_tx;
    proof.extend_from_slice(&[0u8; 32]);
    proof.push(0xff);
    proof.extend_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(
        read_submitted_aux_pow(&proof),
        Err(SubmittedAuxPowError::CoinbaseBranchTooLong)
    );
}

#[test]
fn a_count_in_a_longer_encoding_is_refused() {
    // The coinbase branch's count, 2, written in three bytes.
    let serialized = parts().serialize();
    let count_offset = parts().coinbase_tx.len() + 32;
    assert_eq!(serialized[count_offset], 2);
    let mut proof = serialized[..count_offset].to_vec();
    proof.extend_from_slice(&[0xfd, 0x02, 0x00]);
    proof.extend_from_slice(&serialized[count_offset + 1..]);
    assert_eq!(
        read_submitted_aux_pow(&proof),
        Err(SubmittedAuxPowError::NonCanonicalLength)
    );
}

#[test]
fn a_coinbase_is_read_up_to_the_cap_of_an_aux_pow() {
    let largest = AuxPowParts {
        coinbase_tx: coinbase_of_len(MAX_COINBASE_TX_BYTES),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&largest.serialize()),
        Ok(largest.aux_pow())
    );

    let over = AuxPowParts {
        coinbase_tx: coinbase_of_len(MAX_COINBASE_TX_BYTES + 1),
        ..parts()
    };
    assert_eq!(
        read_submitted_aux_pow(&over.serialize()),
        Err(SubmittedAuxPowError::CoinbaseTooLong)
    );
}

#[test]
fn a_proof_is_read_up_to_its_cap() {
    // A witness item sized so that the proof is exactly the cap, then one byte more.
    let proof_len = |witness_item_len: usize| {
        AuxPowParts {
            coinbase_tx: with_witness(&parts().coinbase_tx, &vec![0u8; witness_item_len]),
            ..parts()
        }
        .serialize()
        .len()
    };
    // An item of 0xfd bytes or more has its length in three bytes.
    let witness_item_len = MAX_SUBMITTED_AUX_POW_BYTES - (proof_len(0xfd) - 0xfd);
    for (extra, expected) in [
        (0, Ok(parts().aux_pow())),
        (1, Err(SubmittedAuxPowError::TooLong)),
    ] {
        let proof = AuxPowParts {
            coinbase_tx: with_witness(&parts().coinbase_tx, &vec![0u8; witness_item_len + extra]),
            ..parts()
        }
        .serialize();
        assert_eq!(proof.len(), MAX_SUBMITTED_AUX_POW_BYTES + extra);
        assert_eq!(read_submitted_aux_pow(&proof), expected);
    }
}

#[test]
fn the_aux_pow_of_a_mining_job_is_encoded_with_empty_branches_and_reads_back() {
    let block_hash = BlockHash::from([0x11; 32]);
    let aux_pow = BitcoinJob::new(&block_hash, 9).unwrap().aux_pow(1_234);
    let written = AuxPowParts {
        coinbase_tx: aux_pow.coinbase_tx.as_slice().to_vec(),
        parent_block_hash: Sha256dHash::of(&aux_pow.bitcoin_header).0,
        coinbase_branch: Vec::new(),
        coinbase_index: 0,
        aux_branch: Vec::new(),
        // A tree of one leaf has one slot.
        chain_index: 0,
        bitcoin_header: aux_pow.bitcoin_header,
    };
    assert_eq!(aux_pow.encode(), written.serialize());
    let read = read_submitted_aux_pow(&aux_pow.encode()).unwrap();
    assert_eq!(read, aux_pow);
    assert_eq!(read.check_commitment(&block_hash, ChainId(0x5350)), Ok(()));
}

#[test]
fn the_largest_aux_pow_is_under_the_cap_of_a_submitted_proof_and_reads_back() {
    let aux_pow = AuxPow {
        coinbase_tx: CoinbaseTx::new(coinbase_of_len(MAX_COINBASE_TX_BYTES)).unwrap(),
        coinbase_branch: BoundedVec::new(vec![Sha256dHash([1; 32]); MAX_COINBASE_BRANCH_LEN])
            .unwrap(),
        aux_branch: BoundedVec::new(vec![Sha256dHash([3; 32]); MAX_AUX_BRANCH_LEN]).unwrap(),
        chain_index: u32::MAX,
        bitcoin_header: [7; BITCOIN_HEADER_BYTES],
    };
    let encoded = aux_pow.encode();
    assert_eq!(encoded.len(), AuxPow::MAX_ENCODED_BYTES);
    assert!(encoded.len() <= MAX_SUBMITTED_AUX_POW_BYTES);
    assert_eq!(read_submitted_aux_pow(&encoded), Ok(aux_pow));
}

proptest! {
    /// Whatever a pool sends for a proof, in the parent block's hash and with or without the
    /// coinbase's witness, it reads as one AuxPoW, whose encoding an AuxPoW's own decoding
    /// accepts and which reads as itself.
    #[test]
    fn any_aux_pow_reads_back_from_its_proof(
        input_script in prop::collection::vec(any::<u8>(), 2..=200),
        witness_item in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
        parent_block_hash in any::<[u8; 32]>(),
        coinbase_branch in arbitrary_hashes(MAX_COINBASE_BRANCH_LEN),
        aux_branch in arbitrary_hashes(MAX_AUX_BRANCH_LEN),
        chain_index in any::<u32>(),
        header_seed in any::<[u8; 32]>(),
    ) {
        let mut bitcoin_header = [0u8; BITCOIN_HEADER_BYTES];
        bitcoin_header[..32].copy_from_slice(&header_seed);
        bitcoin_header[48..].copy_from_slice(&header_seed);
        let without_witness = AuxPowParts {
            coinbase_tx: coinbase_with_script(&input_script),
            parent_block_hash,
            coinbase_branch,
            coinbase_index: 0,
            aux_branch,
            chain_index,
            bitcoin_header,
        };
        let sent = match &witness_item {
            Some(witness_item) => AuxPowParts {
                coinbase_tx: with_witness(&without_witness.coinbase_tx, witness_item),
                ..without_witness.clone()
            },
            None => without_witness.clone(),
        };
        let aux_pow = read_submitted_aux_pow(&sent.serialize()).unwrap();
        prop_assert_eq!(&aux_pow, &without_witness.aux_pow());
        let canonical = aux_pow.encode();
        prop_assert_eq!(decode_exact::<AuxPow>(&canonical), Ok(aux_pow.clone()));
        prop_assert_eq!(read_submitted_aux_pow(&canonical), Ok(aux_pow));
        // The canonical form of what was sent is what was sent, but for the hash.
        let with_the_header_hash = AuxPowParts {
            parent_block_hash: Sha256dHash::of(&bitcoin_header).0,
            ..without_witness
        };
        prop_assert_eq!(canonical, with_the_header_hash.serialize());
    }

    /// The loose reading takes every encoding of an AuxPoW, and gives the AuxPoW.
    #[test]
    fn the_encoding_of_any_aux_pow_reads_as_the_aux_pow(
        aux_pow in arbitrary_aux_pow(),
    ) {
        prop_assert_eq!(read_submitted_aux_pow(&aux_pow.encode()), Ok(aux_pow));
    }

    #[test]
    fn no_bytes_make_the_reader_panic(bytes in prop::collection::vec(any::<u8>(), 0..=600)) {
        // Whatever the answer, it is an answer.
        let _ = read_submitted_aux_pow(&bytes);
    }
}
