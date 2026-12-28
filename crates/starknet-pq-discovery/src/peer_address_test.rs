use std::net::{IpAddr, SocketAddr};

use proptest::prelude::*;
use starknet_pq_primitives::{DecodeError, Encode, decode_exact};

use crate::net_group::NetGroup;
use crate::peer_address::PeerAddress;

proptest! {
    #[test]
    fn encoding_round_trips(socket_addr in any::<SocketAddr>()) {
        let peer_address = PeerAddress::new(socket_addr);
        prop_assert_eq!(decode_exact::<PeerAddress>(&peer_address.encode()), Ok(peer_address));
        prop_assert!(peer_address.encode().len() <= PeerAddress::MAX_ENCODED_BYTES);
    }

    /// Bytes shaped as an IPv4 address decode to the address they are the one encoding of.
    #[test]
    fn ipv4_shaped_bytes_are_the_canonical_encoding(body in any::<[u8; 6]>()) {
        let bytes = [&[1][..], &body[..]].concat();
        let peer_address = decode_exact::<PeerAddress>(&bytes).unwrap();
        prop_assert_eq!(peer_address.encode(), bytes);
    }

    /// Bytes shaped as an IPv6 address are refused as IPv4-mapped, or decode to the address
    /// they are the one encoding of. Both happen: a mapped address is one case in two.
    #[test]
    fn ipv6_shaped_bytes_are_refused_or_the_canonical_encoding(
        body in any::<[u8; 18]>(),
        is_mapped in any::<bool>(),
    ) {
        let mut bytes = [&[2][..], &body[..]].concat();
        if is_mapped {
            bytes[1..13].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff]);
        }
        match decode_exact::<PeerAddress>(&bytes) {
            Ok(peer_address) => {
                prop_assert!(!is_mapped);
                prop_assert_eq!(peer_address.encode(), bytes);
            }
            Err(error) => {
                prop_assert!(is_mapped);
                prop_assert_eq!(error, DecodeError::Invalid {
                    type_name: "PeerAddress",
                    reason: "an IPv4-mapped IPv6 address, which is encoded as IPv4",
                });
            }
        }
    }

    /// A byte string of any other length or tag is refused.
    #[test]
    fn rejects_bytes_of_another_shape(bytes in proptest::collection::vec(any::<u8>(), 0..24)) {
        let is_shaped = matches!((bytes.first(), bytes.len()), (Some(1), 7) | (Some(2), 19));
        prop_assume!(!is_shaped);
        prop_assert!(decode_exact::<PeerAddress>(&bytes).is_err());
    }
}

#[test]
fn at_port_of_takes_the_port_of_the_other_address_and_keeps_its_own_ip() {
    for (seen_at, listening_address, at_port) in [
        ("8.1.2.3:50123", "9.4.5.6:9000", "8.1.2.3:9000"),
        (
            "[2001:db8::1]:50123",
            "[2001:db8::2]:9000",
            "[2001:db8::1]:9000",
        ),
    ] {
        let seen_at = PeerAddress::new(seen_at.parse().unwrap());
        let listening_address = PeerAddress::new(listening_address.parse().unwrap());
        assert_eq!(
            seen_at.at_port_of(listening_address),
            Some(PeerAddress::new(at_port.parse().unwrap()))
        );
    }
}

#[test]
fn at_port_of_a_loopback_listener_gives_only_a_loopback_address() {
    let loopback_listener = PeerAddress::new("127.0.0.1:9000".parse().unwrap());
    let seen_on_the_host = PeerAddress::new("127.0.0.2:50123".parse().unwrap());
    let seen_from_elsewhere = PeerAddress::new("8.1.2.3:50123".parse().unwrap());
    assert_eq!(
        seen_on_the_host.at_port_of(loopback_listener),
        Some(PeerAddress::new("127.0.0.2:9000".parse().unwrap()))
    );
    assert_eq!(seen_from_elsewhere.at_port_of(loopback_listener), None);
    let ipv6_loopback_listener = PeerAddress::new("[::1]:9000".parse().unwrap());
    let seen_at_ipv6 = PeerAddress::new("[2001:db8::1]:50123".parse().unwrap());
    assert_eq!(seen_at_ipv6.at_port_of(ipv6_loopback_listener), None);
}

#[test]
fn at_port_of_gives_no_address_across_ip_versions() {
    let ipv4 = PeerAddress::new("8.1.2.3:50123".parse().unwrap());
    let ipv6 = PeerAddress::new("[2001:db8::1]:9000".parse().unwrap());
    assert_eq!(ipv4.at_port_of(ipv6), None);
    assert_eq!(ipv6.at_port_of(ipv4), None);
}

#[test]
fn encodes_ipv4_as_tag_address_and_little_endian_port() {
    assert_eq!(
        address("1.2.3.4:9000").encode(),
        [1, 1, 2, 3, 4, 0x28, 0x23]
    );
}

#[test]
fn encodes_ipv6_as_tag_address_and_little_endian_port() {
    let mut expected = vec![2, 0x20, 0x01, 0x0d, 0xb8];
    expected.extend([0; 11]);
    expected.extend([1, 0x28, 0x23]);
    assert_eq!(address("[2001:db8::1]:9000").encode(), expected);
}

#[test]
fn holds_ipv4_mapped_address_as_ipv4() {
    let mapped = address("[::ffff:1.2.3.4]:9000");
    assert_eq!(mapped, address("1.2.3.4:9000"));
    assert_eq!(mapped.ip, "1.2.3.4".parse::<IpAddr>().unwrap());
    assert_eq!(mapped.socket_addr(), "1.2.3.4:9000".parse().unwrap());
}

#[test]
fn rejects_ipv4_mapped_address_encoded_as_ipv6() {
    let mut bytes = vec![2];
    bytes.extend([0; 10]);
    bytes.extend([0xff, 0xff, 1, 2, 3, 4, 0x28, 0x23]);
    assert_eq!(
        decode_exact::<PeerAddress>(&bytes),
        Err(DecodeError::Invalid {
            type_name: "PeerAddress",
            reason: "an IPv4-mapped IPv6 address, which is encoded as IPv4",
        })
    );
}

/// Only the mapped form is refused. An IPv6 address near it is an IPv6 address with its one
/// encoding: the translated (`::ffff:0:1.2.3.4`) and IPv4-compatible (`::1.2.3.4`) forms,
/// which hold an IPv4 address, and an address with the mapped form's `ff ff` bytes after a
/// prefix that is not zero, which holds none.
#[test]
fn decodes_ipv6_addresses_near_the_mapped_form() {
    for (text, ip_bytes) in [
        (
            "[::ffff:0:1.2.3.4]:9000",
            [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 1, 2, 3, 4],
        ),
        (
            "[::1.2.3.4]:9000",
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4],
        ),
        // The two bytes that mark a mapped address, after a prefix that is not all zero.
        (
            "[2001:db8::ffff:0:1]:9000",
            [
                0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 1,
            ],
        ),
    ] {
        let bytes = [&[2][..], &ip_bytes[..], &[0x28, 0x23][..]].concat();
        let decoded = decode_exact::<PeerAddress>(&bytes);
        assert_eq!(decoded, Ok(address(text)), "{text}");
        assert_eq!(address(text).encode(), bytes, "{text}");
    }
}

#[test]
fn rejects_ipv6_encoding_of_another_length() {
    let bytes = address("[2001:db8::1]:9000").encode();
    assert_eq!(bytes.len(), 19);
    // The address cut short, then the port cut short, then a byte too many.
    assert_eq!(
        decode_exact::<PeerAddress>(&bytes[..16]),
        Err(DecodeError::UnexpectedEnd {
            needed: 16,
            remaining: 15
        })
    );
    assert_eq!(
        decode_exact::<PeerAddress>(&bytes[..18]),
        Err(DecodeError::UnexpectedEnd {
            needed: 2,
            remaining: 1
        })
    );
    let too_long = [&bytes[..], &[0][..]].concat();
    assert_eq!(
        decode_exact::<PeerAddress>(&too_long),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn rejects_unknown_tag() {
    assert_eq!(
        decode_exact::<PeerAddress>(&[3, 1, 2, 3, 4, 0x28, 0x23]),
        Err(DecodeError::UnknownTag {
            type_name: "PeerAddress",
            tag: 3,
        })
    );
}

#[test]
fn rejects_empty_input() {
    assert_eq!(
        decode_exact::<PeerAddress>(&[]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0,
        })
    );
}

#[test]
fn rejects_truncated_port() {
    assert_eq!(
        decode_exact::<PeerAddress>(&[1, 1, 2, 3, 4, 0x28]),
        Err(DecodeError::UnexpectedEnd {
            needed: 2,
            remaining: 1,
        })
    );
}

#[test]
fn rejects_trailing_byte() {
    assert_eq!(
        decode_exact::<PeerAddress>(&[1, 1, 2, 3, 4, 0x28, 0x23, 0]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

/// Each unroutable IPv4 range at its first and last address, with the routable address on
/// either side of it.
#[test]
fn routes_ipv4_outside_reserved_ranges_only() {
    let ranges = [
        ("0.0.0.0", "0.255.255.255", None, Some("1.0.0.0")),
        (
            "10.0.0.0",
            "10.255.255.255",
            Some("9.255.255.255"),
            Some("11.0.0.0"),
        ),
        (
            "100.64.0.0",
            "100.127.255.255",
            Some("100.63.255.255"),
            Some("100.128.0.0"),
        ),
        (
            "127.0.0.0",
            "127.255.255.255",
            Some("126.255.255.255"),
            Some("128.0.0.0"),
        ),
        (
            "169.254.0.0",
            "169.254.255.255",
            Some("169.253.255.255"),
            Some("169.255.0.0"),
        ),
        (
            "172.16.0.0",
            "172.31.255.255",
            Some("172.15.255.255"),
            Some("172.32.0.0"),
        ),
        (
            "192.0.2.0",
            "192.0.2.255",
            Some("192.0.1.255"),
            Some("192.0.3.0"),
        ),
        (
            "192.168.0.0",
            "192.168.255.255",
            Some("192.167.255.255"),
            Some("192.169.0.0"),
        ),
        (
            "198.18.0.0",
            "198.19.255.255",
            Some("198.17.255.255"),
            Some("198.20.0.0"),
        ),
        (
            "198.51.100.0",
            "198.51.100.255",
            Some("198.51.99.255"),
            Some("198.51.101.0"),
        ),
        (
            "203.0.113.0",
            "203.0.113.255",
            Some("203.0.112.255"),
            Some("203.0.114.0"),
        ),
        (
            "255.255.255.255",
            "255.255.255.255",
            Some("255.255.255.254"),
            None,
        ),
    ];
    for (first, last, before, after) in ranges {
        assert!(!is_routable(first), "{first}");
        assert!(!is_routable(last), "{last}");
        for neighbor in [before, after].into_iter().flatten() {
            assert!(is_routable(neighbor), "{neighbor}");
        }
    }
}

/// Each unroutable IPv6 range at its first and last address, with the routable address on
/// either side of it.
#[test]
fn routes_ipv6_outside_reserved_ranges_only() {
    let ranges = [
        ("::", "::1", None, Some("::2")),
        (
            "2001:10::",
            "2001:2f:ffff:ffff:ffff:ffff:ffff:ffff",
            Some("2001:f:ffff:ffff:ffff:ffff:ffff:ffff"),
            Some("2001:30::"),
        ),
        (
            "2001:db8::",
            "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff",
            Some("2001:db7:ffff:ffff:ffff:ffff:ffff:ffff"),
            Some("2001:db9::"),
        ),
        (
            "fc00::",
            "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            Some("fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            Some("fe00::"),
        ),
        (
            "fe80::",
            "fe80::ffff:ffff:ffff:ffff",
            Some("fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            Some("fe80:0:0:1::"),
        ),
    ];
    for (first, last, before, after) in ranges {
        assert!(!is_routable(first), "{first}");
        assert!(!is_routable(last), "{last}");
        for neighbor in [before, after].into_iter().flatten() {
            assert!(is_routable(neighbor), "{neighbor}");
        }
    }
}

#[test]
fn links_ipv4_of_translation_and_tunnel_ranges() {
    let linked = Some("1.2.3.4".parse().unwrap());
    for text in [
        "1.2.3.4:9000",
        "[::ffff:0:102:304]:9000",
        "[64:ff9b::102:304]:9000",
        "[2002:102:304:9999:9999:9999:9999:9999]:9000",
        "[2001:0:9999:9999:9999:9999:fefd:fcfb]:9000",
    ] {
        assert_eq!(address(text).linked_ipv4(), linked, "{text}");
    }
}

#[test]
fn links_no_ipv4_for_unroutable_or_plain_ipv6() {
    for text in ["10.0.0.1:9000", "[2001:2001::1]:9000", "[::1]:9000"] {
        assert_eq!(address(text).linked_ipv4(), None, "{text}");
    }
}

/// The cases of Bitcoin Core's `netbase_getgroup` test (`src/test/netbase_tests.cpp` at
/// version 28.0), but for the two it has that are not IP addresses. Bitcoin Core sets the four
/// low bits of a /36 group's last byte, where [`NetGroup::HurricaneElectric`] clears them.
#[test]
fn groups_as_bitcoin_core() {
    let ipv4 = NetGroup::Ipv4 { prefix: [1, 2] };
    let cases = [
        ("127.0.0.1", NetGroup::Unroutable),
        ("10.0.0.1", NetGroup::Unroutable),
        ("169.254.1.1", NetGroup::Unroutable),
        ("1.2.3.4", ipv4),
        ("::ffff:0:102:304", ipv4),
        ("64:ff9b::102:304", ipv4),
        ("2002:102:304:9999:9999:9999:9999:9999", ipv4),
        ("2001:0:9999:9999:9999:9999:fefd:fcfb", ipv4),
        (
            "2001:470:abcd:9999:9999:9999:9999:9999",
            NetGroup::HurricaneElectric {
                prefix: [0x20, 0x01, 0x04, 0x70, 0xa0],
            },
        ),
        (
            "2001:2001:9999:9999:9999:9999:9999:9999",
            NetGroup::Ipv6 {
                prefix: [0x20, 0x01, 0x20, 0x01],
            },
        ),
    ];
    for (ip, expected) in cases {
        assert_eq!(group(ip), expected, "{ip}");
    }
}

#[test]
fn groups_ipv4_by_its_first_two_bytes() {
    assert_eq!(group("8.8.0.0"), group("8.8.255.255"));
    assert_eq!(group("8.9.0.0"), NetGroup::Ipv4 { prefix: [8, 9] });
}

#[test]
fn groups_ipv6_by_its_first_four_bytes() {
    for ip in ["2a00:1450::", "2a00:1450:ffff:ffff:ffff:ffff:ffff:ffff"] {
        assert_eq!(
            group(ip),
            NetGroup::Ipv6 {
                prefix: [0x2a, 0x00, 0x14, 0x50]
            },
            "{ip}"
        );
    }
    assert_eq!(
        group("2a00:1451::"),
        NetGroup::Ipv6 {
            prefix: [0x2a, 0x00, 0x14, 0x51]
        }
    );
}

#[test]
fn groups_hurricane_electric_by_its_first_36_bits() {
    assert_eq!(group("2001:470:a000::"), group("2001:470:afff::"));
    assert_eq!(
        group("2001:470:b000::"),
        NetGroup::HurricaneElectric {
            prefix: [0x20, 0x01, 0x04, 0x70, 0xb0]
        }
    );
}

#[test]
fn groups_unroutable_ipv6_together() {
    assert_eq!(group("::1"), NetGroup::Unroutable);
    assert_eq!(group("fe80::1"), NetGroup::Unroutable);
    assert_eq!(group("2001:db8::1"), NetGroup::Unroutable);
}

fn address(text: &str) -> PeerAddress {
    PeerAddress::new(text.parse().unwrap())
}

fn is_routable(ip: &str) -> bool {
    PeerAddress::new(SocketAddr::new(ip.parse().unwrap(), 9000)).is_routable()
}

fn group(ip: &str) -> NetGroup {
    PeerAddress::new(SocketAddr::new(ip.parse().unwrap(), 9000)).range_group()
}
