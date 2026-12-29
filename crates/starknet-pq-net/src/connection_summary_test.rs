use std::net::SocketAddr;

use super::*;

fn addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 7], 9000))
}

#[test]
fn a_connection_is_shown_with_its_address_who_opened_it_and_what_it_is_for() {
    let shown = |kind, is_handshaken| {
        ConnectionSummary {
            addr: addr(),
            kind,
            is_handshaken,
        }
        .to_string()
    };
    assert_eq!(
        shown(ConnectionKind::Inbound, true),
        "10.0.0.7:9000 inbound"
    );
    assert_eq!(
        shown(ConnectionKind::Inbound, false),
        "10.0.0.7:9000 inbound no-handshake"
    );
    assert_eq!(
        DialKind::ALL.map(|kind| shown(ConnectionKind::Outbound(kind), true)),
        [
            "10.0.0.7:9000 outbound given",
            "10.0.0.7:9000 outbound full_relay",
            "10.0.0.7:9000 outbound blocks_only",
            "10.0.0.7:9000 outbound feeler",
        ]
    );
    assert_eq!(
        shown(ConnectionKind::Outbound(DialKind::Feeler), false),
        "10.0.0.7:9000 outbound feeler no-handshake"
    );
}
