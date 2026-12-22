//! The work available for delayed transfers per block.

use core::fmt;

use crate::encoding::Encode;
use crate::policy_execution::MAX_RELEASE_GAS;
use crate::quantities::GasAmount;

/// Why values are not a network's [`DelayParams`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayParamsError {
    /// `block_release_gas_limit` is below [`MAX_RELEASE_GAS`]: a block could
    /// never examine the heaviest delayed transfer, which would then stay first in the queue
    /// for good.
    ReleaseGasLimitBelowHeaviestTransfer { block_release_gas_limit: GasAmount },
}

impl fmt::Display for DelayParamsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReleaseGasLimitBelowHeaviestTransfer {
                block_release_gas_limit,
            } => write!(
                formatter,
                "a block release gas limit of {block_release_gas_limit}: releasing the heaviest \
                 delayed transfer costs {MAX_RELEASE_GAS}"
            ),
        }
    }
}

impl std::error::Error for DelayParamsError {}

/// A network's parameters of delayed actions. Built only through [`Self::new`], which checks
/// their bounds, so a value of the type is one a network can run with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct DelayParams {
    block_release_gas_limit: GasAmount,
}

impl DelayParams {
    /// Set the release budget.
    ///
    /// # Errors
    ///
    /// Every delayed transfer must fit in one block's release budget.
    pub const fn new(block_release_gas_limit: GasAmount) -> Result<Self, DelayParamsError> {
        if block_release_gas_limit.0 < MAX_RELEASE_GAS.0 {
            return Err(DelayParamsError::ReleaseGasLimitBelowHeaviestTransfer {
                block_release_gas_limit,
            });
        }
        Ok(Self {
            block_release_gas_limit,
        })
    }

    /// Release gas available per block, at least [`MAX_RELEASE_GAS`].
    pub const fn block_release_gas_limit(&self) -> GasAmount {
        self.block_release_gas_limit
    }
}

impl Encode for DelayParams {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self {
            block_release_gas_limit,
        } = self;
        block_release_gas_limit.encode_to(out);
    }
}

#[cfg(test)]
#[path = "delay_params_test.rs"]
mod delay_params_test;
