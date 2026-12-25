use serde_json::json;
use starknet_pq_ledger_core::{Amount, GasAmount};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::units::Height;
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::aux_pow::AuxPowError;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::submitted_aux_pow::SubmittedAuxPowError;

use super::*;

/// The digest whose bytes are 0, 1, 2 and so on.
fn counting_digest() -> Digest {
    let mut bytes = [0u8; DIGEST_BYTES];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::try_from(index).unwrap();
    }
    Digest(bytes)
}

/// A credit of 50.00000123 STRK and 4,567 base units, which are below a unit of
/// `coinbasevalue`.
const CREDIT: u128 = 50_000_001_230_000_004_567;
/// The counting digest as `uint256::GetHex` writes it: its last byte first.
const COUNTING_GET_HEX: &str = "1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100";

fn candidate(credit: u128, difficulty_target: CompactTarget) -> AddressCandidate {
    AddressCandidate {
        block_hash: BlockHash(counting_digest()),
        header: BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash(Digest([0xab; DIGEST_BYTES])),
            height: Height(1),
            tx_list_commitment: Digest([1; DIGEST_BYTES]),
            release_commitment: Digest([2; DIGEST_BYTES]),
            gas_used: GasAmount(3),
            reward_address: Address(Digest([5; DIGEST_BYTES])),
            timestamp: 6,
            difficulty_target,
        },
        height: Height(812_345),
        credit: Amount(credit),
        forgotten: None,
    }
}

fn code<T: core::fmt::Debug>(outcome: Result<T, CallError>) -> i32 {
    outcome.unwrap_err().code
}

#[test]
fn the_answer_to_createauxblock_has_namecoins_seven_fields_and_the_exact_credit() {
    // Bitcoin's genesis target, 0x1d00ffff: 0x00000000ffff followed by 26 zero bytes.
    let bitcoin_genesis = CompactTarget::from_bits(0x1d00_ffff).unwrap();
    assert_eq!(
        aux_block(&candidate(CREDIT, bitcoin_genesis), TargetName::Target),
        Ok(json!({
            "hash": COUNTING_GET_HEX,
            "chainid": 39,
            "previousblockhash": "ab".repeat(32),
            // 50.00000123 STRK in units of 10^-8, without what is below one unit.
            "coinbasevalue": 5_000_000_123_u64,
            // The credit itself, in base units.
            "coinbasevaluebaseunits": "50000001230000004567",
            "bits": "1d00ffff",
            "height": 812_345,
            // The least significant byte first.
            "target": format!("{}ffff00000000", "00".repeat(26)),
        }))
    );
    // The easiest target, whose first byte is its most significant.
    let answer = aux_block(&candidate(0, CompactTarget::EASIEST), TargetName::Target).unwrap();
    assert_eq!(answer["bits"], "207fffff");
    assert_eq!(answer["target"], format!("{}ffff7f", "00".repeat(29)));
    assert_eq!(answer["coinbasevalue"], 0);
    assert_eq!(answer["coinbasevaluebaseunits"], "0");
}

#[test]
fn coinbasevalue_is_a_whole_number_of_hundred_millionths_and_the_exact_credit_a_string() {
    let fields_of = |credit: u128| {
        let answer = aux_block(
            &candidate(credit, CompactTarget::EASIEST),
            TargetName::Target,
        )
        .unwrap();
        (
            answer["coinbasevalue"].clone(),
            answer[EXACT_CREDIT_FIELD].clone(),
        )
    };
    // One unit of `coinbasevalue`, 10^-8 STRK, in base units.
    let field_unit = 10u128.pow(UNIT_DECIMALS - 8);
    for (credit, coinbase_value) in [
        // Below one unit: 0, as the devnet's reward of 10^6 base units is.
        (0, 0u64),
        (1_000_000, 0),
        (field_unit - 1, 0),
        // One unit, and rounding down to it.
        (field_unit, 1),
        (2 * field_unit - 1, 1),
        // A large credit: ten billion STRK and one base unit.
        (
            10u128.pow(10 + UNIT_DECIMALS) + 1,
            1_000_000_000_000_000_000,
        ),
        // The largest the field says.
        (
            u128::from(u64::MAX) * field_unit + (field_unit - 1),
            u64::MAX,
        ),
    ] {
        let (coarse, exact) = fields_of(credit);
        // The JSON types pool software checks: a whole number, and a string beside it.
        assert!(coarse.is_u64(), "{credit}: {coarse}");
        assert_eq!(coarse, coinbase_value, "{credit}");
        assert_eq!(exact, Value::String(credit.to_string()), "{credit}");
    }
    // The bytes of the two fields, for a credit of 123.456789012345678901 STRK.
    let answer = aux_block(
        &candidate(123_456_789_012_345_678_901, CompactTarget::EASIEST),
        TargetName::Target,
    )
    .unwrap();
    assert!(
        serde_json::to_string(&answer).unwrap().contains(
            r#""coinbasevalue":12345678901,"coinbasevaluebaseunits":"123456789012345678901""#
        ),
        "{answer}"
    );
}

#[test]
fn the_full_target_is_answered_under_the_name_the_port_is_given_and_no_other() {
    let bitcoin_genesis = CompactTarget::from_bits(0x1d00_ffff).unwrap();
    let answer_bytes = |target_name| {
        let answer = aux_block(&candidate(CREDIT, bitcoin_genesis), target_name);
        serde_json::to_string(&answer.unwrap()).unwrap()
    };
    let full_target = format!("{}ffff00000000", "00".repeat(26));
    let other_fields = format!(
        r#""bits":"1d00ffff","chainid":39,"coinbasevalue":5000000123,"coinbasevaluebaseunits":"50000001230000004567","hash":"{COUNTING_GET_HEX}","height":812345,"previousblockhash":"{}""#,
        "ab".repeat(32)
    );
    // The answer's bytes: the same seven fields, and the target under one name.
    assert_eq!(
        answer_bytes(TargetName::Target),
        format!(r#"{{{other_fields},"target":"{full_target}"}}"#)
    );
    assert_eq!(
        answer_bytes(TargetName::UnderscoreTarget),
        format!(r#"{{"_target":"{full_target}",{other_fields}}}"#)
    );
    // A port that is told no name answers `target`.
    assert_eq!(TargetName::default(), TargetName::Target);
}

#[test]
fn a_target_name_is_read_from_its_field_and_from_nothing_else() {
    assert_eq!(TargetName::from_field("target"), Some(TargetName::Target));
    assert_eq!(
        TargetName::from_field("_target"),
        Some(TargetName::UnderscoreTarget)
    );
    for other in ["", "Target", "_TARGET", "__target", "target ", "bits"] {
        assert_eq!(TargetName::from_field(other), None, "{other:?}");
    }
}

#[test]
fn a_credit_that_coinbasevalue_cannot_say_is_a_named_error_and_no_value() {
    // The first credit past the largest the field says: 2^64 units of 10^-8 STRK.
    let past = (u128::from(u64::MAX) + 1) * 10u128.pow(UNIT_DECIMALS - 8);
    assert_eq!(
        aux_block(&candidate(past, CompactTarget::EASIEST), TargetName::Target),
        Err(CallError::new(
            INTERNAL_ERROR,
            format!(
                "the candidate credits {past} base units, more than `coinbasevalue` can say \
                 in 64 bits"
            )
        ))
    );
}

#[test]
fn createauxblock_takes_one_address_as_the_api_writes_it() {
    let address = format!("0x{}", "5a".repeat(32));
    assert_eq!(
        reward_address_param(&[json!(address)]),
        Ok(Address(Digest([0x5a; DIGEST_BYTES])))
    );
    // Another number of parameters.
    assert_eq!(code(reward_address_param(&[])), WRONG_PARAMS);
    assert_eq!(
        code(reward_address_param(&[json!(address), json!(address)])),
        WRONG_PARAMS
    );
    // Not a string.
    for not_a_string in [
        json!(5),
        json!(null),
        json!([address]),
        json!({"address": address}),
    ] {
        assert_eq!(code(reward_address_param(&[not_a_string])), TYPE_ERROR);
    }
    // Not an address: no prefix, a byte short or long, uppercase, not hex, empty.
    for not_an_address in [
        "5a".repeat(32),
        format!("0x{}", "5a".repeat(31)),
        format!("0x{}", "5a".repeat(33)),
        format!("0x{}", "5A".repeat(32)),
        format!("0x{}zz", "5a".repeat(31)),
        String::new(),
    ] {
        assert_eq!(
            code(reward_address_param(&[json!(not_an_address)])),
            INVALID_ADDRESS,
            "{not_an_address:?}"
        );
    }
}

#[test]
fn a_node_with_no_candidate_hands_out_no_work() {
    assert_eq!(
        candidate_refusal(CandidateRefusal::NoTemplate).code,
        NO_WORK
    );
    assert_eq!(
        candidate_refusal(CandidateRefusal::IncomeOverflows).code,
        INTERNAL_ERROR
    );
}

#[test]
fn submitauxblock_takes_the_hash_in_reversed_order_and_the_proof_as_hex() {
    assert_eq!(
        proof_params(&[json!(COUNTING_GET_HEX), json!("00ff10")]),
        Ok((BlockHash(counting_digest()), vec![0x00, 0xff, 0x10]))
    );
    // Hex of either case, as Bitcoin Core reads it.
    assert_eq!(
        proof_params(&[json!(COUNTING_GET_HEX.to_uppercase()), json!("00Ff10")]),
        Ok((BlockHash(counting_digest()), vec![0x00, 0xff, 0x10]))
    );
    // An empty proof is hex; whether it is a proof is the node's to say.
    assert_eq!(
        proof_params(&[json!(COUNTING_GET_HEX), json!("")]),
        Ok((BlockHash(counting_digest()), vec![]))
    );
}

#[test]
fn submitauxblock_refuses_parameters_that_are_not_a_hash_and_hex() {
    let hash = json!(COUNTING_GET_HEX);
    assert_eq!(code(proof_params(&[])), WRONG_PARAMS);
    assert_eq!(
        code(proof_params(std::slice::from_ref(&hash))),
        WRONG_PARAMS
    );
    assert_eq!(
        code(proof_params(&[hash.clone(), json!("00"), json!("00")])),
        WRONG_PARAMS
    );
    assert_eq!(code(proof_params(&[json!(1), json!("00")])), TYPE_ERROR);
    assert_eq!(code(proof_params(&[hash.clone(), json!(null)])), TYPE_ERROR);
    // A hash a digit short or long, with a prefix, or with a character that is no digit.
    for not_a_hash in [
        COUNTING_GET_HEX[1..].to_string(),
        format!("{COUNTING_GET_HEX}0"),
        format!("{COUNTING_GET_HEX}00"),
        format!("0x{}", &COUNTING_GET_HEX[2..]),
        format!("{}g", &COUNTING_GET_HEX[1..]),
        String::new(),
    ] {
        assert_eq!(
            code(proof_params(&[json!(not_a_hash), json!("00")])),
            UNKNOWN_BLOCK,
            "{not_a_hash:?}"
        );
    }
    // A proof with an odd number of digits, a prefix, or a character that is no digit.
    for not_hex in ["0", "0x00", "0g", "é0"] {
        assert_eq!(
            code(proof_params(&[hash.clone(), json!(not_hex)])),
            UNDECODABLE_PROOF,
            "{not_hex:?}"
        );
    }
}

#[test]
fn a_proof_longer_than_the_cap_is_refused_before_it_is_decoded() {
    let hash = json!(COUNTING_GET_HEX);
    let longest = "00".repeat(MAX_SUBMITTED_AUX_POW_BYTES);
    assert_eq!(
        proof_params(&[hash.clone(), json!(longest)]).map(|(_, bytes)| bytes.len()),
        Ok(MAX_SUBMITTED_AUX_POW_BYTES)
    );
    assert_eq!(
        code(proof_params(&[hash, json!(format!("{longest}00"))])),
        UNDECODABLE_PROOF
    );
}

#[test]
fn the_answer_to_submitauxblock_is_what_the_node_made_of_the_proof() {
    let block_hash = BlockHash(counting_digest());
    assert_eq!(
        proof_outcome(block_hash, Ok(block_hash)),
        Ok(SubmissionOutcome::Stored)
    );
    assert_eq!(
        code(proof_outcome(block_hash, Err(AuxProofRefusal::Syncing))),
        NO_WORK
    );
    assert_eq!(
        code(proof_outcome(
            block_hash,
            Err(AuxProofRefusal::UnknownCandidate)
        )),
        UNKNOWN_BLOCK
    );
    assert_eq!(
        code(proof_outcome(
            block_hash,
            Err(AuxProofRefusal::Undecodable(SubmittedAuxPowError::TooLong))
        )),
        UNDECODABLE_PROOF
    );
    // A proof that fails, and one that passes and whose block is not stored, are answered
    // `false`, each counted by its reason.
    for (not_stored, outcome) in [
        (
            AuxProofRefusal::ProofFails(AuxPowError::WorkNotMet),
            SubmissionOutcome::ProofFails,
        ),
        (
            AuxProofRefusal::TransactionGone,
            SubmissionOutcome::TransactionGone,
        ),
        (
            AuxProofRefusal::NotConnected,
            SubmissionOutcome::NotConnected,
        ),
    ] {
        assert_eq!(proof_outcome(block_hash, Err(not_stored)), Ok(outcome));
    }
}

#[test]
fn a_refused_submission_is_counted_by_its_error_code() {
    for (code, outcome) in [
        (WRONG_PARAMS, SubmissionOutcome::WrongParams),
        (TYPE_ERROR, SubmissionOutcome::WrongType),
        (UNKNOWN_BLOCK, SubmissionOutcome::UnknownBlock),
        (NO_WORK, SubmissionOutcome::Syncing),
        (UNDECODABLE_PROOF, SubmissionOutcome::UndecodableProof),
        (INTERNAL_ERROR, SubmissionOutcome::Internal),
    ] {
        assert_eq!(refusal_outcome(&CallError::new(code, "")), outcome);
    }
    assert_eq!(
        refusal_outcome(&service_stopped()),
        SubmissionOutcome::Internal
    );
}
