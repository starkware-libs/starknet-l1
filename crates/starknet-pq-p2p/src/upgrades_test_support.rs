use super::*;

/// The second upgrade of [`TWO_UPGRADES`]. A node speaks version 2 to run it.
pub(crate) const SECOND_UPGRADE: Upgrade = Upgrade {
    id: UpgradeId([1, 2, 3, 4]),
    height: Height(3),
    min_version: ProtocolVersion(2),
};

/// The launch rules, and [`SECOND_UPGRADE`] from its height on.
pub(crate) const TWO_UPGRADES: Upgrades = Upgrades::new(&[Upgrade::LAUNCH, SECOND_UPGRADE]);
