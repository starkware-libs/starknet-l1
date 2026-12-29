use num_traits::ToPrimitive;
use starknet_pq_ledger_core::{GasAmount, MAX_BLOCK_TIMESTAMP};
use starknet_pq_p2p::hash::{Address, BlockHash, Digest};
use starknet_pq_p2p::release_outcome::release_commitment;
use starknet_pq_p2p::units::Height;
use starknet_pq_p2p::upgrades::Upgrade;

use super::*;

const GENESIS_TIMESTAMP: u64 = 1_000_000;

/// The testnet's rule: a block every 20 seconds and a half-life of 60 of them.
const ADJUSTMENT: DifficultyAdjustment = DifficultyAdjustment {
    block_interval_secs: 20,
    half_life_secs: NonZeroU64::new(1_200).unwrap(),
};

fn target(bits: u32) -> CompactTarget {
    CompactTarget::from_bits(bits).expect("a canonical target in range")
}

/// The target 2^208 * 0x4000: halved and doubled exactly in the compact form.
fn start_target() -> CompactTarget {
    target(0x1c40_0000)
}

fn genesis(difficulty_target: CompactTarget) -> GenesisParams {
    GenesisParams {
        timestamp: GENESIS_TIMESTAMP,
        difficulty_target,
    }
}

/// The header of a block at `height` stamped `timestamp`. Its target is one the rule does not
/// give, and it must not matter.
fn parent(height: u64, timestamp: u64) -> BlockHeader {
    BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash: BlockHash::default(),
        height: Height(height),
        tx_list_commitment: Digest::default(),
        release_commitment: release_commitment(&[]),
        gas_used: GasAmount(0),
        reward_address: Address::default(),
        timestamp,
        difficulty_target: target(0x1b12_3456),
    }
}

/// The target of the child of a block at `height`, `secs_behind` seconds after it was due.
fn target_behind(height: u64, secs_behind: i64) -> CompactTarget {
    target_behind_from(start_target(), height, secs_behind)
}

/// [`target_behind`] on a chain whose genesis block has the target `start_target`.
fn target_behind_from(start_target: CompactTarget, height: u64, secs_behind: i64) -> CompactTarget {
    let due = GENESIS_TIMESTAMP + ADJUSTMENT.block_interval_secs * height;
    ADJUSTMENT.next_target(
        genesis(start_target),
        &parent(height, due.checked_add_signed(secs_behind).unwrap()),
    )
}

#[test]
fn a_block_on_schedule_keeps_the_start_target_at_every_height() {
    // The genesis block is on schedule by definition, so block 1 has the start target.
    for height in [0, 1, 59, 60, 61, 1_000_000] {
        assert_eq!(target_behind(height, 0), start_target(), "height {height}");
    }
}

#[test]
fn every_half_life_behind_doubles_the_target_and_every_one_ahead_halves_it() {
    for height in [1_000, 1_001] {
        assert_eq!(target_behind(height, 1_200), target(0x1d00_8000));
        assert_eq!(target_behind(height, 2_400), target(0x1d01_0000));
        assert_eq!(target_behind(height, -1_200), target(0x1c20_0000));
        assert_eq!(target_behind(height, -2_400), target(0x1c10_0000));
    }
}

#[test]
fn a_target_between_two_compact_ones_is_rounded_down() {
    // Twice 0x4000ff is 0x8001fe, whose last byte the compact form drops: 0x8002 is nearer.
    assert_eq!(
        target_behind_from(target(0x1c40_00ff), 1_000, 1_200),
        target(0x1d00_8001)
    );
}

#[test]
fn part_of_a_half_life_moves_the_target_by_that_power_of_two() {
    // Half a half-life is a factor of 2^(1/2), 1.41421: 0x400000 times it is 0x5a827a.
    assert_within_a_part_in_eight_thousand(target_behind(1_000, 600), 0x5a_827a);
    // Over that factor it is 0x2d413d.
    assert_within_a_part_in_eight_thousand(target_behind(1_000, -600), 0x2d_413d);
    // A parent 30 seconds behind schedule makes the target 1.7 % easier: 2^(1/40) is 1.01748.
    assert_within_a_part_in_eight_thousand(target_behind(1_000, 30), 0x41_1e69);
    // Every second counts.
    assert!(target_behind(1_000, 1) > start_target());
    assert!(target_behind(1_000, -1) < start_target());
}

/// `actual` has the size of the start target, and a mantissa within 0.0125 % of `mantissa`: the
/// fixed-point power is off by 0.012 % at most.
fn assert_within_a_part_in_eight_thousand(actual: CompactTarget, mantissa: u32) {
    assert_eq!(actual.bits() >> 24, 0x1c, "{actual}");
    let off_by = (actual.bits() & 0x00ff_ffff).abs_diff(mantissa);
    assert!(
        off_by <= mantissa / 8_000,
        "{actual} is {off_by} off {mantissa:06x}"
    );
}

#[test]
fn a_target_past_a_limit_is_the_limit() {
    // From 2^254, a half-life behind and a second less: 2^255 is the first past the easiest.
    let half_the_first_past_the_easiest = target(0x2040_0000);
    assert_eq!(
        target_behind_from(half_the_first_past_the_easiest, 1_000, 1_200),
        CompactTarget::EASIEST
    );
    assert!(
        target_behind_from(half_the_first_past_the_easiest, 1_000, 1_199) < CompactTarget::EASIEST
    );
    // From 2^65, a half-life ahead is the hardest itself, and a block more is past it.
    let twice_the_hardest = target(0x0902_0000);
    for secs_ahead in [1_200, 1_220] {
        assert_eq!(
            target_behind_from(twice_the_hardest, 1_000, -secs_ahead),
            CompactTarget::HARDEST
        );
    }
    assert!(target_behind_from(twice_the_hardest, 1_000, -1_180) > CompactTarget::HARDEST);
    // As far behind the schedule as a header can be, and as far ahead: a block every second,
    // the least between two timestamps, up to the last timestamp a header may have.
    assert_eq!(
        ADJUSTMENT.next_target(genesis(start_target()), &parent(1, MAX_BLOCK_TIMESTAMP)),
        CompactTarget::EASIEST
    );
    assert_eq!(
        ADJUSTMENT.next_target(
            genesis(start_target()),
            &parent(MAX_BLOCK_TIMESTAMP - GENESIS_TIMESTAMP, MAX_BLOCK_TIMESTAMP)
        ),
        CompactTarget::HARDEST
    );
}

#[test]
fn a_false_timestamp_leaves_nothing_behind() {
    // Block 10 is stamped 30 seconds after it is due, later than block 11 is due. Block 12 is
    // the first that can be on schedule again, since a block is stamped after its parent.
    assert!(target_behind(10, 30) > start_target());
    assert_eq!(target_behind(12, 0), start_target());
}

// Mining simulated with every block taking the time it is expected to, against the closed forms
// of the rule: after a change of the hash rate by a factor k, the block interval is
// `20 * (1 + (1/k - 1) * 2^(-t/1200))` seconds at time t.

/// The rule's block interval, in seconds.
fn block_interval() -> f64 {
    ADJUSTMENT.block_interval_secs.to_f64().unwrap()
}

fn difficulty_of(target: CompactTarget) -> f64 {
    target
        .work()
        .to_be_bytes()
        .iter()
        .fold(0.0, |hashes, byte| hashes * 256.0 + f64::from(*byte))
}

/// The expected block interval, and the blocks the chain is ahead of its schedule, once
/// `elapsed_secs` have passed since the genesis block of a chain that was made for a hash rate
/// and has `hash_rate_factor` times it.
fn response(hash_rate_factor: f64, elapsed_secs: f64) -> (f64, f64) {
    let hash_rate = difficulty_of(start_target()) / block_interval() * hash_rate_factor;
    let mut now = 0.0;
    let mut head = parent(0, GENESIS_TIMESTAMP);
    loop {
        let next_target = ADJUSTMENT.next_target(genesis(start_target()), &head);
        let interval = difficulty_of(next_target) / hash_rate;
        if now + interval > elapsed_secs {
            let blocks_ahead = head.height.0.to_f64().unwrap() - now / block_interval();
            return (interval, blocks_ahead);
        }
        now += interval;
        // A header's timestamp is in whole seconds.
        head = parent(head.height.0 + 1, GENESIS_TIMESTAMP + now.to_u64().unwrap());
    }
}

#[test]
fn a_change_of_the_hash_rate_is_absorbed_as_the_closed_form_says() {
    // Each case: hash rate factor, minutes since the change, block interval, blocks ahead of
    // schedule.
    for (factor, minutes, interval, blocks_ahead) in [
        // Half the hash rate.
        (0.5, 0.0, 40.0, 0.0),
        (0.5, 10.0, 34.1, -14.0),
        (0.5, 20.0, 30.0, -25.0),
        (0.5, 40.0, 25.0, -41.0),
        (0.5, 60.0, 22.5, -50.0),
        (0.5, 120.0, 20.3, -59.0),
        (0.5, 600.0, 20.0, -60.0),
        // Twice the hash rate.
        (2.0, 0.0, 10.0, 0.0),
        (2.0, 10.0, 12.9, 22.0),
        (2.0, 20.0, 15.0, 35.0),
        (2.0, 40.0, 17.5, 48.0),
        (2.0, 60.0, 18.8, 54.0),
        (2.0, 120.0, 19.8, 59.0),
        (2.0, 600.0, 20.0, 60.0),
    ] {
        let (actual_interval, actual_blocks_ahead) = response(factor, minutes * 60.0);
        let case = format!("factor {factor} after {minutes} minutes");
        // The closed form is of continuous time: a block is up to its own length late.
        assert!(
            (actual_interval - interval).abs() < 0.3,
            "{case}: a block every {actual_interval} s, not {interval}"
        );
        assert!(
            (actual_blocks_ahead - blocks_ahead).abs() < 1.5,
            "{case}: {actual_blocks_ahead} blocks ahead, not {blocks_ahead}"
        );
    }
}

/// SplitMix64 (Steele, Lea and Flood, 2014): a small generator with a fixed seed, so that the
/// simulation is the same on every run.
struct Random(u64);

impl Random {
    /// A value in `(0, 1]`.
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        ((mixed >> 11) + 1).to_f64().unwrap() / 2.0_f64.powi(53)
    }
}

#[test]
fn random_block_times_hold_the_schedule_and_a_steady_difficulty() {
    const NUM_BLOCKS: u32 = 50_000;
    let start_difficulty = difficulty_of(start_target());
    let hash_rate = start_difficulty / block_interval();
    let mut random = Random(1);
    let mut now = 0.0;
    let mut head = parent(0, GENESIS_TIMESTAMP);
    let (mut sum, mut sum_of_squares) = (0.0, 0.0);
    for _ in 0..NUM_BLOCKS {
        let difficulty = difficulty_of(ADJUSTMENT.next_target(genesis(start_target()), &head));
        let relative = difficulty / start_difficulty;
        sum += relative;
        sum_of_squares += relative * relative;
        // A block takes an exponentially distributed time around its difficulty over the hash
        // rate.
        now += -random.unit().ln() * difficulty / hash_rate;
        let timestamp = (GENESIS_TIMESTAMP + now.to_u64().unwrap()).max(head.timestamp + 1);
        head = parent(head.height.0 + 1, timestamp);
    }
    let num_blocks = f64::from(NUM_BLOCKS);
    // On schedule at the end, to within two half-lives of the 11.6 days it took.
    assert!(
        (now - block_interval() * num_blocks).abs() < 2_400.0,
        "{num_blocks} blocks in {now} s"
    );
    // The difficulty strays from its mean by about 7.7 %, one standard deviation.
    let mean = sum / num_blocks;
    let deviation = (sum_of_squares / num_blocks - mean * mean).sqrt() / mean;
    assert!((mean - 1.0).abs() < 0.02, "mean {mean}");
    assert!((0.067..0.087).contains(&deviation), "deviation {deviation}");
}
