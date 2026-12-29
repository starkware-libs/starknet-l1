use starknet_pq_ledger_core::{Address, BlockHash, TxHash};

use crate::client_address::ClientAddress;
use crate::{
    ClientLimit, FaucetHead, NextStep, Payer, PayoutQueue, PayoutRefusal, PayoutState, SubmitAnswer,
};

/// What the server and the payout loop share: the queue, who asked for the payouts in it, and the
/// payer that takes them from it.
pub(crate) struct PayoutDesk {
    queue: PayoutQueue,
    client_limit: ClientLimit,
    payer: Payer,
}

impl PayoutDesk {
    /// A desk without payouts. `payer` pays from the account `faucet`.
    pub(crate) fn new(faucet: Address, payer: Payer) -> Self {
        Self {
            queue: PayoutQueue::new(faucet),
            client_limit: ClientLimit::default(),
            payer,
        }
    }

    /// Queues a payout for `address`, asked for by `client`, or answers the state of the one it has
    /// ([`PayoutQueue::current_state`]). Only a payout that is queued counts against the client.
    /// `now_secs` is in seconds of any one clock.
    ///
    /// # Errors
    ///
    /// [`RequestRefusal`], and nothing changes. An address with a payout is answered before the
    /// client is looked at, and the client's limit is checked before the queue's.
    pub(crate) fn request(
        &mut self,
        address: Address,
        client: ClientAddress,
        now_secs: u64,
    ) -> Result<PayoutState, RequestRefusal> {
        if address == self.queue.faucet() {
            return Err(PayoutRefusal::FaucetAddress.into());
        }
        if let Some(state) = self.queue.current_state(&address, now_secs) {
            return Ok(state);
        }
        let ClientAddress::Known(client) = client else {
            return Err(RequestRefusal::ClientUnknown);
        };
        if !self.client_limit.has_room(client, now_secs) {
            return Err(RequestRefusal::ClientLimit);
        }
        let state = self.queue.request(address, now_secs)?;
        self.client_limit.count(client, now_secs);
        Ok(state)
    }

    /// The state of the payout `address` has at `now_secs` ([`PayoutQueue::current_state`]).
    pub(crate) fn state(&self, address: &Address, now_secs: u64) -> Option<PayoutState> {
        self.queue.current_state(address, now_secs)
    }

    /// [`Payer::next_step`]. Signs, so call it off the async runtime.
    pub(crate) fn next_step(&mut self, head: FaucetHead) -> NextStep {
        self.payer.next_step(head, &mut self.queue)
    }

    /// [`Payer::record_submit_answer`].
    pub(crate) fn record_submit_answer(
        &mut self,
        tx_hash: TxHash,
        answer: SubmitAnswer,
        head: BlockHash,
    ) {
        self.payer
            .record_submit_answer(tx_hash, answer, head, &mut self.queue);
    }

    /// [`Payer::record_inclusion_answer`].
    pub(crate) fn record_inclusion_answer(
        &mut self,
        tx_hash: TxHash,
        depth: Option<u64>,
        head: BlockHash,
    ) {
        self.payer
            .record_inclusion_answer(tx_hash, depth, head, &mut self.queue);
    }
}

/// Why a request for a payout is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestRefusal {
    Queue(PayoutRefusal),
    /// The client queued as many payouts as it may in a day.
    ClientLimit,
    /// The load balancer in front of the faucet did not say who the client is.
    ClientUnknown,
}

impl From<PayoutRefusal> for RequestRefusal {
    fn from(refusal: PayoutRefusal) -> Self {
        Self::Queue(refusal)
    }
}

#[cfg(test)]
#[path = "payout_desk_test.rs"]
mod payout_desk_test;
