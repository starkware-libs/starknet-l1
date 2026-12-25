//! Fake accounts: a signing key of any signature scheme, from a seed that is not secret.

use core::fmt;

use crate::FAKE_NETWORK;
use starknet_pq_ledger_core::{
    AccountPolicy, Address, RoleLists, SchemeLengthError, SignatureScheme, SigningKey, Transaction,
    TxBody,
};

/// A fake signing key and the policy a test can install for it.
/// Its seed comes from fake, non-secret randomness, so the key protects nothing.
pub struct FakeAccount {
    signing_key: SigningKey,
    policy: AccountPolicy,
}

impl FakeAccount {
    /// The account whose `scheme` key derives from `seed`, which must be `scheme.seed_bytes()`
    /// long. The account starts with the single-key policy.
    pub fn from_seed(scheme: SignatureScheme, seed: &[u8]) -> Result<Self, SchemeLengthError> {
        let signing_key = SigningKey::from_seed(scheme, seed)?;
        let policy = AccountPolicy::single_key(signing_key.public_key().clone());
        Ok(Self {
            signing_key,
            policy,
        })
    }

    /// The account's signature scheme.
    pub fn scheme(&self) -> SignatureScheme {
        self.signing_key.scheme()
    }

    /// The original signing key hash.
    pub fn address(&self) -> Address {
        self.signing_key.address()
    }

    /// The policy used by the fixture.
    pub fn policy(&self) -> &AccountPolicy {
        &self.policy
    }

    /// Set a complete policy without changing this account's signing key.
    pub fn with_policy(mut self, policy: AccountPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The account's signing key.
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }

    /// Signs `body` as the sole owner, even if it names another sender.
    pub fn sign_action(&self, body: TxBody) -> Transaction {
        let owner = self.signing_key.authorize_tx(&body.tx_hash(FAKE_NETWORK));
        Transaction {
            body,
            authorization: RoleLists::from_single_signers(Some(owner), None),
        }
    }

    /// Sign with one key in each role on the fake network.
    pub fn co_sign_action(&self, body: TxBody, guardian: &FakeAccount) -> Transaction {
        let digest = body.tx_hash(FAKE_NETWORK);
        let owner = self.signing_key.authorize_tx(&digest);
        let guardian = guardian.signing_key.authorize_tx(&digest);
        Transaction {
            body,
            authorization: RoleLists::from_single_signers(Some(owner), Some(guardian)),
        }
    }

    /// Sign the guardian role alone on the fake network.
    pub fn sign_as_guardian(&self, body: TxBody) -> Transaction {
        let guardian = self.signing_key.authorize_tx(&body.tx_hash(FAKE_NETWORK));
        Transaction {
            body,
            authorization: RoleLists::from_single_signers(None, Some(guardian)),
        }
    }
}

/// `FakeAccount(<scheme>, address=<hex>)`.
impl fmt::Debug for FakeAccount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "FakeAccount({}, address={})",
            self.scheme(),
            self.address()
        )
    }
}

#[cfg(test)]
#[path = "fake_account_test.rs"]
mod fake_account_test;
