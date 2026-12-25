//! A signing key and the policy requested for its account. Only the key determines its address.

use starknet_pq_ledger_core::{
    AccountPolicy, Address, ChainId, PolicyRef, SignatureScheme, SigningKey,
};

use crate::seed_key::{SeedKeyError, key_from_seed_hex};
use starknet_pq_devnet_accounts::{funded_key, funded_policy};

pub struct WalletAccount {
    signing_key: SigningKey,
    policy: AccountPolicy,
}

impl WalletAccount {
    pub fn new(signing_key: SigningKey) -> Self {
        let policy = AccountPolicy::single_key(signing_key.public_key().clone());
        Self {
            signing_key,
            policy,
        }
    }

    /// Funded account `index` of the devnet with chain ID `chain_id`.
    pub fn funded(chain_id: ChainId, index: u64) -> Self {
        let signing_key = funded_key(chain_id, index);
        let policy = funded_policy(index, signing_key.public_key().clone(), || {
            funded_key(chain_id, 0).address()
        });
        Self {
            signing_key,
            policy,
        }
    }

    /// The account made in the wallet from `seed_hex` (`0x` and exactly `scheme`'s seed length
    /// in hex).
    ///
    /// # Errors
    ///
    /// What [`key_from_seed_hex`] returns.
    pub fn from_seed_hex(scheme: SignatureScheme, seed_hex: &str) -> Result<Self, SeedKeyError> {
        Ok(Self::new(key_from_seed_hex(scheme, seed_hex)?))
    }

    /// The requested guardian. The node reports whether this policy is in force.
    pub fn guardian(&self) -> Option<Address> {
        PolicyRef::Stored(&self.policy).guardian()
    }

    pub fn address(&self) -> Address {
        self.signing_key.address()
    }

    pub fn policy(&self) -> &AccountPolicy {
        &self.policy
    }

    /// The key that signs for the account.
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }
}

#[cfg(test)]
#[path = "wallet_account_test.rs"]
mod wallet_account_test;
