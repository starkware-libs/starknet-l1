//! Fake signed transactions, and the account records that fund them.

use starknet_pq_ledger_core::{
    AccountPolicy, AccountRecord, Action, Address, Amount, ChainId, GasPrice, Nonce,
    SignatureScheme, TokenId, Transaction, TransactionVersion, Transfer, Transfers, TripletIndex,
    TxBody, action_max_cost, inclusion_gas::upper_bound_with_signers,
};

use crate::fake_account::FakeAccount;
use crate::rng::FakeRng;

/// The lowest `price` per unit of gas [`FakeTxGenerator`] generates.
pub const MIN_FAKE_PRICE: GasPrice = GasPrice(1);
/// The highest `price` per unit of gas [`FakeTxGenerator`] generates.
pub const MAX_FAKE_PRICE: GasPrice = GasPrice(10);

/// The network every generated action is for (ASCII "FAKE"). No devnet runs on it by default.
pub const FAKE_NETWORK: ChainId = ChainId::from_static("FAKE");

/// A signed fake action of the account design, with what a state must hold of its sender for
/// the action to be valid there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FakeAction {
    pub transaction: Transaction,
    /// The sender's record in a state where the action is valid: see [`funded_action_record`].
    pub sender_record: AccountRecord,
    /// The policy expected in the test state.
    pub sender_policy: AccountPolicy,
}

/// Fund every recipient and the largest possible fee, even if payment is delayed.
pub fn funded_action_record(transaction: &Transaction) -> Option<AccountRecord> {
    let gas = upper_bound_with_signers(&transaction.body, &transaction.authorization);
    Some(AccountRecord {
        balance: action_max_cost(&transaction.body, gas)?,
        nonce: transaction.body.nonce,
        ..AccountRecord::default()
    })
}

#[derive(Clone, Debug)]
pub struct FakeTxGenerator {
    rng: FakeRng,
    scheme: SignatureScheme,
}

impl FakeTxGenerator {
    /// A generator seeded with `seed`, whose accounts sign with SLH-BLAKE2s-128s, the
    /// scheme the proofs cover.
    pub fn new(seed: u64) -> Self {
        Self::with_scheme(seed, SignatureScheme::SlhBlake2s128s)
    }

    /// A generator like [`Self::new`] whose accounts sign with `scheme`.
    pub fn with_scheme(seed: u64, scheme: SignatureScheme) -> Self {
        Self {
            rng: FakeRng::from_seed(seed),
            scheme,
        }
    }

    /// The scheme the generated accounts sign with.
    pub fn scheme(&self) -> SignatureScheme {
        self.scheme
    }

    /// A fresh account of this generator's scheme, its key seeded from this generator's stream.
    pub fn account(&mut self) -> FakeAccount {
        let seed = self.rng.bytes(self.scheme.seed_bytes());
        FakeAccount::from_seed(self.scheme, &seed).expect("the stream gives the seed's length")
    }
    /// At least one recipient, with positive amounts.
    pub fn transfers(&mut self) -> Transfers {
        let num_transfers = 1 + self.rng.below(3);
        self.transfers_of(num_transfers)
    }

    /// `num_transfers`, at most three, transfers of 1 to 10,000 to random addresses.
    fn transfers_of(&mut self, num_transfers: u64) -> Transfers {
        let mut transfers: Vec<_> = (0..num_transfers)
            .map(|_| Transfer {
                recipient: Address(self.rng.digest()),
                amount: Amount((1 + self.rng.below(10_000)).into()),
            })
            .collect();
        transfers.sort_unstable_by_key(|transfer| transfer.recipient);
        Transfers::new(transfers).expect("at most 3 transfers")
    }

    /// A random action of the account design from `account`.
    pub fn tx_body(&mut self, account: &FakeAccount) -> TxBody {
        let index = TripletIndex::new(0).expect("the first triplet index");
        let action = if self.rng.below(8) == 0 {
            Action::ChangePolicy {
                triplet_index: index,
                stop_actions: true,
                proposed_policy: account.policy().clone(),
            }
        } else {
            Action::Transfer {
                triplet_index: index,
                token_id: TokenId::Strk,
                transfers: self.transfers(),
            }
        };
        let nonce = Nonce(self.rng.below(4));
        self.tx_body_with(account, nonce, action)
    }

    /// Choose the nonce and action explicitly and draw prices from the usual ranges.
    pub fn tx_body_with(&mut self, account: &FakeAccount, nonce: Nonce, action: Action) -> TxBody {
        let price_above_min = self.rng.below(10);
        TxBody {
            version: TransactionVersion::V1,
            sender: account.address(),
            nonce,
            price: GasPrice(MIN_FAKE_PRICE.0 + u128::from(price_above_min)),
            action,
            metadata: None,
        }
    }

    /// An action of the account design from a fresh account, signed by it, with the record
    /// and the policy a state must hold of its sender.
    pub fn action_transaction(&mut self) -> FakeAction {
        let account = self.account();
        let body = self.tx_body(&account);
        let transaction = account.sign_action(body);
        let sender_record =
            funded_action_record(&transaction).expect("fake amounts are far too small to overflow");
        FakeAction {
            transaction,
            sender_record,
            sender_policy: account.policy().clone(),
        }
    }
}

#[cfg(test)]
#[path = "tx_generator_test.rs"]
mod tx_generator_test;
