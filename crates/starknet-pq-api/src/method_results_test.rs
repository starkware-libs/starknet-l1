use starknet_pq_pow::aux_pow::AUX_POW_CHAIN_ID;
use std::collections::BTreeSet;

use jsonrpsee::core::server::{MethodResponse, ResponsePayload};
use jsonrpsee::types::Id;
use proptest::prelude::*;
use serde_json::{Value, json};
use starknet_pq_ledger_core::domain_tags::{BLOCK_HASH_TAG, TX_HASH_TAG};
use starknet_pq_ledger_core::{
    AccountPolicy, BoundedVec, CancelCount, ChainId, Delay, DelayParams, FeeParams, GasAmount,
    GasPrice, LogicalKey, MAX_TXS_PER_BLOCK, METADATA_BYTES, Metadata, PublicKey, RoleLists,
    SignatureScheme, TokenId, TransactionVersion, Triplet, TripletIndex,
};
use starknet_pq_ledger_core::{Decode, decode_exact};
use starknet_pq_ledger_core::{LedgerHash, LedgerHasher};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::hash::{BlockHash, Digest};
use starknet_pq_p2p::node::{PolicyStateAtHead, TxInclusion};
use starknet_pq_p2p::release_outcome::{ReleaseEffect, ReleaseListEntry};
use starknet_pq_p2p::storage::{Arrival, BlockStatus, StoredHeader};
use starknet_pq_p2p::transaction::{Action, Amount, Nonce, Transfer, Transfers, TxBody};
use starknet_pq_p2p::transfer_status::DelayedStatusError;
use starknet_pq_p2p::units::Height;
use starknet_pq_p2p::upgrades::{Upgrade, UpgradeId};
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

use super::*;
use crate::api_error::Role;
use crate::api_server::ApiLimits;
use crate::hex_param::from_hex;
use crate::network_info::{API_VERSION, NetworkInfo, NetworkResult};
use crate::policy_state_result::PendingChangeResult;

fn hex_of(byte: u8) -> String {
    to_prefixed_hex(&[byte; 32])
}

fn head(height: u64) -> ChainHead {
    ChainHead {
        hash: BlockHash(Digest([0xaa; 32])),
        height: Height(height),
        total_work: Work::from(1),
    }
}

fn header() -> BlockHeader {
    BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash: BlockHash(Digest([1; 32])),
        height: Height(7),
        tx_list_commitment: Digest([2; 32]),
        release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
        gas_used: GasAmount(52_048),
        reward_address: Address(Digest([3; 32])),
        timestamp: 1_764_750_000,
        difficulty_target: CompactTarget::EASIEST,
    }
}

#[test]
fn amounts_and_prices_are_decimal_strings_up_to_the_largest() {
    let account = AccountAtHead {
        head: head(7),
        record: AccountRecord {
            balance: Amount(u128::MAX),
            nonce: Nonce(u64::MAX),
            waiting_fees: Amount(u128::MAX),
            cancel_count: CancelCount(u32::MAX),
        },
        policy_state: PolicyStateAtHead::default(),
    };
    assert_eq!(
        serde_json::to_value(AccountResult::new(Address(Digest([4; 32])), &account)).unwrap(),
        json!({
            "head": {"hash": hex_of(0xaa), "height": "7"},
            "address": hex_of(4),
            "exists": true,
            "balance": "340282366920938463463374607431768211455",
            "nonce": "18446744073709551615",
            "waiting_fees": "340282366920938463463374607431768211455",
            "policy_state": PolicyStateResult::from(&PolicyStateAtHead::default()),
            "alert": null,
        })
    );
    let head_result = HeadResult::from(HeadWithHeader {
        head: head(7),
        header: header(),
    });
    assert_eq!(
        serde_json::to_value(head_result).unwrap(),
        json!({
            "hash": hex_of(0xaa),
            "height": "7",
            "timestamp": "1764750000",
        })
    );
}

#[test]
fn forks_include_parent_links_and_snapshot_head() {
    let forks = Forks {
        head: head(2),
        current: vec![ForkBlock {
            height: Height(2),
            hash: BlockHash::from([0xaa; 32]),
            parent_hash: BlockHash::from([2; 32]),
        }],
        older_height: Some(Height(1)),
        newer_height: None,
        blocks: vec![ForkBlock {
            height: Height(2),
            hash: BlockHash::from([1; 32]),
            parent_hash: BlockHash::from([2; 32]),
        }],
        truncated: false,
    };
    assert_eq!(
        json!(ForksResult::from(forks)),
        json!({
            "head":{"height":"2","hash":hex_of(0xaa)},
            "current":[{"height":"2","hash":hex_of(0xaa),"parent_hash":hex_of(2)}],
            "older_height":"1", "newer_height":null,
            "blocks":[{"height":"2","hash":hex_of(1),"parent_hash":hex_of(2)}],
            "truncated":false
        })
    );
}

#[test]
fn an_address_without_a_record_does_not_exist() {
    let account = AccountAtHead {
        head: head(0),
        record: AccountRecord::default(),
        policy_state: PolicyStateAtHead::default(),
    };
    let result = serde_json::to_value(AccountResult::new(Address::default(), &account)).unwrap();
    assert_eq!(result["exists"], json!(false));
    assert_eq!(result["balance"], json!("0"));
    assert_eq!(result["nonce"], json!("0"));
    assert_eq!(result["waiting_fees"], json!("0"));
    assert_eq!(result.get("pool_tx_hash"), None);
    // A record with a nonce and no balance exists: the account spent all it had.
    let spent = AccountAtHead {
        record: AccountRecord {
            nonce: Nonce(1),
            ..AccountRecord::default()
        },
        ..account
    };
    assert!(AccountResult::new(Address::default(), &spent).exists);
}

#[test]
fn test_an_account_shows_its_current_alert_until_cleared() {
    let mut account = AccountAtHead {
        head: head(4),
        record: AccountRecord::default(),
        policy_state: PolicyStateAtHead::default(),
    };
    let alert = |account: &AccountAtHead| {
        serde_json::to_value(AccountResult::new(Address::default(), account)).unwrap()["alert"]
            .clone()
    };
    assert_eq!(alert(&account), json!(null));
    account
        .policy_state
        .watcher
        .transition(Delay::TwoHours, 1_000_030)
        .unwrap();
    assert_eq!(alert(&account), json!({"level":3,"level_set_at":"1000030"}));
    account
        .policy_state
        .watcher
        .transition(Delay::SixHours, 1_000_031)
        .unwrap();
    assert_eq!(alert(&account), json!({"level":4,"level_set_at":"1000031"}));
    account
        .policy_state
        .watcher
        .transition(Delay::Zero, 1_021_631)
        .unwrap();
    assert_eq!(alert(&account), json!(null));
}

#[test]
fn test_watcher_levels_preserve_idle_slots_and_use_the_maximum() {
    let account = AccountAtHead {
        head: head(4),
        record: AccountRecord::default(),
        policy_state: PolicyStateAtHead {
            watcher_alert_levels: Some(vec![Delay::Zero, Delay::SixHours, Delay::TwoHours]),
            ..PolicyStateAtHead::default()
        },
    };
    let result = serde_json::to_value(AccountResult::new(Address::default(), &account)).unwrap();
    assert_eq!(result["watcher_alert_levels"], json!([0, 4, 3]));
    assert_eq!(result["watcher_delay_level"], 4);
}

#[test]
fn test_an_account_shows_full_active_keys() {
    let policy_state = PolicyStateAtHead {
        active: Some(AccountPolicy::single_key(block_key(0xc1))),
        ..PolicyStateAtHead::default()
    };
    let account = AccountAtHead {
        head: head(3),
        record: AccountRecord {
            nonce: Nonce(1),
            ..AccountRecord::default()
        },
        policy_state: policy_state.clone(),
    };
    let result = AccountResult::new(Address(Digest([4; 32])), &account);
    assert_eq!(result.policy_state, PolicyStateResult::from(&policy_state));
    assert_eq!(
        serde_json::to_value(result).unwrap()["policy_state"]["in_force"]["keys"],
        json!([[{"scheme":"slh_blake2s_128s","public_key":hex_of(0xc1)},null]])
    );
}

#[test]
fn invalid_block_depth_is_an_internal_error() {
    let hash = BlockHash(Digest([6; 32]));
    for (height, head_height) in [(11, 10), (0, u64::MAX)] {
        assert_eq!(
            ConfirmedBlock::new(hash, Height(height), head(head_height)),
            Err(ApiError::Internal {
                reason: format!(
                    "invalid depth for block at height {height} with head at {head_height}"
                ),
            })
        );
    }
}

#[test]
fn status_reports_only_canonical_inclusion_at_the_observed_head() {
    let status = |inclusion| {
        let status = TxStatus {
            head: head(10),
            txs_kept_from_height: Height(6),
            inclusion,
            delayed: Ok(None),
        };
        serde_json::to_value(TxStatusResult::new(TxHash(Digest([5; 32])), status).unwrap()).unwrap()
    };
    let head_ref = json!({"hash": hex_of(0xaa), "height": "10"});
    assert_eq!(
        status(None),
        json!({"head": head_ref, "txs_kept_from_height": "6", "inclusion": null})
    );
    for (height, depth) in [(10, "1"), (7, "4")] {
        assert_eq!(
            status(Some(TxInclusion {
                block_hash: BlockHash(Digest([6; 32])),
                height: Height(height),
                position: 2,
            })),
            json!({
                "head": head_ref,
                "txs_kept_from_height": "6",
                "inclusion": {"hash": hex_of(6), "height": height.to_string(), "position": 2, "depth": depth},
                "delayed": null,
            })
        );
    }
}

#[test]
fn test_an_included_transfer_that_waits_shows_where_it_stands() {
    let delayed = |state| {
        let status = TxStatus {
            head: head(10),
            txs_kept_from_height: Height(1),
            inclusion: Some(TxInclusion {
                block_hash: BlockHash(Digest([6; 32])),
                height: Height(7),
                position: 0,
            }),
            delayed: Ok(Some(DelayedStatus {
                state,
                release_time: 1_764_750_120,
            })),
        };
        let result = TxStatusResult::new(TxHash(Digest([5; 32])), status).unwrap();
        assert_eq!(
            result.inclusion.as_ref().unwrap().block.depth,
            DecimalU64(4)
        );
        serde_json::to_value(result).unwrap()["delayed"].clone()
    };
    let shown = [
        (
            DelayedState::Waiting,
            json!({"outcome": null, "reason": null, "release_at": "1764750120",
                "release_block": null}),
        ),
        (
            DelayedState::Released {
                block_hash: BlockHash(Digest([9; 32])),
                height: Height(9),
            },
            json!({"outcome": "released", "reason": null, "release_at": "1764750120",
                "release_block": {"hash": hex_of(9), "height": "9", "depth": "2"}}),
        ),
        (
            DelayedState::Dropped {
                reason: DropReason::InsufficientFunds,
                block_hash: BlockHash(Digest([9; 32])),
                height: Height(9),
            },
            json!({"outcome": "dropped", "reason": "insufficient_funds",
                "release_at": "1764750120", "release_block": {"hash": hex_of(9), "height": "9", "depth": "2"}}),
        ),
        (
            DelayedState::Dropped {
                reason: DropReason::Canceled,
                block_hash: BlockHash(Digest([9; 32])),
                height: Height(9),
            },
            json!({"outcome": "dropped", "reason": "canceled", "release_at": "1764750120",
                "release_block": {"hash": hex_of(9), "height": "9", "depth": "2"}}),
        ),
    ];
    for (state, expected) in shown {
        assert_eq!(delayed(state), expected, "{state:?}");
    }
}

#[test]
fn test_a_status_index_that_breaks_its_rules_is_a_broken_state() {
    let status = TxStatus {
        head: head(10),
        txs_kept_from_height: Height(1),
        inclusion: Some(TxInclusion {
            block_hash: BlockHash(Digest([6; 32])),
            height: Height(7),
            position: 0,
        }),
        delayed: Err(DelayedStatusError::SecondRequest {
            block_hash: BlockHash(Digest([9; 32])),
        }),
    };
    assert_eq!(
        TxStatusResult::new(TxHash(Digest([5; 32])), status),
        Err(ApiError::Internal {
            reason: format!(
                "the delayed transfer of {}: block {} has a second request of the transfer in \
                 the status index",
                hex_of(5),
                hex_of(9)
            ),
        })
    );
}

#[test]
fn a_submission_names_the_hash_and_the_place() {
    assert_eq!(
        serde_json::to_value(SubmitResult::new(TxHash(Digest([8; 32])), StatusName::Pool)).unwrap(),
        json!({"hash": hex_of(8), "status": "pool"})
    );
}

/// A body of account 7 at nonce 3 that does `action`.
fn body_with(action: Action) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: Address(Digest([7; 32])),
        nonce: Nonce(3),
        price: GasPrice(30),
        action,
        metadata: None,
    }
}

fn body() -> TxBody {
    body_with(Action::Transfer {
        triplet_index: TripletIndex::new(0).unwrap(),
        token_id: TokenId::Strk,
        transfers: Transfers::new(vec![
            Transfer {
                recipient: Address(Digest([8; 32])),
                amount: Amount(u128::MAX),
            },
            Transfer {
                recipient: Address(Digest([9; 32])),
                amount: Amount(1),
            },
        ])
        .unwrap(),
    })
}

#[test]
fn test_each_role_reports_the_keys_it_commits() {
    for (sender, guardian) in [(true, false), (true, true), (false, true)] {
        let entry = TxListEntry {
            tx_hash: TxHash(Digest([0xd1; 32])),
            keys: RoleLists::from_single_signers(
                sender.then(|| block_key(0xc1)),
                guardian.then(|| block_key(0xc2)),
            ),
        };
        let result = EntryResult::new(&entry, BODIES, None);
        assert_eq!(
            result.signers,
            EntrySigners::Full {
                sender_signers: sender.then(|| block_key(0xc1)).into_iter().collect(),
                guardian_signers: guardian.then(|| block_key(0xc2)).into_iter().collect(),
            }
        );
    }
}

#[test]
fn a_block_gives_its_difficulty_target_as_eight_hex_digits_of_the_compact_form() {
    // The hardest target's first byte is `0x09`: its leading zero is kept.
    for (difficulty_target, expected) in [
        (CompactTarget::EASIEST, "0x207fffff"),
        (CompactTarget::HARDEST, "0x09010000"),
    ] {
        let mut contents = block_contents(Vec::new());
        contents.stored.header.difficulty_target = difficulty_target;
        let result = BlockResult::new(&contents, BlockParts::default());
        assert_eq!(json!(result.difficulty_target), json!(expected));
    }
}

#[test]
fn a_block_lists_its_hashes_and_its_bodies_only_when_asked() {
    // Independently computed over one scheme-2 signer per role, 0xc1 then 0xc2.
    const EXPECTED_DIGEST: &str =
        "0x2da1a0abe5bef3a373d9957e9c997cddf39d38683ea6863dfcc8fbec8665d7b9";

    let body = body();
    let contents = |bodies| BlockContents {
        bodies,
        ..block_contents(vec![TxListEntry {
            tx_hash: body.tx_hash(ChainId::DEVNET),
            keys: RoleLists::from_single_signers(Some(block_key(0xc1)), Some(block_key(0xc2))),
        }])
    };
    let tx_hash = to_prefixed_hex(body.tx_hash(ChainId::DEVNET).as_bytes());
    let without = json!({
        "hash": hex_of(0xbb),
        "height": "12",
        "upgrade_id": "0xc427aef6",
        "parent_hash": hex_of(1),
        "timestamp": "1764750000",
        "gas_used": "52048",
        "reward_address": hex_of(3),
        "tx_list_commitment": hex_of(2),
        "release_commitment": hex_of(4),
        "difficulty_target": "0x207fffff",
        "tx_entries": [{
            "tx_hash": tx_hash,
            "signer_keys_hash": EXPECTED_DIGEST
        }],
    });
    assert_eq!(
        serde_json::to_value(BlockResult::new(&contents(None), BlockParts::default())).unwrap(),
        without
    );
    // Asked for, and held.
    let mut with = without;
    with["tx_entries"][0] = json!({
        "tx_hash": tx_hash,
        "sender_signers":[{"scheme":"slh_blake2s_128s","public_key":hex_of(0xc1)}],
        "guardian_signers":[{"scheme":"slh_blake2s_128s","public_key":hex_of(0xc2)}]
    });
    with["tx_entries"][0]["body"] = json!({
        "version": 1,
        "sender": hex_of(7),
        "nonce": "3",
        "price": "30",
        "action":"transfer","triplet_index":0,"token_id":0,"transfers": [
            {"recipient": hex_of(8), "amount": "340282366920938463463374607431768211455"},
            {"recipient": hex_of(9), "amount": "1"},
        ],
        "metadata": null,
    });
    assert_eq!(
        serde_json::to_value(BlockResult::new(
            &contents(Some(vec![Some(BlockBody {
                body: body.clone(),
                effect: None
            })])),
            BODIES
        ))
        .unwrap(),
        with
    );
    // Asked for, and not all held: the field is there, and null.
    let mut not_held = with;
    not_held["tx_entries"][0]["body"] = json!(null);
    assert_eq!(
        serde_json::to_value(BlockResult::new(&contents(None), BODIES)).unwrap(),
        not_held
    );
}

#[test]
fn test_partial_bodies_keep_their_positions_in_both_forms() {
    let alert = body_with(Action::Alert {
        level: Delay::TwoHours,
    });
    let mut block = block_of(header(), vec![body(), body(), body(), alert.clone()]);
    let slots = block.bodies.as_mut().unwrap();
    slots[0].as_mut().unwrap().effect = Some(TransferEffect::Paid);
    slots[1] = None;
    slots[2].as_mut().unwrap().effect = Some(TransferEffect::Delayed);
    let value = serde_json::to_value(
        BlockResult::new(&block, BODIES)
            .with_raw(&block, Some(&aux_pow_of(&block)))
            .unwrap(),
    )
    .unwrap();
    let entries = &value["tx_entries"];
    assert_eq!(entries[0]["body"]["action"], "transfer");
    assert!(entries[0]["body"].get("effect").is_none());
    assert!(entries[0]["body"].get("release_at").is_none());
    assert_eq!(entries[1].get("body"), Some(&Value::Null));
    assert_eq!(entries[0]["effect"], "paid");
    assert!(entries[1].get("effect").is_none());
    assert_eq!(entries[2]["effect"], "delayed");
    assert_eq!(entries[3]["body"]["action"], "alert");
    assert!(entries[3].get("effect").is_none());
    assert_eq!(
        value["raw_bodies"],
        json!([
            to_prefixed_hex(&body().encode()),
            null,
            to_prefixed_hex(&body().encode()),
            to_prefixed_hex(&alert.encode())
        ])
    );
}

#[test]
fn test_a_block_lists_only_final_releases_in_commitment_order_when_asked() {
    let release = |tx_hash: u8, effect| ReleaseListEntry {
        tx_hash: TxHash(Digest([tx_hash; 32])),
        effect,
    };
    let releases = vec![
        release(0xd1, ReleaseEffect::Released),
        release(
            0xd2,
            ReleaseEffect::Rescheduled {
                release_time: u64::MAX,
            },
        ),
        release(0xd3, ReleaseEffect::DroppedCanceled),
        release(0xd4, ReleaseEffect::DroppedInsufficientFunds),
    ];
    let contents = |releases| BlockContents {
        releases,
        ..block_contents(Vec::new())
    };
    let without = serde_json::to_value(BlockResult::new(
        &contents(Some(releases.clone())),
        BlockParts::default(),
    ))
    .unwrap();
    assert_eq!(without.get("releases"), None);
    // Asked for, and held: each in order, with what became of it.
    let mut with = without.clone();
    with["releases"] = json!([
        {"tx_hash": hex_of(0xd1), "outcome": "released"},
        {"tx_hash": hex_of(0xd3), "outcome": "dropped"},
        {"tx_hash": hex_of(0xd4), "outcome": "dropped"},
    ]);
    assert_eq!(
        serde_json::to_value(BlockResult::new(&contents(Some(releases)), RELEASES)).unwrap(),
        with
    );
    // A block that examined no row has an empty list.
    let mut empty = without.clone();
    empty["releases"] = json!([]);
    assert_eq!(
        serde_json::to_value(BlockResult::new(&contents(Some(Vec::new())), RELEASES)).unwrap(),
        empty
    );
    // Asked for, and not held: the field is there, and null.
    let mut not_held = without.clone();
    not_held["releases"] = json!(null);
    assert_eq!(
        serde_json::to_value(BlockResult::new(&contents(None), RELEASES)).unwrap(),
        not_held
    );
    // Both parts asked for: each has its field.
    let mut both = without;
    both["releases"] = json!([]);
    assert_eq!(
        serde_json::to_value(BlockResult::new(
            &BlockContents {
                bodies: Some(Vec::new()),
                ..contents(Some(Vec::new()))
            },
            BlockParts {
                bodies: true,
                raw: false,
                releases: true,
            },
        ))
        .unwrap(),
        both
    );
}

#[test]
fn test_unrequested_raw_fields_are_absent() {
    let contents = BlockContents {
        releases: Some(Vec::new()),
        ..block_contents(vec![TxListEntry {
            tx_hash: TxHash(Digest([0xd1; 32])),
            keys: RoleLists::from_single_signers(Some(block_key(0xc1)), None),
        }])
    };
    let parts = BlockParts {
        bodies: true,
        raw: false,
        releases: true,
    };
    // The whole result as text, every field in its order, with nothing of the raw form.
    let value = serde_json::to_value(BlockResult::new(&contents, parts)).unwrap();
    for field in ["raw_header", "raw_bodies", "raw_aux_pow"] {
        assert!(value.get(field).is_none());
    }
    assert_eq!(value["releases"], json!([]));
    assert_eq!(
        value["tx_entries"],
        json!([{
            "tx_hash":hex_of(0xd1),
            "sender_signers":[{"scheme":"slh_blake2s_128s","public_key":hex_of(0xc1)}],
            "guardian_signers":[],"body":null
        }])
    );
}

#[test]
fn the_raw_form_is_the_header_and_every_body_encoded_beside_the_decoded_fields() {
    let bodies = vec![
        TxBody {
            metadata: Some(Metadata([0x4d; METADATA_BYTES])),
            ..body()
        },
        body_with(Action::Alert {
            level: Delay::TwoHours,
        }),
        body_with(Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).unwrap(),
            stop_actions: true,
            proposed_policy: AccountPolicy::single_key(block_key(2)),
        }),
    ];
    let contents = block_of(header(), bodies.clone());
    let decoded = BlockResult::new(&contents, BODIES);
    let mut with_raw = serde_json::to_value(
        decoded
            .clone()
            .with_raw(&contents, Some(&aux_pow_of(&contents)))
            .unwrap(),
    )
    .unwrap();

    assert_eq!(header_of_raw(&with_raw), header());
    assert_eq!(bodies_of_raw(&with_raw), bodies);
    let entries = &with_raw["tx_entries"];
    assert_eq!(entries[1]["body"]["level"], 3);
    let proposal = &entries[2]["body"]["proposed_policy"];
    assert_eq!(proposal["transfer_triplets"][0]["delay_level"], 0);
    assert_eq!(proposal["change_policy_triplets"][0]["delay_level"], 0);
    assert_raw_form_hashes_to_the_decoded_one(&with_raw);
    // The raw form adds its three fields and changes no other.
    let fields = with_raw.as_object_mut().unwrap();
    assert!(fields.remove("raw_header").is_some());
    assert!(fields.remove("raw_bodies").is_some());
    assert!(fields.remove("raw_aux_pow").is_some());
    assert_eq!(with_raw, serde_json::to_value(decoded).unwrap());
}

#[test]
fn test_full_block_with_all_fields_fits_the_default_response_limit() {
    // The default 450M release budget at 10,000 gas per empty transfer.
    const MAX_EMPTY_RELEASES: usize = 45_000;

    // Repeat a transfer with full-width amounts to stress serialization alone.
    let recipients = (0..Transfers::MAX_LEN)
        .map(|index| Transfer {
            recipient: Address(Digest([u8::try_from(index).unwrap(); 32])),
            amount: Amount(u128::MAX),
        })
        .collect();
    let mut payment = body_with(Action::Transfer {
        triplet_index: TripletIndex::new(0).unwrap(),
        token_id: TokenId::Strk,
        transfers: Transfers::new(recipients).unwrap(),
    });
    payment.metadata = Some(Metadata([0xff; METADATA_BYTES]));
    let mut block = block_of(header(), vec![payment; MAX_TXS_PER_BLOCK]);
    let release = ReleaseListEntry {
        tx_hash: TxHash(Digest([0xd1; 32])),
        effect: ReleaseEffect::Released,
    };
    block.releases = Some(vec![release; MAX_EMPTY_RELEASES]);
    let parts = BlockParts {
        bodies: true,
        raw: true,
        releases: true,
    };
    let result = BlockResult::new(&block, parts)
        .with_raw(&block, Some(&aux_pow_of(&block)))
        .unwrap();
    let limit = usize::try_from(ApiLimits::default().max_response_bytes).unwrap();
    let response = MethodResponse::response(
        Id::Number(u64::MAX),
        ResponsePayload::success(result),
        limit,
    );
    assert_eq!(response.as_error_code(), None);
}

#[test]
fn the_raw_form_alone_has_the_bodies_bytes_and_no_decoded_transactions() {
    let contents = block_of(header(), vec![body()]);
    let parts = BlockParts {
        raw: true,
        ..BlockParts::default()
    };
    let raw_alone = serde_json::to_value(
        BlockResult::new(&contents, parts)
            .with_raw(&contents, Some(&aux_pow_of(&contents)))
            .unwrap(),
    )
    .unwrap();
    let entry = &raw_alone["tx_entries"][0];
    assert_eq!(entry.get("body"), None);
    assert_eq!(entry["sender_signers"][0]["public_key"], hex_of(0xc1));
    assert!(entry.get("signer_keys_hash").is_none());
    assert_eq!(
        raw_alone["raw_bodies"],
        json!([to_prefixed_hex(&body().encode())])
    );
    // A block of no transaction has an empty list, not `null`.
    let empty = block_of(header(), Vec::new());
    assert_eq!(
        serde_json::to_value(
            BlockResult::new(&empty, parts)
                .with_raw(&empty, Some(&aux_pow_of(&empty)))
                .unwrap()
        )
        .unwrap()["raw_bodies"],
        json!([])
    );
}

#[test]
fn the_raw_bodies_are_null_and_the_raw_header_is_there_when_the_node_holds_no_bodies() {
    let held = block_of(header(), vec![body()]);
    let not_held = BlockContents {
        bodies: None,
        ..held
    };
    let result = serde_json::to_value(
        BlockResult::new(&not_held, BODIES)
            .with_raw(&not_held, Some(&aux_pow_of(&not_held)))
            .unwrap(),
    )
    .unwrap();
    // As the decoded bodies are.
    assert_eq!(result["tx_entries"][0].get("body"), Some(&json!(null)));
    assert_eq!(result.get("raw_bodies"), Some(&json!(null)));
    assert_eq!(header_of_raw(&result), header());
    assert_eq!(
        result["tx_entries"][0]["tx_hash"],
        json!(to_prefixed_hex(body().tx_hash(ChainId::DEVNET).as_bytes()))
    );
}

#[test]
fn the_raw_aux_pow_is_the_stored_one_and_null_for_genesis() {
    let contents = block_of(header(), vec![body()]);
    let aux_pow = aux_pow_of(&contents);
    let result = serde_json::to_value(
        BlockResult::new(&contents, BlockParts::default())
            .with_raw(&contents, Some(&aux_pow))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        result["raw_aux_pow"],
        json!(to_prefixed_hex(&aux_pow.encode()))
    );

    let genesis = genesis_of(contents);
    let of_genesis = serde_json::to_value(
        BlockResult::new(&genesis, BlockParts::default())
            .with_raw(&genesis, None)
            .unwrap(),
    )
    .unwrap();
    // Present and `null`, not left out.
    assert_eq!(of_genesis.get("raw_aux_pow"), Some(&json!(null)));
}

#[test]
fn a_block_past_genesis_stored_without_an_aux_pow_is_a_broken_state() {
    let contents = block_of(header(), vec![body()]);
    let result = BlockResult::new(&contents, BlockParts::default());
    assert_eq!(
        result.with_raw(&contents, None),
        Err(ApiError::Internal {
            reason: format!(
                "block {} at height 12 is stored without an AuxPoW",
                to_prefixed_hex(contents.hash.as_bytes())
            ),
        })
    );
}

#[test]
fn a_genesis_block_stored_with_an_aux_pow_is_a_broken_state() {
    let genesis = genesis_of(block_of(header(), vec![body()]));
    let result = BlockResult::new(&genesis, BlockParts::default());
    assert_eq!(
        result.with_raw(&genesis, Some(&aux_pow_of(&genesis))),
        Err(ApiError::Internal {
            reason: format!(
                "block {} at height 0 is stored with an AuxPoW",
                to_prefixed_hex(genesis.hash.as_bytes())
            ),
        })
    );
}

proptest! {
    #[test]
    fn any_raw_body_hashes_to_its_tx_hash_and_any_raw_header_to_the_block_hash(
        header in any_header(),
        bodies in prop::collection::vec(any_body(), 0..5),
    ) {
        let contents = block_of(header, bodies.clone());
        let result = serde_json::to_value(
            BlockResult::new(&contents, BlockParts::default())
                .with_raw(&contents, Some(&aux_pow_of(&contents)))
.unwrap(),
        )
        .unwrap();
        prop_assert_eq!(header_of_raw(&result), header);
        prop_assert_eq!(bodies_of_raw(&result), bodies);
        assert_raw_form_hashes_to_the_decoded_one(&result);
    }
}

/// `contents` as the genesis block: the same block at height 0.
fn genesis_of(contents: BlockContents) -> BlockContents {
    BlockContents {
        stored: StoredHeader {
            height: Height::GENESIS,
            ..contents.stored
        },
        ..contents
    }
}

/// An AuxPoW that commits to the hash of `contents` and meets the easiest target.
fn aux_pow_of(contents: &BlockContents) -> AuxPow {
    BitcoinJob::new(&contents.hash, 0)
        .unwrap()
        .grind(CompactTarget::EASIEST, 0, u32::MAX)
        .aux_pow
        .unwrap()
}

/// A stored block with `header` under its own hash and `bodies`, each listed under its own hash,
/// read with its bodies.
fn block_of(header: BlockHeader, bodies: Vec<TxBody>) -> BlockContents {
    let tx_list = bodies
        .iter()
        .map(|body| TxListEntry {
            tx_hash: body.tx_hash(ChainId::DEVNET),
            keys: RoleLists::from_single_signers(Some(block_key(0xc1)), None),
        })
        .collect();
    let mut contents = block_contents(tx_list);
    contents.hash = header.hash();
    contents.stored.header = header;
    contents.bodies = Some(
        bodies
            .into_iter()
            .map(|body| Some(BlockBody { body, effect: None }))
            .collect(),
    );
    contents
}

/// The bytes of a result's hex string `field`, at most those of the longest body, which is
/// longer than a header.
fn bytes_of_hex(field: &Value) -> Vec<u8> {
    from_hex(field.as_str().unwrap(), TxBody::MAX_ENCODED_BYTES).unwrap()
}

/// What a result's hex string `field` decodes to, from all of its bytes.
fn decoded_hex<T: Decode>(field: &Value) -> T {
    decode_exact(&bytes_of_hex(field)).unwrap()
}

/// The header a client decodes from a result's `raw_header`.
fn header_of_raw(result: &Value) -> BlockHeader {
    decoded_hex(&result["raw_header"])
}

/// The bodies a client decodes from a result's `raw_bodies`, in order.
fn bodies_of_raw(result: &Value) -> Vec<TxBody> {
    result["raw_bodies"]
        .as_array()
        .unwrap()
        .iter()
        .map(decoded_hex)
        .collect()
}

/// Asserts what lets a client check a block from the bytes alone, with no decoder: the hash of
/// `raw_header` under the block hash's tag is the result's `hash`, and the hash of each entry
/// of `raw_bodies` under the transaction hash's tag is the entry of `tx_entries` at the same
/// position. And `raw_aux_pow` commits to that block hash; its work is not checked here, since
/// a header of these tests may name a target its AuxPoW was not ground for.
fn assert_raw_form_hashes_to_the_decoded_one(result: &Value) {
    let block_hash = LedgerHasher::hash(BLOCK_HASH_TAG, &bytes_of_hex(&result["raw_header"]));
    assert_eq!(
        json!(to_prefixed_hex(block_hash.as_bytes())),
        result["hash"]
    );
    let aux_pow: AuxPow = decoded_hex(&result["raw_aux_pow"]);
    assert_eq!(
        aux_pow.check_commitment(&BlockHash(block_hash), AUX_POW_CHAIN_ID),
        Ok(())
    );
    let hashes_of_raw_bodies: Vec<Value> = result["raw_bodies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|raw_body| {
            json!(to_prefixed_hex(
                LedgerHasher::hash(
                    TX_HASH_TAG,
                    &[
                        ChainId::DEVNET.as_bytes().as_slice(),
                        &bytes_of_hex(raw_body)
                    ]
                    .concat(),
                )
                .as_bytes()
            ))
        })
        .collect();
    let entries = result["tx_entries"].as_array().unwrap();
    assert_eq!(hashes_of_raw_bodies.len(), entries.len());
    for (hash, entry) in hashes_of_raw_bodies.iter().zip(entries) {
        assert_eq!(hash, &entry["tx_hash"]);
    }
}

fn any_header() -> impl Strategy<Value = BlockHeader> {
    (
        any::<[u8; 4]>(),
        any::<[[u8; 32]; 4]>(),
        any::<[u64; 3]>(),
        prop_oneof![Just(CompactTarget::EASIEST), Just(CompactTarget::HARDEST)],
    )
        .prop_map(
            |(
                upgrade_id,
                [
                    parent_hash,
                    tx_list_commitment,
                    release_commitment,
                    reward_address,
                ],
                [height, gas, timestamp],
                difficulty_target,
            )| BlockHeader {
                upgrade_id: UpgradeId(upgrade_id),
                parent_hash: BlockHash(Digest(parent_hash)),
                height: Height(height),
                tx_list_commitment: Digest(tx_list_commitment),
                release_commitment: Digest(release_commitment),
                gas_used: GasAmount(gas),
                reward_address: Address(Digest(reward_address)),
                timestamp,
                difficulty_target,
            },
        )
}

/// A body of any sender, nonce, price and metadata, that pays one recipient or raises an
/// alert.
fn any_body() -> impl Strategy<Value = TxBody> {
    let action = prop_oneof![
        (any::<[u8; 32]>(), 1..=u128::MAX).prop_map(|(recipient, amount)| {
            Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                token_id: TokenId::Strk,
                transfers: Transfers::new(vec![Transfer {
                    recipient: Address(Digest(recipient)),
                    amount: Amount(amount),
                }])
                .unwrap(),
            }
        }),
        Just(Action::Alert {
            level: Delay::TwoHours
        }),
    ];
    (
        any::<[u8; 32]>(),
        any::<u64>(),
        any::<u128>(),
        any::<Option<[u8; METADATA_BYTES]>>(),
        action,
    )
        .prop_map(|(sender, nonce, price, metadata, action)| TxBody {
            sender: Address(Digest(sender)),
            nonce: Nonce(nonce),
            price: GasPrice(price),
            metadata: metadata.map(Metadata),
            ..body_with(action)
        })
}

/// What `spq_getBlock` asks for with `bodies` alone.
const BODIES: BlockParts = BlockParts {
    bodies: true,
    raw: false,
    releases: false,
};

/// The names of the fields of `value`, at any depth, that hold a JSON number or a list of
/// them, into `number_fields`, and of every field into `all_fields`.
fn collect_fields(
    value: &Value,
    number_fields: &mut BTreeSet<String>,
    all_fields: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                all_fields.insert(name.clone());
                let holds_a_number = match field {
                    Value::Number(_) => true,
                    Value::Array(items) => items.iter().any(Value::is_number),
                    _ => false,
                };
                if holds_a_number {
                    number_fields.insert(name.clone());
                }
                collect_fields(field, number_fields, all_fields);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_fields(item, number_fields, all_fields);
            }
        }
        _ => {}
    }
}

/// The fields the API writes as JSON numbers: each is 32 bits or fewer, or an index or a
/// count of a list that short. Every other integer is a decimal string.
const NUMBER_FIELDS: [&str; 15] = [
    "actual",
    "delay_level",
    "expected",
    "level",
    "owner_threshold",
    "position",
    "signature_index",
    "threshold_as_guardian",
    "threshold_as_watcher",
    "token_id",
    "triplet_index",
    "tx_versions",
    "version",
    "watcher_alert_levels",
    "watcher_delay_level",
];

/// The fields wider than 32 bits that the results of this test hold, none of which is a
/// number.
const WIDE_FIELDS: [&str; 23] = [
    "amount",
    "balance",
    "block_interval_seconds",
    "block_release_gas_limit",
    "depth",
    "expected_activation_at",
    "expected_nonce",
    "funded_accounts",
    "gas_used",
    "height",
    "level_set_at",
    "lowering_allowed_at",
    "max_price",
    "min_price",
    "max_future_timestamp_seconds",
    "nonce",
    "own_due_at",
    "price",
    "release_at",
    "replacement_allowed_at",
    "requested_at",
    "timestamp",
    "txs_kept_from_height",
];

#[test]
fn test_no_result_writes_an_integer_wider_than_32_bits_as_a_json_number() {
    let network = NetworkResult {
        unsafe_schemes: &[SignatureScheme::SlhDsaSha2_128s],
        info: NetworkInfo {
            api_version: API_VERSION,
            chain_id: ChainId::from_static("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            genesis_hash: BlockHash(Digest([1; 32])),
            tx_versions: &[1],
            block_interval_seconds: DecimalU64(60),
            max_future_timestamp_seconds: DecimalU64(7_200),
            funded_accounts: Some(DecimalU64(8)),
            node_commit: None,
            fee_params: FeeParams::new(GasPrice(1), GasPrice(u128::MAX)).unwrap(),
            delay_params: DelayParams::new(GasAmount(u64::MAX)).unwrap(),
        },
    };
    let head_result = HeadResult::from(HeadWithHeader {
        head: head(7),
        header: header(),
    });
    let mut account = AccountAtHead {
        head: head(7),
        record: AccountRecord::default(),
        policy_state: PolicyStateAtHead::default(),
    };
    account
        .policy_state
        .watcher
        .transition(Delay::TwoHours, 1_000_030)
        .unwrap();
    account.policy_state.watcher_alert_levels = Some(vec![Delay::Zero]);
    // A policy with every optional threshold set, so that each is written.
    let proposed_policy = AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(block_key(0xc1), None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::new(true, 1, Delay::TenMinutes).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, Delay::OneDay).unwrap()]).unwrap(),
        Some(Address::from([3; 32])),
        BoundedVec::new(vec![Address::from([4; 32])]).unwrap(),
        Some(1),
        Some(1),
    )
    .unwrap();
    let pending_change = PendingChangeResult {
        triplet_index: TripletIndex::new(0).unwrap(),
        stop_actions: true,
        proposed_policy,
        requested_at: DecimalU64(1),
        own_due_at: DecimalU64(2),
        expected_activation_at: DecimalU64(3),
    };
    let status = TxStatus {
        head: head(10),
        txs_kept_from_height: Height(1),
        inclusion: Some(TxInclusion {
            block_hash: BlockHash(Digest([6; 32])),
            height: Height(7),
            position: 0,
        }),
        delayed: Ok(Some(DelayedStatus {
            state: DelayedState::Released {
                block_hash: BlockHash(Digest([9; 32])),
                height: Height(9),
            },
            release_time: 1_764_750_120,
        })),
    };
    let body = body();
    let block = BlockContents {
        bodies: Some(vec![Some(BlockBody {
            body: body.clone(),
            effect: None,
        })]),
        ..block_contents(vec![TxListEntry {
            tx_hash: body.tx_hash(ChainId::DEVNET),
            keys: RoleLists::from_single_signers(Some(block_key(0xc1)), Some(block_key(0xc2))),
        }])
    };
    let errors = [
        ApiError::NonceTooLow {
            expected_nonce: Nonce(u64::MAX),
        },
        ApiError::ChangeReplacementTooEarly {
            replacement_allowed_at: 410,
        },
        ApiError::AlertLoweringTooEarly {
            lowering_allowed_at: 8_000,
        },
        ApiError::HeadMoved {
            head: head(7).into(),
        },
        ApiError::InvalidSignature {
            role: Role::Owner,
            signature_index: 1,
        },
        ApiError::SignatureCountMismatch {
            role: Role::Owner,
            expected: 2,
            actual: 1,
        },
    ];
    let mut results = vec![
        serde_json::to_value(network).unwrap(),
        serde_json::to_value(head_result).unwrap(),
        serde_json::to_value(AccountResult::new(Address::default(), &account)).unwrap(),
        serde_json::to_value(pending_change).unwrap(),
        serde_json::to_value(TxStatusResult::new(TxHash(Digest([5; 32])), status).unwrap())
            .unwrap(),
        serde_json::to_value(BlockResult::new(&block, BODIES)).unwrap(),
    ];
    results.extend(errors.iter().map(|error| error.data().unwrap()));

    let mut number_fields = BTreeSet::new();
    let mut all_fields = BTreeSet::new();
    for result in &results {
        collect_fields(result, &mut number_fields, &mut all_fields);
    }
    assert_eq!(
        number_fields,
        NUMBER_FIELDS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    );
    // The results above hold every wide field, so none is missing from what was checked.
    for name in WIDE_FIELDS {
        assert!(all_fields.contains(name), "{name}");
    }
}

/// What `spq_getBlock` asks for with `releases` alone.
const RELEASES: BlockParts = BlockParts {
    bodies: false,
    raw: false,
    releases: true,
};

/// A stored block at height 12 whose header commits to the release list `[4; 32]`, with
/// `tx_list` and neither part read.
fn block_contents(tx_list: Vec<TxListEntry>) -> BlockContents {
    BlockContents {
        hash: BlockHash(Digest([0xbb; 32])),
        stored: StoredHeader {
            header: BlockHeader {
                height: Height(12),
                release_commitment: Digest([4; 32]),
                ..header()
            },
            height: Height(12),
            total_work: Work::from(13),
            status: BlockStatus::Stored,
            arrival: Arrival::GENESIS,
            validated_secs: Some(0),
        },
        tx_list,
        bodies: None,
        releases: None,
    }
}

fn block_key(byte: u8) -> PublicKey {
    PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap()
}
