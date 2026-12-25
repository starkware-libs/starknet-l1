use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::storage::ChainHead;
use starknet_pq_p2p::units::Height;
use starknet_pq_pow::work::Work;

use super::*;

/// The ops of a write that connects a block.
fn connect_ops() -> Vec<WriteOp> {
    vec![WriteOp::ConnectHead {
        head: ChainHead {
            hash: BlockHash::from([1; 32]),
            height: Height(1),
            total_work: Work::default(),
        },
    }]
}

#[test]
fn a_clone_reads_the_durations_counted_through_the_other() {
    let durations = ConnectWriteDurations::default();
    let reader = durations.clone();
    assert_eq!(reader.snapshot(), DurationCounts::default());

    durations.observe(Duration::from_millis(40));
    durations.observe(Duration::from_millis(7));

    let counted = reader.snapshot();
    assert_eq!((counted.count(), counted.sum_micros()), (2, 47_000));
}

#[test]
fn a_write_is_counted_only_if_it_connects_a_block_and_does_not_fail() {
    let durations = ConnectWriteDurations::default();
    let other_ops = || {
        vec![WriteOp::DeleteScore {
            ip: "10.0.0.1".parse().unwrap(),
        }]
    };

    // The write is given the ops, and its error comes back.
    let written = durations.timed(connect_ops(), |ops| {
        assert_eq!(ops, connect_ops());
        Ok::<(), &str>(())
    });
    assert_eq!(written, Ok(()));
    assert_eq!(durations.snapshot().count(), 1);

    assert_eq!(durations.timed(other_ops(), |_| Ok::<(), &str>(())), Ok(()));
    assert_eq!(durations.snapshot().count(), 1);

    assert_eq!(
        durations.timed(connect_ops(), |_| Err("failed")),
        Err("failed")
    );
    assert_eq!(durations.snapshot().count(), 1);
}
