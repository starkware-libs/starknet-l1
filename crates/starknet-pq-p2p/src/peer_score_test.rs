use std::net::{IpAddr, Ipv4Addr};

use super::*;

const START: u64 = 1_000;

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
}

#[test]
fn scores_are_halved_every_minute_and_zeroes_are_removed() {
    let mut scores = PeerScores::new([], START);
    scores.add(ip(1), 16);
    scores.add(ip(2), 1);

    assert_eq!(scores.halve_due(START + 59), vec![]);
    assert_eq!(scores.halve_due(START + 60), vec![(ip(1), 8), (ip(2), 0)]);
    assert_eq!(scores.len(), 1);
    // Three halvings at once.
    assert_eq!(scores.halve_due(START + 240), vec![(ip(1), 1)]);
    assert_eq!(scores.halve_due(START + 300), vec![(ip(1), 0)]);
    assert!(scores.is_empty());
}

#[test]
fn an_address_is_refused_until_its_score_falls_below_three() {
    let mut scores = PeerScores::new([], START);
    assert_eq!(scores.add(ip(1), 2), 2);
    assert_eq!(scores.refused_until(ip(1), START), None);

    scores.add(ip(2), INVALID_DATA_POINTS);
    // 16 → 8 → 4 → 2: the third halving.
    assert_eq!(scores.refused_until(ip(2), START), Some(START + 180));
    assert_eq!(scores.refused_until(ip(2), START + 179), Some(START + 180));
    assert_eq!(scores.refused_until(ip(2), START + 180), None);

    scores.add(ip(3), DISCONNECT_POINTS);
    assert_eq!(scores.refused_until(ip(3), START), Some(START + 60));
}

#[test]
fn stored_zeroes_are_not_loaded() {
    let scores = PeerScores::new([(ip(1), 0), (ip(2), 5)], START);

    assert_eq!(scores.len(), 1);
    assert_eq!(scores.score(ip(2), START + 60), 2);
}
