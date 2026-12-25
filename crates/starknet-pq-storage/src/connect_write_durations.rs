//! How long a database's writes that connect a block took, for metrics.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_p2p::duration_counts::DurationCounts;
use starknet_pq_p2p::storage::WriteOp;

/// The durations of the writes of one database that connect a block, each from the start of
/// the write to the end of its commit, whatever the engine. A process reads them while its node
/// owns the storage: a clone reads the same counts.
#[derive(Clone, Debug, Default)]
pub struct ConnectWriteDurations(Arc<Mutex<DurationCounts>>);

impl ConnectWriteDurations {
    /// The durations so far.
    pub fn snapshot(&self) -> DurationCounts {
        *self.0.lock().expect("no holder of the durations panics")
    }

    /// Has `write` write `ops` to the database, and counts how long that took if `ops`
    /// connect a block and the write did not fail.
    ///
    /// # Errors
    ///
    /// That of `write`.
    pub(crate) fn timed<E>(
        &self,
        ops: Vec<WriteOp>,
        write: impl FnOnce(Vec<WriteOp>) -> Result<(), E>,
    ) -> Result<(), E> {
        let connects_block = ops
            .iter()
            .any(|op| matches!(op, WriteOp::ConnectHead { .. }));
        // A metric: no decision reads it.
        let started = Instant::now();
        write(ops)?;
        if connects_block {
            self.observe(started.elapsed());
        }
        Ok(())
    }

    fn observe(&self, elapsed: Duration) {
        self.0
            .lock()
            .expect("no holder of the durations panics")
            .observe(elapsed);
    }
}

#[cfg(test)]
#[path = "connect_write_durations_test.rs"]
mod connect_write_durations_test;
