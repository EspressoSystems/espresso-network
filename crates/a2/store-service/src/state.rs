//! The state after each height the API services follow, which they answer catchup from.
//!
//! See [`store_api::state`] for what it holds. One API service at a time writes it, so the store
//! needs no merging of writes, only that each write commits whole.

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use committable::{Commitment, Committable};
use espresso_types::ChainConfig;
use hotshot_types::data::BlockNumber;
use store_api::{
    FeeBalances, RewardBalances, RewardWrite, StateRow, StoredRewards,
    encoding::{decode, encode},
};

mod mem;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

/// The state after the heights the API services follow, in memory, in Postgres or in SQLite.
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

    /// The reward balances after `height`: the latest copy of every balance at or before it,
    /// with the changes since applied in height order.
    pub async fn reward_balances(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<StoredRewards>> {
        let Some((all, changes)) = self.backend.rewards(*height).await? else {
            return Ok(None);
        };
        let all: RewardBalances = decode(&all)?;
        let mut balances: HashMap<_, _> = all.into_iter().collect();
        let mut applied = 0;
        for changes in changes {
            let changes: RewardBalances = decode(&changes)?;
            applied += changes.len() as u64;
            balances.extend(changes);
        }
        let mut balances: RewardBalances = balances.into_iter().collect();
        balances.sort_unstable_by_key(|(account, _)| *account);
        Ok(Some(StoredRewards {
            balances,
            changes: applied,
        }))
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

    /// Stores `row`, the state after `height`, its chain config and `rewards`; see
    /// [`store_api::Store::save_state_row`].
    pub async fn save_row(
        &self,
        height: BlockNumber,
        row: &StateRow,
        rewards: Option<&RewardWrite>,
    ) -> anyhow::Result<()> {
        let rewards = match rewards {
            None => None,
            Some(RewardWrite::Changes(changes)) => Some(RewardRow::Changes(encode(changes)?)),
            Some(RewardWrite::All(balances)) => Some(RewardRow::All(encode(balances)?)),
        };
        let write = RowWrite {
            height: *height,
            row: encode(row)?,
            config: config_entry(&row.chain_config)?,
            rewards,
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

    /// Forgets the state after the heights before `height`, keeping what the reward balances
    /// after `height` and later are rebuilt from.
    pub async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        self.backend.prune_below(*height).await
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

    /// The row's chain config, by its commitment.
    config: (Bytes, Bytes),

    rewards: Option<RewardRow>,
}

/// The encoded reward balances of a [`RowWrite`].
#[derive(Debug)]
enum RewardRow {
    /// The balances the height changed.
    Changes(Bytes),

    /// Every balance after the height.
    All(Bytes),
}

/// Where a [`StateStore`] keeps its data.
#[async_trait]
trait Backend: Send + Sync + 'static {
    async fn row(&self, height: u64) -> anyhow::Result<Option<Bytes>>;

    async fn newest_row(&self) -> anyhow::Result<Option<(u64, Bytes)>>;

    /// The latest copy of every reward balance at or before `height`, and the reward changes
    /// after it up to `height`, in height order. As of one moment.
    async fn rewards(&self, height: u64) -> anyhow::Result<Option<(Bytes, Vec<Bytes>)>>;

    async fn chain_config(&self, commitment: &[u8]) -> anyhow::Result<Option<Bytes>>;

    async fn fee_balances(&self) -> anyhow::Result<Option<Bytes>>;

    /// Stores the row of `write`, its chain config and its reward balances, each unless stored.
    /// In one commit.
    async fn put_row(&self, write: RowWrite) -> anyhow::Result<()>;

    async fn put_chain_config(&self, commitment: Bytes, config: Bytes) -> anyhow::Result<()>;

    async fn put_fee_balances(&self, balances: Bytes) -> anyhow::Result<()>;

    /// Deletes the rows before `height`; and, if there is a copy of every reward balance at or
    /// before `height`, the earlier copies and the reward changes up to the latest such copy. In
    /// one commit.
    async fn prune_below(&self, height: u64) -> anyhow::Result<()>;
}

#[cfg(test)]
pub(crate) mod tests {
    use alloy::primitives::Address;
    use espresso_types::{FeeAccount, FeeAmount, v0_3::RewardAmount, v0_4::RewardAccountV2};

    use super::*;

    /// Runs every check on a new empty store from `fresh()`.
    pub(crate) async fn conformance<F: Future<Output = StateStore>>(mut fresh: impl FnMut() -> F) {
        keeps_every_row(fresh().await).await;
        rebuilds_reward_balances_from_the_latest_copy(fresh().await).await;
        prunes_what_later_heights_do_not_need(fresh().await).await;
        prunes_only_rows_without_an_earlier_copy(fresh().await).await;
        prunes_up_to_a_copy_at_the_height(fresh().await).await;
        keeps_what_is_stored(fresh().await).await;
        finds_chain_configs(fresh().await).await;
        replaces_the_fee_balances(fresh().await).await;
    }

    #[tokio::test]
    async fn conforms() {
        conformance(|| async { StateStore::memory() }).await;
    }

    fn h(height: u64) -> BlockNumber {
        BlockNumber::new(height)
    }

    /// A row with a chain config told apart by `config`.
    fn row(config: u64) -> StateRow {
        StateRow {
            frontier: None,
            chain_config: ChainConfig {
                base_fee: config.into(),
                ..Default::default()
            },
        }
    }

    /// Reward balances of the accounts told apart by the first of each pair, in account order.
    fn balances(balances: &[(u8, u64)]) -> RewardBalances {
        balances
            .iter()
            .map(|&(account, amount)| {
                let account = RewardAccountV2(Address::with_last_byte(account));
                (account, RewardAmount::from(amount))
            })
            .collect()
    }

    fn all(of: &[(u8, u64)]) -> Option<RewardWrite> {
        Some(RewardWrite::All(balances(of)))
    }

    fn changes(of: &[(u8, u64)]) -> Option<RewardWrite> {
        Some(RewardWrite::Changes(balances(of)))
    }

    /// Stores a row at each of `rows`, with its reward balances.
    async fn save(store: &StateStore, rows: Vec<(u64, Option<RewardWrite>)>) {
        for (height, rewards) in rows {
            store
                .save_row(h(height), &row(0), rewards.as_ref())
                .await
                .unwrap();
        }
    }

    async fn rewards_after(store: &StateStore, height: u64) -> Option<(RewardBalances, u64)> {
        let rewards = store.reward_balances(h(height)).await.unwrap()?;
        Some((rewards.balances, rewards.changes))
    }

    async fn keeps_every_row(store: StateStore) {
        assert_eq!(store.newest_row().await.unwrap(), None);
        save(&store, (0..5).map(|height| (height, None)).collect()).await;
        assert_eq!(store.newest_row().await.unwrap(), Some((h(4), row(0))));
        for height in 0..5 {
            assert_eq!(store.row(h(height)).await.unwrap(), Some(row(0)));
        }
    }

    async fn rebuilds_reward_balances_from_the_latest_copy(store: StateStore) {
        save(
            &store,
            vec![
                (1, all(&[(1, 1), (2, 1)])),
                (2, changes(&[(1, 2)])),
                (3, None),
                (4, changes(&[(3, 4), (2, 4)])),
                (5, all(&[(1, 5)])),
                (6, changes(&[(2, 6)])),
            ],
        )
        .await;
        assert_eq!(rewards_after(&store, 0).await, None, "no copy before");
        let after = |b: &[(u8, u64)], n| Some((balances(b), n));
        assert_eq!(rewards_after(&store, 1).await, after(&[(1, 1), (2, 1)], 0));
        assert_eq!(rewards_after(&store, 3).await, after(&[(1, 2), (2, 1)], 1));
        assert_eq!(
            rewards_after(&store, 4).await,
            after(&[(1, 2), (2, 4), (3, 4)], 3)
        );
        assert_eq!(rewards_after(&store, 5).await, after(&[(1, 5)], 0));
        assert_eq!(rewards_after(&store, 9).await, after(&[(1, 5), (2, 6)], 1));
    }

    async fn prunes_what_later_heights_do_not_need(store: StateStore) {
        save(
            &store,
            vec![
                (1, all(&[(1, 1)])),
                (2, changes(&[(1, 2)])),
                (3, all(&[(1, 3)])),
                (4, changes(&[(1, 4)])),
                (5, changes(&[(1, 5)])),
            ],
        )
        .await;
        store.prune_below(h(4)).await.unwrap();
        assert_eq!(store.row(h(3)).await.unwrap(), None);
        assert_eq!(store.row(h(4)).await.unwrap(), Some(row(0)));
        assert_eq!(rewards_after(&store, 2).await, None, "its copy is gone");
        assert_eq!(
            rewards_after(&store, 4).await,
            Some((balances(&[(1, 4)]), 1))
        );
        assert_eq!(
            rewards_after(&store, 5).await,
            Some((balances(&[(1, 5)]), 2))
        );
    }

    async fn prunes_up_to_a_copy_at_the_height(store: StateStore) {
        save(
            &store,
            vec![(1, None), (2, all(&[(1, 2)])), (3, changes(&[(1, 3)]))],
        )
        .await;
        store.prune_below(h(2)).await.unwrap();
        assert_eq!(store.row(h(1)).await.unwrap(), None);
        assert_eq!(
            rewards_after(&store, 3).await,
            Some((balances(&[(1, 3)]), 1))
        );
    }

    async fn prunes_only_rows_without_an_earlier_copy(store: StateStore) {
        save(
            &store,
            vec![
                (1, None),
                (2, changes(&[(1, 2)])),
                (3, all(&[(1, 3)])),
                (4, changes(&[(1, 4)])),
            ],
        )
        .await;
        store.prune_below(h(2)).await.unwrap();
        assert_eq!(store.row(h(1)).await.unwrap(), None);
        assert_eq!(store.row(h(2)).await.unwrap(), Some(row(0)));
        assert_eq!(
            rewards_after(&store, 4).await,
            Some((balances(&[(1, 4)]), 1))
        );
        store.prune_below(h(3)).await.unwrap();
        assert_eq!(
            rewards_after(&store, 4).await,
            Some((balances(&[(1, 4)]), 1))
        );
    }

    async fn keeps_what_is_stored(store: StateStore) {
        save(&store, vec![(3, all(&[(1, 1)])), (4, changes(&[(1, 2)]))]).await;
        store
            .save_row(h(3), &row(1), all(&[(1, 9)]).as_ref())
            .await
            .unwrap();
        store
            .save_row(h(4), &row(1), changes(&[(1, 9)]).as_ref())
            .await
            .unwrap();
        assert_eq!(store.row(h(3)).await.unwrap(), Some(row(0)));
        assert_eq!(
            rewards_after(&store, 4).await,
            Some((balances(&[(1, 2)]), 1))
        );
    }

    async fn finds_chain_configs(store: StateStore) {
        let in_row = row(1).chain_config;
        let apart = row(2).chain_config;
        assert_eq!(store.chain_config(in_row.commit()).await.unwrap(), None);
        store.save_row(h(0), &row(1), None).await.unwrap();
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
