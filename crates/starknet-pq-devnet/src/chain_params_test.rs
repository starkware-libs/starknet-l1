use starknet_pq_ledger_core::{
    Delay, GasAmount, Height, LedgerHash, LedgerHasher, PolicyRef, Triplet,
};
use starknet_pq_p2p::merkle::tx_list_root;
use starknet_pq_p2p::pruning::PRUNE_TXS_PER_BATCH;
use starknet_pq_p2p::upgrades::{Upgrade, UpgradeId};

use super::*;
use crate::testnet_preset::TESTNET_PARAMS;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

const CHAIN_ID: ChainId = ChainId::from_static("DEV_7");

fn params(chain_id: ChainId, difficulty: u64) -> ChainParams {
    ChainParams {
        chain_id,
        genesis_timestamp: DEFAULT_GENESIS_TIMESTAMP,
        difficulty,
        fee_params: DEFAULT_FEE_PARAMS,
        schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        block_interval_secs: 10,
        difficulty_half_life_blocks: None,
        ..DEVNET_PARAMS
    }
}

#[test]
fn the_default_pruning_batch_keeps_up_with_full_blocks_at_the_default_interval() {
    assert_eq!(
        PruneBatchTxs::new(
            PRUNE_TXS_PER_BATCH,
            DEVNET_PARAMS.max_txs_per_block,
            DEVNET_PARAMS.block_interval_secs
        ),
        Ok(PruneBatchTxs::DEFAULT)
    );
}

#[test]
fn each_network_has_exactly_these_upgrades() {
    // An upgrade that a network has passed never changes: its values are written out here.
    const LAUNCH_ALONE: Upgrades = Upgrades::new(&[Upgrade {
        id: UpgradeId([0xc4, 0x27, 0xae, 0xf6]),
        height: Height(0),
        min_version: ProtocolVersion(1),
        unsafe_schemes: &[],
    }]);
    assert_eq!(DEVNET_PARAMS.upgrades, LAUNCH_ALONE);
    assert_eq!(TESTNET_PARAMS.upgrades, LAUNCH_ALONE);
}

fn compact(bits: u32) -> CompactTarget {
    CompactTarget::from_bits(bits).expect("a canonical target in range")
}

#[test]
fn the_target_is_2_to_the_256_over_the_difficulty_rounded_down_to_compact() {
    // (2^256 - 1) / 2 is 2^255 - 1, and its compact form is the easiest target.
    assert_eq!(
        params(ChainId::DEVNET, MIN_DIFFICULTY).target(),
        CompactTarget::EASIEST
    );
    assert_eq!(params(ChainId::DEVNET, 3).target(), compact(0x2055_5555));
    assert_eq!(params(ChainId::DEVNET, 10).target(), compact(0x2019_9999));
    assert_eq!(
        params(ChainId::DEVNET, 1_000_000).target(),
        compact(0x1e10_c6f7)
    );
    // The largest difficulty gives 2^192, far above the hardest target.
    assert_eq!(
        params(ChainId::DEVNET, u64::MAX).target(),
        compact(0x1901_0000)
    );
}

#[test]
fn a_block_at_the_target_takes_at_least_the_difficulty_in_hashes() {
    // Rounding down to the compact form makes the target harder, by less than one part in
    // 2^15.
    for difficulty in [2, 3, 10, 500, 1_000_000, 75_000_000, u64::MAX] {
        let work = params(ChainId::DEVNET, difficulty).target().work();
        let asked = Work::from(u128::from(difficulty));
        let slack = Work::from(u128::from(difficulty >> 15) + 1);
        assert!(work >= asked, "difficulty {difficulty}: {work}");
        assert!(work <= asked.plus(slack), "difficulty {difficulty}: {work}");
    }
}

#[test]
#[should_panic(expected = "a difficulty is at least 2")]
fn a_difficulty_below_the_least_has_no_target() {
    params(ChainId::DEVNET, MIN_DIFFICULTY - 1).target();
}

#[test]
fn genesis_differs_per_network_and_carries_the_target_and_no_transactions() {
    let genesis_7 = params(CHAIN_ID, 10).genesis_header(Vec::new());
    let genesis_8 = params(ChainId::from_static("DEV_8"), 10).genesis_header(Vec::new());
    assert_ne!(genesis_7.hash(), genesis_8.hash());
    assert_eq!(genesis_7.difficulty_target, compact(0x2019_9999));
    assert_eq!(genesis_7.timestamp, DEFAULT_GENESIS_TIMESTAMP);
    let later = ChainParams {
        genesis_timestamp: DEFAULT_GENESIS_TIMESTAMP + 1,
        ..params(CHAIN_ID, 10)
    }
    .genesis_header(Vec::new());
    assert_eq!(later.timestamp, DEFAULT_GENESIS_TIMESTAMP + 1);
    assert_ne!(later.hash(), genesis_7.hash());
    assert_eq!(genesis_7.tx_list_commitment, tx_list_root(&[]));
    assert_eq!(genesis_7.gas_used, GasAmount(0));
    assert_eq!(params(CHAIN_ID, 10).genesis_header(Vec::new()), genesis_7);
}

#[test]
fn test_genesis_differs_per_funded_accounts_and_schemes() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    let funded = params(CHAIN_ID, 10).genesis_header(accounts.genesis_accounts());
    assert_ne!(
        funded.hash(),
        params(CHAIN_ID, 10).genesis_header(Vec::new()).hash()
    );
    let more_accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 9, None);
    assert_ne!(
        params(CHAIN_ID, 10)
            .genesis_header(more_accounts.genesis_accounts())
            .hash(),
        funded.hash()
    );
    let two_schemes = ChainParams {
        schemes: SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2]).unwrap(),
        ..params(CHAIN_ID, 10)
    };
    assert_ne!(
        two_schemes
            .genesis_header(accounts.genesis_accounts())
            .hash(),
        funded.hash()
    );
}

#[test]
fn funded_accounts_are_distinct_reproducible_and_differ_per_network() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    assert_eq!(accounts.len(), 8);
    assert!(!accounts.is_empty());
    let genesis = accounts.genesis_accounts();
    let addresses: std::collections::HashSet<_> =
        genesis.iter().map(|(address, _)| *address).collect();
    assert_eq!(addresses.len(), genesis.len());
    assert!(
        genesis
            .iter()
            .all(|(_, balance)| *balance == FUNDED_BALANCE)
    );
    assert_eq!(genesis[3].0, accounts.address(3));
    assert_eq!(accounts.key(3).address(), accounts.address(3));
    assert_eq!(accounts.key(3).scheme(), SignatureScheme::SlhBlake2s128s);
    // The same network gives the same accounts; another network, others.
    assert_eq!(
        FundedAccounts::derive(&params(CHAIN_ID, 99), 8, None).address(3),
        accounts.address(3)
    );
    assert_ne!(
        FundedAccounts::derive(&params(ChainId::from_static("DEV_8"), 10), 8, None).address(3),
        accounts.address(3)
    );
}

const SLH_SHA2: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const SLH_SHA2_128F: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;
const SLH_BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;
const SLH_BLAKE2S_128F: SignatureScheme = SignatureScheme::SlhBlake2s128f;

/// Funded key hashes by network, scheme and account index.
const PINNED_FUNDED_ADDRESSES: &[(ChainId, SignatureScheme, u64, &str)] =
    include!("funded_addresses.in");

#[test]
fn funded_keys_have_the_pinned_addresses() {
    for &(chain_id, scheme, index, address_hex) in PINNED_FUNDED_ADDRESSES {
        let params = params(chain_id, 10);
        let key = SigningKey::from_seed(scheme, &params.funded_seed(scheme, index)).unwrap();
        let hex = key.address().to_string();
        assert_eq!(
            hex,
            address_hex,
            "network {chain_id}, {}, account {index}",
            scheme.name()
        );
    }
}

#[test]
fn the_pinned_addresses_are_the_ones_the_genesis_state_funds() {
    let accounts = FundedAccounts::new(&ChainParams {
        schemes: SchemeSet::single(SLH_BLAKE2S),

        ..params(ChainId::DEVNET, 10)
    });
    let funded: Vec<(String, Amount)> = accounts
        .genesis_accounts()
        .into_iter()
        .map(|(address, balance)| (address.to_string(), balance))
        .collect();
    let pinned: Vec<(String, Amount)> = PINNED_FUNDED_ADDRESSES
        .iter()
        .filter(|&&(chain_id, scheme, index, _)| {
            chain_id == ChainId::DEVNET && scheme == SLH_BLAKE2S && index < 2
        })
        .map(|&(_, _, _, address_hex)| {
            (
                address_hex.to_owned(),
                Amount(10_000_000_000_000_000_000_000_000_000),
            )
        })
        .collect();
    assert_eq!(funded, pinned);
}

#[test]
fn funded_accounts_start_at_their_key_hash_and_odd_accounts_install_a_policy() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    assert_eq!(
        accounts.policy(4),
        &AccountPolicy::single_key(accounts.key(4).public_key().clone())
    );
    for index in 0..accounts.len() {
        let policy = accounts.policy(index);
        let active = PolicyRef::Stored(policy);
        assert_eq!(policy.keys().len(), 1);
        assert!(
            policy.keys()[0]
                .slots()
                .eq([accounts.key(index).public_key()])
        );
        let odd = index % 2 == 1;
        assert_eq!(active.guardian(), odd.then(|| accounts.address(0)));
    }
    assert_eq!(accounts.genesis_accounts()[3].0, accounts.address(3));
    assert_eq!(
        accounts.address(3).as_bytes(),
        accounts.key(3).public_key().key_hash().0.as_bytes()
    );
}

#[test]
fn test_account_5_alone_has_recovery_on_with_a_recovery_key_anyone_can_derive() {
    let params = params(CHAIN_ID, 10);
    let accounts = FundedAccounts::derive(&params, 8, None);
    let with_recovery: Vec<usize> = (0..accounts.len())
        .filter(|&index| {
            PolicyRef::Stored(accounts.policy(index))
                .change_policy_triplets()
                .iter()
                .any(|row| row.guardian_required() && row.owner_threshold() == 0)
        })
        .collect();
    assert_eq!(with_recovery, [5]);
    let active = PolicyRef::Stored(accounts.policy(5));
    assert_eq!(active.guardian(), Some(accounts.address(0)));
    assert_eq!(
        active.change_policy_triplets(),
        [
            Triplet::new(false, 1, Delay::TenMinutes).unwrap(),
            Triplet::new(true, 0, Delay::TenMinutes).unwrap(),
        ]
    );
    // Its recovery key's seed: the first 48 bytes of the blocks
    // H("SNPQ/DEVNET-RECOVERY-KEY/v0", chain ID, index, counter) for counters 0 and 1.
    let block = |counter: u64| {
        LedgerHasher::hash(
            DomainTag::new("SNPQ/DEVNET-RECOVERY-KEY/v0"),
            &[
                CHAIN_ID.as_bytes().as_slice(),
                &5u64.to_be_bytes(),
                &counter.to_be_bytes(),
            ]
            .concat(),
        )
    };
    let seed = [block(0).as_bytes().as_slice(), &block(1).as_bytes()[..16]].concat();
    assert_eq!(seed.len(), SignatureScheme::SlhBlake2s128s.seed_bytes());
    let recovery_key = SigningKey::from_seed(SignatureScheme::SlhBlake2s128s, &seed).unwrap();
    // Account 5 alone has one.
    for index in 0..accounts.len() {
        let expected = (index == 5).then(|| recovery_key.public_key());
        assert_eq!(
            accounts.recovery_key(index).map(SigningKey::public_key),
            expected
        );
        assert_eq!(
            accounts
                .shared_recovery_key(index)
                .as_deref()
                .map(SigningKey::public_key),
            expected
        );
    }
    // A devnet of 5 accounts funds no account 5, so none of its accounts has a recovery key.
    let few = FundedAccounts::derive(&params, 5, None);
    assert_eq!(
        (0..few.len())
            .filter(|&index| few.recovery_key(index).is_some())
            .count(),
        0
    );
}

#[test]
fn seeds_have_the_length_of_every_scheme() {
    for scheme in SignatureScheme::ALL {
        let params = ChainParams {
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..params(CHAIN_ID, 10)
        };
        assert_eq!(params.funded_seed(scheme, 0).len(), scheme.seed_bytes());
        assert_ne!(params.funded_seed(scheme, 0), params.funded_seed(scheme, 1));
    }
}

#[test]
fn node_config_validates_for_a_relay_node_and_a_producer() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    let relay = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), true, None);
    assert_eq!(relay.validate(), Ok(()));
    assert_eq!(relay.producer, None);
    assert!(relay.relay_txs);
    let tx_simulator = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), false, None);
    assert_eq!(tx_simulator.validate(), Ok(()));
    assert!(!tx_simulator.relay_txs);
    assert_eq!(relay.genesis, params(CHAIN_ID, 10).genesis_params());
    assert_eq!(
        relay.genesis_header(),
        params(CHAIN_ID, 10).genesis_header(accounts.genesis_accounts())
    );
    assert_eq!(relay.genesis_accounts, accounts.genesis_accounts());
    assert_eq!(
        relay.signature_schemes,
        SchemeSet::single(SignatureScheme::SlhBlake2s128s)
    );
    assert_eq!(relay.block_gas_limit, GasAmount(450_000_000));
    assert_eq!(
        relay.delay_params.block_release_gas_limit(),
        GasAmount(450_000_000)
    );
    assert_eq!(relay.max_txs_per_block, 4_096);
    assert_eq!(relay.fee_params.min_price(), GasPrice(100_000_000_000));
    assert_eq!(
        relay.fee_params.max_price(),
        GasPrice(1_300_000_000_000_000)
    );
    assert_eq!(relay.pending_forget_intervals, 6);

    let producer = params(CHAIN_ID, 10).producer_config();
    let producing =
        params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), true, Some(producer));
    assert_eq!(producing.validate(), Ok(()));
    assert_eq!(producing.producer, Some(producer));
    assert_eq!(producer.candidate_cap.get(), 1_000);
}

#[test]
fn the_rebuild_interval_is_a_quarter_of_the_block_interval_and_at_least_a_second() {
    for (block_interval_secs, expected) in [(1, 1), (7, 1), (8, 2), (20, 5)] {
        let params = ChainParams {
            block_interval_secs,
            ..DEVNET_PARAMS
        };
        assert_eq!(params.producer_config().rebuild_interval_secs, expected);
    }
}

#[test]
fn reward_address_puts_the_id_in_the_last_bytes() {
    let mut expected = [0; 32];
    expected[31] = 3;
    assert_eq!(reward_address(3), Address::from(expected));
    assert_eq!(
        reward_address(0x0102_0304_0506_0708).to_string(),
        "0000000000000000000000000000000000000000000000000102030405060708"
    );
}

#[test]
fn test_growing_a_simulator_keeps_its_keys_and_separates_instances() {
    let params = params(CHAIN_ID, 10);
    let genesis = FundedAccounts::derive(&params, 8, None);
    let mut first = FundedAccounts::default();
    first.extend_workers(&params, &SeedSource::Public, 1, 2);
    let before = first.shared_key(0);
    first.extend_workers(&params, &SeedSource::Public, 1, 6);
    let restarted = FundedAccounts::derive(&params, 6, Some((&SeedSource::Public, 1)));
    let other = FundedAccounts::derive(&params, 6, Some((&SeedSource::Public, 2)));
    assert!(Arc::ptr_eq(&before, &first.shared_key(0)));
    assert_eq!(first.len(), 6);
    for index in 0..6 {
        assert_eq!(first.address(index), restarted.address(index));
        assert_ne!(first.address(index), other.address(index));
        assert_ne!(first.address(index), genesis.address(SIMULATOR_SOURCE));
    }
    let recovery = |accounts: &FundedAccounts| accounts.recovery_key(5).unwrap().address();
    assert_eq!(recovery(&first), recovery(&restarted));
    assert_ne!(recovery(&first), recovery(&other));
}

#[test]
fn a_stored_chain_is_bound_to_its_difficulty_adjustment() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    let config = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), true, None);
    let fixed = network_params(&config, None);
    // A chain of a fixed difficulty is bound by its genesis hash alone.
    assert_eq!(fixed, format!("genesis={}", config.genesis_header().hash()));
    let adjustment = |block_interval_secs, half_life_secs| {
        Some(DifficultyAdjustment {
            genesis_timestamp: DEFAULT_GENESIS_TIMESTAMP,
            block_interval_secs,
            half_life_secs: NonZeroU64::new(half_life_secs).unwrap(),
        })
    };
    let minute = network_params(&config, adjustment(60, 3_600));
    assert_eq!(
        minute,
        format!("{fixed} block-interval-secs=60 difficulty-half-life-secs=3600")
    );
    // Another interval or another half-life is another network.
    assert_ne!(network_params(&config, adjustment(180, 3_600)), minute);
    assert_ne!(network_params(&config, adjustment(60, 1_800)), minute);
    // So is another number of funded accounts.
    let more_accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 9, None);
    let more = params(CHAIN_ID, 10).node_config(more_accounts.genesis_accounts(), true, None);
    assert_ne!(network_params(&more, None), fixed);
}

#[test]
fn a_stored_chain_of_several_schemes_is_bound_to_all_of_them() {
    let two_schemes = ChainParams {
        schemes: SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2]).unwrap(),
        ..params(CHAIN_ID, 10)
    };
    let accounts = FundedAccounts::derive(&two_schemes, 5, None);
    let config = two_schemes.node_config(accounts.genesis_accounts(), true, None);
    // The same accounts under one scheme alone are another network.
    let one_scheme = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), true, None);
    assert_ne!(
        network_params(&config, None),
        network_params(&one_scheme, None)
    );
}

#[test]
fn the_schemes_take_the_funded_accounts_in_turn() {
    let two_schemes = ChainParams {
        schemes: SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2]).unwrap(),

        ..params(ChainId::DEVNET, 10)
    };
    let expected = [
        (SLH_SHA2, 0),
        (SLH_BLAKE2S, 0),
        (SLH_SHA2, 1),
        (SLH_BLAKE2S, 1),
        (SLH_SHA2, 2),
    ];
    assert_eq!(
        (0..5)
            .map(|position| two_schemes.funded_account(position))
            .collect::<Vec<_>>(),
        expected
    );
    // An account of a scheme and an index has the key a network of that scheme alone gives
    // it: the addresses the demo wallet pins.
    let accounts = FundedAccounts::derive(&two_schemes, 5, None);
    let pinned = |scheme, index| {
        PINNED_FUNDED_ADDRESSES
            .iter()
            .find(|&&(chain_id, pinned_scheme, pinned_index, _)| {
                chain_id == ChainId::DEVNET && pinned_scheme == scheme && pinned_index == index
            })
            .map(|&(_, _, _, address_hex)| address_hex)
            .unwrap()
    };
    for (position, (scheme, index)) in expected.into_iter().enumerate() {
        assert_eq!(accounts.key(position).scheme(), scheme);
        assert_eq!(
            accounts.address(position).to_string(),
            pinned(scheme, index)
        );
        // The policy follows the account's place in the funded range, not its scheme's index.
        assert_eq!(
            *accounts.policy(position),
            funded_policy(
                u64::try_from(position).unwrap(),
                accounts.key(position).public_key().clone(),
                || accounts.address(0)
            )
        );
    }
    // A network of one scheme has account `position` at index `position`.
    let one_scheme = params(ChainId::DEVNET, 10);
    for position in 0..5 {
        assert_eq!(one_scheme.funded_account(position), (SLH_BLAKE2S, position));
    }
}

#[test]
fn the_rules_are_the_network_s_target_adjustment_and_reward() {
    let fixed = params(CHAIN_ID, 10);
    assert_eq!(fixed.difficulty_adjustment(), None);
    assert_eq!(
        fixed.rules(),
        DevnetRules {
            start_target: compact(0x2019_9999),
            difficulty_adjustment: None,
            reward: BLOCK_REWARD,
        }
    );
    let adjusted = ChainParams {
        block_interval_secs: 60,
        difficulty_half_life_blocks: Some(DIFFICULTY_HALF_LIFE_BLOCKS),
        ..fixed
    };
    let adjustment = DifficultyAdjustment {
        genesis_timestamp: DEFAULT_GENESIS_TIMESTAMP,
        block_interval_secs: 60,
        half_life_secs: NonZeroU64::new(3_600).unwrap(),
    };
    assert_eq!(adjusted.difficulty_adjustment(), Some(adjustment));
    assert_eq!(
        adjusted.rules(),
        DevnetRules {
            difficulty_adjustment: Some(adjustment),
            ..fixed.rules()
        }
    );
}

#[test]
fn a_transaction_stays_in_the_pool_an_hour_or_sixty_intervals() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    let pool_ttl = |block_interval_secs: u64| {
        ChainParams {
            block_interval_secs,
            ..params(CHAIN_ID, 10)
        }
        .node_config(accounts.genesis_accounts(), true, None)
        .pool_tx_ttl_secs
    };
    assert_eq!(pool_ttl(10), 3_600);
    assert_eq!(pool_ttl(60), 3_600);
    assert_eq!(pool_ttl(61), 3_660);
    assert_eq!(pool_ttl(600), 36_000);
    assert_eq!(pool_ttl(86_400), 5_184_000);
}

#[test]
fn test_funded_accounts_require_explicit_watcher_opt_in() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    for index in 0..accounts.len() {
        let active = PolicyRef::Stored(accounts.policy(index));
        assert!(active.watchers().is_empty());
        assert_eq!(active.threshold_as_watcher(), None);
        assert_eq!(active.threshold_as_guardian(), Some(1));
    }
}

#[test]
fn test_every_node_of_a_devnet_has_the_devnet_s_delay_parameters() {
    let delay_params = params(CHAIN_ID, 10).delay_params;
    assert_eq!(delay_params.block_release_gas_limit(), BLOCK_GAS_LIMIT);
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    for relay_txs in [true, false] {
        let config = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), relay_txs, None);
        assert_eq!(config.delay_params, delay_params);
    }
}

#[test]
fn test_guarded_accounts_use_the_two_funded_delays() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    for index in 0..accounts.len() {
        let active = PolicyRef::Stored(accounts.policy(index));
        let delay = match index % 4 {
            1 => Delay::TenMinutes,
            3 => Delay::ThirtyMinutes,
            _ => Delay::Zero,
        };
        assert_eq!(
            active.transfer_triplets(),
            [Triplet::new(index % 2 == 1, 1, delay).unwrap()]
        );
        assert_eq!(
            active.change_policy_triplets()[0],
            Triplet::new(false, 1, delay).unwrap()
        );
    }
}

#[test]
fn test_a_stored_chain_is_bound_to_price_bounds_and_release_limit() {
    let accounts = FundedAccounts::derive(&params(CHAIN_ID, 10), 8, None);
    let config = params(CHAIN_ID, 10).node_config(accounts.genesis_accounts(), true, None);
    let line = network_params(&config, None);
    let mut changed = config.clone();
    changed.fee_params = FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap();
    assert_ne!(network_params(&changed, None), line);
    let mut changed = config;
    changed.delay_params = DelayParams::new(GasAmount(BLOCK_GAS_LIMIT.0 - 1)).unwrap();
    assert_ne!(network_params(&changed, None), line);
}

#[test]
fn test_long_delay_does_not_depend_on_the_block_interval() {
    for block_interval_secs in [1, 60, MAX_BLOCK_INTERVAL_SECS] {
        let accounts = FundedAccounts::derive(
            &ChainParams {
                block_interval_secs,
                ..params(CHAIN_ID, 10)
            },
            4,
            None,
        );
        let active = PolicyRef::Stored(accounts.policy(3));
        assert_eq!(active.transfer_triplets()[0].delay(), Delay::ThirtyMinutes);
    }
    let with_long_delay: Vec<u64> = (0..12).filter(|index| has_long_delay(*index)).collect();
    assert_eq!(with_long_delay, [3, 7, 11]);
}
