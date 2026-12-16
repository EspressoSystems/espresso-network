//! Stake tables the store lacks, built from the L1 stake-table events it holds.
//!
//! Consensus sends the store the stake table and membership of each epoch from the first epoch it
//! sends a block of, and every L1 stake-table event. Earlier epochs have none, as in a deployment
//! that caught up from peers. The builder replays the events, as consensus does, up to the
//! `l1_finalized` block of the root two epochs before each epoch. It checks the result against
//! the `next_stake_table_hash` of the root one epoch before, where that root has one, and stores
//! the epoch's stake table and membership. The block reward comes from the token's initial
//! supply where it is known for the network, and is left out elsewhere. The first two epochs run
//! on the genesis stake table, which is not built.
//!
//! A store that prunes heights keeps a checkpoint in place of the events before its oldest
//! heights: the state of the first epoch whose root two epochs before is not pruned. The builder
//! starts from it, moves it along as heights are pruned, and forgets the epochs whose heights are
//! all pruned. A store that prunes nothing keeps every event. The epochs between the first with
//! a kept height and the checkpoint's cannot be built, as their roots are pruned; their stake
//! tables come from consensus or not at all.
//!
//! The API services of a deployment share the work through one lease.

use std::{collections::BTreeSet, convert::Infallible, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use committable::Committable;
use espresso_types::{
    AuthenticatedValidatorMap, Header, StakeTableState, ValidatorSet, dynamic_block_reward,
    fixed_block_reward, known_initial_supply, peer_config,
    v0_3::{RewardAmount, consensus_scheme},
};
use hotshot_types::{
    data::{BlockNumber, EpochNumber},
    utils::{epoch_from_block_number, root_block_in_epoch},
};
use store_api::{Checkpoint, EpochMembership, Store};
use tokio::time::sleep;
use versions::{DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION};

/// The lease the API services of a deployment build stake tables under.
const LEASE: &str = "repair/stake-tables";

/// How long the lease lasts; the builder renews it with each epoch.
const LEASE_TTL: Duration = Duration::from_secs(60);

/// The time between two passes.
const PASS_INTERVAL: Duration = match cfg!(test) {
    true => Duration::from_millis(50),
    false => Duration::from_secs(30),
};

/// How many events or stake tables one read of the store takes at most.
const PAGE: usize = 1000;

/// Builds the stake tables the store lacks, and keeps its checkpoint.
pub struct StakeTableBuilder {
    store: Arc<dyn Store>,
    epoch_height: u64,

    /// The epoch of the genesis stake table's first block.
    first_epoch: u64,

    /// Who this builder is among the API services of the deployment.
    holder: String,

    /// The epoch up to which the store is known to hold every stake table the builder could build.
    complete_through: Option<u64>,
}

/// The stake-table state of an epoch, and the L1 block up to which it applies the events.
struct Replay {
    epoch: u64,
    l1_block: u64,
    state: StakeTableState,

    /// The epoch of the store's checkpoint the events after `l1_block` are read against.
    checkpoint: Option<EpochNumber>,
}

impl StakeTableBuilder {
    pub fn new(store: Arc<dyn Store>, epoch_height: u64, first_epoch: u64, holder: String) -> Self {
        Self {
            store,
            epoch_height,
            first_epoch,
            holder,
            complete_through: None,
        }
    }

    /// Makes a pass every [`PASS_INTERVAL`], for good.
    pub async fn run(mut self) -> Infallible {
        loop {
            if let Err(err) = self.pass().await {
                tracing::warn!("building stake tables failed: {err:#}");
            }
            sleep(PASS_INTERVAL).await;
        }
    }

    /// Builds the stake tables the store lacks of the epochs from the first after its pruned
    /// heights, up to the last whose next root it holds, and moves the checkpoint and forgets
    /// epochs as its pruned heights require.
    ///
    /// It stops at the first epoch whose roots or events the store does not hold yet; a later
    /// pass goes on from there.
    pub(crate) async fn pass(&mut self) -> anyhow::Result<()> {
        if !self.store.lease(LEASE, &self.holder, LEASE_TTL).await? {
            tracing::debug!("another API service builds the stake tables");
            return Ok(());
        }
        ensure!(
            root_block_in_epoch(1, self.epoch_height) > 0,
            "epochs of {} blocks have no root",
            self.epoch_height
        );
        let bounds = self.store.bounds().await?;
        let Some(newest) = bounds.newest.map(|height| *height) else {
            return Ok(());
        };
        let floor = *bounds.floor;
        let start = self.start(floor);
        let mut last = start;
        while root_block_in_epoch(last, self.epoch_height) <= newest {
            last += 1;
        }
        let from = self
            .complete_through
            .map_or(start, |epoch| start.max(epoch + 1));
        let missing = self.missing(from, last).await?;
        let checkpoint = self.store.checkpoint().await?;
        let moves = floor > 0 && checkpoint.as_ref().is_none_or(|cp| *cp.epoch < start);
        if !missing.is_empty() || moves {
            let Some(replay) = self.replay(start, checkpoint, floor > 0).await? else {
                return Ok(());
            };
            if !self.build(replay, &missing).await? {
                return Ok(());
            }
        }
        if floor > 0 {
            let oldest = epoch_from_block_number(floor, self.epoch_height);
            self.store
                .forget_epochs_before(EpochNumber::new(oldest))
                .await?;
        }
        self.complete_through = Some(last);
        Ok(())
    }

    /// The first epoch whose stake table the builder can build: the first after the genesis
    /// stake table whose root two epochs before is at `floor` or later.
    fn start(&self, floor: u64) -> u64 {
        let mut epoch = self.first_epoch + 2;
        if floor > 0 {
            epoch = epoch.max(epoch_from_block_number(floor, self.epoch_height));
            while root_block_in_epoch(epoch - 2, self.epoch_height) < floor {
                epoch += 1;
            }
        }
        epoch
    }

    /// The epochs from `from` through `last` that the store holds no stake table of.
    async fn missing(&self, from: u64, last: u64) -> anyhow::Result<BTreeSet<u64>> {
        let mut missing: BTreeSet<u64> = (from..=last).collect();
        let mut before = Some(EpochNumber::new(last + 1));
        loop {
            let page = self.store.stakes(before, PAGE).await?;
            let Some((oldest, _)) = page.last() else {
                return Ok(missing);
            };
            for (epoch, _) in &page {
                missing.remove(&**epoch);
            }
            if **oldest <= from {
                return Ok(missing);
            }
            before = Some(*oldest);
        }
    }

    /// The state of epoch `start`, from the store's checkpoint, or from the first event if it
    /// has none; saved as the new checkpoint if `keep` and the store's is earlier. None if the
    /// store does not hold the roots or events yet.
    async fn replay(
        &self,
        start: u64,
        checkpoint: Option<Checkpoint>,
        keep: bool,
    ) -> anyhow::Result<Option<Replay>> {
        let expected = checkpoint.as_ref().map(|cp| cp.epoch);
        let (mut state, from) = match checkpoint {
            Some(cp) if *cp.epoch >= start => {
                if *cp.epoch > start {
                    tracing::warn!(
                        start,
                        checkpoint = *cp.epoch,
                        "the epochs before the checkpoint cannot be built"
                    );
                }
                return Ok(Some(Replay {
                    epoch: *cp.epoch,
                    l1_block: cp.l1_block,
                    state: cp.state,
                    checkpoint: expected,
                }));
            },
            Some(cp) => (cp.state, Some(cp.l1_block)),
            None => (StakeTableState::default(), None),
        };
        let Some(root) = self
            .header(root_block_in_epoch(start - 2, self.epoch_height))
            .await?
        else {
            return Ok(None);
        };
        let to = l1_finalized(&root)?;
        if !self.apply(&mut state, from, to).await? {
            return Ok(None);
        }
        let mut replay = Replay {
            epoch: start,
            l1_block: to,
            state,
            checkpoint: expected,
        };
        if keep {
            let next_root = root_block_in_epoch(start - 1, self.epoch_height);
            let Some(next_root) = self.header(next_root).await? else {
                return Ok(None);
            };
            check(start, &replay.state, &next_root)?;
            let checkpoint = Checkpoint::new(EpochNumber::new(start), to, replay.state.clone());
            // The save fails if another builder moved the checkpoint, and with it deleted
            // events, since this one read it.
            self.store.save_checkpoint(expected, &checkpoint).await?;
            replay.checkpoint = Some(checkpoint.epoch);
            tracing::info!(
                epoch = start,
                l1_block = to,
                "moved the stake-table checkpoint"
            );
        } else {
            self.ensure_unmoved(expected).await?;
        }
        Ok(Some(replay))
    }

    /// Replays epoch by epoch from `replay` and builds the stake tables of the `missing` epochs.
    /// False if it stopped at an epoch whose roots or events the store does not hold yet.
    async fn build(&self, mut replay: Replay, missing: &BTreeSet<u64>) -> anyhow::Result<bool> {
        let Some(&last) = missing.last() else {
            return Ok(true);
        };
        while replay.epoch <= last {
            if !self.store.lease(LEASE, &self.holder, LEASE_TTL).await? {
                return Ok(false);
            }
            let epoch = replay.epoch;
            let root = root_block_in_epoch(epoch - 2, self.epoch_height);
            let next_root = root_block_in_epoch(epoch - 1, self.epoch_height);
            let (Some(root), Some(next_root)) =
                (self.header(root).await?, self.header(next_root).await?)
            else {
                return Ok(false);
            };
            if missing.contains(&epoch) {
                self.build_epoch(epoch, &replay.state, &root, &next_root)
                    .await?;
            }
            let to = l1_finalized(&next_root)?;
            if !self
                .apply(&mut replay.state, Some(replay.l1_block), to)
                .await?
            {
                return Ok(false);
            }
            self.ensure_unmoved(replay.checkpoint).await?;
            replay.l1_block = to;
            replay.epoch += 1;
        }
        Ok(true)
    }

    /// Stores the stake table and membership of `epoch` that `state` defines, with `root` the
    /// root two epochs before and `next_root` the one after it, once `state` checks against it.
    async fn build_epoch(
        &self,
        epoch: u64,
        state: &StakeTableState,
        root: &Header,
        next_root: &Header,
    ) -> anyhow::Result<()> {
        let epoch_number = EpochNumber::new(epoch);
        // Consensus may have sent the epoch since the pass began.
        let sent = self.store.membership(epoch_number).await?.stake.is_some()
            || self.store.stake_table(epoch_number).await?.is_some();
        if sent {
            return Ok(());
        }
        let hash = check(epoch, state, next_root)?;
        let set = ValidatorSet::from_state(state, root.version())?;
        let validators = set.active_validators();
        let reward = self.block_reward(epoch, root, validators).await?;
        let scheme = consensus_scheme(set.protocol_version());
        let table: Vec<_> = validators
            .values()
            .map(|v| peer_config(v, scheme))
            .collect::<Option<_>>()
            .with_context(|| format!("a validator of epoch {epoch} has no {scheme:?} key"))?;
        self.store.save_stake_table(epoch_number, &table).await?;
        let mut membership = EpochMembership::default();
        membership.stake = Some((validators.clone(), reward, Some(hash), scheme));
        membership.validators = Some(set.all_validators().clone());
        self.store.save_membership(epoch_number, membership).await?;
        tracing::info!(epoch, "built a stake table from the stake-table events");
        Ok(())
    }

    /// The block reward of `epoch`, whose stake table the epoch root `root` defines with the
    /// active `validators`; none if the network's initial supply is not known, or the root before
    /// `root`, which the reward needs, is pruned.
    async fn block_reward(
        &self,
        epoch: u64,
        root: &Header,
        validators: &AuthenticatedValidatorMap,
    ) -> anyhow::Result<Option<RewardAmount>> {
        let version = root.version();
        if version < EPOCH_VERSION {
            return Ok(None);
        }
        let commitment = root.chain_config().commit();
        let config = match root.chain_config().resolve() {
            Some(config) => Some(config),
            None => self.store.chain_config(commitment).await?,
        };
        let config = config.context("the chain config of the epoch root is not stored")?;
        let Some(supply) = config
            .stake_table_contract
            .and_then(|contract| known_initial_supply(config.chain_id, contract))
        else {
            return Ok(None);
        };
        if version < DRB_AND_HEADER_UPGRADE_VERSION {
            return Ok(Some(fixed_block_reward(supply)?));
        }
        // The first two epochs from the first assume a block time and need no root before.
        let root_epoch = epoch_from_block_number(root.height(), self.epoch_height);
        let preceding = if root_epoch > self.first_epoch + 2 {
            let height = root.height().saturating_sub(self.epoch_height);
            let Some(preceding) = self.header(height).await? else {
                tracing::debug!(epoch, "no block reward without the root before {height}");
                return Ok(None);
            };
            Some(preceding.timestamp_millis_internal())
        } else {
            None
        };
        let reward = dynamic_block_reward(
            EpochNumber::new(epoch),
            root,
            validators,
            supply,
            preceding,
            EpochNumber::new(self.first_epoch),
            self.epoch_height,
        )?;
        Ok(Some(reward))
    }

    /// Applies to `state` the events after L1 block `from`, or all if none, up to `to`. False if
    /// the store does not hold every event up to `to` yet.
    async fn apply(
        &self,
        state: &mut StakeTableState,
        from: Option<u64>,
        to: u64,
    ) -> anyhow::Result<bool> {
        let mut next = from.map_or((0, 0), |block| (block + 1, 0));
        loop {
            let page = self.store.events(next, to, PAGE).await?;
            if page.until.is_none_or(|until| until < to) {
                return Ok(false);
            }
            let Some(&((block, index), _)) = page.events.last() else {
                return Ok(true);
            };
            next = (block, index + 1);
            for (key, event) in page.events {
                // Consensus skips an event the contract allowed but the state refuses, as here.
                let applied = state.apply_event(event);
                if let Err(err) = applied.with_context(|| format!("stake-table event {key:?}"))? {
                    tracing::debug!(?key, "skipping a refused stake-table event: {err:#}");
                }
            }
        }
    }

    /// Ensures the store's checkpoint is still that of epoch `expected`.
    ///
    /// Another builder that moved it deleted the events up to its block, so a read of events
    /// from before that block, though complete when it began, missed some.
    async fn ensure_unmoved(&self, expected: Option<EpochNumber>) -> anyhow::Result<()> {
        let stored = self.store.checkpoint().await?.map(|cp| cp.epoch);
        ensure!(
            stored == expected,
            "the stake-table checkpoint moved from {expected:?} to {stored:?} during the replay"
        );
        Ok(())
    }

    async fn header(&self, height: u64) -> anyhow::Result<Option<Header>> {
        let item = self.store.item(BlockNumber::new(height)).await?;
        Ok(item.map(|item| item.proposal.block_header().clone()))
    }
}

/// The hash of `state`, the state of `epoch`, after checking it against the
/// `next_stake_table_hash` of `next_root`, the root one epoch before. A root of a version without
/// that hash leaves the state unchecked, as consensus does.
fn check(
    epoch: u64,
    state: &StakeTableState,
    next_root: &Header,
) -> anyhow::Result<espresso_types::StakeTableHash> {
    let hash = state.commit();
    if let Some(decided) = next_root.next_stake_table_hash() {
        ensure!(
            decided == hash,
            "the stake table of epoch {epoch} is {hash}, but the root at height {} decided \
             {decided}",
            next_root.height()
        );
    }
    Ok(hash)
}

fn l1_finalized(root: &Header) -> anyhow::Result<u64> {
    let finalized = root.l1_finalized().with_context(|| {
        format!(
            "the epoch root at {} has no L1 finalized block",
            root.height()
        )
    })?;
    Ok(finalized.number())
}

#[cfg(test)]
mod tests;
