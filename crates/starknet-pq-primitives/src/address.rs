use crate::{Digest, impl_digest_newtype};

/// An account address. Under the default policy it is the hash of the public key,
/// including its scheme tag. See `starknet_pq_ledger_core::authorization::PublicKey::address`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct Address(pub Digest);

impl_digest_newtype!(Address);
