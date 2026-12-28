//! The ledger hash `H` in the circuit: the counterpart of `starknet_pq_ledger_core::LedgerHasher`.
//!
//! The leaf circuit rebuilds two ledger hashes, a key's hash and the digest of the entry list,
//! and both go through [`ledger_hash`]. A circuit that verifies SLH-BLAKE2s hashes with BLAKE2s
//! by that scheme's definition and does not use it. So when the protocol's hash is replaced,
//! this function is the one place of the circuit that changes with it; the circuits it changes
//! then have new keys, which is a new proof format.

use circuits::blake::blake2s_u32s;
use circuits::context::{Context, Var};
use circuits::hash::HashValue;
use circuits::ivalue::IValue;
use circuits::utils::words_from_le_bytes;
use itertools::chain;
use starknet_pq_ledger_core::DomainTag;
use starknet_pq_ledger_core::hash::domain_prefix;

use crate::wires::{Byte, constant_bytes};

/// `H(domain, data)` as `starknet_pq_ledger_core::LedgerHasher` computes it: today the in-circuit
/// BLAKE2s of [`domain_prefix`] of `domain`, as constants, then `data`.
pub(crate) fn ledger_hash<Value: IValue>(
    context: &mut Context<Value>,
    domain: DomainTag,
    data: &[Byte],
) -> HashValue<Var> {
    let prefix = constant_bytes(context, &domain_prefix(domain));
    let preimage: Vec<Byte> = chain!(&prefix, data).copied().collect();
    let message_words = words_from_le_bytes(context, &preimage);
    blake2s_u32s(context, message_words, preimage.len())
}

#[cfg(test)]
#[path = "ledger_hash_test.rs"]
mod ledger_hash_test;
