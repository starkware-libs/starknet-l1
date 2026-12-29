use proptest::prelude::*;

use super::*;
use crate::gas::BLOCK_GAS_LIMIT;

/// The parameters of the tests.
fn sample_params() -> DelayParams {
    DelayParams::new(BLOCK_GAS_LIMIT).unwrap()
}

#[test]
fn the_parameters_are_read_back() {
    let params = sample_params();
    assert_eq!(params.block_release_gas_limit(), GasAmount(450_000_000));
}

#[test]
fn test_the_release_limit_covers_the_most_expensive_release() {
    let with_release_limit =
        |block_release_gas_limit: u64| DelayParams::new(GasAmount(block_release_gas_limit));
    assert_eq!(MAX_RELEASE_GAS, GasAmount(106_000));
    assert_eq!(
        with_release_limit(106_000)
            .unwrap()
            .block_release_gas_limit(),
        GasAmount(106_000)
    );
    for block_release_gas_limit in [0, 105_999] {
        assert_eq!(
            with_release_limit(block_release_gas_limit),
            Err(DelayParamsError::ReleaseGasLimitBelowHeaviestTransfer {
                block_release_gas_limit: GasAmount(block_release_gas_limit)
            })
        );
    }
    assert_eq!(
        with_release_limit(u64::MAX)
            .unwrap()
            .block_release_gas_limit(),
        GasAmount(u64::MAX)
    );
}

#[test]
fn the_errors_say_which_bound_broke() {
    assert_eq!(
        DelayParamsError::ReleaseGasLimitBelowHeaviestTransfer {
            block_release_gas_limit: GasAmount(105_999)
        }
        .to_string(),
        "a block release gas limit of 105999: releasing the heaviest delayed transfer costs 106000"
    );
}

proptest! {
    #[test]
    fn parameters_are_accepted_exactly_within_their_bounds(
        block_release_gas_limit in 105_900u64..106_100,
    ) {
        let params = DelayParams::new(
            GasAmount(block_release_gas_limit),
        );
        prop_assert_eq!(
            params.is_ok(),
            block_release_gas_limit >= 106_000
        );
    }
}

#[test]
fn test_delay_parameters_commit_the_release_budget() {
    let expected = 450_000_000_u64.to_le_bytes();
    assert_eq!(sample_params().encode(), expected);
}
