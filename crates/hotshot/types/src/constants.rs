// Copyright (c) 2021-2024 Espresso Systems (espressosys.com)
// This file is part of the HotShot repository.

// You should have received a copy of the MIT License
// along with the HotShot repository. If not, see <https://mit-license.org/>.

//! configurable constants for hotshot

pub const EPOCH_PARTICIPATION_HISTORY: u64 = 100;

/// Number of recent per-epoch stake tables kept in memory.
///
/// `reload_stake` loads this many epochs from persistence on startup and
/// `prune_epochs` evicts anything older as the tip advances, so a
/// long-running node holds the same window as a freshly restarted one.
/// Evicted epochs are recovered on demand via the membership coordinator's
/// catchup.
pub const RECENT_STAKE_TABLES_LIMIT: u64 = 20;

/// The default network data request delay in milliseconds
pub const REQUEST_DATA_DELAY: u64 = 5000;

/// Default channel size for HotShot -> application communication
pub const EXTERNAL_EVENT_CHANNEL_SIZE: usize = 10_000;

/// default number of rounds to run
pub const ORCHESTRATOR_DEFAULT_NUM_ROUNDS: usize = 100;
/// default number of transactions per round
pub const ORCHESTRATOR_DEFAULT_TRANSACTIONS_PER_ROUND: usize = 10;
/// default size of transactions
pub const ORCHESTRATOR_DEFAULT_TRANSACTION_SIZE: usize = 100;
