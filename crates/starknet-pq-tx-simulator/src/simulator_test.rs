use super::*;
use crate::wallet::WalletAccount;
use crate::wallet_loop::OrderSource;
use starknet_pq_devnet::chain_params::SeedSource;
use starknet_pq_devnet::cli::default_config;
use starknet_pq_ledger_core::FeeParams;
use starknet_pq_ledger_core::GasPrice;
use starknet_pq_ledger_core::{
    AccountRecord, Action, NetworkId, Nonce, RoleLists, SchemeSet, SignatureScheme,
};
use std::fs;
use tempfile::tempdir;

#[test]
fn test_simulator_instances_share_the_target_even_when_it_does_not_divide_evenly() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    let write = |count, rate| {
        fs::write(
            &path,
            format!(r#"{{"active_accounts":3,"target_tps":{rate},"simulator_count":{count}}}"#),
        )
        .unwrap();
    };
    write(1, 2);
    let load = Load::read(&path).unwrap();
    for (count, rate, nanos) in [
        (3, 2, 1_500_000_000),
        (2, 3, 666_666_667),
        (3, 1, 3_000_000_000),
        (60, 1, 60_000_000_000),
    ] {
        write(count, rate);
        assert_eq!(
            load.reload(&path).unwrap().interval,
            Duration::from_nanos(nanos)
        );
    }
    for count in [0, 61] {
        write(count, 2);
        assert_eq!(
            load.reload(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn test_live_load_is_bounded_and_pauses_at_zero() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    fs::write(&path, r#"{"active_accounts":8192,"target_tps":2}"#).unwrap();
    assert_eq!(
        Load::read(&path).unwrap(),
        Load {
            workers: WorkerSettings::default(),
            num_active_accounts: 8192,
            signing_workers: 1,
            interval: Duration::from_millis(500)
        }
    );
    for (rate, nanos) in [(1, 1_000_000_000), (3, 333_333_334)] {
        fs::write(
            &path,
            format!(r#"{{"active_accounts":2,"target_tps":{rate}}}"#),
        )
        .unwrap();
        assert_eq!(
            Load::read(&path).unwrap().interval,
            Duration::from_nanos(nanos)
        );
    }
    for value in [
        // Accept the upper bound with no active workers. This never sends a payment.
        r#"{"active_accounts":0,"target_tps":100}"#,
        r#"{"active_accounts":2,"target_tps":0}"#,
    ] {
        fs::write(&path, value).unwrap();
        assert!(Load::read(&path).unwrap().paused());
    }
    for (value, kind) in [
        (r#"{"active_accounts":2"#, io::ErrorKind::UnexpectedEof),
        (
            r#"{"active_accounts":1,"target_tps":2}"#,
            io::ErrorKind::InvalidInput,
        ),
        (
            r#"{"active_accounts":8193,"target_tps":2}"#,
            io::ErrorKind::InvalidInput,
        ),
        (
            r#"{"active_accounts":2,"target_tps":2.35}"#,
            io::ErrorKind::InvalidData,
        ),
        (
            r#"{"active_accounts":2,"target_tps":-1}"#,
            io::ErrorKind::InvalidData,
        ),
        (
            r#"{"active_accounts":2,"target_tps":101}"#,
            io::ErrorKind::InvalidInput,
        ),
        (
            r#"{"active_accounts":2,"target_tps":2,"extra":3}"#,
            io::ErrorKind::InvalidData,
        ),
    ] {
        fs::write(&path, value).unwrap();
        let error = Load::read(&path).unwrap_err();
        assert_eq!(error.kind(), kind, "{value}");
        assert!(error.to_string().contains(&path.display().to_string()));
    }
    fs::write(&path, [b' '; 1025]).unwrap();
    assert_eq!(
        Load::read(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn test_success_keeps_the_target_cadence_and_idle_workers_get_a_future_retry() {
    let interval = Duration::from_millis(500);
    let load = Load::new(2, interval, 2).unwrap();
    let due = Instant::now();
    let now = due + Duration::from_millis(30);
    assert_eq!(load.next_send(due, now, true), due + interval);
    assert_eq!(load.next_send(due, now, false), now + interval);
    // Even if both slots become free at once after a missed tick, start only one job.
    for late in [due + interval, now + interval, due + 10 * interval] {
        assert_eq!(load.next_send(due, late, true), late + interval);
        assert_eq!(load.next_send(due, late, false), late + interval);
    }
}

#[test]
fn test_changing_capacity_or_the_rate_does_not_grant_an_extra_start() {
    let start = Instant::now();
    let now = start + Duration::from_millis(2);
    let load = Load::new(3, Duration::from_millis(500), 8).unwrap();
    assert_eq!(load.after_reload(None, now), now);
    for interval in [
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_secs(5),
    ] {
        let updated = Load {
            interval,
            signing_workers: 16,
            ..load
        };
        let mut next = updated.after_reload(Some(start), now);
        assert_eq!(next, start + interval);
        assert!(!updated.start_if_due(&mut next, now, 0, || true));
        assert!(updated.start_if_due(&mut next, start + interval, 0, || true));
        assert_eq!(updated.after_reload(Some(start), next), next);
    }
}

#[test]
fn test_two_completions_after_saturation_start_only_one_job_in_the_interval() {
    let interval = Duration::from_millis(500);
    let load = Load::new(4, interval, 2).unwrap();
    let first_tick = Instant::now();
    let mut next_send = first_tick;
    let mut num_signing = 0;
    let mut turn = |now, num_completed| {
        num_signing -= num_completed;
        load.start_if_due(&mut next_send, now, num_signing, || {
            num_signing += 1;
            true
        });
        num_signing
    };

    assert_eq!(turn(first_tick, 0), 1);
    assert_eq!(turn(first_tick + interval, 0), 2);
    assert_eq!(turn(first_tick + 2 * interval, 0), 2);
    let completion = first_tick + 5 * interval;
    assert_eq!(turn(completion, 1), 2);
    assert_eq!(turn(completion + Duration::from_micros(1), 1), 1);
    assert_eq!(turn(completion + interval, 0), 2);
}

#[test]
fn test_signing_workers_are_bounded_independently_of_the_target() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    for count in [0, 1, 8, 16, 64, 65] {
        fs::write(
            &path,
            format!(r#"{{"active_accounts":500,"target_tps":2,"signing_workers":{count}}}"#),
        )
        .unwrap();
        let load = Load::read(&path);
        if matches!(count, 0 | 65) {
            assert_eq!(load.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        } else {
            assert_eq!(
                load.unwrap(),
                Load {
                    workers: WorkerSettings::default(),
                    num_active_accounts: 500,
                    interval: Duration::from_millis(500),
                    signing_workers: count,
                }
            );
        }
    }
}

#[test]
fn the_payment_interval_spreads_the_payments_per_block_over_the_block_interval() {
    assert_eq!(payment_interval(5, 10), Duration::from_secs(2));
    assert_eq!(payment_interval(141, 60), Duration::from_millis(425));
    assert_eq!(payment_interval(283, 180), Duration::from_millis(636));
    // One payment per block, however long the block interval: not one a minute.
    assert_eq!(payment_interval(1, 600), Duration::from_secs(600));
    assert_eq!(payment_interval(5, 3_600), Duration::from_secs(720));
    assert_eq!(payment_interval(1, 86_400), Duration::from_secs(86_400));
    // And no faster than the transaction simulator sends.
    assert_eq!(payment_interval(1_024, 1), MIN_PAYMENT_INTERVAL);
    assert_eq!(payment_interval(100, 1), MIN_PAYMENT_INTERVAL);
    assert_eq!(payment_interval(99, 1), Duration::from_millis(10));
    assert_eq!(payment_interval(50, 1), Duration::from_millis(20));
    assert_eq!(payment_interval(u64::MAX, 1), MIN_PAYMENT_INTERVAL);
    // The default is the default number of payments over the default block interval.
    assert_eq!(
        SimulatorConfig::default().payment_interval,
        Duration::from_secs(4)
    );
}

#[test]
fn invalid_worker_settings_are_rejected_before_launch() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    let config = SimulatorConfig {
        settings: Some(path.clone()),
        ..SimulatorConfig::default()
    };
    // A network without SLH-BLAKE2s-128f, for the entry it refuses.
    let params = ChainParams {
        schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        ..default_config().params
    };
    for (entry, kind, message) in [
        (
            r#""single_key":1"#,
            io::ErrorKind::InvalidData,
            "expected a boolean",
        ),
        (
            r#""scheme_probabilities":null"#,
            io::ErrorKind::InvalidData,
            "expected a map of signature schemes",
        ),
        (
            r#""scheme_probabilities":[100,0,0,0]"#,
            io::ErrorKind::InvalidData,
            "expected a map of signature schemes",
        ),
        (
            r#""scheme_probabilities":{}"#,
            io::ErrorKind::InvalidData,
            "scheme_probabilities must sum to 100",
        ),
        (
            r#""scheme_probabilities":{"unknown":100}"#,
            io::ErrorKind::InvalidData,
            "unknown signature scheme unknown",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128s":99}"#,
            io::ErrorKind::InvalidData,
            "scheme_probabilities must sum to 100",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128s":101}"#,
            io::ErrorKind::InvalidData,
            "scheme_probabilities must sum to 100",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128s":-1}"#,
            io::ErrorKind::InvalidData,
            "expected u8",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128s":0.5}"#,
            io::ErrorKind::InvalidData,
            "expected u8",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128s":0,"SLH-BLAKE2s-128s":100}"#,
            io::ErrorKind::InvalidData,
            "duplicate signature scheme SLH-BLAKE2s-128s",
        ),
        (
            r#""scheme_probabilities":{"SLH-BLAKE2s-128f":100}"#,
            io::ErrorKind::InvalidInput,
            "SLH-BLAKE2s-128f, which the network does not accept",
        ),
    ] {
        fs::write(
            &path,
            format!(r#"{{"active_accounts":2,"target_tps":1,{entry}}}"#),
        )
        .unwrap();
        let Err(error) = Workload::new(&config, NetworkChoice::Devnet, params) else {
            panic!("accepted invalid setting {entry}");
        };
        assert_eq!(error.kind(), kind, "{entry}");
        assert!(error.to_string().contains(message), "{entry}: {error}");
    }
}

#[test]
fn growing_the_worker_set_checks_the_first_long_delay_cycle() {
    let mut params = default_config().params;
    params.schemes = SchemeSet::single(SignatureScheme::SlhBlake2s128s);
    // At 0.0002 STRK per gas the first three workers can pay their fees.
    // Worker 3 also needs a cancellation, a second payment and an overdraft.
    let price = GasPrice(200_000_000_000_000);
    params.fee_params = FeeParams::new(price, price).unwrap();
    let budget = |count| {
        Load::new(count, MIN_PAYMENT_INTERVAL, 1)
            .unwrap()
            .check_budget(&params, 0)
    };
    budget(3).unwrap();
    assert_eq!(budget(4).unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn only_pacing_and_capacity_change_on_reload() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    let write = |single_key, percent: u8, count| {
        let rest = 100 - percent;
        let settings = serde_json::json!({
            "active_accounts": count,
            "target_tps": 1,
            "single_key": single_key,
            "scheme_probabilities": {"SLH-BLAKE2s-128s": percent, "SLH-BLAKE2s-128f": rest},
        });
        fs::write(&path, settings.to_string()).unwrap();
    };
    write(true, 20, 2);
    let initial = Load::read(&path).unwrap();
    write(true, 20, 6);
    assert_eq!(initial.reload(&path).unwrap().num_active_accounts, 6);
    for (single_key, percent) in [(false, 20), (true, 21)] {
        write(single_key, percent, 8);
        assert_eq!(
            initial.reload(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn weighted_workers_keep_their_scheme_on_growth_and_restart_and_sign_alone() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    fs::write(&path, include_str!("../load.example.json")).unwrap();
    let config = SimulatorConfig {
        id: 1,
        settings: Some(path),
        ..SimulatorConfig::default()
    };
    let blake = SignatureScheme::SlhBlake2s128f;
    let sha = SignatureScheme::SlhDsaSha2_128f;
    let params = ChainParams {
        network: NetworkId(1),
        schemes: SchemeSet::new(&[blake, sha]).unwrap(),
        ..default_config().params
    };
    let mut workload = Workload::new(&config, NetworkChoice::Devnet, params).unwrap();
    let settings = workload.load.workers;
    let mut accounts = settings.accounts(&params, &SeedSource::Public, config.id, 0..2);
    accounts.extend(settings.accounts(&params, &SeedSource::Public, config.id, 2..6));
    let addresses = |workers: &[WalletAccount]| {
        workers
            .iter()
            .map(WalletAccount::address)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        addresses(&accounts),
        addresses(&settings.accounts(&params, &SeedSource::Public, config.id, 0..6))
    );
    assert_eq!(
        accounts
            .iter()
            .map(|account| account.key().scheme())
            .collect::<Vec<_>>(),
        [blake, blake, blake, sha, sha, sha]
    );
    workload.payments.recipients = addresses(&accounts);
    let owner = accounts[5].key().public_key().clone();
    let mut wallet = workload.shared.wallet.lock().unwrap();
    wallet.extend(accounts);
    wallet.observe_account(
        5,
        AccountRecord {
            balance: WORKER_BALANCE,
            nonce: Nonce(0),
        },
        1_000,
        |_| true,
    );
    let payment = wallet
        .send(5, workload.payments.next_order(5, Nonce(0)), 1_000)
        .unwrap();
    assert!(matches!(payment.body.action, Action::Transfer { .. }));
    assert_eq!(
        payment.authorization.signers(),
        RoleLists::from_single_signers(Some(owner), None)
    );
    payment
        .authorization
        .verify_signatures(&payment.tx_hash(params.network), params.schemes)
        .unwrap();
}
