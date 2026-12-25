use super::*;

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
