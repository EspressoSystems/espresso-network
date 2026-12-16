//! [`MembershipStore`] as the persistence the membership coordinator and the stake table fetcher
//! use.

use std::collections::BTreeSet;

use anyhow::{Context, bail};
use async_trait::async_trait;
use espresso_types::{
    AuthenticatedValidatorMap, Header, RegisteredValidatorMap, SeqTypes, StakeTableHash,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_3::{EventKey, IndexedStake, RegisteredValidator, RewardAmount, StakeTableEvent},
};
use hotshot_types::{
    data::{
        DaProposal2, EpochNumber, QuorumProposalWrapper, VidCommitment, VidDisperseShare,
        ViewNumber,
    },
    drb::{DrbInput, DrbResult},
    event::HotShotAction,
    message::Proposal,
    signature_key::BLSPubKey,
    simple_certificate::{LightClientStateUpdateCertificateV2, UpgradeCertificate},
    traits::{signature_key::SchemeId, storage::Storage},
};

use crate::{EpochMembership, MembershipStore, store::Part};

/// How many epochs or events the methods that must return all of them read at a time.
pub(crate) const PAGE: usize = 1000;

#[async_trait]
impl MembershipPersistence for MembershipStore {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        self.get_part(Part::Stake, epoch).await
    }

    async fn load_latest_stake(&self, limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let stakes = self.stakes(None, limit).await?;
        Ok(Some(
            stakes
                .into_iter()
                .map(|(epoch, (validators, reward, hash, scheme))| {
                    (epoch, (validators, reward), hash, scheme)
                })
                .collect(),
        ))
    }

    /// TODO: paging. The stake-table backfill asks for every epoch.
    ///
    /// A consensus store lists only the latest [`crate::RETAINED_EPOCHS`] epochs: a backfill
    /// that expects every epoch would fetch the earlier ones again on every fill.
    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        let mut epochs = BTreeSet::new();
        let mut before = None;
        loop {
            let page = self.stake_epochs(before, PAGE).await?;
            let Some(&last) = page.last() else {
                return Ok(epochs);
            };
            epochs.extend(page);
            before = Some(last);
        }
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        self.get_part(Part::DrbResult, epoch).await
    }

    async fn load_epoch_root(&self, epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
        self.get_part(Part::Root, epoch).await
    }

    async fn store_epoch_root(
        &self,
        epoch: EpochNumber,
        block_header: Header,
    ) -> anyhow::Result<()> {
        let update = EpochMembership {
            root: Some(block_header),
            ..Default::default()
        };
        self.save(epoch, update).await
    }

    /// Stores the stake table of `epoch`; see [`MembershipStore::save`].
    async fn store_stake(
        &self,
        epoch: EpochNumber,
        stake: AuthenticatedValidatorMap,
        block_reward: Option<RewardAmount>,
        stake_table_hash: Option<StakeTableHash>,
        scheme: SchemeId,
    ) -> anyhow::Result<()> {
        let update = EpochMembership {
            stake: Some((stake, block_reward, stake_table_hash, scheme)),
            ..Default::default()
        };
        self.save(epoch, update).await
    }

    async fn store_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        self.save_events(l1_finalized, events).await
    }

    /// The events from `from_l1_block` to `to_l1_block`, and whether the store holds every event
    /// of the range or only up to an earlier block.
    ///
    /// TODO: paging. The stake table fetcher asks for every event since L1 block 0.
    async fn load_events(
        &self,
        from_l1_block: u64,
        to_l1_block: u64,
    ) -> anyhow::Result<(
        Option<EventsPersistenceRead>,
        Vec<(EventKey, StakeTableEvent)>,
    )> {
        let mut read = self.events((from_l1_block, 0), to_l1_block, PAGE).await?;
        let Some(until) = read.until else {
            return Ok((None, Vec::new()));
        };
        let last = until.min(to_l1_block);
        let mut events = Vec::new();
        while read.events.len() == PAGE {
            let (block, index) = read.events[PAGE - 1].0;
            events.append(&mut read.events);
            // The events up to `until` do not change, unless they are cleared.
            read = self.events((block, index + 1), last, PAGE).await?;
            if read.until.is_none_or(|later| later < until) {
                bail!("the stake-table events were cleared while being read");
            }
        }
        events.append(&mut read.events);
        let complete = match last == to_l1_block {
            true => EventsPersistenceRead::Complete,
            false => EventsPersistenceRead::UntilL1Block(last),
        };
        Ok((Some(complete), events))
    }

    async fn delete_stake_tables(&self) -> anyhow::Result<()> {
        self.clear_stake_tables().await
    }

    async fn store_all_validators(
        &self,
        epoch: EpochNumber,
        all_validators: RegisteredValidatorMap,
    ) -> anyhow::Result<()> {
        let update = EpochMembership {
            validators: Some(all_validators),
            ..Default::default()
        };
        self.save(epoch, update).await
    }

    async fn load_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        let Some(map): Option<RegisteredValidatorMap> =
            self.get_part(Part::Validators, epoch).await?
        else {
            bail!("no validators stored for epoch {epoch}");
        };
        let mut validators: Vec<_> = map.into_values().collect();
        validators.sort_by_key(|v| v.account);
        Ok(validators
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect())
    }
}

/// The DRB storage of the membership coordinator. Consensus keeps everything else this trait
/// covers in its own tables, so those methods fail.
#[async_trait]
impl Storage<SeqTypes> for MembershipStore {
    async fn append_vid(
        &self,
        _: &Proposal<SeqTypes, VidDisperseShare<SeqTypes>>,
    ) -> anyhow::Result<()> {
        bail!("consensus keeps VID shares in its own tables")
    }

    async fn append_da2(
        &self,
        _: &Proposal<SeqTypes, DaProposal2<SeqTypes>>,
        _: VidCommitment,
    ) -> anyhow::Result<()> {
        bail!("consensus keeps payloads in its own tables")
    }

    async fn append_proposal_wrapper(
        &self,
        _: &Proposal<SeqTypes, QuorumProposalWrapper<SeqTypes>>,
    ) -> anyhow::Result<()> {
        bail!("consensus keeps proposals in its own tables")
    }

    async fn record_action(&self, _: ViewNumber, _: HotShotAction) -> anyhow::Result<()> {
        bail!("consensus keeps its actions in its own tables")
    }

    async fn update_state_cert(
        &self,
        _: LightClientStateUpdateCertificateV2<SeqTypes>,
    ) -> anyhow::Result<()> {
        bail!("consensus keeps state certificates in its own tables")
    }

    async fn update_decided_upgrade_certificate(
        &self,
        _: Option<UpgradeCertificate<SeqTypes>>,
    ) -> anyhow::Result<()> {
        bail!("consensus keeps the upgrade certificate in its own tables")
    }

    async fn store_drb_result(
        &self,
        epoch: EpochNumber,
        drb_result: DrbResult,
    ) -> anyhow::Result<()> {
        let update = EpochMembership {
            drb_result: Some(drb_result),
            ..Default::default()
        };
        self.save(epoch, update).await
    }

    async fn store_epoch_root(
        &self,
        epoch: EpochNumber,
        block_header: Header,
    ) -> anyhow::Result<()> {
        MembershipPersistence::store_epoch_root(self, epoch, block_header).await
    }

    /// The stored result, as [`MembershipPersistence::load_drb_result`] has it, and not the result
    /// of the stored progress.
    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<DrbResult> {
        MembershipPersistence::load_drb_result(self, epoch)
            .await?
            .with_context(|| format!("no DRB result stored for epoch {epoch}"))
    }

    /// Refuses to replace the progress of the same computation with older progress.
    async fn store_drb_input(&self, drb_input: DrbInput) -> anyhow::Result<()> {
        self.save_drb_input(drb_input).await
    }

    async fn load_drb_input(&self, epoch: u64) -> anyhow::Result<DrbInput> {
        self.drb_input(epoch)
            .await?
            .with_context(|| format!("no DRB progress stored for epoch {epoch}"))
    }
}
