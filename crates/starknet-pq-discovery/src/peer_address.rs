//! The address of a peer: an IP address and a TCP port. The rules for which addresses the
//! internet routes, which IPv6 addresses stand for an IPv4 one and which range groups an
//! address are Bitcoin Core's (`netaddress.cpp` and `netgroup.cpp` at version 28.0).
//!
//! This module is the one place that knows what an address is made of. The rest of the crate,
//! and its callers, hold a [`PeerAddress`] as a value they compare, hash and encode, and ask
//! it five things: where to connect ([`PeerAddress::socket_addr`]), whether it can be dialed,
//! whether the internet routes it, its group by range, and the address of the same host at
//! the port another listens at ([`PeerAddress::at_port_of`]). Another format, such as one
//! that names a node by an ID, replaces the fields, the encoding and those five answers here.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use starknet_pq_primitives::{Decode, DecodeError, Encode, Reader};

use crate::net_group::NetGroup;

/// Where a peer accepts connections. An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is held as
/// the IPv4 address it stands for, so that one endpoint is one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerAddress {
    ip: IpAddr,
    port: u16,
}

impl PeerAddress {
    /// The most bytes an address encodes to: the tag, the 16 bytes of an IPv6 address and
    /// the port.
    pub const MAX_ENCODED_BYTES: usize = 1 + 16 + 2;

    /// The tag of an IPv4 address in the encoding: its network ID in BIP 155.
    const IPV4_TAG: u8 = 1;
    /// The tag of an IPv6 address in the encoding: its network ID in BIP 155.
    const IPV6_TAG: u8 = 2;

    pub fn new(socket_addr: SocketAddr) -> Self {
        Self {
            ip: socket_addr.ip().to_canonical(),
            port: socket_addr.port(),
        }
    }

    /// Where to connect to reach the peer.
    pub const fn socket_addr(self) -> SocketAddr {
        let Self { ip, port } = self;
        SocketAddr::new(ip, port)
    }

    /// Whether the two addresses are of one host: the same IP, at whatever ports.
    pub(crate) fn is_same_host(self, other: Self) -> bool {
        self.ip == other.ip
    }

    /// This address at the port of `listening_address`: where a node that listens at
    /// `listening_address` is reached, if a peer it dialed sees it at this address. Such a
    /// peer sees the port the node dialed from, at which nothing listens. `None` if the two
    /// are not of one IP version: a node that listens on one may dial out on the other, and
    /// nothing says it is reached there, also when its listener takes both. `None` also if
    /// `listening_address` is a loopback address and this one is not: only the node's own
    /// host reaches such a listener.
    #[must_use]
    pub const fn at_port_of(self, listening_address: Self) -> Option<Self> {
        if self.ip.is_ipv4() != listening_address.ip.is_ipv4()
            || (listening_address.ip.is_loopback() && !self.ip.is_loopback())
        {
            return None;
        }
        Some(Self {
            ip: self.ip,
            port: listening_address.port,
        })
    }

    /// Whether a TCP connection to the address can be attempted at all: its port is not 0, and
    /// its IP is not the unspecified one, the IPv4 broadcast address, a multicast address, or
    /// an IPv6 link-local address (`fe80::/10`), which names a host only with the interface
    /// it is on, and an address holds none.
    pub(crate) fn is_dialable(self) -> bool {
        let Self { ip, port } = self;
        let names_one_host = match ip {
            IpAddr::V4(ipv4) => !ipv4.is_broadcast(),
            IpAddr::V6(ipv6) => !ipv6.is_unicast_link_local(),
        };
        port != 0 && !ip.is_unspecified() && !ip.is_multicast() && names_one_host
    }

    /// Whether the internet routes the IP address. It does not route:
    ///
    /// - IPv4: `0.0.0.0/8`, loopback (`127.0.0.0/8`), the broadcast address, private networks
    ///   (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), carrier-grade NAT
    ///   (`100.64.0.0/10`), link-local (`169.254.0.0/16`), benchmarking (`198.18.0.0/15`) and
    ///   documentation (`192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`).
    /// - IPv6: the unspecified address, loopback (`::1`), link-local (`fe80::/64`), unique
    ///   local (`fc00::/7`), documentation (`2001:db8::/32`) and the ORCHID identifiers
    ///   (`2001:10::/28`, `2001:20::/28`).
    ///
    /// The port is not looked at.
    pub(crate) fn is_routable(self) -> bool {
        match self.ip {
            IpAddr::V4(ip) => is_routable_ipv4(ip),
            IpAddr::V6(ip) => is_routable_ipv6(ip),
        }
    }

    /// The group of the address by its range on the internet: Bitcoin Core's rule without an
    /// `asmap` (`NetGroupManager::GetGroup`).
    pub(crate) fn range_group(self) -> NetGroup {
        if let Some(ipv4) = self.linked_ipv4() {
            let [first, second, ..] = ipv4.octets();
            return NetGroup::Ipv4 {
                prefix: [first, second],
            };
        }
        match self.ip {
            IpAddr::V6(ip) if self.is_routable() => match ip.octets() {
                [0x20, 0x01, 0x04, 0x70, fifth, ..] => NetGroup::HurricaneElectric {
                    prefix: [0x20, 0x01, 0x04, 0x70, fifth & 0xf0],
                },
                [first, second, third, fourth, ..] => NetGroup::Ipv6 {
                    prefix: [first, second, third, fourth],
                },
            },
            IpAddr::V4(_) | IpAddr::V6(_) => NetGroup::Unroutable,
        }
    }

    /// The IPv4 address a routable address is or stands for: itself, or the one an IPv6
    /// address of a translation or tunnel range carries. `None` for an address the internet
    /// does not route and for any other IPv6 address.
    fn linked_ipv4(self) -> Option<Ipv4Addr> {
        if !self.is_routable() {
            return None;
        }
        let ip = match self.ip {
            IpAddr::V4(ip) => return Some(ip),
            IpAddr::V6(ip) => ip,
        };
        let octets = ip.octets();
        let [.., last_0, last_1, last_2, last_3] = octets;
        match octets {
            // RFC 6145 (`::ffff:0:a.b.c.d`) and RFC 6052 (`64:ff9b::a.b.c.d`): translated
            // IPv4, in the last four bytes.
            [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, ..]
            | [0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0, ..] => {
                Some(Ipv4Addr::new(last_0, last_1, last_2, last_3))
            }
            // RFC 3964 (`2002::/16`): 6to4, the IPv4 address follows the prefix.
            [0x20, 0x02, first, second, third, fourth, ..] => {
                Some(Ipv4Addr::new(first, second, third, fourth))
            }
            // RFC 4380 (`2001::/32`): Teredo, the IPv4 address is the last four bytes with
            // every bit flipped.
            [0x20, 0x01, 0, 0, ..] => Some(Ipv4Addr::new(!last_0, !last_1, !last_2, !last_3)),
            _ => None,
        }
    }
}

impl Encode for PeerAddress {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self { ip, port } = *self;
        match ip {
            IpAddr::V4(ip) => {
                out.push(Self::IPV4_TAG);
                out.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                out.push(Self::IPV6_TAG);
                out.extend_from_slice(&ip.octets());
            }
        }
        port.encode_to(out);
    }
}

impl Decode for PeerAddress {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let ip = match reader.read_u8()? {
            Self::IPV4_TAG => IpAddr::V4(Ipv4Addr::from(reader.take_array::<4>()?)),
            Self::IPV6_TAG => {
                let ip = Ipv6Addr::from(reader.take_array::<16>()?);
                if ip.to_ipv4_mapped().is_some() {
                    return Err(DecodeError::Invalid {
                        type_name: "PeerAddress",
                        reason: "an IPv4-mapped IPv6 address, which is encoded as IPv4",
                    });
                }
                IpAddr::V6(ip)
            }
            tag => {
                return Err(DecodeError::UnknownTag {
                    type_name: "PeerAddress",
                    tag,
                });
            }
        };
        Ok(Self {
            ip,
            port: reader.read_u16()?,
        })
    }
}

fn is_routable_ipv4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        // The unspecified address and the rest of `0.0.0.0/8`, and the loopback range.
        [0 | 127, ..]
            // The broadcast address.
            | [255, 255, 255, 255]
            // RFC 1918: private networks.
            | [10, ..]
            | [192, 168, ..]
            | [172, 16..=31, ..]
            // RFC 2544: benchmarking.
            | [198, 18..=19, ..]
            // RFC 3927: link-local.
            | [169, 254, ..]
            // RFC 6598: carrier-grade NAT.
            | [100, 64..=127, ..]
            // RFC 5737: documentation.
            | [192, 0, 2, _]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

fn is_routable_ipv6(ip: Ipv6Addr) -> bool {
    !(ip.is_unspecified()
        || ip.is_loopback()
        || matches!(
            ip.octets(),
            // RFC 3849: documentation.
            [0x20, 0x01, 0x0d, 0xb8, ..]
                // RFC 4862: link-local.
                | [0xfe, 0x80, 0, 0, 0, 0, 0, 0, ..]
                // RFC 4193: unique local.
                | [0xfc..=0xfd, ..]
                // RFC 4843 and RFC 7343: ORCHID and ORCHIDv2 identifiers.
                | [0x20, 0x01, 0x00, 0x10..=0x2f, ..]
        ))
}

#[cfg(test)]
#[path = "peer_address_test.rs"]
mod peer_address_test;
