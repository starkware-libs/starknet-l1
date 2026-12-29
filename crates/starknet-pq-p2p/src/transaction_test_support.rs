//! Builders for signed transactions in tests across the crate. Test accounts use
//! SLH-BLAKE2s-128s, the scheme the proofs cover.
//!
//! Deriving a key of that scheme takes hundreds of thousands of hashes and signing takes
//! millions, and both are deterministic. So only signing derives a key: the accounts'
//! addresses are read from a table ([`PINNED_ADDRESSES`]), which one test checks against the
//! keys. And a test process derives each key it signs with once and signs each transaction
//! hash once per key, with later calls answered by the same bytes: a property test that
//! builds the same transactions in every case signs them once.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use starknet_pq_ledger_core::{
    Authorization, ChainId, GasAmount, GasPrice, KeyHash, PublicKey, RoleLists, SigningKey,
    TransactionVersion, TripletIndex,
    inclusion_gas::{self, InclusionGasContext},
};

use super::*;
use crate::hash::{Address, Digest, TxHash};
use starknet_pq_ledger_core::{
    AccountPolicy, AccountPolicyState, BoundedVec, Delay, LogicalKey, Triplet,
};

/// The network of the test transactions: the one of the test config.
pub(crate) const TEST_NETWORK: ChainId = ChainId::DEVNET;

pub(crate) const TEST_SCHEME: SignatureScheme = SignatureScheme::SlhBlake2s128s;
/// The signing key of test account `seed`, derived on the first call.
pub(crate) fn signing_key(seed: u8) -> &'static SigningKey {
    static SIGNING_KEYS: [OnceLock<SigningKey>; 256] = [const { OnceLock::new() }; 256];
    SIGNING_KEYS[usize::from(seed)].get_or_init(|| SigningKey::slh_blake2s_128s(&[seed; 48]))
}

/// Test account `signer`'s authorization of the transaction with hash `tx_hash`, signed on
/// the first call for the pair.
fn authorization_by(signer: u8, tx_hash: TxHash) -> Authorization {
    static AUTHORIZATIONS: Mutex<Option<HashMap<(u8, TxHash), Authorization>>> = Mutex::new(None);
    if let Some(authorization) = AUTHORIZATIONS
        .lock()
        .expect("no test panics holding the table")
        .get_or_insert_default()
        .get(&(signer, tx_hash))
    {
        return authorization.clone();
    }
    // Signed outside the lock, so tests of one process sign in parallel.
    let authorization = signing_key(signer).authorize_tx(&tx_hash);
    AUTHORIZATIONS
        .lock()
        .expect("no test panics holding the table")
        .get_or_insert_default()
        .insert((signer, tx_hash), authorization.clone());
    authorization
}

/// The key hashes of the test accounts the crate's tests name, as `(seed, key hash hex)`:
/// the hash of the public key of [`signing_key`] of each seed, which
/// `the_pinned_key_hashes_are_the_keys` in `transaction_test.rs` derives and compares.
#[rustfmt::skip]
pub(crate) const PINNED_KEY_HASHES: &[(u8, &str)] = &[
    (1, "75e91527cdda232d38a1e48d19fcf8f4ca1becd044343f0458c750fa8cb166ee"),
    (2, "4eaa2001110e37631fe0961d72d21f5959fe36db4bc11f92ae5a1c605ffe84b3"),
    (3, "877bd109ee4a6a884bca3c50244e791bd60cb6b9c5ed5255e10dca2e8f9c99ca"),
    (4, "999be21ef206408ee77ec38edd1d2793db14b9e11a6b6a0856f0487ddcd699e2"),
    (5, "25e9c8f1e2795a7b1813179b4fc01f8ddf1cf2cac4b18cd3338ffab4061e201f"),
    (6, "75448cad9fe42da4df85a23572fe84b1c7a4aae7f58c33097b74ed8079ce86f9"),
    (7, "4526d11d4c24ae87dcd0fa3f2863dc55895bee7950a2e94c7041a8c08e8704af"),
    (8, "466cc99389f63cd23c5125d5da88ed8c427620e5b81dcf246ece9b89570675a0"),
    (9, "507c0a92ac9351f68aaa481d154fd15e62c8a7df7e32ef066e66d850f2ed9eda"),
    (10, "87f9b3c51a42e8333e8883925d2eb6e6ce7d1b286c0ba77fac208791797ab389"),
    (11, "f44f4ec1c530c410fb0d20a216ee5e922e57e787d55340ef32e6d48ab08d4a05"),
    (12, "888b2f83114e2076b9a53fbf7fd63998d7f1eeb5df7af74d243e69e3d1902208"),
    (13, "bd5056f847808f99bff1388afda697cda1e8f3dfa30c45b13e20eca0230e7f53"),
    (14, "1237d220ef4de6a97a890e37e2f347be43d3000b0223aaa689a0007654e7f86f"),
    (15, "26492142667b7dcec2bb0336375122e4da2c4c5e3aba5760c5fa8c3034b42b03"),
    (16, "d567bb317fd0648292d36be7e646a855a9e083026c36bdeccf635f85a85f4854"),
    (17, "c7c17a178cba51437e64792be720cca03e1c963c0ee8c76c5eedece1729be9ed"),
    (18, "38b2bf8326ecd79721a10b36e4b9955600d97a3e5f106ff78fdf2728ff7a29d7"),
    (19, "e1c22492121862130c3fd53d6e03847a071807c77c0ea09e0ae127c3830be8a2"),
    (20, "a3f3c7d299d4c494e6bcdfe1799fba35891ca1e6fc11892d72574a8aa676017e"),
    (21, "8ce66c2de6c15774607869ef240c52126551451c778b0da2d9432ba568a9efdc"),
    (22, "10a79ebe3303092fa4f52e5a21cc584877ab43af55937423438a0700f1c55301"),
    (23, "f863741568aca516fb5efa0b7204c8faa67ca1ab0de5fdd27bed73fd7ea29eba"),
    (24, "94be1d818c76ef598fed67c93823abd55a0b90a980f9211bc89db969eae15fd9"),
    (25, "6c6081da59ab85946470d4de7dba46d1e52c5b596643371e861645e391038918"),
    (26, "4cb5130c0f3edc980bc370be45db9536f0132cf26d088b07afb37982bee2b10e"),
    (27, "1038112e9e7f29fadf67e4519d3e181cf5c5cd6891eb7a846b7cfff0e87c65f7"),
    (28, "8a71dfb49f34601b9e7d7163d045b5ecf6268135054c80aa1881753b236e41ba"),
    (29, "954f84d54092b790b18598cc2f262e1ed27ff9eddb9153b0306f76ae5d6ca84b"),
    (30, "69080b23547b5f3e6a9d21b5146b95db1907f958dd39c119bc406a614c1454c1"),
    (31, "f4f990b6bfc4522f6e4ef39ccedf90adf8d7558e7f97c19f9c81bd64357b467b"),
    (32, "35fb9d32114e581845c53e6597c8ef3d61abee582947c01ba03219e1a9b58c83"),
    (33, "cd6b2879e58ff0cb6b00018bab07fe08e6bfd7995f93927d954d067610d32191"),
    (34, "803c4da82dc50eec237d9b5aaf70ef8181e1f369badea49d605928b09b522233"),
    (35, "2387bd764481aea5438df4c86b6f0f447005efa1548d031f0178e288f4477984"),
    (36, "87bfb1ac75f006e4b8c45ed56996eb6b3cc93c63457c654d413239e54460c653"),
    (37, "ad903d59fb0a75751ca3d9f9695df30e5616d6276cb5c0f2f8c26c6c8fc76c7c"),
    (38, "5a098230af5ae984b83bbaf087c906130b10fc2d22e1bfad55d366b9518848d4"),
    (39, "660ccf2438b42c1d4d8bd7eebf8457def3cb3e6b6c3b48bfeda82b5af9bab59d"),
    (40, "fc8128e57853ccb93c493e0c2a2a515b3fc441e2f1d0e159bdf72904b1485b8a"),
    (50, "f732a4efd5a00cc7e04708c7faa885bb3796598fe0d6ba10424be4e9c36fa932"),
    (77, "47581d94170dbbe6a2c664dfbf38c66f213a63c3b8dfb47340e2b3a0e3da2116"),
    (200, "7c69c5d1c25483132a247e336b4bbc0c90461ee773d78f356c08076e619c5c81"),
];

/// The hashes of `keys`, in their order: what a test compares with the keys a transaction
/// list's entry holds.
pub(crate) fn key_hashes(keys: &[PublicKey]) -> Vec<KeyHash> {
    keys.iter().map(PublicKey::key_hash).collect()
}

/// The hash of the key of test account `seed`, the key of [`signing_key`] of `seed`. Read
/// from [`PINNED_KEY_HASHES`] without deriving the key; a seed the table does not hold has
/// its key derived.
pub(crate) fn key_hash(seed: u8) -> KeyHash {
    let Some((_, key_hash_hex)) = PINNED_KEY_HASHES
        .iter()
        .find(|(pinned_seed, _)| *pinned_seed == seed)
    else {
        return signing_key(seed).public_key().key_hash();
    };
    assert_eq!(key_hash_hex.len(), 64, "a key hash is 32 bytes");
    let mut bytes = [0; 32];
    let (digit_pairs, _) = key_hash_hex.as_bytes().as_chunks::<2>();
    for (byte, digits) in bytes.iter_mut().zip(digit_pairs) {
        let digits = std::str::from_utf8(digits).expect("the table is ASCII");
        *byte = u8::from_str_radix(digits, 16).expect("the table is hex");
    }
    KeyHash(Digest(bytes))
}

/// The address of test account `seed`: the hash of its one key, so with no policy row
/// the account has the initial policy of that key.
pub(crate) fn address(seed: u8) -> Address {
    Address(key_hash(seed).0)
}

pub(crate) fn first_row() -> TripletIndex {
    TripletIndex::new(0).unwrap()
}

pub(crate) fn configured(policy: AccountPolicy) -> AccountPolicyState {
    AccountPolicyState::request(None, policy, first_row(), true, 0, |_| unreachable!()).unwrap()
}

pub(crate) fn policy(seeds: &[u8], delay: Delay, watchers: Vec<Address>) -> AccountPolicy {
    let keys = seeds
        .iter()
        .map(|&seed| LogicalKey::new(signing_key(seed).public_key().clone(), None).unwrap())
        .collect();
    let row = Triplet::new(false, 1, delay).unwrap();
    AccountPolicy::new(
        BoundedVec::new(keys).unwrap(),
        BoundedVec::new(vec![row]).unwrap(),
        BoundedVec::new(vec![row]).unwrap(),
        None,
        BoundedVec::new(watchers).unwrap(),
        Some(1),
        None,
    )
    .unwrap()
}

pub(crate) fn body(from: u8, nonce: u64, price: u128, to: u8, amount: u128) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: address(from),
        nonce: Nonce(nonce),
        price: GasPrice(price),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![Transfer {
                recipient: address(to),
                amount: Amount(amount),
            }])
            .unwrap(),
        },
        metadata: None,
    }
}

/// `body` signed by test account `signer` as the owner, with no custody authorization.
pub(crate) fn signed_by(signer: u8, body: TxBody) -> Transaction {
    let owner = authorization_by(signer, body.tx_hash(TEST_NETWORK));
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

/// A transaction of account `from` paying `amount` to account `to`, signed by `from`.
pub(crate) fn transaction(from: u8, nonce: u64, price: u128, to: u8, amount: u128) -> Transaction {
    signed_by(from, body(from, nonce, price, to, amount))
}

/// `body` under a signature of its sender's that is on another transaction: the key is
/// the sender's, the signature does not verify.
pub(crate) fn forged(from: u8, body: TxBody) -> Transaction {
    let other = TxBody {
        price: GasPrice(body.price.0 + 1_000),
        ..body.clone()
    };
    let owner = authorization_by(from, other.tx_hash(TEST_NETWORK));
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

/// The gas of `body`, a transfer of a single-key test account with no delay, where
/// `num_created_records` of its recipients have no record yet.
pub(crate) fn gas_of(body: &TxBody, num_created_records: usize) -> GasAmount {
    let signers = RoleLists::from_single_signers(Some(signing_key(1).public_key().clone()), None);
    inclusion_gas::calculate(
        body,
        &signers,
        InclusionGasContext {
            num_new_recipients: num_created_records,
            ..InclusionGasContext::INITIAL
        },
    )
    .unwrap()
}

/// The gas of a test transaction, one transfer, where the recipient has a record already.
pub(crate) fn one_transfer_gas() -> GasAmount {
    gas_of(&body(1, 0, 0, 2, 1), 0)
}

/// The gas of a test transaction whose transfer creates the recipient's record: the most
/// gas a test transaction has.
pub(crate) fn one_transfer_gas_creating() -> GasAmount {
    gas_of(&body(1, 0, 0, 2, 1), 1)
}
