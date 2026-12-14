//! The state after the newest heights, which the API services make and answer catchup from.
//!
//! See [`store_api::state`] for what it holds. One API service at a time writes it, so the store
//! needs no merging of writes, only that each write commits whole.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use committable::{Commitment, Committable};
use espresso_types::ChainConfig;
use hotshot_types::data::BlockNumber;
use store_api::{
    FeeBalances, KEPT_STATES, RewardBalances, StateRow,
    encoding::{decode, encode},
};

mod mem;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

/// The state after the newest heights, in memory, in Postgres or in SQLite.
///
/// Clones share it.
#[derive(Clone)]
pub struct StateStore {
    backend: Arc<dyn Backend>,
}

impl std::fmt::Debug for StateStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateStore").finish_non_exhaustive()
    }
}

impl StateStore {
    /// A store in memory.
    pub fn memory() -> Self {
        Self {
            backend: Arc::new(mem::Mem::default()),
        }
    }

    /// A store in the tables `state_*` of the Postgres database of `pool`.
    ///
    /// This creates the tables if they do not exist yet. Several processes can share them.
    #[cfg(feature = "postgres")]
    pub async fn postgres(pool: sqlx::PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(postgres::Postgres::new(pool).await?),
        })
    }

    /// A store in the tables `state_*` of the SQLite database of `pool`; see
    /// [`crate::sqlite::pool`].
    ///
    /// This creates the tables if they do not exist yet. Only this process may use them.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite(pool: sqlx::SqlitePool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(sqlite::Sqlite::new(pool).await?),
        })
    }

    /// The row of the state after `height`, if kept.
    pub async fn row(&self, height: BlockNumber) -> anyhow::Result<Option<StateRow>> {
        let row = self.backend.row(*height).await?;
        row.map(|row| decode(&row)).transpose()
    }

    /// The row of the newest height kept, with the height.
    pub async fn newest_row(&self) -> anyhow::Result<Option<(BlockNumber, StateRow)>> {
        match self.backend.newest_row().await? {
            Some((height, row)) => Ok(Some((BlockNumber::new(height), decode(&row)?))),
            None => Ok(None),
        }
    }

    /// The reward balances stored under `at`.
    pub async fn reward_balances(&self, at: BlockNumber) -> anyhow::Result<Option<RewardBalances>> {
        let balances = self.backend.rewards(*at).await?;
        balances.map(|balances| decode(&balances)).transpose()
    }

    /// The chain config whose commitment is `commitment`.
    pub async fn chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<Option<ChainConfig>> {
        let config = self.backend.chain_config(commitment.as_ref()).await?;
        config.map(|config| decode(&config)).transpose()
    }

    /// The fee balances.
    pub async fn fee_balances(&self) -> anyhow::Result<Option<FeeBalances>> {
        let balances = self.backend.fee_balances().await?;
        balances.map(|balances| decode(&balances)).transpose()
    }

    /// Stores `row`, the state after `height`, its chain config, and `rewards` under `height` if
    /// given; see [`store_api::Store::save_state_row`].
    pub async fn save_row(
        &self,
        height: BlockNumber,
        row: &StateRow,
        rewards: Option<&RewardBalances>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            rewards.is_none() || row.rewards_at == height,
            "reward balances stored under height {height} for a row of those at {}",
            row.rewards_at
        );
        let write = RowWrite {
            height: *height,
            row: encode(row)?,
            rewards_at: *row.rewards_at,
            config: config_entry(&row.chain_config)?,
            rewards: rewards.map(encode).transpose()?,
            keep_from: (*height + 1).saturating_sub(KEPT_STATES),
        };
        self.backend.put_row(write).await
    }

    /// Stores `config` apart from the rows.
    pub async fn save_chain_config(&self, config: &ChainConfig) -> anyhow::Result<()> {
        let (commitment, config) = config_entry(config)?;
        self.backend.put_chain_config(commitment, config).await
    }

    /// Stores the fee balances, replacing those stored.
    pub async fn save_fee_balances(&self, balances: &FeeBalances) -> anyhow::Result<()> {
        self.backend.put_fee_balances(encode(balances)?).await
    }
}

/// `config` by its commitment, as the store keeps it.
fn config_entry(config: &ChainConfig) -> anyhow::Result<(Bytes, Bytes)> {
    let commitment = Bytes::copy_from_slice(config.commit().as_ref());
    Ok((commitment, encode(config)?))
}

/// A row to store, encoded.
#[derive(Debug)]
struct RowWrite {
    height: u64,
    row: Bytes,
    rewards_at: u64,

    /// The row's chain config, by its commitment.
    config: (Bytes, Bytes),

    /// Reward balances to store under `height`.
    rewards: Option<Bytes>,

    /// The first height whose row is kept.
    keep_from: u64,
}

/// Where a [`StateStore`] keeps its data.
#[async_trait]
trait Backend: Send + Sync + 'static {
    async fn row(&self, height: u64) -> anyhow::Result<Option<Bytes>>;

    async fn newest_row(&self) -> anyhow::Result<Option<(u64, Bytes)>>;

    async fn rewards(&self, at: u64) -> anyhow::Result<Option<Bytes>>;

    async fn chain_config(&self, commitment: &[u8]) -> anyhow::Result<Option<Bytes>>;

    async fn fee_balances(&self) -> anyhow::Result<Option<Bytes>>;

    /// Stores the row of `write`, unless its height has one, its chain config unless stored, and
    /// its reward balances unless stored; then forgets the rows before `keep_from` and the reward
    /// balances before the earliest any kept row refers to. In one commit.
    ///
    /// Followers that overlap may store rows whose reward balances come before those of earlier
    /// rows, so the earliest referred to is that of all kept rows, not of the oldest.
    async fn put_row(&self, write: RowWrite) -> anyhow::Result<()>;

    async fn put_chain_config(&self, commitment: Bytes, config: Bytes) -> anyhow::Result<()>;

    async fn put_fee_balances(&self, balances: Bytes) -> anyhow::Result<()>;
}

#[cfg(test)]
pub(crate) mod tests {
    use espresso_types::{FeeAccount, FeeAmount, v0_3::RewardAmount, v0_4::RewardAccountV2};

    use super::*;

    /// Runs every check on a new empty store from `fresh()`.
    pub(crate) async fn conformance<F: Future<Output = StateStore>>(mut fresh: impl FnMut() -> F) {
        keeps_the_rows_of_the_newest_heights(fresh().await).await;
        keeps_the_reward_balances_kept_rows_refer_to(fresh().await).await;
        keeps_reward_balances_a_later_row_refers_back_to(fresh().await).await;
        keeps_a_row_stored(fresh().await).await;
        finds_chain_configs(fresh().await).await;
        replaces_the_fee_balances(fresh().await).await;
    }

    #[tokio::test]
    async fn conforms() {
        conformance(|| async { StateStore::memory() }).await;
    }

    #[tokio::test]
    async fn refuses_rewards_of_another_height() {
        let store = StateStore::memory();
        let saved = store.save_row(h(2), &row(1, 0), Some(&balances(1))).await;
        assert!(saved.is_err());
    }

    fn h(height: u64) -> BlockNumber {
        BlockNumber::new(height)
    }

    /// A row with reward balances at `rewards_at` and a chain config told apart by `config`.
    fn row(rewards_at: u64, config: u64) -> StateRow {
        StateRow {
            frontier: None,
            chain_config: ChainConfig {
                base_fee: config.into(),
                ..Default::default()
            },
            rewards_at: h(rewards_at),
        }
    }

    /// Reward balances told apart by `n`.
    fn balances(n: u64) -> RewardBalances {
        vec![(RewardAccountV2::default(), RewardAmount::from(n))]
    }

    async fn keeps_the_rows_of_the_newest_heights(store: StateStore) {
        assert_eq!(store.newest_row().await.unwrap(), None);
        for height in 0..KEPT_STATES + 2 {
            store.save_row(h(height), &row(0, 0), None).await.unwrap();
        }
        let newest = KEPT_STATES + 1;
        assert_eq!(
            store.newest_row().await.unwrap(),
            Some((h(newest), row(0, 0)))
        );
        assert_eq!(store.row(h(1)).await.unwrap(), None, "forgotten");
        assert_eq!(store.row(h(2)).await.unwrap(), Some(row(0, 0)), "kept");
    }

    async fn keeps_reward_balances_a_later_row_refers_back_to(store: StateStore) {
        store
            .save_row(h(3), &row(3, 0), Some(&balances(3)))
            .await
            .unwrap();
        store
            .save_row(h(4), &row(4, 0), Some(&balances(4)))
            .await
            .unwrap();
        store
            .save_row(h(3 + KEPT_STATES), &row(3, 0), None)
            .await
            .unwrap();
        assert_eq!(store.row(h(3)).await.unwrap(), None, "forgotten");
        assert_eq!(
            store.reward_balances(h(3)).await.unwrap(),
            Some(balances(3)),
            "the newest row refers to them"
        );
    }

    async fn keeps_the_reward_balances_kept_rows_refer_to(store: StateStore) {
        store
            .save_row(h(1), &row(1, 0), Some(&balances(1)))
            .await
            .unwrap();
        let later = 1 + KEPT_STATES;
        store
            .save_row(h(later - 1), &row(1, 0), None)
            .await
            .unwrap();
        assert_eq!(
            store.reward_balances(h(1)).await.unwrap(),
            Some(balances(1))
        );
        store
            .save_row(h(later), &row(later, 0), Some(&balances(2)))
            .await
            .unwrap();
        assert_eq!(
            store.reward_balances(h(1)).await.unwrap(),
            Some(balances(1)),
            "the row before still refers to them"
        );
        store
            .save_row(h(later + KEPT_STATES - 1), &row(later, 0), None)
            .await
            .unwrap();
        assert_eq!(store.reward_balances(h(1)).await.unwrap(), None);
        assert_eq!(
            store.reward_balances(h(later)).await.unwrap(),
            Some(balances(2))
        );
    }

    async fn keeps_a_row_stored(store: StateStore) {
        store
            .save_row(h(3), &row(3, 0), Some(&balances(1)))
            .await
            .unwrap();
        store
            .save_row(h(3), &row(3, 1), Some(&balances(2)))
            .await
            .unwrap();
        assert_eq!(store.row(h(3)).await.unwrap(), Some(row(3, 0)));
        assert_eq!(
            store.reward_balances(h(3)).await.unwrap(),
            Some(balances(1))
        );
    }

    async fn finds_chain_configs(store: StateStore) {
        let in_row = row(0, 1).chain_config;
        let apart = row(0, 2).chain_config;
        assert_eq!(store.chain_config(in_row.commit()).await.unwrap(), None);
        store.save_row(h(0), &row(0, 1), None).await.unwrap();
        store.save_chain_config(&apart).await.unwrap();
        store.save_chain_config(&apart).await.unwrap();
        assert_eq!(
            store.chain_config(in_row.commit()).await.unwrap(),
            Some(in_row)
        );
        assert_eq!(
            store.chain_config(apart.commit()).await.unwrap(),
            Some(apart)
        );
    }

    async fn replaces_the_fee_balances(store: StateStore) {
        assert_eq!(store.fee_balances().await.unwrap(), None);
        let first = vec![(FeeAccount::default(), FeeAmount::from(1u64))];
        let second = vec![(FeeAccount::default(), FeeAmount::from(2u64))];
        store.save_fee_balances(&first).await.unwrap();
        store.save_fee_balances(&second).await.unwrap();
        assert_eq!(store.fee_balances().await.unwrap(), Some(second));
    }
}
