//! Counts of what a mining port was asked and how it answered, since the process started,
//! for the process's metrics: the calls by method, what became of each `submitauxblock`,
//! and the requests refused before a method was read.

use core::sync::atomic::{AtomicU64, Ordering};

/// The method of a call the port's calls were handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalledMethod {
    CreateAuxBlock,
    SubmitAuxBlock,
    Help,
    GetNetworkInfo,
    /// A method the port does not serve. One label for all of them: a caller chooses the
    /// name, and a label for each would let it grow the metrics without bound.
    Other,
}

impl CalledMethod {
    /// Every method, in the order of the counts.
    pub const ALL: [Self; 5] = [
        Self::CreateAuxBlock,
        Self::SubmitAuxBlock,
        Self::Help,
        Self::GetNetworkInfo,
        Self::Other,
    ];

    /// The value of the metric's `method` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::CreateAuxBlock => "createauxblock",
            Self::SubmitAuxBlock => "submitauxblock",
            Self::Help => "help",
            Self::GetNetworkInfo => "getnetworkinfo",
            Self::Other => "other",
        }
    }
}

/// What became of one `submitauxblock` that was answered (a call whose caller hangs up
/// before the answer is counted by its method alone): the block joined the chain, or the
/// one reason it did not, named for the answer's error code or, where the answer is `false`, for what the
/// node made of the proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionOutcome {
    /// Answered `true`: the block is the new head.
    Stored,
    /// Answered `false`: the proof fails its check.
    ProofFails,
    /// Answered `false`: the proof passes and a transaction of the block is gone.
    TransactionGone,
    /// Answered `false`: the proof passes and the block's state validation fails.
    NotConnected,
    /// -1: another number of parameters than two.
    WrongParams,
    /// -3: a parameter that is not a string.
    WrongType,
    /// -8: a hash that is not 64 hex digits, or of no candidate the node holds.
    UnknownBlock,
    /// -10: the node is syncing.
    Syncing,
    /// -22: a proof that is not hex, is too long or does not decode.
    UndecodableProof,
    /// -32603: the node is stopping.
    Internal,
}

impl SubmissionOutcome {
    /// Every outcome, in the order of the counts.
    pub const ALL: [Self; 10] = [
        Self::Stored,
        Self::ProofFails,
        Self::TransactionGone,
        Self::NotConnected,
        Self::WrongParams,
        Self::WrongType,
        Self::UnknownBlock,
        Self::Syncing,
        Self::UndecodableProof,
        Self::Internal,
    ];

    /// The value of the metric's `outcome` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stored => "stored",
            Self::ProofFails => "proof_fails",
            Self::TransactionGone => "transaction_gone",
            Self::NotConnected => "not_connected",
            Self::WrongParams => "wrong_params",
            Self::WrongType => "wrong_type",
            Self::UnknownBlock => "unknown_block",
            Self::Syncing => "syncing",
            Self::UndecodableProof => "undecodable_proof",
            Self::Internal => "internal",
        }
    }
}

/// Why the port refused a request before it read a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestRefusal {
    /// Answered 401: no credential, or a wrong one.
    Authentication,
    /// What is not an HTTP request, another path than `/` or another HTTP method than
    /// `POST`, a body that broke off, or a body that is not one call.
    Malformed,
    /// Answered 413: a body over the limit.
    TooLarge,
    /// Closed unanswered: the body did not arrive within the time limit of its head, or
    /// the first head of a connection within the time limit of its opening.
    TimedOut,
    /// Closed a connection above the port’s concurrent connection limit.
    OverCapacity,
}

impl RequestRefusal {
    /// Every reason, in the order of the counts.
    pub const ALL: [Self; 5] = [
        Self::Authentication,
        Self::Malformed,
        Self::TooLarge,
        Self::TimedOut,
        Self::OverCapacity,
    ];

    /// The value of the metric's `reason` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Malformed => "malformed",
            Self::TooLarge => "too_large",
            Self::TimedOut => "timed_out",
            Self::OverCapacity => "over_capacity",
        }
    }
}

/// The counts at one moment, each in the order of its kind's `ALL`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MiningCounts {
    pub calls: [u64; CalledMethod::ALL.len()],
    pub submissions: [u64; SubmissionOutcome::ALL.len()],
    pub refusals: [u64; RequestRefusal::ALL.len()],
}

/// The counters of one mining port, which its layers and its calls share.
#[derive(Debug, Default)]
pub struct MiningCounters {
    calls: [AtomicU64; CalledMethod::ALL.len()],
    submissions: [AtomicU64; SubmissionOutcome::ALL.len()],
    refusals: [AtomicU64; RequestRefusal::ALL.len()],
}

impl MiningCounters {
    /// One more call of `method`.
    pub fn count_call(&self, method: CalledMethod) {
        add_one(&self.calls[method as usize]);
    }

    /// One more `submitauxblock` that ended in `outcome`.
    pub fn count_submission(&self, outcome: SubmissionOutcome) {
        add_one(&self.submissions[outcome as usize]);
    }

    /// One more request refused for `reason`.
    pub fn count_refusal(&self, reason: RequestRefusal) {
        add_one(&self.refusals[reason as usize]);
    }

    /// The counts now.
    pub fn counts(&self) -> MiningCounts {
        MiningCounts {
            calls: read(&self.calls),
            submissions: read(&self.submissions),
            refusals: read(&self.refusals),
        }
    }
}

// A count is a metric: it wraps at 2^64, and a reader sees each counter at its own moment.
fn add_one(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

fn read<const NUM_COUNTERS: usize>(counters: &[AtomicU64; NUM_COUNTERS]) -> [u64; NUM_COUNTERS] {
    core::array::from_fn(|index| counters[index].load(Ordering::Relaxed))
}

#[cfg(test)]
#[path = "mining_counters_test.rs"]
mod mining_counters_test;
