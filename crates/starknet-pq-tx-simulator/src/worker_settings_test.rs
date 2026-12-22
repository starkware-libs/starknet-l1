use super::*;
use starknet_pq_devnet::cli::default_config;
use starknet_pq_ledger_core::PolicyRef;

#[test]
fn scheme_selection_is_independent_of_the_policy() {
    let mut params = default_config().params;
    let blake = SignatureScheme::SlhBlake2s128f;
    let sha = SignatureScheme::SlhDsaSha2_128f;
    params.schemes = SchemeSet::new(&[blake, sha]).unwrap();
    let single = WorkerSettings {
        single_key: true,
        ..WorkerSettings::default()
    };
    let workers = single.accounts(&params, &SeedSource::Public, 0, 0..2);
    assert_eq!(workers[0].key().scheme(), blake);
    assert_eq!(workers[1].key().scheme(), sha);
    let mixed = WorkerSettings {
        single_key: false,
        scheme_probabilities: serde_json::from_str(r#"{"SLH-DSA-SHA2-128f":100}"#).unwrap(),
    };
    let workers = mixed.accounts(&params, &SeedSource::Public, 0, 0..6);
    assert_eq!(
        workers.iter().map(|w| w.key().scheme()).collect::<Vec<_>>(),
        [sha; 6]
    );
    assert!(workers[3].transfers_wait());
    assert_eq!(
        PolicyRef::Stored(workers[3].policy()).guardian(),
        Some(workers[0].address())
    );
    assert_eq!(workers[5].recovery_key().unwrap().scheme(), sha);
    let suffix = mixed.accounts(&params, &SeedSource::Public, 0, 3..6);
    assert_eq!(suffix[0].policy(), workers[3].policy());
    assert_eq!(
        suffix[2].recovery_key().unwrap().address(),
        workers[5].recovery_key().unwrap().address()
    );
}
