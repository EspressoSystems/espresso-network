//! The v1 node routes.
//!
//! The height, the header windows, the stake tables, the validators and the block reward of an
//! epoch are served. Counts, sizes, sync status, DA stake tables and the oldest block and leaf are
//! not yet. VID shares and participation are not: the deployment's consensus node keeps them, if
//! anything does.

use std::collections::HashMap;

use espresso_api::{
    error::AvailabilityError,
    v1::{HeaderWindowStart, NodeApi, VidShareId, node::StakeTableWithEpochNumber},
};
use espresso_types::{
    AuthenticatedValidatorMap, PubKey, SeqTypes,
    v0_3::{RegisteredValidator, RewardAmount},
};
use hotshot_query_service_types::{
    Header,
    availability::{BlockQueryData, LeafQueryData},
    node::{Limits, SyncStatusQueryData, TimeWindowQueryData},
};
use hotshot_types::{
    PeerConfig,
    data::{EpochNumber, VidShare},
    signature_key::BLSPubKey,
};

use super::{V1, error, not_served};
use crate::{
    node::{VALIDATORS_LIMIT, WINDOW_LIMIT},
    request::{BlockKey, parse},
};

#[tonic::async_trait]
impl NodeApi for V1 {
    /// The number of heights up to and including the newest stored.
    async fn block_height(&self) -> anyhow::Result<u64> {
        let newest = self.0.reader.newest().await.map_err(error)?;
        Ok(newest.map_or(0, |height| height + 1))
    }

    async fn count_transactions(
        &self,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> anyhow::Result<u64> {
        Err(not_served("transaction counts in v1 yet"))
    }

    async fn payload_size(
        &self,
        _: Option<u64>,
        _: Option<u64>,
        _: Option<u64>,
    ) -> anyhow::Result<u64> {
        Err(not_served("payload sizes in v1 yet"))
    }

    async fn get_vid_share(&self, _: VidShareId) -> anyhow::Result<VidShare> {
        Err(not_served("VID shares"))
    }

    async fn sync_status(&self) -> anyhow::Result<SyncStatusQueryData> {
        Err(not_served("the sync status in v1 yet"))
    }

    async fn get_header_window(
        &self,
        start: HeaderWindowStart,
        end: u64,
    ) -> anyhow::Result<TimeWindowQueryData<Header<SeqTypes>>> {
        let service = &self.0;
        let window = match start {
            HeaderWindowStart::Time(start) => service.time_window(start, end).await,
            HeaderWindowStart::Height(height) => service.height_window(height, end).await,
            HeaderWindowStart::Hash(hash) => {
                let key = BlockKey::Header(parse(&hash, "hash").map_err(error)?);
                let height = service.reader.height(&key).await.map_err(error)?;
                service.height_window(height, end).await
            },
        };
        window.map_err(error)
    }

    async fn limits(&self) -> anyhow::Result<Limits> {
        Ok(Limits {
            window_limit: WINDOW_LIMIT,
        })
    }

    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Vec<PeerConfig<SeqTypes>>> {
        let epoch = Some(EpochNumber::new(epoch));
        let table = self.0.stake_table(epoch).await.map_err(error)?;
        Ok(table.stake_table)
    }

    /// The stake table of the epoch of the newest stored block.
    async fn stake_table_current(&self) -> anyhow::Result<StakeTableWithEpochNumber<SeqTypes>> {
        self.0.stake_table(None).await.map_err(error)
    }

    async fn da_stake_table(&self, _: u64) -> anyhow::Result<Vec<PeerConfig<SeqTypes>>> {
        Err(not_served("DA stake tables in v1 yet"))
    }

    async fn da_stake_table_current(&self) -> anyhow::Result<StakeTableWithEpochNumber<SeqTypes>> {
        Err(not_served("DA stake tables in v1 yet"))
    }

    /// The validators of the stake table of `epoch`. An epoch the store does not keep the stake
    /// table of fails, as one main's node has not loaded.
    async fn get_validators(&self, epoch: u64) -> anyhow::Result<AuthenticatedValidatorMap> {
        let membership = self.0.membership(EpochNumber::new(epoch));
        let stake = membership.await.map_err(error)?.stake;
        let (validators, ..) =
            stake.ok_or_else(|| anyhow::anyhow!("no validators of epoch {epoch}"))?;
        Ok(validators)
    }

    /// A page of the validators registered in `epoch`, by account. An epoch the store does not
    /// keep the validators of has none, as in main's API.
    async fn get_all_validators(
        &self,
        epoch: u64,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        if limit > VALIDATORS_LIMIT {
            return Err(AvailabilityError::BadRequest(format!(
                "Limit cannot be greater than {VALIDATORS_LIMIT}"
            ))
            .into());
        }
        let page = self
            .0
            .validators_page(EpochNumber::new(epoch), offset, limit);
        Ok(page.await.map_err(error)?.unwrap_or_default())
    }

    async fn current_proposal_participation(&self) -> anyhow::Result<HashMap<PubKey, f64>> {
        Err(not_served("participation"))
    }

    async fn proposal_participation(&self, _: u64) -> anyhow::Result<HashMap<PubKey, f64>> {
        Err(not_served("participation"))
    }

    async fn current_vote_participation(&self) -> anyhow::Result<HashMap<PubKey, f64>> {
        Err(not_served("participation"))
    }

    async fn vote_participation(&self, _: u64) -> anyhow::Result<HashMap<PubKey, f64>> {
        Err(not_served("participation"))
    }

    /// The block reward of an epoch the store keeps the stake table of. The fixed reward from
    /// before rewards depended on the epoch is not served yet: it needs the token's initial supply.
    async fn get_block_reward(&self, epoch: Option<u64>) -> anyhow::Result<Option<RewardAmount>> {
        let Some(epoch) = epoch else {
            return Err(not_served("the block reward without an epoch yet"));
        };
        let membership = self.0.membership(EpochNumber::new(epoch));
        let stake = membership.await.map_err(error)?.stake;
        Ok(stake.and_then(|(_, reward, ..)| reward))
    }

    async fn get_oldest_block(&self) -> anyhow::Result<Option<BlockQueryData<SeqTypes>>> {
        Err(not_served("the oldest block in v1 yet"))
    }

    async fn get_oldest_leaf(&self) -> anyhow::Result<Option<LeafQueryData<SeqTypes>>> {
        Err(not_served("the oldest leaf in v1 yet"))
    }
}
