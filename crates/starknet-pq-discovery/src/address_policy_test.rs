use crate::address_policy::AddressPolicy;
use crate::net_group::NetGroup;
use crate::peer_address::PeerAddress;

#[test]
fn internet_accepts_routable_addresses_only() {
    assert!(AddressPolicy::Internet.accepts(address("1.2.3.4:9000")));
    assert!(AddressPolicy::Internet.accepts(address("[2a00:1450::1]:9000")));
    assert!(!AddressPolicy::Internet.accepts(address("127.0.0.1:9000")));
    assert!(!AddressPolicy::Internet.accepts(address("10.0.0.1:9000")));
    assert!(!AddressPolicy::Internet.accepts(address("[fe80::1]:9000")));
}

#[test]
fn private_network_accepts_loopback_and_private_addresses() {
    assert!(AddressPolicy::PrivateNetwork.accepts(address("127.0.0.1:9000")));
    assert!(AddressPolicy::PrivateNetwork.accepts(address("10.0.0.1:9000")));
    assert!(AddressPolicy::PrivateNetwork.accepts(address("[::1]:9000")));
    assert!(AddressPolicy::PrivateNetwork.accepts(address("1.2.3.4:9000")));
}

#[test]
fn no_policy_accepts_port_zero() {
    assert!(!AddressPolicy::Internet.accepts(address("1.2.3.4:0")));
    assert!(AddressPolicy::Internet.accepts(address("1.2.3.4:1")));
    assert!(!AddressPolicy::PrivateNetwork.accepts(address("127.0.0.1:0")));
    assert!(AddressPolicy::PrivateNetwork.accepts(address("127.0.0.1:1")));
}

#[test]
fn private_network_refuses_unspecified_address() {
    assert!(!AddressPolicy::PrivateNetwork.accepts(address("0.0.0.0:9000")));
    assert!(!AddressPolicy::PrivateNetwork.accepts(address("[::]:9000")));
}

#[test]
fn private_network_refuses_addresses_that_name_no_single_host() {
    for refused in [
        "255.255.255.255:9000",
        "224.0.0.1:9000",
        "239.255.255.255:9000",
        "[ff02::1]:9000",
        "[fe80::1]:9000",
        "[febf::1]:9000",
    ] {
        assert!(
            !AddressPolicy::PrivateNetwork.accepts(address(refused)),
            "{refused}"
        );
    }
    // The neighbors of the refused ranges, and IPv4 link-local, which needs no interface.
    for accepted in [
        "255.255.255.254:9000",
        "223.255.255.255:9000",
        "240.0.0.1:9000",
        "[fec0::1]:9000",
        "[fe7f::1]:9000",
        "169.254.0.1:9000",
    ] {
        assert!(
            AddressPolicy::PrivateNetwork.accepts(address(accepted)),
            "{accepted}"
        );
    }
}

#[test]
fn internet_groups_by_range() {
    assert_eq!(
        AddressPolicy::Internet.group(address("1.2.3.4:9000")),
        NetGroup::Ipv4 { prefix: [1, 2] }
    );
    assert_eq!(
        AddressPolicy::Internet.group(address("127.0.0.1:9000")),
        NetGroup::Unroutable
    );
}

#[test]
fn private_network_groups_each_address_alone() {
    let first = address("127.0.0.1:9000");
    let second = address("127.0.0.1:9001");
    assert_eq!(
        AddressPolicy::PrivateNetwork.group(first),
        NetGroup::Single(first)
    );
    assert_eq!(
        AddressPolicy::PrivateNetwork.group(second),
        NetGroup::Single(second)
    );
}

#[test]
fn internet_shares_23_percent_of_a_book_and_a_private_network_all_of_it() {
    assert_eq!(AddressPolicy::Internet.max_shared_percent(), 23);
    assert_eq!(AddressPolicy::PrivateNetwork.max_shared_percent(), 100);
}

#[test]
fn internet_keeps_the_answer_to_a_request_for_addresses_and_a_private_network_does_not() {
    assert!(AddressPolicy::Internet.keeps_address_answer());
    assert!(!AddressPolicy::PrivateNetwork.keeps_address_answer());
}

#[test]
fn internet_takes_two_addresses_of_one_host_for_one_peer() {
    let policy = AddressPolicy::Internet;
    assert!(policy.is_same_peer(address("8.8.8.8:9000"), address("8.8.8.8:9000")));
    assert!(policy.is_same_peer(address("8.8.8.8:9000"), address("8.8.8.8:50123")));
    assert!(!policy.is_same_peer(address("8.8.8.8:9000"), address("8.8.8.9:9000")));
    assert!(policy.is_same_peer(
        address("[2001:4860:4860::8888]:9000"),
        address("[2001:4860:4860::8888]:50123")
    ));
    assert!(!policy.is_same_peer(
        address("[2001:4860:4860::8888]:9000"),
        address("[2001:4860:4860::8844]:9000")
    ));
}

#[test]
fn private_network_takes_only_the_same_address_for_one_peer() {
    let policy = AddressPolicy::PrivateNetwork;
    assert!(policy.is_same_peer(address("127.0.0.1:9000"), address("127.0.0.1:9000")));
    assert!(!policy.is_same_peer(address("127.0.0.1:9000"), address("127.0.0.1:9001")));
    assert!(!policy.is_same_peer(address("10.0.0.1:9000"), address("10.0.0.2:9000")));
}

fn address(text: &str) -> PeerAddress {
    PeerAddress::new(text.parse().unwrap())
}
