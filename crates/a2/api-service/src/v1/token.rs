//! The v1 token routes.
//!
//! The figures are main's, from the newest block's header: its time, which decides how much of
//! the token the unlock schedule has released, and the rewards distributed up to it. All but the
//! rewards distributed also need the token's initial supply, which is known for mainnet and decaf
//! only, or the token's supply on L1, which needs an L1 provider.

use alloy::primitives::{Address, U256, utils::format_ether};
use anyhow::Context;
use espresso_api::{error::AvailabilityError, v1::TokenApi};
use espresso_types::{known_initial_supply, unlock_schedule::SupplyCalculator};

use super::{V1, not_served};

#[tonic::async_trait]
impl TokenApi for V1 {
    /// The token's supply on L1.
    async fn total_minted_supply(&self) -> anyhow::Result<String> {
        let (_, config) = self.newest_header().await?.ok_or_else(no_block)?;
        let contract = config
            .stake_table_contract
            .context("no stake table contract in the chain config")?;
        Ok(format_ether(self.l1_supply(contract).await?))
    }

    /// The supply that can move on Espresso and L1: the initial supply and the rewards
    /// distributed, less what the unlock schedule still locks.
    async fn circulating_supply(&self) -> anyhow::Result<String> {
        Ok(format_ether(self.supply(false).await?.circulating_supply()))
    }

    /// The supply that can move on L1: the token's supply there, less what the unlock schedule
    /// still locks.
    async fn circulating_supply_ethereum(&self) -> anyhow::Result<String> {
        let supply = self.supply(true).await?;
        Ok(format_ether(supply.circulating_supply_ethereum()))
    }

    /// The initial supply and the rewards distributed.
    async fn total_issued_supply(&self) -> anyhow::Result<String> {
        Ok(format_ether(
            self.supply(false).await?.total_issued_supply(),
        ))
    }

    /// The rewards distributed up to the newest block, which need neither the initial supply nor
    /// L1.
    async fn total_reward_distributed(&self) -> anyhow::Result<String> {
        let (header, _) = self.newest_header().await?.ok_or_else(no_block)?;
        let distributed = header.total_reward_distributed().unwrap_or_default();
        Ok(format_ether(distributed.0))
    }
}

impl V1 {
    /// The supply figures as of the newest block, with the token's supply on L1 if `on_l1`, else
    /// with zero for it.
    async fn supply(&self, on_l1: bool) -> anyhow::Result<SupplyCalculator> {
        let (header, config) = self.newest_header().await?.ok_or_else(no_block)?;
        let contract = config
            .stake_table_contract
            .context("no stake table contract in the chain config")?;
        let initial = known_initial_supply(config.chain_id, contract)
            .ok_or_else(|| not_served("the token supply outside mainnet and decaf"))?;
        let supply_on_l1 = match on_l1 {
            true => self.l1_supply(contract).await?,
            false => U256::ZERO,
        };
        Ok(SupplyCalculator::new(
            config.chain_id,
            header.timestamp_internal(),
            initial,
            supply_on_l1,
            header.total_reward_distributed(),
        ))
    }

    /// The supply on L1 of the token that the stake table contract at `stake_table` names.
    async fn l1_supply(&self, stake_table: Address) -> anyhow::Result<U256> {
        let l1 = self.0.l1.as_ref();
        let l1 = l1.ok_or_else(|| not_served("the token supply on L1 without an L1 provider"))?;
        l1.total_supply(stake_table).await
    }
}

/// The error of a store that keeps no block yet.
fn no_block() -> anyhow::Error {
    AvailabilityError::NotFound("no block is stored yet".into()).into()
}
