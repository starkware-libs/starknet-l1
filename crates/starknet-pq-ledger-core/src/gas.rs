//! Block limits and account funding. Inclusion prices are in [`crate::inclusion_gas`].

use crate::transaction::{Action, Amount, Transfer, TxBody, total_amount};
use crate::{Address, GasAmount};

/// Default inclusion gas limit per block.
pub const BLOCK_GAS_LIMIT: GasAmount = GasAmount(450_000_000);
/// Default number of transaction slots per block. Releases use no slots.
pub const MAX_TXS_PER_BLOCK: usize = 4_096;

/// Upper bound on [`crate::inclusion_gas::calculate`] for every transaction.
/// A delayed transfer reaches it with metadata, eighteen SHA2-128f signers,
/// eighteen distinct watchers and sixteen new recipients.
pub const MAX_TX_GAS: GasAmount = GasAmount(19_460_896);
const _: () = assert!(
    MAX_TX_GAS.0 <= BLOCK_GAS_LIMIT.0,
    "a maximal transaction of the account design fits a block"
);

/// Counts recipients without a record. Valid transfers name each address once.
pub fn num_new_recipients(
    transfers: &[Transfer],
    mut record_exists: impl FnMut(&Address) -> bool,
) -> usize {
    transfers
        .iter()
        .filter(|transfer| !record_exists(&transfer.recipient))
        .count()
}

/// Budget for the largest fee and the full principal. The wallet wants a
/// delayed payment to succeed at release even though inclusion only costs its fee.
/// Returns `None` if the maximum fee, total principal or their sum overflows `u128`.
pub fn action_max_cost(body: &TxBody, gas: GasAmount) -> Option<Amount> {
    let fees = gas.checked_mul(body.price)?;
    match &body.action {
        Action::Transfer { transfers, .. } => total_amount(transfers.as_slice())?.checked_add(fees),
        Action::ChangePolicy { .. } | Action::Alert { .. } => Some(fees),
    }
}

#[cfg(test)]
#[path = "gas_test.rs"]
mod gas_test;
