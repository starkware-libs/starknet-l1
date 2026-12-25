use super::*;

/// The second upgrade of [`TWO_UPGRADES`]. A node speaks version 2 to run it. It flags both
/// SHA-2 schemes, as an upgrade would after a break of SHA-2.
pub(crate) const SECOND_UPGRADE: Upgrade = Upgrade {
    id: UpgradeId([1, 2, 3, 4]),
    height: Height(3),
    min_version: ProtocolVersion(2),
    unsafe_schemes: &[
        SignatureScheme::SlhDsaSha2_128s,
        SignatureScheme::SlhDsaSha2_128f,
    ],
};

/// The launch rules, and [`SECOND_UPGRADE`] from its height on.
pub(crate) const TWO_UPGRADES: Upgrades = Upgrades::new(&[Upgrade::LAUNCH, SECOND_UPGRADE]);
