use super::*;

/// The second upgrade of [`TWO_UPGRADES`].
pub(crate) const SECOND_UPGRADE: Upgrade = Upgrade {
    id: UpgradeId([1, 2, 3, 4]),
    height: Height(3),
};

/// The launch rules, and [`SECOND_UPGRADE`] from its height on.
pub(crate) const TWO_UPGRADES: Upgrades = Upgrades::new(&[Upgrade::LAUNCH, SECOND_UPGRADE]);
