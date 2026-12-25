use super::test_support::{SECOND_UPGRADE, TWO_UPGRADES};
use super::*;

const fn upgrade(id: u8, height: u64) -> Upgrade {
    Upgrade {
        id: UpgradeId([0, 0, 0, id]),
        height: Height(height),
        min_version: ProtocolVersion::V1,
        unsafe_schemes: &[],
    }
}

#[test]
fn refuses_a_list_that_is_empty_starts_late_does_not_rise_or_repeats_an_id() {
    const NOT_FROM_GENESIS: &str = "no upgrade is in force from genesis";
    const NOT_INCREASING: &str = "the heights of the upgrades do not increase";
    // The last list repeats the ID of an upgrade that is not the one right before.
    let cases: [(&[Upgrade], &str); 5] = [
        (&[], NOT_FROM_GENESIS),
        (const { &[upgrade(1, 1)] }, NOT_FROM_GENESIS),
        (
            const { &[upgrade(1, 0), upgrade(2, 5), upgrade(3, 5)] },
            NOT_INCREASING,
        ),
        (
            const { &[upgrade(1, 0), upgrade(2, 5), upgrade(3, 4)] },
            NOT_INCREASING,
        ),
        (
            const { &[upgrade(1, 0), upgrade(2, 5), upgrade(1, 6)] },
            "two upgrades have one ID",
        ),
    ];
    for (upgrades, expected_message) in cases {
        let refusal = std::panic::catch_unwind(|| Upgrades::new(upgrades)).unwrap_err();
        assert_eq!(
            refusal.downcast_ref(),
            Some(&expected_message),
            "{upgrades:?}"
        );
    }
}

#[test]
fn an_upgrade_is_in_force_from_its_own_height() {
    let last_old_height = SECOND_UPGRADE.height.minus(1).unwrap();
    assert_eq!(*TWO_UPGRADES.at(last_old_height), Upgrade::LAUNCH);
    assert_eq!(*TWO_UPGRADES.at(SECOND_UPGRADE.height), SECOND_UPGRADE);
}

#[test]
fn an_id_is_shown_as_its_four_bytes_in_wire_order() {
    let id = UpgradeId([0x0a, 0xff, 0x00, 0x1b]);
    assert_eq!(id.to_string(), "0x0aff001b");
}
