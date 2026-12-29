use std::net::Ipv4Addr;

use starknet_pq_ledger_core::{ChainId, Digest, GasPrice, Nonce, SignatureScheme, SigningKey};

use super::*;
use crate::{MAX_PAYOUTS_PER_CLIENT, MAX_QUEUED, PAYOUT_INTERVAL_SECS};

const NOW_SECS: u64 = 5;

fn desk() -> PayoutDesk {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let key = SigningKey::from_seed(scheme, &vec![1; scheme.seed_bytes()]).unwrap();
    PayoutDesk::new(faucet(), Payer::new(key, ChainId::DEVNET, GasPrice(1)))
}

fn address(number: u32) -> Address {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&number.to_be_bytes());
    Address::from(bytes)
}

fn faucet() -> Address {
    address(0)
}

fn client(number: u32) -> ClientAddress {
    ClientAddress::Known(Ipv4Addr::from_bits(number).into())
}

/// A desk with a payout for each of the addresses 1 to `num_payouts`, asked for by as many clients
/// as it takes, `MAX_PAYOUTS_PER_CLIENT` each, the first of them `client(0)`.
fn desk_with(num_payouts: u32) -> PayoutDesk {
    let mut desk = desk();
    let payouts_per_client = u32::try_from(MAX_PAYOUTS_PER_CLIENT).unwrap();
    for number in 0..num_payouts {
        assert_eq!(
            desk.request(
                address(number + 1),
                client(number / payouts_per_client),
                NOW_SECS
            ),
            Ok(PayoutState::Queued)
        );
    }
    desk
}

#[test]
fn a_client_gets_fifty_new_payouts_and_another_client_its_own() {
    let mut desk = desk_with(50);
    assert_eq!(
        desk.request(address(51), client(0), NOW_SECS),
        Err(RequestRefusal::ClientLimit)
    );
    assert_eq!(desk.state(&address(51), NOW_SECS), None);
    assert_eq!(
        desk.request(address(51), client(1), NOW_SECS),
        Ok(PayoutState::Queued)
    );
}

#[test]
fn asking_again_for_an_address_counts_nothing() {
    let mut desk = desk_with(49);
    for _ in 0..3 {
        assert_eq!(
            desk.request(address(1), client(0), NOW_SECS),
            Ok(PayoutState::Queued)
        );
    }
    assert_eq!(
        desk.request(address(50), client(0), NOW_SECS),
        Ok(PayoutState::Queued)
    );
}

#[test]
fn the_faucets_address_then_a_payout_then_the_client_then_the_queue_decide() {
    let max_queued = u32::try_from(MAX_QUEUED).unwrap();
    let mut desk = desk_with(max_queued);
    // The queue is full, and `client(0)` and `Unknown` can queue nothing.
    let new_address = address(max_queued + 1);
    let mut request = |address, client| desk.request(address, client, NOW_SECS);
    for client in [client(0), ClientAddress::Unknown] {
        assert_eq!(
            request(faucet(), client),
            Err(PayoutRefusal::FaucetAddress.into())
        );
        assert_eq!(request(address(1), client), Ok(PayoutState::Queued));
    }
    assert_eq!(
        request(new_address, client(0)),
        Err(RequestRefusal::ClientLimit)
    );
    assert_eq!(
        request(new_address, ClientAddress::Unknown),
        Err(RequestRefusal::ClientUnknown)
    );
    assert_eq!(
        request(new_address, client(1_000)),
        Err(PayoutRefusal::QueueFull.into())
    );
}

#[test]
fn a_full_queue_does_not_count_against_the_client() {
    let max_queued = u32::try_from(MAX_QUEUED).unwrap();
    let mut desk = desk_with(max_queued);
    let late_client = client(1_000);
    for number in 1..=60 {
        assert_eq!(
            desk.request(address(max_queued + number), late_client, NOW_SECS),
            Err(PayoutRefusal::QueueFull.into())
        );
    }
    // A signed batch leaves room for 16.
    let head = FaucetHead {
        hash: BlockHash(Digest([1; 32])),
        nonce: Nonce(0),
    };
    assert!(matches!(desk.next_step(head), NextStep::Submit(_)));
    assert_eq!(
        desk.request(address(max_queued + 1), late_client, NOW_SECS),
        Ok(PayoutState::Queued)
    );
}

#[test]
fn an_included_payout_is_forgotten_a_day_after_its_request() {
    let mut desk = desk_with(1);
    let head = |byte, nonce| FaucetHead {
        hash: BlockHash(Digest([byte; 32])),
        nonce: Nonce(nonce),
    };
    let NextStep::Submit(transaction) = desk.next_step(head(1, 0)) else {
        panic!("a queued payout is submitted");
    };
    let tx_hash = transaction.tx_hash(ChainId::DEVNET);
    desk.record_submit_answer(tx_hash, SubmitAnswer::Accepted, head(1, 0).hash);
    assert_eq!(
        desk.next_step(head(2, 1)),
        NextStep::CheckInclusion { tx_hash }
    );
    desk.record_inclusion_answer(tx_hash, Some(1), head(2, 1).hash);

    let included = PayoutState::Included {
        tx_hash,
        nonce: Nonce(0),
    };
    let day_later_secs = NOW_SECS + PAYOUT_INTERVAL_SECS;
    assert_eq!(desk.state(&address(1), day_later_secs - 1), Some(included));
    assert_eq!(desk.state(&address(1), day_later_secs), None);
    // It is a new payout, which needs a client.
    assert_eq!(
        desk.request(address(1), ClientAddress::Unknown, day_later_secs),
        Err(RequestRefusal::ClientUnknown)
    );
    assert_eq!(
        desk.request(address(1), client(0), day_later_secs),
        Ok(PayoutState::Queued)
    );
}
