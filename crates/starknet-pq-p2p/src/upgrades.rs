//! A network's upgrades: which rules are in force at each height (design item 38).

use core::fmt;

use starknet_pq_ledger_core::{Decode, DecodeError, Encode, Height, Reader, SignatureScheme};

use crate::units::ProtocolVersion;

/// Names one upgrade: random bytes drawn once for it, in the order a header carries them. Two
/// releases that disagree on a height never share an ID, so they refuse each other's blocks.
/// Any four bytes decode: a header with an unknown ID reaches the check that names it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct UpgradeId(pub [u8; Self::BYTES]);

impl UpgradeId {
    pub const BYTES: usize = 4;
}

/// `0x` and eight hex digits.
impl fmt::Display for UpgradeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:#010x}", u32::from_be_bytes(self.0))
    }
}

/// `UpgradeId(<id>)`, with the ID as in `Display`.
impl fmt::Debug for UpgradeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "UpgradeId({self})")
    }
}

impl Encode for UpgradeId {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

impl Decode for UpgradeId {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.take_array().map(Self)
    }
}

/// The rules in force from `height` on, until the next upgrade's height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upgrade {
    pub id: UpgradeId,
    /// The first height under these rules.
    pub height: Height,
    /// The lowest protocol version that knows the upgrade: that of the release that added it.
    pub min_version: ProtocolVersion,
    /// The signature schemes that may be broken: a key signs with one only if each of its enabled
    /// slots has one of them (`LogicalKey::select`). None carries over from the upgrade before:
    /// list them again, except those to clear.
    pub unsafe_schemes: &'static [SignatureScheme],
}

impl Upgrade {
    /// The rules a network launches with. The ID means nothing: every upgrade has a random one,
    /// so that no two share it.
    pub const LAUNCH: Self = Self {
        id: UpgradeId([0xc4, 0x27, 0xae, 0xf6]),
        height: Height::GENESIS,
        min_version: ProtocolVersion::V1,
        unsafe_schemes: &[],
    };
}

/// A network's upgrades, in the order of their heights. The first is in force from genesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upgrades(&'static [Upgrade]);

impl Upgrades {
    /// The upgrades of a network that had none since its launch.
    pub const LAUNCH_ALONE: Self = Self::new(&[Upgrade::LAUNCH]);

    /// # Panics
    ///
    /// The first upgrade is not in force from genesis, the heights do not increase, or two
    /// upgrades have one ID. The lists are constants, so a wrong one does not compile.
    pub const fn new(upgrades: &'static [Upgrade]) -> Self {
        assert!(
            !upgrades.is_empty() && upgrades[0].height.0 == Height::GENESIS.0,
            "no upgrade is in force from genesis"
        );
        // Loops over indices: a constant function has no iterators and no `==` on arrays.
        let mut index = 1;
        while index < upgrades.len() {
            assert!(
                upgrades[index - 1].height.0 < upgrades[index].height.0,
                "the heights of the upgrades do not increase"
            );
            let id = u32::from_be_bytes(upgrades[index].id.0);
            let mut earlier_index = 0;
            while earlier_index < index {
                assert!(
                    u32::from_be_bytes(upgrades[earlier_index].id.0) != id,
                    "two upgrades have one ID"
                );
                earlier_index += 1;
            }
            index += 1;
        }
        Self(upgrades)
    }

    /// The upgrade in force at `height`: the last one whose height is at most `height`.
    pub fn at(self, height: Height) -> &'static Upgrade {
        self.0
            .iter()
            .rfind(|upgrade| upgrade.height <= height)
            .expect("`Self::new` checked that the first upgrade is in force from genesis")
    }

    /// Every upgrade, in the order of their heights.
    pub(crate) const fn as_slice(self) -> &'static [Upgrade] {
        self.0
    }
}

#[cfg(test)]
#[path = "upgrades_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "upgrades_test.rs"]
mod upgrades_test;
