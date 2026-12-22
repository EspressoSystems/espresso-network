//! What the v1 routes read from L1: the token's supply and the HotShot height the light client
//! contract has finalized.
//!
//! The stake table contract names the token and light client contracts. Each read is kept for as
//! long as main's nodes keep it, and requests wait behind the one reading it, so an API service
//! reads L1 at most once in that time. A failed read fails the requests that waited for it too,
//! and is not kept: the next request reads again. The finalized height only grows,
//! so when it cannot be read the height read before is kept for another while: it answers fewer
//! heights, never wrong ones.

use std::{
    future::{Future, IntoFuture},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use alloy::{
    primitives::{Address, U256},
    providers::{DynProvider, Provider, ProviderBuilder},
};
use anyhow::Context;
use hotshot_contract_adapter::sol_types::{EspToken, LightClientV3, StakeTableV3};
use tokio::{
    sync::{Mutex, OnceCell},
    time::timeout,
};
use url::Url;

/// How long the token's supply on L1 is kept.
const SUPPLY_KEPT: Duration = Duration::from_secs(3600);

/// How long the finalized height is kept.
const FINALIZED_KEPT: Duration = Duration::from_secs(30);

/// How long a read of L1 may take.
const L1_TIMEOUT: Duration = Duration::from_secs(10);

/// The reads of L1 the v1 routes make, through an L1 provider.
pub(crate) struct L1 {
    provider: DynProvider,

    /// The token contract, which the stake table contract names.
    token: OnceCell<Address>,

    /// The light client contract, which the stake table contract names.
    light_client: OnceCell<Address>,

    /// The token's supply.
    supply: Kept<U256>,

    /// The finalized height.
    finalized: Kept<u64>,
}

impl L1 {
    /// Reads through the L1 provider at `l1`.
    pub(crate) fn new(l1: Url) -> Self {
        Self {
            provider: ProviderBuilder::new().connect_http(l1).erased(),
            token: OnceCell::new(),
            light_client: OnceCell::new(),
            supply: Kept::default(),
            finalized: Kept::default(),
        }
    }

    /// The supply of the token that the stake table contract at `stake_table` names.
    pub(crate) async fn total_supply(&self, stake_table: Address) -> anyhow::Result<U256> {
        self.supply
            .get(SUPPLY_KEPT, false, async {
                let token = self.token.get_or_try_init(|| async {
                    let stake_table = StakeTableV3::new(stake_table, &self.provider);
                    read(stake_table.token().call())
                        .await
                        .context("reading the token contract from the stake table contract")
                });
                let token = EspToken::new(*token.await?, &self.provider);
                read(token.totalSupply().call())
                    .await
                    .context("reading the token's total supply")
            })
            .await
    }

    /// The HotShot height that the light client contract the stake table contract at
    /// `stake_table` names has finalized.
    pub(crate) async fn finalized_height(&self, stake_table: Address) -> anyhow::Result<u64> {
        self.finalized
            .get(FINALIZED_KEPT, true, async {
                let light_client = self.light_client.get_or_try_init(|| async {
                    let stake_table = StakeTableV3::new(stake_table, &self.provider);
                    read(stake_table.lightClient().call())
                        .await
                        .context("reading the light client contract from the stake table contract")
                });
                let light_client = LightClientV3::new(*light_client.await?, &self.provider);
                let state = read(light_client.finalizedState().call())
                    .await
                    .context("reading the light client's finalized state")?;
                Ok(state.blockHeight)
            })
            .await
    }
}

/// A value read from L1, with when it was read.
struct Kept<T> {
    value: Mutex<Option<(Instant, T)>>,

    /// How many reads of the value failed, so that the requests that waited for a failed read
    /// fail with it rather than read again.
    failures: AtomicU64,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            value: Mutex::new(None),
            failures: AtomicU64::new(0),
        }
    }
}

impl<T: Copy> Kept<T> {
    /// The value kept if it was read less than `keep` ago, else the value `read` reads, which is
    /// kept if it is read.
    ///
    /// If the read fails and `stale` allows it, the value kept before is kept for another `keep`,
    /// if there is one. Else the requests that waited for the read fail too.
    async fn get(
        &self,
        keep: Duration,
        stale: bool,
        read: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let failures = self.failures.load(Ordering::SeqCst);
        let mut value = self.value.lock().await;
        if let Some((at, kept)) = *value
            && at.elapsed() < keep
        {
            return Ok(kept);
        }
        if self.failures.load(Ordering::SeqCst) != failures {
            anyhow::bail!("reading L1 failed while this request waited for it");
        }
        let read = match (read.await, *value) {
            (Ok(read), _) => read,
            (Err(err), Some((_, kept))) if stale => {
                tracing::warn!("reading L1 failed, keeping the value read before: {err:#}");
                kept
            },
            (Err(err), _) => {
                self.failures.fetch_add(1, Ordering::SeqCst);
                return Err(err);
            },
        };
        *value = Some((Instant::now(), read));
        Ok(read)
    }
}

/// The answer of the contract call `call`, which fails after [`L1_TIMEOUT`].
async fn read<T, E>(call: impl IntoFuture<Output = Result<T, E>>) -> anyhow::Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    Ok(timeout(L1_TIMEOUT, call).await.context("timed out")??)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::time::sleep;

    use super::*;

    /// A failed read keeps the value read before only if stale values are allowed, and then for
    /// another while, so the next request does not read again.
    #[tokio::test]
    async fn keeps_a_stale_value_only_if_allowed() {
        let keep = Duration::from_secs(30);
        let old = Instant::now() - 2 * keep;
        let failed = || async { anyhow::bail!("unavailable") };
        let kept = |value| Kept {
            value: Mutex::new(value),
            failures: AtomicU64::new(0),
        };
        assert!(
            kept(Some((old, 7u64)))
                .get(keep, false, failed())
                .await
                .is_err()
        );
        let stale = kept(Some((old, 7u64)));
        assert_eq!(stale.get(keep, true, failed()).await.unwrap(), 7);
        let read = async { panic!("the value kept is read again") };
        assert_eq!(stale.get(keep, true, read).await.unwrap(), 7);
        assert!(kept(None).get(keep, true, failed()).await.is_err());
    }

    /// The requests that waited for a failed read fail with it, and the next request reads again.
    #[tokio::test]
    async fn fails_the_requests_waiting_for_a_failed_read() {
        let keep = Duration::from_secs(30);
        let kept = Arc::new(Kept::<u64>::default());
        let reading = {
            let kept = kept.clone();
            tokio::spawn(async move {
                let read = async {
                    sleep(Duration::from_millis(100)).await;
                    anyhow::bail!("unavailable")
                };
                kept.get(keep, false, read).await
            })
        };
        while kept.value.try_lock().is_ok() {
            sleep(Duration::from_millis(1)).await;
        }
        let read = async { panic!("a waiting request reads again") };
        assert!(kept.get(keep, false, read).await.is_err());
        assert!(reading.await.unwrap().is_err());
        assert_eq!(kept.get(keep, false, async { Ok(7) }).await.unwrap(), 7);
    }
}
