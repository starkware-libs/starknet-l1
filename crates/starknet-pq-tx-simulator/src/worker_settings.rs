//! Worker identities are fixed at startup, independently of live pacing and payment seeds.

use std::fmt;
use std::io;
use std::ops::Range;
use std::thread;

use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use starknet_pq_devnet::chain_params::{
    ChainParams, RECOVERED_ACCOUNT_INDEX, SeedSource, account_index, simulator_index,
};
use starknet_pq_devnet_accounts::funded_policy;
use starknet_pq_ledger_core::{
    AccountPolicy, DomainTag, LedgerHash, LedgerHasher, SchemeSet, SignatureScheme, SigningKey,
};

use crate::simulator::MAX_SIMULATOR_ACCOUNTS;
use crate::wallet::WalletAccount;

const _: () = assert!(MAX_SIMULATOR_ACCOUNTS <= 1 << 16);

const SCHEME_DRAW: DomainTag = DomainTag::new("SNPQ/SIM-SCHEME/v0");
const SINGLE_WORKER: DomainTag = DomainTag::new("SNPQ/SIM-SINGLE/v0");
const MIXED_WORKER: DomainTag = DomainTag::new("SNPQ/SIM-MIXED/v0");
const RECOVERY: DomainTag = DomainTag::new("SNPQ/SIM-RECOVERY/v0");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkerSettings {
    pub(crate) single_key: bool,
    pub(crate) scheme_probabilities: SchemeProbabilities,
}

impl WorkerSettings {
    /// Derive only the new suffix. A configured worker has its own key space so it
    /// never inherits an incompatible policy from a previous workload. Every key's seed is
    /// from `seeds`.
    pub(crate) fn accounts(
        self,
        params: &ChainParams,
        seeds: &SeedSource,
        instance: u32,
        range: Range<usize>,
    ) -> Vec<WalletAccount> {
        let guardian_tag = (!self.single_key).then(|| self.scheme(params, instance, 0).tag());
        let key = |index, tag| {
            let scheme = self.scheme(params, instance, index);
            // Include the guardian's scheme in the mixed worker identity. Changing
            // worker zero must not leave old policies pointing at the old guardian.
            // The lower 16 bits hold the bounded worker index.
            let key_position =
                guardian_tag.map_or(index, |tag_byte| (usize::from(tag_byte) << 16) | index);
            let seed = seeds.seed(
                tag,
                params.network.0,
                simulator_index(instance, key_position),
                scheme,
            );
            SigningKey::from_seed(scheme, &seed).expect("the seed has the scheme's length")
        };
        let independent = |key: SigningKey| {
            let policy = AccountPolicy::single_key(key.public_key().clone());
            WalletAccount::new(key, policy).expect("the worker signs alone")
        };
        let guardian = (!self.single_key).then(|| independent(key(0, MIXED_WORKER)));
        // Reuse the guardian as worker zero when deriving the initial batch.
        let include_guardian = guardian.is_some() && range.contains(&0);
        let mut workers = Vec::with_capacity(range.len());
        let range = range.start.max(usize::from(include_guardian))..range.end;
        let account = |index: usize| {
            let Some(guardian) = &guardian else {
                return independent(key(index, SINGLE_WORKER));
            };
            let owner = key(index, MIXED_WORKER);
            let position = account_index(index);
            if position.is_multiple_of(2) {
                return independent(owner);
            }
            let policy = funded_policy(position, owner.public_key().clone(), || guardian.address());
            let worker = WalletAccount::with_guardian(owner, policy, guardian)
                .expect("odd workers name worker zero as guardian");
            if position == RECOVERED_ACCOUNT_INDEX {
                worker
                    .with_recovery_key(key(index, RECOVERY))
                    .expect("the recovery worker has a guardian-only change row")
            } else {
                worker
            }
        };
        let num_threads = thread::available_parallelism().map_or(1, |count| count.get());
        let chunk = range.len().div_ceil(num_threads).max(1);
        let batches = thread::scope(|scope| {
            let jobs: Vec<_> = range
                .clone()
                .step_by(chunk)
                .map(|start| {
                    let end = start
                        .checked_add(chunk)
                        .expect("at most twice the worker limit")
                        .min(range.end);
                    scope.spawn(move || (start..end).map(account).collect::<Vec<_>>())
                })
                .collect();
            jobs.into_iter()
                .map(|job| job.join().expect("worker derivation does not panic"))
                .collect::<Vec<_>>()
        });
        if include_guardian {
            workers.push(guardian.expect("the first worker is the guardian"));
        }
        workers.extend(batches.into_iter().flatten());
        workers
    }

    pub(crate) fn scheme(
        self,
        params: &ChainParams,
        instance: u32,
        index: usize,
    ) -> SignatureScheme {
        let Some(weights) = self.scheme_probabilities.0 else {
            return params.funded_account(account_index(index)).0;
        };
        let input = [
            params.network.0.to_be_bytes(),
            simulator_index(instance, index).to_be_bytes(),
        ]
        .concat();
        let digest = LedgerHasher::hash(SCHEME_DRAW, &input);
        let mut draw =
            u32::from_be_bytes(digest.0[..4].try_into().expect("four digest bytes")) % 100;
        for (scheme, percent) in SignatureScheme::ALL.into_iter().zip(weights) {
            if draw < u32::from(percent) {
                return scheme;
            }
            draw -= u32::from(percent);
        }
        unreachable!("validated percentages cover every draw from 0 through 99")
    }
}

/// Omission preserves round robin. An explicit map must cover exactly 100 percent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SchemeProbabilities(Option<[u8; SignatureScheme::ALL.len()]>);

impl SchemeProbabilities {
    pub(crate) fn validate(self, schemes: SchemeSet) -> io::Result<()> {
        if let Some(weights) = self.0 {
            for (scheme, percent) in SignatureScheme::ALL.into_iter().zip(weights) {
                if percent > 0 && !schemes.contains(scheme) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "scheme_probabilities includes {scheme}, which the network does not accept"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for SchemeProbabilities {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(ProbabilityMap)
    }
}

/// Parse entries before collecting so duplicate keys cannot silently overwrite a weight.
struct ProbabilityMap;

impl<'de> Visitor<'de> for ProbabilityMap {
    type Value = SchemeProbabilities;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map of signature schemes to integer percentages")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = [None; SignatureScheme::ALL.len()];
        while let Some((name, percent)) = map.next_entry::<String, u8>()? {
            let position = SignatureScheme::ALL
                .iter()
                .position(|scheme| scheme.name() == name)
                .ok_or_else(|| M::Error::custom(format!("unknown signature scheme {name}")))?;
            if entries[position].replace(percent).is_some() {
                return Err(M::Error::custom(format!(
                    "duplicate signature scheme {name}"
                )));
            }
        }
        let weights = entries.map(|percent| percent.unwrap_or(0));
        if weights.iter().copied().map(u16::from).sum::<u16>() != 100 {
            return Err(M::Error::custom("scheme_probabilities must sum to 100"));
        }
        Ok(SchemeProbabilities(Some(weights)))
    }
}

#[cfg(test)]
#[path = "worker_settings_test.rs"]
mod worker_settings_test;
