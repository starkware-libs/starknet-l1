//! The keys and policies of the funded accounts.

use starknet_pq_ledger_core::{
    AccountPolicy, Address, BoundedVec, ChainId, DIGEST_BYTES, Delay, Digest, DomainTag,
    LedgerHash, LedgerHasher, LogicalKey, PublicKey, SignatureScheme, SigningKey, Triplet,
};
use zeroize::Zeroizing;

/// The one funded account with a guardian-only recovery row.
pub const RECOVERED_ACCOUNT_INDEX: u64 = 5;

/// Domain tag of a funded account's key seed, `H(tag, chain ID, index, counter)`, so that
/// networks differ in their genesis accounts.
pub const FUNDED_KEY_TAG: DomainTag = DomainTag::new("SNPQ/DEVNET-ACCOUNT/v0");

/// Domain tag of a block of a seed that comes from a secret ([`SeedSource::Secret`]).
const SECRET_SEED_TAG: DomainTag = DomainTag::new("SNPQ/SECRET-SEED/v0");

/// Whether funded account `index` is one whose transfers and owner's policy changes wait
/// thirty minutes, for an account of index 3 modulo 4.
pub const fn has_long_delay(index: u64) -> bool {
    index % 4 == 3
}

/// Even accounts use the initial policy. Odd accounts require both roles for
/// transfers. Account five also permits a guardian-only key replacement.
pub fn funded_policy(
    index: u64,
    key: PublicKey,
    guardian: impl FnOnce() -> Address,
) -> AccountPolicy {
    if index.is_multiple_of(2) {
        return AccountPolicy::single_key(key);
    }
    let delay = if has_long_delay(index) {
        Delay::ThirtyMinutes
    } else {
        Delay::TenMinutes
    };
    let owner = LogicalKey::new(key, None).expect("one key slot");
    let transfer = Triplet::new(true, 1, delay).expect("one owner and a guardian");
    let mut changes = vec![Triplet::new(false, 1, delay).expect("one owner")];
    if index == RECOVERED_ACCOUNT_INDEX {
        changes.push(Triplet::new(true, 0, delay).expect("guardian recovery"));
    }
    AccountPolicy::new(
        BoundedVec::new(vec![owner]).expect("one owner key fits"),
        BoundedVec::new(vec![transfer]).expect("one transfer row fits"),
        BoundedVec::new(changes).expect("at most two change rows"),
        Some(guardian()),
        BoundedVec::new(vec![]).expect("empty watcher list"),
        Some(1),
        None,
    )
    .expect("the funded policy has one owner and one guardian")
}

/// The scheme of funded account `index`, and the account's index among those of that scheme.
/// The schemes take the accounts in turn, in the order of [`SignatureScheme::ALL`].
pub fn funded_account(index: u64) -> (SignatureScheme, u64) {
    let num_schemes = u64::try_from(SignatureScheme::ALL.len()).expect("four schemes");
    let position = usize::try_from(index % num_schemes).expect("below the number of schemes");
    (SignatureScheme::ALL[position], index / num_schemes)
}

/// The key of funded account `index` of the devnet with chain ID `chain_id`.
pub fn funded_key(chain_id: ChainId, index: u64) -> SigningKey {
    let (scheme, scheme_index) = funded_account(index);
    // The seed is public, but `from_seed` leaves wiping it to its caller all the same.
    let seed = Zeroizing::new(funded_seed(chain_id, scheme_index, scheme));
    SigningKey::from_seed(scheme, &seed).expect("funded_seed gives a seed of the scheme's length")
}

/// The key seed of the funded account at `index` among those of `scheme`, on the devnet with
/// chain ID `chain_id`, of the scheme's seed length. It is the same whatever the number of
/// funded accounts.
pub fn funded_seed(chain_id: ChainId, index: u64, scheme: SignatureScheme) -> Vec<u8> {
    devnet_seed(FUNDED_KEY_TAG, chain_id, index, scheme)
}

/// Where the key seeds of the transaction simulator's accounts come from.
///
/// It holds a secret, so it implements neither `Debug` nor `Clone`: share it in an `Arc`.
pub enum SeedSource {
    /// Public data alone, so anyone can derive the keys.
    Public,
    /// This secret and the same public data, so only its holder can derive the keys.
    Secret(Zeroizing<Vec<u8>>),
}

impl SeedSource {
    /// The key seed of account `index` among the accounts of `tag` on the chain with ID
    /// `chain_id`, of `scheme`'s seed length.
    ///
    /// It is the first bytes of a sequence of 32-byte blocks. Block `counter`, from 0, is
    /// `H(tag, chain_id || index || counter)` for [`Self::Public`], the two integers in 8
    /// big-endian bytes each, and `H("SNPQ/SECRET-SEED/v0", secret || scheme || that block)` for
    /// [`Self::Secret`], `scheme` being the one byte of [`SignatureScheme::tag`]. `H` is the
    /// ledger hash.
    pub fn seed(
        &self,
        tag: DomainTag,
        chain_id: ChainId,
        index: u64,
        scheme: SignatureScheme,
    ) -> Zeroizing<Vec<u8>> {
        match self {
            Self::Public => Zeroizing::new(devnet_seed(tag, chain_id, index, scheme)),
            Self::Secret(secret) => {
                // The buffers made here that hold secret bytes are wiped, and none grows, which
                // would leave a copy behind. The hasher does not wipe its own state.
                let mut seed = Zeroizing::new(vec![0; scheme.seed_bytes()]);
                let public_blocks = public_blocks(tag, chain_id, index);
                for (part, public_block) in seed.chunks_mut(DIGEST_BYTES).zip(public_blocks) {
                    let preimage = Zeroizing::new(
                        [secret.as_slice(), &[scheme.tag()], public_block.as_bytes()].concat(),
                    );
                    let block = Zeroizing::new(LedgerHasher::hash(SECRET_SEED_TAG, &preimage).0);
                    part.copy_from_slice(&block[..part.len()]);
                }
                seed
            }
        }
    }
}

/// The first bytes of the [`public_blocks`] of `tag`, `chain_id` and `index`, as many as
/// `scheme`'s seed has.
fn devnet_seed(tag: DomainTag, chain_id: ChainId, index: u64, scheme: SignatureScheme) -> Vec<u8> {
    public_blocks(tag, chain_id, index)
        .flat_map(|block| block.0)
        .take(scheme.seed_bytes())
        .collect()
}

/// `H(tag, chain_id || index || counter)` for each `counter` from 0, the two integers in 8
/// big-endian bytes each.
fn public_blocks(tag: DomainTag, chain_id: ChainId, index: u64) -> impl Iterator<Item = Digest> {
    (0u64..).map(move |counter| {
        let preimage = [
            chain_id.as_bytes().as_slice(),
            &index.to_be_bytes(),
            &counter.to_be_bytes(),
        ]
        .concat();
        LedgerHasher::hash(tag, &preimage)
    })
}

#[cfg(test)]
#[path = "funded_account_test.rs"]
mod funded_account_test;
