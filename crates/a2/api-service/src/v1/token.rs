//! The v1 token routes.
//!
//! The figures are main's, from the newest block's header: its time, which decides how much of
//! the token the unlock schedule has released, and the rewards distributed up to it. All but the
//! rewards distributed also need the token's initial supply, which is known for mainnet and decaf
//! only, or the token's supply on L1, which needs an L1 provider.

use std::time::{Duration, Instant};

use alloy::{
    primitives::{Address, U256, utils::format_ether},
    providers::{DynProvider, Provider, ProviderBuilder},
};
use anyhow::Context;
use espresso_api::{error::AvailabilityError, v1::TokenApi};
use espresso_types::{known_initial_supply, unlock_schedule::SupplyCalculator};
use hotshot_contract_adapter::sol_types::{EspToken, StakeTableV3};
use tokio::{
    sync::{Mutex, OnceCell},
    time::timeout,
};
use url::Url;

use super::{V1, not_served};

/// How long the token's supply on L1 is kept, as main's nodes keep it.
const SUPPLY_KEPT: Duration = Duration::from_secs(3600);

/// How long a read of L1 may take. Requests for the supply wait behind the one reading it.
const L1_TIMEOUT: Duration = Duration::from_secs(10);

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

/// The token's supply on L1, read through an L1 provider and kept for an hour.
pub(crate) struct L1Supply {
    provider: DynProvider,

    /// The token contract, which the stake table contract names.
    token: OnceCell<Address>,

    /// The supply, with when it was read.
    supply: Mutex<Option<(Instant, U256)>>,
}

impl L1Supply {
    /// The supply read through the L1 provider at `l1`.
    pub(crate) fn new(l1: Url) -> Self {
        Self {
            provider: ProviderBuilder::new().connect_http(l1).erased(),
            token: OnceCell::new(),
            supply: Mutex::new(None),
        }
    }

    /// The supply of the token that the stake table contract at `stake_table` names.
    async fn total_supply(&self, stake_table: Address) -> anyhow::Result<U256> {
        let mut kept = self.supply.lock().await;
        if let Some((read, supply)) = *kept
            && read.elapsed() < SUPPLY_KEPT
        {
            return Ok(supply);
        }
        let token = self.token.get_or_try_init(|| async {
            let stake_table = StakeTableV3::new(stake_table, &self.provider);
            let token = timeout(L1_TIMEOUT, stake_table.token().call()).await;
            token
                .context("timed out")
                .and_then(|token| Ok(token?))
                .context("reading the token contract from the stake table contract")
        });
        let token = EspToken::new(*token.await?, &self.provider);
        let supply = timeout(L1_TIMEOUT, token.totalSupply().call()).await;
        let supply = supply
            .context("timed out")
            .and_then(|supply| Ok(supply?))
            .context("reading the token's total supply")?;
        *kept = Some((Instant::now(), supply));
        Ok(supply)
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
        let l1 = self.0.l1_supply.as_ref();
        let l1 = l1.ok_or_else(|| not_served("the token supply on L1 without an L1 provider"))?;
        l1.total_supply(stake_table).await
    }
}

/// The error of a store that keeps no block yet.
fn no_block() -> anyhow::Error {
    AvailabilityError::NotFound("no block is stored yet".into()).into()
}
