//! Sequencer node persistence.
//!
//! This module implements the persistence required for a sequencer node to rejoin the network and
//! resume participating in consensus, in the event that its process crashes or is killed and loses
//! all in-memory state.
//!
//! This is distinct from the query service persistent storage found in the `api` module, which is
//! an extension that node operators can opt into. This module defines the minimum level of
//! persistence which is _required_ to run a node.

use std::collections::HashMap;

use alloy::primitives::{Address, U256};
use anyhow::Context;
use async_trait::async_trait;
use espresso_types::{
    SeqTypes,
    v0_3::{ChainConfig, RegisteredValidator},
};
use hotshot_types::{
    data::ViewNumber, event::LeafInfo, signature_key::BLSPubKey, simple_certificate::Certificate2,
};

pub mod fs;
pub mod no_storage;
mod persistence_metrics;
/// Persistence backed by a SQL database, with one module per backend.
///
/// [`postgres`](sql::postgres) and [`sqlite`](sql::sqlite) compile the same code against their own
/// database. [`sql::Options::embedded_db`] picks one, and the options are shared by both.
pub mod sql {
    mod options;

    pub use options::*;

    pub mod postgres;
    pub mod sqlite;
}
pub(crate) mod storage_probe;

/// RegisteredValidator without x25519_key/p2p_addr fields.
/// Used for migrating data written before x25519 support was added.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RegisteredValidatorNoX25519 {
    pub account: Address,
    pub stake_table_key: BLSPubKey,
    pub state_ver_key: hotshot_types::light_client::StateVerKey,
    pub stake: U256,
    pub commission: u16,
    pub delegators: HashMap<Address, U256>,
    pub authenticated: bool,
}

impl RegisteredValidatorNoX25519 {
    pub fn migrate(self) -> RegisteredValidator<BLSPubKey> {
        RegisteredValidator {
            account: self.account,
            stake_table_key: Some(self.stake_table_key),
            state_ver_key: Some(self.state_ver_key),
            stake: self.stake,
            commission: self.commission,
            delegators: self.delegators,
            authenticated: self.authenticated,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
        }
    }
}

// TODO: replace with a proper data migration if it is ever deemed worthwhile.
// Field order must match `RegisteredValidator<KEY>` in v0_3::stake_table exactly (bincode is order-sensitive).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RegisteredValidatorPreOption {
    pub account: Address,
    pub stake_table_key: BLSPubKey,
    pub state_ver_key: hotshot_types::light_client::StateVerKey,
    pub stake: U256,
    pub commission: u16,
    pub delegators: HashMap<Address, U256>,
    pub authenticated: bool,
    pub x25519_key: Option<hotshot_types::x25519::PublicKey>,
    pub p2p_addr: Option<hotshot_types::addr::NetAddr>,
}

impl RegisteredValidatorPreOption {
    pub fn migrate(self) -> RegisteredValidator<BLSPubKey> {
        RegisteredValidator {
            account: self.account,
            stake_table_key: Some(self.stake_table_key),
            state_ver_key: Some(self.state_ver_key),
            stake: self.stake,
            commission: self.commission,
            delegators: self.delegators,
            authenticated: self.authenticated,
            x25519_key: self.x25519_key,
            p2p_addr: self.p2p_addr,
            slh_dsa_key: None,
        }
    }
}

// TODO: replace with a proper data migration if it is ever deemed worthwhile.
// Layout written before the SLH-DSA key: both keys as Option, no slh_dsa_key.
// Field order must match exactly (bincode is order-sensitive).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RegisteredValidatorPreSlhDsa {
    pub account: Address,
    pub stake_table_key: Option<BLSPubKey>,
    pub state_ver_key: Option<hotshot_types::light_client::StateVerKey>,
    pub stake: U256,
    pub commission: u16,
    pub delegators: HashMap<Address, U256>,
    pub authenticated: bool,
    pub x25519_key: Option<hotshot_types::x25519::PublicKey>,
    pub p2p_addr: Option<hotshot_types::addr::NetAddr>,
}

impl RegisteredValidatorPreSlhDsa {
    pub fn migrate(self) -> RegisteredValidator<BLSPubKey> {
        RegisteredValidator {
            account: self.account,
            stake_table_key: self.stake_table_key,
            state_ver_key: self.state_ver_key,
            stake: self.stake,
            commission: self.commission,
            delegators: self.delegators,
            authenticated: self.authenticated,
            x25519_key: self.x25519_key,
            p2p_addr: self.p2p_addr,
            slh_dsa_key: None,
        }
    }
}

// TODO: replace with a proper data migration if it is ever deemed worthwhile.
// Layout written after BLS fix (381b0f9207) but before Schnorr Option fix.
// stake_table_key is Option<KEY>, state_ver_key is raw StateVerKey.
// Field order must match exactly (bincode is order-sensitive).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RegisteredValidatorPreSchnorrOption {
    pub account: Address,
    pub stake_table_key: Option<BLSPubKey>,
    pub state_ver_key: hotshot_types::light_client::StateVerKey,
    pub stake: U256,
    pub commission: u16,
    pub delegators: HashMap<Address, U256>,
    pub authenticated: bool,
    pub x25519_key: Option<hotshot_types::x25519::PublicKey>,
    pub p2p_addr: Option<hotshot_types::addr::NetAddr>,
}

impl RegisteredValidatorPreSchnorrOption {
    pub fn migrate(self) -> RegisteredValidator<BLSPubKey> {
        RegisteredValidator {
            account: self.account,
            stake_table_key: self.stake_table_key,
            state_ver_key: Some(self.state_ver_key),
            stake: self.stake,
            commission: self.commission,
            delegators: self.delegators,
            authenticated: self.authenticated,
            x25519_key: self.x25519_key,
            p2p_addr: self.p2p_addr,
            slh_dsa_key: None,
        }
    }
}

/// Each cert2 with the view of the leaf it finalizes. That is the leaf at its block number: the
/// view of a re-vote's cert2 is later than its leaf's.
fn cert2s_by_leaf_view<'a, C>(
    leaf_chain: &[(&LeafInfo<SeqTypes>, C)],
    cert2s: Vec<&'a Certificate2<SeqTypes>>,
) -> Vec<(ViewNumber, &'a Certificate2<SeqTypes>)> {
    cert2s
        .into_iter()
        .filter_map(|cert2| {
            let height = cert2.data.block_number;
            let leaf = leaf_chain
                .iter()
                .find(|(info, _)| info.leaf.height() == height);
            if leaf.is_none() {
                tracing::warn!(height, "cert2 without a decided leaf; not stored");
            }
            leaf.map(|(info, _)| (info.leaf.view_number(), cert2))
        })
        .collect()
}

/// Update a `NetworkConfig` that may have originally been persisted with an old version.
fn migrate_network_config(
    mut network_config: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let config = network_config
        .get_mut("config")
        .context("missing field `config`")?
        .as_object_mut()
        .context("`config` must be an object")?;

    if !config.contains_key("builder_urls") {
        // When multi-builder support was added, the configuration field `builder_url: Url` was
        // replaced by an array `builder_urls: Vec<Url>`. If the saved config has no `builder_urls`
        // field, it is older than this change. Populate `builder_urls` with a singleton array
        // formed from the old value of `builder_url`, and delete the no longer used `builder_url`.
        let url = config
            .remove("builder_url")
            .context("missing field `builder_url`")?;
        config.insert("builder_urls".into(), vec![url].into());
    }

    // HotShotConfig was upgraded to include parameters for proposing and voting on upgrades.
    // Configs which were persisted before this upgrade may be missing these parameters. This
    // migration initializes them with a default. By default, we use JS MAX_SAFE_INTEGER for the
    // start parameters so that nodes will never do an upgrade, unless explicitly configured
    // otherwise.
    if !config.contains_key("start_proposing_view") {
        config.insert("start_proposing_view".into(), 9007199254740991u64.into());
    }
    if !config.contains_key("stop_proposing_view") {
        config.insert("stop_proposing_view".into(), 0.into());
    }
    if !config.contains_key("start_voting_view") {
        config.insert("start_voting_view".into(), 9007199254740991u64.into());
    }
    if !config.contains_key("stop_voting_view") {
        config.insert("stop_voting_view".into(), 0.into());
    }
    if !config.contains_key("start_proposing_time") {
        config.insert("start_proposing_time".into(), 9007199254740991u64.into());
    }
    if !config.contains_key("stop_proposing_time") {
        config.insert("stop_proposing_time".into(), 0.into());
    }
    if !config.contains_key("start_voting_time") {
        config.insert("start_voting_time".into(), 9007199254740991u64.into());
    }
    if !config.contains_key("stop_voting_time") {
        config.insert("stop_voting_time".into(), 0.into());
    }

    // HotShotConfig was upgraded to include an `epoch_height` parameter. Initialize with a default
    // if missing.
    if !config.contains_key("epoch_height") {
        config.insert("epoch_height".into(), 0.into());
    }

    // HotShotConfig was upgraded to include `drb_difficulty` and `drb_upgrade_difficulty` parameters. Initialize with a default
    // if missing.
    if !config.contains_key("drb_difficulty") {
        config.insert("drb_difficulty".into(), 0.into());
    }
    if !config.contains_key("drb_upgrade_difficulty") {
        config.insert("drb_upgrade_difficulty".into(), 0.into());
    }

    // HotShotConfig was upgraded to include `da_committeees`. Initialize with an empty `da_committees` if missing.
    if !config.contains_key("da_committees") {
        config.insert("da_committees".into(), serde_json::json!([]));
    }

    Ok(network_config)
}

#[async_trait]
pub trait ChainConfigPersistence: Sized + Send + Sync {
    async fn insert_chain_config(&mut self, chain_config: ChainConfig) -> anyhow::Result<()>;
}

#[cfg(test)]
mod tests {
    use std::{
        cmp::max,
        collections::{BTreeMap, BTreeSet},
        marker::PhantomData,
        sync::Arc,
        time::Duration,
    };

    use alloy::{
        network::EthereumWallet,
        primitives::{Address, U256},
        providers::{Provider, ProviderBuilder, ext::AnvilApi},
    };
    use anyhow::{bail, ensure};
    use async_lock::{Mutex, RwLock};
    use async_trait::async_trait;
    use committable::{Commitment, Committable};
    use espresso_contract_deployer::{
        Contract, Contracts, DEFAULT_EXIT_ESCROW_PERIOD_SECONDS, HttpProviderWithWallet,
        builder::DeployerArgsBuilder, network_config::light_client_genesis_from_stake_table,
    };
    use espresso_types::{
        L1Client, L1ClientOptions, Leaf, Leaf2, NodeState, Payload, PubKey, SeqTypes, TEST_UPGRADE,
        ValidatedState,
        testing::{TestValidator, key_update_v4, register_v4, slh_dsa_key_update},
        traits::{
            EventConsumer, EventsPersistenceRead, EventsScan, MembershipPersistence,
            NullEventConsumer, PersistenceOptions, SequencerPersistence,
        },
        v0_3::{
            AuthenticatedValidator, EventKey, Fetcher, RegisteredValidator, RewardAmount,
            StakeTableEvent,
        },
        validators_from_l1_events,
    };
    use futures::{FutureExt, StreamExt, TryStreamExt, future::join_all};
    use hotshot_contract_adapter::{
        sol_types::{StakeTableV4, StakeTableV4::Delegated},
        stake_table::StakeTableContractVersion,
    };
    use hotshot_example_types::node_types::TEST_VERSIONS;
    use hotshot_new_protocol::message::Certificate2;
    use hotshot_query_service::{
        availability::BlockQueryData,
        fetching::{Provider as FetchProvider, request::PayloadRequest},
        testing::mocks::MOCK_UPGRADE,
    };
    use hotshot_types::{
        data::{
            DaProposal2, EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommitment,
            ViewNumber,
            ns_table::parse_ns_table,
            vid_commitment,
            vid_disperse::{AvidMDisperseShare, AvidmGf2DisperseShare},
        },
        event::{HotShotAction, LeafInfo},
        initializer::InitializerEpochInfo,
        light_client::{LightClientState, StakeTableState, StateKeyPair},
        message::{Proposal, UpgradeLock, convert_proposal},
        new_protocol::CoordinatorEvent,
        signature_key::BLSPubKey,
        simple_certificate::{
            CertificatePair, LightClientStateUpdateCertificateV2, NextEpochQuorumCertificate2,
            QuorumCertificate, QuorumCertificate2, UpgradeCertificate,
        },
        simple_vote::{
            NextEpochQuorumData2, QuorumData2, UpgradeProposalData, VersionedVoteData, Vote2Data,
        },
        slh_dsa::SlhDsaPrivKey,
        traits::{
            EncodeBytes,
            block_contents::{BlockHeader, BlockPayload},
            signature_key::{SchemeId, SignatureKey},
        },
        utils::EpochTransitionIndicator,
        vid::{
            avidm::{AvidMScheme, init_avidm_param},
            avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
        },
        vote::HasViewNumber,
    };
    use http_client::{Client, error::ClientErr};
    use indexmap::IndexMap;
    use staking_cli::demo::{DelegationConfig, StakingKeySet, StakingTransactions};
    use test_utils::reserve_tcp_port;
    use tokio::{spawn, time::sleep};
    use url::Url;
    use vbs::version::Version;
    use versions::Upgrade;

    use crate::{
        RECENT_STAKE_TABLES_LIMIT, SequencerApiVersion,
        api::{
            Options,
            data_source::testing::TestableSqlDataSource,
            test_helpers::{STAKE_TABLE_CAPACITY_FOR_TEST, TestNetwork, TestNetworkConfigBuilder},
        },
        catchup::NullStateCatchup,
        legacy_chain::LegacyChain,
        persistence::sql::DECIDE_GAP_FILL_HORIZON,
        prefetch_stake_table_events,
        testing::{TestConfig, TestConfigBuilder, bls_signed_vid_share, staking_priv_keys},
    };

    #[async_trait]
    pub trait TestablePersistence: SequencerPersistence + MembershipPersistence {
        type Storage: Sync;

        async fn tmp_storage() -> Self::Storage;

        /// Seed the historical eQC format without depending on a production writer.
        async fn insert_legacy_eqc(
            &self,
            high_qc: &QuorumCertificate2<SeqTypes>,
            next_epoch_qc: &NextEpochQuorumCertificate2<SeqTypes>,
        ) -> anyhow::Result<()>;
        fn options(storage: &Self::Storage) -> impl PersistenceOptions<Persistence = Self>;

        /// The views that each table keyed by view holds, in order. The file backend goes by the
        /// SQL names.
        async fn stored_views(&self) -> BTreeMap<&'static str, Vec<u64>>;

        async fn connect(storage: &Self::Storage) -> Self {
            Self::options(storage).create().await.unwrap()
        }
    }

    #[rstest_reuse::template]
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[case::fs(PhantomData::<crate::persistence::fs::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub fn persistence_types<P: TestablePersistence>(#[case] _p: PhantomData<P>) {}

    #[derive(Clone, Debug, Default)]
    struct EventCollector {
        events: Arc<RwLock<Vec<CoordinatorEvent<SeqTypes>>>>,
    }

    impl EventCollector {
        /// The leaves of every decide event received so far, oldest first.
        async fn leaf_chain(&self) -> Vec<LeafInfo<SeqTypes>> {
            self.events
                .read()
                .await
                .iter()
                .flat_map(|event| {
                    let CoordinatorEvent::NewDecide { leaf_infos, .. } = event else {
                        panic!("expected decide event, got {event:?}");
                    };
                    leaf_infos.iter().cloned().rev()
                })
                .collect::<Vec<_>>()
        }
    }

    #[async_trait]
    impl EventConsumer for EventCollector {
        async fn handle_event(&self, event: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            self.events.write().await.push(event.clone());
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct FailConsumer;

    #[async_trait]
    impl EventConsumer for FailConsumer {
        async fn handle_event(&self, _: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            bail!("mock error injection");
        }
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_voted_view<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Initially, there is no saved view.
        assert_eq!(storage.load_latest_acted_view().await.unwrap(), None);

        // Store a view.
        let view1 = ViewNumber::genesis();
        storage
            .record_action(view1, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_latest_acted_view().await.unwrap().unwrap(),
            view1
        );

        // Store a newer view, make sure storage gets updated.
        let view2 = view1 + 1;
        storage
            .record_action(view2, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_latest_acted_view().await.unwrap().unwrap(),
            view2
        );

        // Store an old view, make sure storage is unchanged.
        storage
            .record_action(view1, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_latest_acted_view().await.unwrap().unwrap(),
            view2
        );
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_high_qc2_monotonic<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Initially there is no persisted lock.
        assert_eq!(storage.load_high_qc2().await.unwrap(), None);

        let mut qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            TEST_VERSIONS.test,
        )
        .await;

        // Persist a lock at view 5.
        qc.view_number = ViewNumber::new(5);
        storage.append_high_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            storage.load_high_qc2().await.unwrap().unwrap().view_number,
            ViewNumber::new(5)
        );

        // A newer lock advances the stored view.
        qc.view_number = ViewNumber::new(6);
        storage.append_high_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            storage.load_high_qc2().await.unwrap().unwrap().view_number,
            ViewNumber::new(6)
        );

        // A stale (older) lock is a no-op: the compare-and-set never regresses
        // the persisted view, even though the file/row write is unconditional.
        qc.view_number = ViewNumber::new(4);
        storage.append_high_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            storage.load_high_qc2().await.unwrap().unwrap().view_number,
            ViewNumber::new(6)
        );

        // Locks order by epoch first: a later epoch at an earlier view replaces
        // the stored lock, and an earlier epoch at a later view does not.
        let epoch = qc.data.epoch.unwrap_or_else(EpochNumber::genesis);
        let at = |qc: &QuorumCertificate2<SeqTypes>| (qc.data.epoch, qc.view_number);
        qc.data.epoch = Some(epoch + 1);
        qc.view_number = ViewNumber::new(5);
        storage.append_high_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_high_qc2().await.unwrap().unwrap()),
            (Some(epoch + 1), ViewNumber::new(5))
        );
        qc.data.epoch = Some(epoch);
        qc.view_number = ViewNumber::new(9);
        storage.append_high_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_high_qc2().await.unwrap().unwrap()),
            (Some(epoch + 1), ViewNumber::new(5))
        );
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_boundary_qc2_monotonic<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        assert_eq!(storage.load_boundary_qc2().await.unwrap(), None);

        let mut qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            TEST_VERSIONS.test,
        )
        .await;
        let at = |qc: &QuorumCertificate2<SeqTypes>| (qc.data.epoch, qc.view_number);

        // Epoch 2, view 5.
        qc.data.epoch = Some(EpochNumber::new(2));
        qc.view_number = ViewNumber::new(5);
        storage.append_boundary_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_boundary_qc2().await.unwrap().unwrap()),
            (Some(EpochNumber::new(2)), ViewNumber::new(5))
        );

        // An earlier epoch at a later view is older: locks order by epoch first.
        qc.data.epoch = Some(EpochNumber::new(1));
        qc.view_number = ViewNumber::new(9);
        storage.append_boundary_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_boundary_qc2().await.unwrap().unwrap()),
            (Some(EpochNumber::new(2)), ViewNumber::new(5))
        );

        // A later epoch replaces it.
        qc.data.epoch = Some(EpochNumber::new(3));
        qc.view_number = ViewNumber::new(4);
        storage.append_boundary_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_boundary_qc2().await.unwrap().unwrap()),
            (Some(EpochNumber::new(3)), ViewNumber::new(4))
        );

        // Within an epoch, a later view replaces it and an earlier one does not.
        qc.view_number = ViewNumber::new(6);
        storage.append_boundary_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_boundary_qc2().await.unwrap().unwrap()),
            (Some(EpochNumber::new(3)), ViewNumber::new(6))
        );
        qc.view_number = ViewNumber::new(5);
        storage.append_boundary_qc2(qc.clone()).await.unwrap();
        assert_eq!(
            at(&storage.load_boundary_qc2().await.unwrap().unwrap()),
            (Some(EpochNumber::new(3)), ViewNumber::new(6))
        );
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_restart_view<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Initially, there is no saved view.
        assert_eq!(storage.load_restart_view().await.unwrap(), None);

        // Store a view.
        let view1 = ViewNumber::genesis();
        storage
            .record_action(view1, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_restart_view().await.unwrap().unwrap(),
            view1 + 1
        );

        // Store a newer view, make sure storage gets updated.
        let view2 = view1 + 1;
        storage
            .record_action(view2, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_restart_view().await.unwrap().unwrap(),
            view2 + 1
        );

        // Store an old view, make sure storage is unchanged.
        storage
            .record_action(view1, HotShotAction::Vote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_restart_view().await.unwrap().unwrap(),
            view2 + 1
        );

        // store a higher proposed view, make sure storage is unchanged.
        storage
            .record_action(view2 + 1, HotShotAction::Propose)
            .await
            .unwrap();
        assert_eq!(
            storage.load_restart_view().await.unwrap().unwrap(),
            view2 + 1
        );

        // store a higher timeout vote view, make sure storage is unchanged.
        storage
            .record_action(view2 + 1, HotShotAction::TimeoutVote)
            .await
            .unwrap();
        assert_eq!(
            storage.load_restart_view().await.unwrap().unwrap(),
            view2 + 1
        );
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_drb_input<P: TestablePersistence>(_p: PhantomData<P>) {
        use hotshot_types::drb::DrbInput;

        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let difficulty_level = 10;

        // Initially, there is no saved info.
        if storage.load_drb_input(10).await.is_ok() {
            panic!("unexpected nonempty drb_input");
        }

        let drb_input_1 = DrbInput {
            epoch: 10,
            iteration: 10,
            value: [0u8; 32],
            difficulty_level,
        };

        let drb_input_2 = DrbInput {
            epoch: 10,
            iteration: 20,
            value: [0u8; 32],
            difficulty_level,
        };

        let drb_input_3 = DrbInput {
            epoch: 10,
            iteration: 30,
            value: [0u8; 32],
            difficulty_level,
        };

        let _ = storage.store_drb_input(drb_input_1.clone()).await;

        assert_eq!(storage.load_drb_input(10).await.unwrap(), drb_input_1);

        let _ = storage.store_drb_input(drb_input_3.clone()).await;

        // check that the drb input is overwritten
        assert_eq!(storage.load_drb_input(10).await.unwrap(), drb_input_3);

        let _ = storage.store_drb_input(drb_input_2.clone()).await;

        // check that the drb input is not overwritten by the older value
        assert_eq!(storage.load_drb_input(10).await.unwrap(), drb_input_3);
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_epoch_info<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Initially, there is no saved info.
        assert_eq!(storage.load_start_epoch_info().await.unwrap(), Vec::new());

        // Store a drb result.
        storage
            .store_drb_result(EpochNumber::new(1), [1; 32])
            .await
            .unwrap();
        assert_eq!(
            storage.load_start_epoch_info().await.unwrap(),
            vec![InitializerEpochInfo::<SeqTypes> {
                epoch: EpochNumber::new(1),
                drb_result: [1; 32],
                block_header: None,
            }]
        );

        // Store a second DRB result
        storage
            .store_drb_result(EpochNumber::new(2), [3; 32])
            .await
            .unwrap();
        assert_eq!(
            storage.load_start_epoch_info().await.unwrap(),
            vec![
                InitializerEpochInfo::<SeqTypes> {
                    epoch: EpochNumber::new(1),
                    drb_result: [1; 32],
                    block_header: None,
                },
                InitializerEpochInfo::<SeqTypes> {
                    epoch: EpochNumber::new(2),
                    drb_result: [3; 32],
                    block_header: None,
                }
            ]
        );

        // Make a header
        let instance_state = NodeState::mock();
        let validated_state = hotshot_types::traits::ValidatedState::genesis(&instance_state).0;
        let leaf: Leaf2 = Leaf::genesis(&validated_state, &instance_state, MOCK_UPGRADE.base)
            .await
            .into();
        let header = leaf.block_header().clone();

        // Test storing the header
        storage
            .store_epoch_root(EpochNumber::new(1), header.clone())
            .await
            .unwrap();
        assert_eq!(
            storage.load_start_epoch_info().await.unwrap(),
            vec![
                InitializerEpochInfo::<SeqTypes> {
                    epoch: EpochNumber::new(1),
                    drb_result: [1; 32],
                    block_header: Some(header.clone()),
                },
                InitializerEpochInfo::<SeqTypes> {
                    epoch: EpochNumber::new(2),
                    drb_result: [3; 32],
                    block_header: None,
                }
            ]
        );

        // Store more than the limit
        let total_epochs = RECENT_STAKE_TABLES_LIMIT + 10;
        for i in 0..total_epochs {
            let epoch = EpochNumber::new(i);
            let drb = [i as u8; 32];
            storage
                .store_drb_result(epoch, drb)
                .await
                .unwrap_or_else(|_| panic!("Failed to store DRB result for epoch {i}"));
        }

        let results = storage.load_start_epoch_info().await.unwrap();

        // Check that only the most recent RECENT_STAKE_TABLES_LIMIT epochs are returned
        assert_eq!(
            results.len(),
            RECENT_STAKE_TABLES_LIMIT as usize,
            "Should return only the most recent {RECENT_STAKE_TABLES_LIMIT} epochs",
        );

        for (i, info) in results.iter().enumerate() {
            let expected_epoch =
                EpochNumber::new(total_epochs - RECENT_STAKE_TABLES_LIMIT + i as u64);
            let expected_drb = [(total_epochs - RECENT_STAKE_TABLES_LIMIT + i as u64) as u8; 32];
            assert_eq!(info.epoch, expected_epoch, "invalid epoch at index {i}",);
            assert_eq!(info.drb_result, expected_drb, "invalid DRB at index {i}",);
            assert!(info.block_header.is_none(), "Expected no block header");
        }
    }

    fn leaf_info(leaf: Leaf2) -> LeafInfo<SeqTypes> {
        LeafInfo {
            leaf,
            vid_share: None,
            state: Default::default(),
            delta: None,
            state_cert: None,
        }
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_append_and_decide<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Test append VID
        assert_eq!(
            storage.load_vid_share(ViewNumber::new(0)).await.unwrap(),
            None
        );

        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let leaf: Leaf2 =
            Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;
        let leaf_payload = leaf.block_payload().unwrap();
        let leaf_payload_bytes_arc = leaf_payload.encode();

        let avidm_param = init_avidm_gf2_param(2).unwrap();
        let weights = vec![1u32; 2];

        let ns_table = parse_ns_table(
            leaf_payload.byte_len().as_usize(),
            &leaf_payload.ns_table().encode(),
        );
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&avidm_param, &weights, &leaf_payload_bytes_arc, ns_table)
                .unwrap();

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let signature = PubKey::sign(&privkey, &[], SchemeId::Bls).unwrap();
        let mut vid = AvidmGf2DisperseShare::<SeqTypes> {
            view_number: ViewNumber::new(0),
            payload_commitment,
            share: shares[0].clone(),
            recipient_key: pubkey,
            epoch: Some(EpochNumber::new(0)),
            target_epoch: Some(EpochNumber::new(0)),
            common,
        };
        let mut quorum_proposal = Proposal {
            data: QuorumProposalWrapper::<SeqTypes> {
                proposal: QuorumProposal2::<SeqTypes> {
                    epoch: None,
                    block_header: leaf.block_header().clone(),
                    view_number: ViewNumber::genesis(),
                    justify_qc: QuorumCertificate2::genesis(
                        &ValidatedState::default(),
                        &node_state,
                        TEST_UPGRADE,
                    )
                    .await,
                    upgrade_certificate: None,
                    view_change_evidence: None,
                    next_drb_result: None,
                    next_epoch_justify_qc: None,
                    state_cert: None,
                },
            },
            signature,
            _pd: Default::default(),
        };

        let vid_share0 = convert_proposal(bls_signed_vid_share(vid.clone(), &privkey));

        storage.append_vid(&vid_share0).await.unwrap();

        assert_eq!(
            storage.load_vid_share(ViewNumber::new(0)).await.unwrap(),
            Some(vid_share0.clone())
        );

        vid.view_number = ViewNumber::new(1);

        let vid_share1 = convert_proposal(bls_signed_vid_share(vid.clone(), &privkey));
        storage.append_vid(&vid_share1).await.unwrap();

        assert_eq!(
            storage.load_vid_share(vid.view_number()).await.unwrap(),
            Some(vid_share1.clone())
        );

        vid.view_number = ViewNumber::new(2);

        let vid_share2 = convert_proposal(bls_signed_vid_share(vid.clone(), &privkey));
        storage.append_vid(&vid_share2).await.unwrap();

        assert_eq!(
            storage.load_vid_share(vid.view_number()).await.unwrap(),
            Some(vid_share2.clone())
        );

        vid.view_number = ViewNumber::new(3);

        let vid_share3 = convert_proposal(bls_signed_vid_share(vid.clone(), &privkey));
        storage.append_vid(&vid_share3).await.unwrap();

        assert_eq!(
            storage.load_vid_share(vid.view_number()).await.unwrap(),
            Some(vid_share3.clone())
        );

        let block_payload_signature =
            BLSPubKey::sign(&privkey, &leaf_payload_bytes_arc, SchemeId::Bls)
                .expect("Failed to sign block payload");

        let da_proposal_inner = DaProposal2::<SeqTypes> {
            encoded_transactions: leaf_payload_bytes_arc.clone(),
            metadata: leaf_payload.ns_table().clone(),
            view_number: ViewNumber::new(0),
            epoch: None,
            epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
        };

        let da_proposal = Proposal {
            data: da_proposal_inner,
            signature: block_payload_signature,
            _pd: Default::default(),
        };

        let vid_commitment = vid_commitment(
            &leaf_payload_bytes_arc,
            &leaf.block_header().metadata().encode(),
            2,
            TEST_UPGRADE.base,
        );

        storage
            .append_da2(&da_proposal, vid_commitment)
            .await
            .unwrap();

        assert_eq!(
            storage.load_da_proposal(ViewNumber::new(0)).await.unwrap(),
            Some(da_proposal.clone())
        );

        let mut da_proposal1 = da_proposal.clone();
        da_proposal1.data.view_number = ViewNumber::new(1);
        storage
            .append_da2(&da_proposal1.clone(), vid_commitment)
            .await
            .unwrap();

        assert_eq!(
            storage
                .load_da_proposal(da_proposal1.data.view_number)
                .await
                .unwrap(),
            Some(da_proposal1.clone())
        );

        let mut da_proposal2 = da_proposal1.clone();
        da_proposal2.data.view_number = ViewNumber::new(2);
        storage
            .append_da2(&da_proposal2.clone(), vid_commitment)
            .await
            .unwrap();

        assert_eq!(
            storage
                .load_da_proposal(da_proposal2.data.view_number)
                .await
                .unwrap(),
            Some(da_proposal2.clone())
        );

        let mut da_proposal3 = da_proposal2.clone();
        da_proposal3.data.view_number = ViewNumber::new(3);
        storage
            .append_da2(&da_proposal3.clone(), vid_commitment)
            .await
            .unwrap();

        assert_eq!(
            storage
                .load_da_proposal(da_proposal3.data.view_number)
                .await
                .unwrap(),
            Some(da_proposal3.clone())
        );

        let quorum_proposal1 = quorum_proposal.clone();

        storage
            .append_quorum_proposal2(&quorum_proposal1)
            .await
            .unwrap();

        assert_eq!(
            storage.load_quorum_proposals().await.unwrap(),
            BTreeMap::from_iter([(ViewNumber::genesis(), quorum_proposal1.clone())])
        );

        quorum_proposal.data.proposal.view_number = ViewNumber::new(1);
        let quorum_proposal2 = quorum_proposal.clone();
        storage
            .append_quorum_proposal2(&quorum_proposal2)
            .await
            .unwrap();

        assert_eq!(
            storage.load_quorum_proposals().await.unwrap(),
            BTreeMap::from_iter([
                (ViewNumber::genesis(), quorum_proposal1.clone()),
                (ViewNumber::new(1), quorum_proposal2.clone())
            ])
        );

        quorum_proposal.data.proposal.view_number = ViewNumber::new(2);
        quorum_proposal.data.proposal.justify_qc.view_number = ViewNumber::new(1);
        let quorum_proposal3 = quorum_proposal.clone();
        storage
            .append_quorum_proposal2(&quorum_proposal3)
            .await
            .unwrap();

        assert_eq!(
            storage.load_quorum_proposals().await.unwrap(),
            BTreeMap::from_iter([
                (ViewNumber::genesis(), quorum_proposal1.clone()),
                (ViewNumber::new(1), quorum_proposal2.clone()),
                (ViewNumber::new(2), quorum_proposal3.clone())
            ])
        );

        quorum_proposal.data.proposal.view_number = ViewNumber::new(3);
        quorum_proposal.data.proposal.justify_qc.view_number = ViewNumber::new(2);

        // This one should stick around after GC runs.
        let quorum_proposal4 = quorum_proposal.clone();
        storage
            .append_quorum_proposal2(&quorum_proposal4)
            .await
            .unwrap();

        assert_eq!(
            storage.load_quorum_proposals().await.unwrap(),
            BTreeMap::from_iter([
                (ViewNumber::genesis(), quorum_proposal1.clone()),
                (ViewNumber::new(1), quorum_proposal2.clone()),
                (ViewNumber::new(2), quorum_proposal3.clone()),
                (ViewNumber::new(3), quorum_proposal4.clone())
            ])
        );

        // Test decide and garbage collection. Pass in a leaf chain with no VID shares or payloads,
        // so we have to fetch the missing data from storage.
        let leaves = [
            Leaf2::from_quorum_proposal(&quorum_proposal1.data),
            Leaf2::from_quorum_proposal(&quorum_proposal2.data),
            Leaf2::from_quorum_proposal(&quorum_proposal3.data),
            Leaf2::from_quorum_proposal(&quorum_proposal4.data),
        ];
        let mut final_qc = leaves[3].justify_qc().clone();
        final_qc.view_number += 1;
        final_qc.data.leaf_commit = Committable::commit(&leaf);
        let qcs = [
            CertificatePair::non_epoch_change(leaves[1].justify_qc().clone()),
            CertificatePair::non_epoch_change(leaves[2].justify_qc().clone()),
            CertificatePair::non_epoch_change(leaves[3].justify_qc().clone()),
            CertificatePair::non_epoch_change(final_qc),
        ];

        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::genesis()
        );

        let consumer = EventCollector::default();
        let leaf_chain = leaves
            .iter()
            .take(3)
            .map(|leaf| leaf_info(leaf.clone()))
            .zip(&qcs)
            .collect::<Vec<_>>();
        tracing::info!(?leaf_chain, "decide view 2");
        storage
            .append_decided_leaves(
                ViewNumber::new(2),
                leaf_chain.iter().map(|(leaf, qc)| (leaf, (*qc).clone())),
                &consumer,
            )
            .await
            .unwrap();
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(2)
        );

        for i in 0..=2 {
            assert_eq!(
                storage.load_da_proposal(ViewNumber::new(i)).await.unwrap(),
                None
            );

            assert_eq!(
                storage.load_vid_share(ViewNumber::new(i)).await.unwrap(),
                None
            );
        }

        assert_eq!(
            storage.load_da_proposal(ViewNumber::new(3)).await.unwrap(),
            Some(da_proposal3)
        );

        assert_eq!(
            storage.load_vid_share(ViewNumber::new(3)).await.unwrap(),
            Some(convert_proposal(vid_share3.clone()))
        );

        let proposals = storage.load_quorum_proposals().await.unwrap();
        assert_eq!(
            proposals,
            BTreeMap::from_iter([(ViewNumber::new(3), quorum_proposal4)])
        );

        // A decide event should have been processed.
        for (leaf, info) in leaves.iter().zip(consumer.leaf_chain().await.iter()) {
            assert_eq!(info.leaf, *leaf);
            let decided_vid_share = info.vid_share.as_ref().unwrap();
            assert_eq!(decided_vid_share.view_number(), leaf.view_number());
        }

        // The decided leaf should not have been garbage collected.
        assert_eq!(
            storage.load_anchor_leaf().await.unwrap(),
            Some((leaves[2].clone(), qcs[2].clone()))
        );
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            leaves[2].view_number()
        );

        // Process a second decide event.
        let consumer = EventCollector::default();
        tracing::info!(leaf = ?leaves[3], qc = ?qcs[3], "decide view 3");
        storage
            .append_decided_leaves(
                ViewNumber::new(3),
                vec![(&leaf_info(leaves[3].clone()), qcs[3].clone())],
                &consumer,
            )
            .await
            .unwrap();
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(3)
        );

        // A decide event should have been processed.
        let events = consumer.events.read().await;
        assert_eq!(events.len(), 1);
        let CoordinatorEvent::NewDecide {
            leaf_infos, cert1, ..
        } = &events[0]
        else {
            panic!("expected decide event, got {:?}", events[0]);
        };
        assert_eq!(cert1, qcs[3].qc());
        assert_eq!(leaf_infos.len(), 1);
        let info = &leaf_infos[0];
        assert_eq!(info.leaf, leaves[3]);
        assert_eq!(info.leaf.view_number(), ViewNumber::new(3));

        // The remaining data should have been GCed.
        assert_eq!(
            storage.load_da_proposal(ViewNumber::new(3)).await.unwrap(),
            None
        );

        assert_eq!(
            storage.load_vid_share(ViewNumber::new(3)).await.unwrap(),
            None
        );
        assert_eq!(
            storage.load_quorum_proposals().await.unwrap(),
            BTreeMap::new()
        );
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_upgrade_certificate<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Test get upgrade certificate
        assert_eq!(storage.load_upgrade_certificate().await.unwrap(), None);

        let upgrade_data = UpgradeProposalData {
            old_version: Version { major: 0, minor: 1 },
            new_version: Version { major: 1, minor: 0 },
            decide_by: ViewNumber::genesis(),
            new_version_hash: Default::default(),
            old_version_last_view: ViewNumber::genesis(),
            new_version_first_view: ViewNumber::genesis(),
        };

        let decide_upgrade_certificate = UpgradeCertificate::<SeqTypes>::new(
            upgrade_data.clone(),
            upgrade_data.commit(),
            ViewNumber::genesis(),
            Default::default(),
            Default::default(),
        );
        let res = storage
            .store_upgrade_certificate(Some(decide_upgrade_certificate.clone()))
            .await;
        assert!(res.is_ok());

        let res = storage.load_upgrade_certificate().await.unwrap();
        let view_number = res.unwrap().view_number;
        assert_eq!(view_number, ViewNumber::genesis());

        let new_view_number_for_certificate = ViewNumber::new(50);
        let mut new_upgrade_certificate = decide_upgrade_certificate.clone();
        new_upgrade_certificate.view_number = new_view_number_for_certificate;

        let res = storage
            .store_upgrade_certificate(Some(new_upgrade_certificate.clone()))
            .await;
        assert!(res.is_ok());

        let res = storage.load_upgrade_certificate().await.unwrap();
        let view_number = res.unwrap().view_number;
        assert_eq!(view_number, new_view_number_for_certificate);
    }

    /// The `NewProtocolStorage` impl on `Arc<P>` (the object the coordinator actually holds) is the
    /// persist-before-vote hook. It must durably route to the `high_qc2` table and stay monotonic.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_arc_storage_append_high_qc2_persists<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        use hotshot_new_protocol::storage::NewProtocolStorage;

        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        // Production wraps the persistence as `Arc<P>`; that is the impl under test.
        let arc = Arc::new(storage.clone());

        assert_eq!(storage.load_high_qc2().await.unwrap(), None);

        let mut high_qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            TEST_VERSIONS.test,
        )
        .await;
        high_qc.view_number = ViewNumber::new(7);
        NewProtocolStorage::append_high_qc2(&arc, high_qc.clone())
            .await
            .unwrap();
        assert_eq!(
            storage.load_high_qc2().await.unwrap().unwrap().view_number,
            ViewNumber::new(7)
        );

        // A stale write through the wrapper must not regress the persisted view.
        let mut stale = high_qc.clone();
        stale.view_number = ViewNumber::new(3);
        NewProtocolStorage::append_high_qc2(&arc, stale)
            .await
            .unwrap();
        assert_eq!(
            storage.load_high_qc2().await.unwrap().unwrap().view_number,
            ViewNumber::new(7)
        );
    }

    /// `load_consensus_state` must fold the running high QC persisted via `append_high_qc2` back into
    /// the recovered `high_qc` (which `Consensus::new` then uses to restore `locked_view` past the
    /// decided anchor). With no decided anchor, recovery starts from the genesis QC at view 0 and
    /// must pick up a persisted high QC at a higher view.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_load_consensus_state_recovers_high_qc<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let mut high_qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            TEST_VERSIONS.test,
        )
        .await;
        high_qc.view_number = ViewNumber::new(9);
        storage.append_high_qc2(high_qc).await.unwrap();

        let (initializer, _anchor_view) = storage
            .load_consensus_state(
                NodeState::mock(),
                Upgrade::trivial(versions::EPOCH_REWARD_VERSION),
            )
            .await
            .unwrap();

        // Without the recovery fold this would be the genesis view (0); with it, the persisted lock.
        assert_eq!(initializer.high_qc().view_number, ViewNumber::new(9));
    }

    /// `load_consensus_state` adopts the running high QC persisted via `append_high_qc2` over an
    /// older eQC checkpoint.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_load_consensus_state_prefers_running_high_qc_over_eqc<
        P: TestablePersistence,
    >(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Build a next-epoch QC we can re-stamp at different views.
        let upgrade_lock = UpgradeLock::<SeqTypes>::new(TEST_VERSIONS.test);
        let leaf = Leaf2::genesis(
            &ValidatedState::default(),
            &NodeState::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        let data: NextEpochQuorumData2<SeqTypes> = QuorumData2 {
            leaf_commit: leaf.commit(),
            epoch: Some(EpochNumber::new(1)),
            block_number: Some(leaf.height()),
        }
        .into();
        let versioned_data =
            VersionedVoteData::new_infallible(data.clone(), ViewNumber::new(5), &upgrade_lock);
        let bytes: [u8; 32] = versioned_data.commit().into();
        let next_epoch_qc = NextEpochQuorumCertificate2::new(
            data,
            Commitment::from_raw(bytes),
            ViewNumber::new(5),
            None,
            PhantomData,
        );

        // eQC checkpoint: high QC + corresponding next-epoch QC, both at view 5.
        let mut eqc_high_qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            TEST_VERSIONS.test,
        )
        .await;
        eqc_high_qc.view_number = ViewNumber::new(5);
        storage
            .insert_legacy_eqc(&eqc_high_qc, &next_epoch_qc)
            .await
            .unwrap();

        let storage = P::connect(&tmp).await;
        assert_eq!(
            storage.load_eqc().await,
            Some((eqc_high_qc.clone(), next_epoch_qc))
        );
        let epoch_height = 10;
        let (initializer, _) = storage
            .load_consensus_state(
                NodeState::mock().with_epoch_height(epoch_height),
                Upgrade::trivial(versions::EPOCH_REWARD_VERSION),
            )
            .await
            .unwrap();
        assert_eq!(initializer.high_qc().view_number, ViewNumber::new(5));

        // A newer running high QC (view 9): recovery adopts it over the eQC checkpoint.
        let mut running_high_qc = eqc_high_qc.clone();
        running_high_qc.view_number = ViewNumber::new(9);
        running_high_qc.data.block_number = Some(epoch_height);
        storage
            .append_high_qc2(running_high_qc.clone())
            .await
            .unwrap();

        let (initializer, _anchor_view) = storage
            .load_consensus_state(
                NodeState::mock().with_epoch_height(epoch_height),
                Upgrade::trivial(versions::EPOCH_REWARD_VERSION),
            )
            .await
            .unwrap();

        assert_eq!(initializer.high_qc().view_number, ViewNumber::new(9));
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_decide_with_failing_event_consumer<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Create a short blockchain.
        let mut chain = vec![];

        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let leaf: Leaf2 =
            Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;
        let leaf_payload = leaf.block_payload().unwrap();
        let leaf_payload_bytes_arc = leaf_payload.encode();
        let avidm_param = init_avidm_gf2_param(2).unwrap();
        let weights = vec![1u32; 2];
        let ns_table = parse_ns_table(
            leaf_payload.byte_len().as_usize(),
            &leaf_payload.ns_table().encode(),
        );
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&avidm_param, &weights, &leaf_payload_bytes_arc, ns_table)
                .unwrap();

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let mut vid = bls_signed_vid_share(
            AvidmGf2DisperseShare::<SeqTypes> {
                view_number: ViewNumber::new(0),
                payload_commitment,
                share: shares[0].clone(),
                recipient_key: pubkey,
                epoch: Some(EpochNumber::new(0)),
                target_epoch: Some(EpochNumber::new(0)),
                common,
            },
            &privkey,
        );
        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: leaf.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_UPGRADE,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let mut qc =
            QuorumCertificate2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE)
                .await;

        let block_payload_signature =
            BLSPubKey::sign(&privkey, &leaf_payload_bytes_arc, SchemeId::Bls)
                .expect("Failed to sign block payload");
        let mut da_proposal = Proposal {
            data: DaProposal2::<SeqTypes> {
                encoded_transactions: leaf_payload_bytes_arc.clone(),
                metadata: leaf_payload.ns_table().clone(),
                view_number: ViewNumber::new(0),
                epoch: Some(EpochNumber::new(0)),
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            },
            signature: block_payload_signature,
            _pd: Default::default(),
        };

        let vid_commitment = vid_commitment(
            &leaf_payload_bytes_arc,
            &leaf.block_header().metadata().encode(),
            2,
            TEST_UPGRADE.base,
        );

        for i in 0..4 {
            quorum_proposal.proposal.view_number = ViewNumber::new(i);
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            qc.view_number = leaf.view_number();
            qc.data.leaf_commit = Committable::commit(&leaf);
            vid.data.view_number = leaf.view_number();
            da_proposal.data.view_number = leaf.view_number();
            chain.push((leaf.clone(), qc.clone(), vid.clone(), da_proposal.clone()));
        }

        // Add proposals.
        for (_, _, vid, da) in &chain {
            tracing::info!(?da, ?vid, "insert proposal");
            storage.append_da2(da, vid_commitment).await.unwrap();
            storage
                .append_vid(&convert_proposal(vid.clone()))
                .await
                .unwrap();
        }

        // Decide 2 leaves, but fail in event processing.
        let leaf_chain = chain
            .iter()
            .take(2)
            .map(|(leaf, qc, ..)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        tracing::info!("decide with event handling failure");
        storage
            .append_decided_leaves(
                ViewNumber::new(1),
                leaf_chain
                    .iter()
                    .map(|(leaf, qc)| (leaf, CertificatePair::non_epoch_change(qc.clone()))),
                &FailConsumer,
            )
            .await
            .unwrap();
        // No garbage collection should have run.
        for i in 0..4 {
            tracing::info!(i, "check proposal availability");
            assert!(
                storage
                    .load_vid_share(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                storage
                    .load_da_proposal(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        tracing::info!("check anchor leaf updated");
        assert_eq!(
            storage
                .load_anchor_leaf()
                .await
                .unwrap()
                .unwrap()
                .0
                .view_number(),
            ViewNumber::new(1)
        );
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(1)
        );

        // Now decide remaining leaves successfully. We should now garbage collect and process a
        // decide event for all the leaves.
        let consumer = EventCollector::default();
        let leaf_chain = chain
            .iter()
            .skip(2)
            .map(|(leaf, qc, ..)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        tracing::info!("decide successfully");
        storage
            .append_decided_leaves(
                ViewNumber::new(3),
                leaf_chain
                    .iter()
                    .map(|(leaf, qc)| (leaf, CertificatePair::non_epoch_change(qc.clone()))),
                &consumer,
            )
            .await
            .unwrap();
        // Garbage collection should have run.
        for i in 0..4 {
            tracing::info!(i, "check proposal garbage collected");
            assert!(
                storage
                    .load_vid_share(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                storage
                    .load_da_proposal(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        tracing::info!("check anchor leaf updated");
        assert_eq!(
            storage
                .load_anchor_leaf()
                .await
                .unwrap()
                .unwrap()
                .0
                .view_number(),
            ViewNumber::new(3)
        );
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(3)
        );

        // Check decide event.
        tracing::info!("check decide event");
        let leaf_chain = consumer.leaf_chain().await;
        assert_eq!(leaf_chain.len(), 4, "{leaf_chain:#?}");
        for ((leaf, ..), info) in chain.iter().zip(leaf_chain.iter()) {
            assert_eq!(info.leaf, *leaf);
            let decided_vid_share = info.vid_share.as_ref().unwrap();
            assert_eq!(decided_vid_share.view_number(), leaf.view_number());
            assert!(info.leaf.block_payload().is_some());
        }
    }

    /// Splitting a decide into `persist_decided_leaves` (persist only, no events/GC) and a later
    /// `process_decided_events` loses no data: multiple persists can accumulate, and one process
    /// pass at the latest view drains the whole backlog and runs GC.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_deferred_decide_processing<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        // Create a short blockchain (same setup as `test_decide_with_failing_event_consumer`).
        let mut chain = vec![];

        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let leaf: Leaf2 =
            Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;
        let leaf_payload = leaf.block_payload().unwrap();
        let leaf_payload_bytes_arc = leaf_payload.encode();
        let avidm_param = init_avidm_gf2_param(2).unwrap();
        let weights = vec![1u32; 2];
        let ns_table = parse_ns_table(
            leaf_payload.byte_len().as_usize(),
            &leaf_payload.ns_table().encode(),
        );
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&avidm_param, &weights, &leaf_payload_bytes_arc, ns_table)
                .unwrap();

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let mut vid = bls_signed_vid_share(
            AvidmGf2DisperseShare::<SeqTypes> {
                view_number: ViewNumber::new(0),
                payload_commitment,
                share: shares[0].clone(),
                recipient_key: pubkey,
                epoch: Some(EpochNumber::new(0)),
                target_epoch: Some(EpochNumber::new(0)),
                common,
            },
            &privkey,
        );
        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: leaf.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_UPGRADE,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let mut qc =
            QuorumCertificate2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE)
                .await;

        let block_payload_signature =
            BLSPubKey::sign(&privkey, &leaf_payload_bytes_arc, SchemeId::Bls)
                .expect("Failed to sign block payload");
        let mut da_proposal = Proposal {
            data: DaProposal2::<SeqTypes> {
                encoded_transactions: leaf_payload_bytes_arc.clone(),
                metadata: leaf_payload.ns_table().clone(),
                view_number: ViewNumber::new(0),
                epoch: Some(EpochNumber::new(0)),
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            },
            signature: block_payload_signature,
            _pd: Default::default(),
        };

        let vid_commitment = vid_commitment(
            &leaf_payload_bytes_arc,
            &leaf.block_header().metadata().encode(),
            2,
            TEST_UPGRADE.base,
        );

        for i in 0..4 {
            quorum_proposal.proposal.view_number = ViewNumber::new(i);
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            qc.view_number = leaf.view_number();
            qc.data.leaf_commit = Committable::commit(&leaf);
            vid.data.view_number = leaf.view_number();
            da_proposal.data.view_number = leaf.view_number();
            chain.push((leaf.clone(), qc.clone(), vid.clone(), da_proposal.clone()));
        }

        // Per-view artifacts, as persisted at receive time (before any decide).
        for (_, _, vid, da) in &chain {
            storage.append_da2(da, vid_commitment).await.unwrap();
            storage
                .append_vid(&convert_proposal(vid.clone()))
                .await
                .unwrap();
        }

        let consumer = EventCollector::default();

        // Two decides with no processing in between (a lagging/coalescing processor): {0,1}, {2,3}.
        for (from, to) in [(0usize, 2usize), (2, 4)] {
            let leaf_chain = chain
                .iter()
                .take(to)
                .skip(from)
                .map(|(leaf, qc, ..)| (leaf_info(leaf.clone()), qc.clone()))
                .collect::<Vec<_>>();
            storage
                .persist_decided_leaves(
                    leaf_chain
                        .iter()
                        .map(|(leaf, qc)| (leaf, CertificatePair::non_epoch_change(qc.clone()))),
                    vec![],
                    &consumer,
                )
                .await
                .unwrap();
        }

        // Persist-only: leaves saved (anchor advanced), but no events emitted and no GC.
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(3),
            "anchor view should reflect the latest persisted leaf"
        );
        assert!(
            consumer.leaf_chain().await.is_empty(),
            "persist_decided_leaves must not emit decide events"
        );
        for i in 0..4 {
            assert!(
                storage
                    .load_vid_share(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_some(),
                "persist_decided_leaves must not garbage collect VID shares"
            );
            assert!(
                storage
                    .load_da_proposal(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_some(),
                "persist_decided_leaves must not garbage collect DA proposals"
            );
        }

        // A failing consumer propagates the error and leaves the cursor un-advanced: nothing is
        // GC'd and the range is retried below.
        storage
            .process_decided_events(ViewNumber::new(3), &FailConsumer)
            .await
            .unwrap_err();
        for i in 0..4 {
            assert!(
                storage
                    .load_da_proposal(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_some(),
                "a failed process pass must not garbage collect anything"
            );
        }

        // One process pass at the latest view drains the whole backlog, runs GC, and reports the
        // cursor it advanced to.
        let processed = storage
            .process_decided_events(ViewNumber::new(3), &consumer)
            .await
            .unwrap();
        assert_eq!(
            processed,
            Some(ViewNumber::new(3)),
            "process_decided_events should report the highest processed view"
        );

        // All four leaves delivered, with payloads and VID shares reconstructed from storage.
        let leaf_chain = consumer.leaf_chain().await;
        assert_eq!(leaf_chain.len(), 4, "{leaf_chain:#?}");
        for ((leaf, ..), info) in chain.iter().zip(leaf_chain.iter()) {
            assert_eq!(info.leaf, *leaf);
            let decided_vid_share = info.vid_share.as_ref().unwrap();
            assert_eq!(decided_vid_share.view_number(), leaf.view_number());
            assert!(info.leaf.block_payload().is_some());
        }

        // GC ran for the processed range.
        for i in 0..4 {
            assert!(
                storage
                    .load_vid_share(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_none(),
                "process_decided_events should have garbage collected VID shares"
            );
            assert!(
                storage
                    .load_da_proposal(ViewNumber::new(i))
                    .await
                    .unwrap()
                    .is_none(),
                "process_decided_events should have garbage collected DA proposals"
            );
        }

        // Re-processing with nothing new is a no-op.
        let consumer2 = EventCollector::default();
        storage
            .process_decided_events(ViewNumber::new(3), &consumer2)
            .await
            .unwrap();
        assert!(
            consumer2.leaf_chain().await.is_empty(),
            "re-processing an already-drained backlog must emit no events"
        );
        assert_eq!(
            storage.load_anchor_view().await.unwrap(),
            ViewNumber::new(3)
        );
    }

    /// A chain of `n` V6 mock leaves at views `0..n` with real, consecutive block heights (the
    /// other mock chains in this module reuse the genesis header, so every leaf has height 0).
    async fn consecutive_height_chain(n: u64) -> Vec<(Leaf2, QuorumCertificate2<SeqTypes>)> {
        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let genesis_leaf = Leaf2::genesis(
            &ValidatedState::default(),
            &node_state,
            TEST_VERSIONS.test.base,
        )
        .await;
        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: genesis_leaf.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_VERSIONS.test,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let mut qc = QuorumCertificate2::genesis(
            &ValidatedState::default(),
            &node_state,
            TEST_VERSIONS.test,
        )
        .await;

        let mut chain = vec![];
        for i in 0..n {
            quorum_proposal.proposal.view_number = ViewNumber::new(i);
            *quorum_proposal.proposal.block_header.height_mut() = i;
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            qc.view_number = leaf.view_number();
            qc.data.leaf_commit = Committable::commit(&leaf);
            chain.push((leaf, qc.clone()));
        }
        chain
    }

    /// Decide the leaves of `chain` at indices (== views) `range`.
    async fn decide_range<P: TestablePersistence>(
        storage: &P,
        chain: &[(Leaf2, QuorumCertificate2<SeqTypes>)],
        range: std::ops::Range<usize>,
        consumer: &(impl EventConsumer + 'static),
    ) {
        let decided_view = ViewNumber::new(range.end as u64 - 1);
        let leaf_chain = chain[range]
            .iter()
            .map(|(leaf, qc)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        storage
            .append_decided_leaves(
                decided_view,
                leaf_chain
                    .iter()
                    .map(|(leaf, qc)| (leaf, CertificatePair::non_epoch_change(qc.clone()))),
                consumer,
            )
            .await
            .unwrap();
    }

    /// Records the views delivered in decide events, in delivery order.
    #[derive(Clone, Debug, Default)]
    struct DecideViewCollector {
        views: Arc<RwLock<Vec<u64>>>,
    }

    #[async_trait]
    impl EventConsumer for DecideViewCollector {
        async fn handle_event(&self, event: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            // Decide events carry their leaves newest first.
            if let CoordinatorEvent::NewDecide { leaf_infos, .. } = event {
                self.views.write().await.extend(
                    leaf_infos
                        .iter()
                        .rev()
                        .map(|info| info.leaf.view_number().u64()),
                );
            }
            Ok(())
        }
    }

    async fn received_views(consumer: &DecideViewCollector) -> Vec<u64> {
        consumer.views.read().await.clone()
    }

    /// Until a gap-fill decide arrives, event processing holds its cursor at the gap: nothing
    /// past it is delivered, and the pending leaves are neither skipped nor dropped.
    ///
    /// sql-only: the fs backend keeps the pop-oldest cursor and skips gaps (the consumer
    /// re-fetches missing blocks), trading gap-fill delivery for cheap decide passes.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_decide_gap_holds_events<P: TestablePersistence>(#[case] _p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let consumer = DecideViewCollector::default();
        let chain = consecutive_height_chain(5).await;

        decide_range(&storage, &chain, 0..2, &consumer).await;
        assert_eq!(received_views(&consumer).await, vec![0, 1]);

        // Views 3..=4 decide while view 2 is still pending.
        decide_range(&storage, &chain, 3..5, &consumer).await;
        assert_eq!(
            received_views(&consumer).await,
            vec![0, 1],
            "leaves past a height gap must not be delivered before the gap is filled"
        );

        // Nothing was lost: the pending leaves are still in storage...
        assert_eq!(
            storage
                .load_anchor_leaf()
                .await
                .unwrap()
                .unwrap()
                .0
                .view_number(),
            ViewNumber::new(4)
        );

        // ...and re-processing neither skips the gap nor emits duplicates.
        storage
            .process_decided_events(ViewNumber::new(4), &consumer)
            .await
            .unwrap();
        assert_eq!(received_views(&consumer).await, vec![0, 1]);

        // The last delivered leaf stays while the cursor is held there: its height is how the next
        // pass sees the gap.
        assert_eq!(storage.stored_views().await["anchor_leaf2"], [1, 3, 4]);
    }

    /// Once the gap-fill decide arrives, the consumer receives the gap leaf and everything held
    /// up behind it, in order, exactly once each.
    ///
    /// sql-only: see [`test_decide_gap_holds_events`].
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_decide_gap_fill_delivers_all<P: TestablePersistence>(
        #[case] _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let consumer = DecideViewCollector::default();
        let chain = consecutive_height_chain(5).await;

        decide_range(&storage, &chain, 0..2, &consumer).await;
        decide_range(&storage, &chain, 3..5, &consumer).await;
        assert_eq!(received_views(&consumer).await, vec![0, 1]);

        // The gap-fill decide of view 2 arrives.
        decide_range(&storage, &chain, 2..3, &consumer).await;
        // A re-process pass at the watermark must not skip or duplicate anything.
        storage
            .process_decided_events(ViewNumber::new(4), &consumer)
            .await
            .unwrap();

        assert_eq!(
            received_views(&consumer).await,
            vec![0, 1, 2, 3, 4],
            "after the gap fills, every leaf is delivered in order, exactly once"
        );
        assert_eq!(storage.stored_views().await["anchor_leaf2"], [4]);
    }

    fn empty_da_proposal(view: ViewNumber) -> Proposal<SeqTypes, DaProposal2<SeqTypes>> {
        let (_, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let (payload, metadata) = Payload::empty();
        let encoded_transactions = payload.encode();
        let signature = BLSPubKey::sign(&privkey, &encoded_transactions, SchemeId::Bls).unwrap();
        Proposal {
            data: DaProposal2::<SeqTypes> {
                encoded_transactions,
                metadata,
                view_number: view,
                epoch: None,
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            },
            signature,
            _pd: Default::default(),
        }
    }

    /// Stores a DA proposal while the decide of its view goes out without a payload, which is
    /// when the storage worker's write lands if it commits during decide processing.
    #[derive(Debug)]
    struct LateDaWrite<P> {
        storage: Arc<P>,
        da: Proposal<SeqTypes, DaProposal2<SeqTypes>>,
        commitment: VidCommitment,
        written: Arc<RwLock<bool>>,
    }

    #[async_trait]
    impl<P: SequencerPersistence + std::fmt::Debug> EventConsumer for LateDaWrite<P> {
        async fn handle_event(&self, event: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            let CoordinatorEvent::NewDecide { leaf_infos, .. } = event else {
                return Ok(());
            };
            let view = self.da.data.view_number;
            if leaf_infos
                .iter()
                .any(|info| info.leaf.view_number() == view && info.leaf.block_payload().is_none())
            {
                self.storage.append_da2(&self.da, self.commitment).await?;
                *self.written.write().await = true;
            }
            Ok(())
        }
    }

    /// A DA proposal stored after its leaf's decide went out without the payload must survive
    /// decide processing, so the query service can fetch the payload from consensus storage.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_late_da_proposal_survives_decide<P>(#[case] _p: PhantomData<P>)
    where
        P: TestablePersistence + FetchProvider<SeqTypes, PayloadRequest> + std::fmt::Debug,
    {
        let tmp = P::tmp_storage().await;
        let storage = Arc::new(P::connect(&tmp).await);
        let chain = consecutive_height_chain(4).await;
        let on_time = [chain[1].0.view_number(), chain[3].0.view_number()];
        let late = &chain[2].0;
        let commitment = late.block_header().payload_commitment();

        for view in on_time {
            storage
                .append_da2(&empty_da_proposal(view), commitment)
                .await
                .unwrap();
        }
        let consumer = LateDaWrite {
            storage: storage.clone(),
            da: empty_da_proposal(late.view_number()),
            commitment,
            written: Default::default(),
        };
        decide_range(&*storage, &chain, 0..4, &consumer).await;
        assert!(
            *consumer.written.read().await,
            "the decide must go out before the late DA write lands"
        );

        for view in on_time {
            assert!(
                storage.load_da_proposal(view).await.unwrap().is_none(),
                "a DA proposal the decide consumed is still garbage collected: {view:?}"
            );
        }
        assert!(
            storage
                .load_da_proposal(late.view_number())
                .await
                .unwrap()
                .is_some(),
            "a DA proposal that landed after its decide must be kept"
        );
        assert_eq!(
            FetchProvider::fetch(&*storage, PayloadRequest(commitment)).await,
            Some(Payload::empty().0),
            "the query service fetches the late payload from consensus storage"
        );
    }

    type DecidedCert2s = BTreeMap<ViewNumber, Option<Certificate2<SeqTypes>>>;

    /// Records the cert2 of each new-protocol decide event, keyed by its newest leaf's view.
    #[derive(Clone, Debug, Default)]
    struct Cert2Collector {
        cert2s: Arc<RwLock<DecidedCert2s>>,
    }

    #[async_trait]
    impl EventConsumer for Cert2Collector {
        async fn handle_event(&self, event: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            if let CoordinatorEvent::NewDecide {
                leaf_infos, cert2, ..
            } = event
            {
                self.cert2s
                    .write()
                    .await
                    .insert(leaf_infos[0].leaf.view_number(), cert2.clone());
            }
            Ok(())
        }
    }

    /// A decide's cert2 must reach the replayed `NewDecide`, since a single node has no peer to
    /// fetch it from.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_decide_event_carries_cert2_persisted_with_leaves<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let chain = consecutive_height_chain(2).await;
        let (newest, _) = &chain[1];

        let vote_data = Vote2Data {
            leaf_commit: Committable::commit(newest),
            epoch: EpochNumber::new(0),
            block_number: newest.height(),
        };
        let cert2 = Certificate2::new(
            vote_data.clone(),
            vote_data.commit(),
            newest.view_number(),
            None,
            PhantomData,
        );

        let decide = CoordinatorEvent::NewDecide {
            leaf_infos: chain
                .iter()
                .rev()
                .map(|(leaf, _)| leaf_info(leaf.clone()))
                .collect(),
            cert1: chain[1].1.clone(),
            cert2: Some(cert2.clone()),
            boundary_cert2s: vec![],
        };
        storage
            .persist_event(&decide, &NullEventConsumer)
            .await
            .expect("a new-protocol decide is persisted");

        let consumer = Cert2Collector::default();
        storage
            .process_decided_events(newest.view_number(), &consumer)
            .await
            .unwrap();

        assert_eq!(
            consumer.cert2s.read().await.get(&newest.view_number()),
            Some(&Some(cert2))
        );
    }

    /// The cert2 of an epoch's last block is stored with the first proposal of the next epoch,
    /// before either block is decided. A node that restarts in between has it nowhere else, so the
    /// decide of the block must deliver it.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_cert2_stored_before_the_decide_is_delivered<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        use hotshot_new_protocol::storage::NewProtocolStorage;

        let tmp = P::tmp_storage().await;
        let chain = consecutive_height_chain(4).await;
        let boundary = cert2_for(&chain[1].0);
        let newest = cert2_for(&chain[3].0);

        let storage = Arc::new(P::connect(&tmp).await);
        decide_range(&*storage, &chain, 0..1, &NullEventConsumer).await;
        NewProtocolStorage::append_boundary_cert2(
            &storage,
            chain[1].0.view_number(),
            boundary.clone(),
        )
        .await
        .unwrap();
        drop(storage);

        // After the restart, block 3 decides blocks 1 and 2 without a cert2 of their own.
        let storage = P::connect(&tmp).await;
        let leaves = chain[1..]
            .iter()
            .rev()
            .map(|(leaf, qc)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        storage
            .persist_decided_leaves(
                leaves
                    .iter()
                    .map(|(info, qc)| (info, CertificatePair::non_epoch_change(qc.clone()))),
                vec![&newest],
                &NullEventConsumer,
            )
            .await
            .unwrap();
        let consumer = EventCollector::default();
        storage
            .process_decided_events(ViewNumber::new(3), &consumer)
            .await
            .unwrap();

        let cert2s = consumer
            .events
            .read()
            .await
            .iter()
            .filter_map(|event| match event {
                CoordinatorEvent::NewDecide {
                    leaf_infos, cert2, ..
                } => Some((leaf_infos[0].leaf.view_number().u64(), cert2.clone()?)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(cert2s, BTreeMap::from([(1, boundary), (3, newest)]));
    }

    /// Processing that falls behind must still deliver the cert2 of every decide it catches up on.
    /// The cert2 of an epoch's last block is the only proof of that epoch, and storage deletes it
    /// once the event is out.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_decide_backlog_keeps_each_cert2<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let chain = consecutive_height_chain(6).await;

        // Three decides pile up unprocessed: {0, 1} ends at the last block of an epoch, {2, 3} was
        // stored without a cert2, and {4, 5} is the newest.
        let boundary = cert2_for(&chain[1].0);
        let newest = cert2_for(&chain[5].0);
        for (range, cert2s) in [
            (0..2, vec![&boundary]),
            (2..4, vec![]),
            (4..6, vec![&newest]),
        ] {
            let leaves = chain[range]
                .iter()
                .rev()
                .map(|(leaf, qc)| (leaf_info(leaf.clone()), qc.clone()))
                .collect::<Vec<_>>();
            storage
                .persist_decided_leaves(
                    leaves
                        .iter()
                        .map(|(info, qc)| (info, CertificatePair::non_epoch_change(qc.clone()))),
                    cert2s,
                    &NullEventConsumer,
                )
                .await
                .unwrap();
        }

        let consumer = EventCollector::default();
        let processed = storage
            .process_decided_events(ViewNumber::new(5), &consumer)
            .await
            .unwrap();
        assert_eq!(processed, Some(ViewNumber::new(5)));

        let delivered = consumer
            .leaf_chain()
            .await
            .iter()
            .map(|info| info.leaf.view_number().u64())
            .collect::<Vec<_>>();
        assert_eq!(delivered, vec![0, 1, 2, 3, 4, 5]);

        let cert2s = consumer
            .events
            .read()
            .await
            .iter()
            .filter_map(|event| match event {
                CoordinatorEvent::NewDecide {
                    leaf_infos, cert2, ..
                } => Some((leaf_infos[0].leaf.view_number().u64(), cert2.clone()?)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(cert2s, BTreeMap::from([(1, boundary), (5, newest)]));
    }

    /// Once a decide is processed, only its newest leaf is needed, to restart from. The leaves of
    /// earlier decides must not pile up until retention: with post-quantum certificates each takes
    /// megabytes.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>, 1)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>, 1)]
    // The file backend also keeps the leaf it takes for the one already delivered.
    #[case::fs(PhantomData::<crate::persistence::fs::Persistence>, 2)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_processed_decides_keep_only_the_anchor<P: TestablePersistence>(
        #[case] _p: PhantomData<P>,
        #[case] max_leaves: usize,
    ) {
        let tmp = P::tmp_storage().await;
        for (leaf, qc) in consecutive_height_chain(6).await {
            let view = leaf.view_number();
            let cert2 = cert2_for(&leaf);
            let anchor = (leaf.clone(), CertificatePair::non_epoch_change(qc));

            // Each stage starts from what a node that stopped after the previous one left behind.
            let storage = P::connect(&tmp).await;
            append_proposal_of(&storage, &leaf).await;
            append_da_and_vid(&storage, view).await;
            storage
                .persist_decided_leaves(
                    [(&leaf_info(leaf), anchor.1.clone())],
                    vec![&cert2],
                    &NullEventConsumer,
                )
                .await
                .unwrap();
            drop(storage);

            let storage = P::connect(&tmp).await;
            assert_eq!(
                storage.load_anchor_leaf().await.unwrap().as_ref(),
                Some(&anchor)
            );
            storage
                .process_decided_events(view, &NullEventConsumer)
                .await
                .unwrap();
            drop(storage);

            let storage = P::connect(&tmp).await;
            assert_eq!(storage.load_anchor_leaf().await.unwrap(), Some(anchor));
            assert_eq!(storage.load_cert2(view).await.unwrap(), Some(cert2));
            for (table, views) in storage.stored_views().await {
                let max = match table {
                    "anchor_leaf2" | "decided_cert2" => max_leaves,
                    _ => 0,
                };
                assert!(views.len() <= max, "{table} at view {view}: {views:?}");
            }
        }
    }

    /// A pass that fails partway deletes what its consumer took, and nothing else.
    ///
    /// sql-only: the fs backend deletes nothing when a pass fails.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_failed_decide_keeps_what_was_not_consumed<P: TestablePersistence>(
        #[case] _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let consumer = DecideViewCollector::default();
        let chain = consecutive_height_chain(5).await;
        decide_range(&storage, &chain, 0..2, &consumer).await;

        // Each of these has a cert2, so each is an event of its own.
        for (leaf, qc) in &chain[2..] {
            storage
                .persist_decided_leaves(
                    [(
                        &leaf_info(leaf.clone()),
                        CertificatePair::non_epoch_change(qc.clone()),
                    )],
                    vec![&cert2_for(leaf)],
                    &NullEventConsumer,
                )
                .await
                .unwrap();
        }

        let newest = ViewNumber::new(4);
        for (consumer, leaves, cert2s) in [
            // Nothing is consumed, so the leaf of the last decide stays the cursor's.
            (FailAtView(2), vec![1, 2, 3, 4], vec![2, 3, 4]),
            // View 2 is consumed and takes the place of view 1.
            (FailAtView(3), vec![2, 3, 4], vec![2, 3, 4]),
        ] {
            storage
                .process_decided_events(newest, &consumer)
                .await
                .unwrap_err();
            let stored = storage.stored_views().await;
            assert_eq!(stored["anchor_leaf2"], leaves);
            assert_eq!(stored["decided_cert2"], cert2s);
        }

        storage
            .process_decided_events(newest, &consumer)
            .await
            .unwrap();
        assert_eq!(received_views(&consumer).await, vec![0, 1, 3, 4]);
        let stored = storage.stored_views().await;
        assert_eq!(stored["anchor_leaf2"], [4]);
        assert_eq!(stored["decided_cert2"], [4]);
    }

    /// A pass can skip a view whose leaf never came. If consensus stores that leaf while the pass
    /// runs, the pass has not processed it and must not delete it.
    ///
    /// sql-only: the fs backend holds its lock for the whole pass.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::persistence::sql::postgres::Persistence>)]
    #[case::sqlite(PhantomData::<crate::persistence::sql::sqlite::Persistence>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    pub async fn test_decide_keeps_a_leaf_stored_meanwhile<P>(#[case] _p: PhantomData<P>)
    where
        P: TestablePersistence + std::fmt::Debug,
    {
        let tmp = P::tmp_storage().await;
        let storage = Arc::new(P::connect(&tmp).await);
        // Far enough ahead that nothing waits for view 2 any more.
        let newest = 3 + DECIDE_GAP_FILL_HORIZON;
        let chain = consecutive_height_chain(newest + 1).await;
        decide_range(&*storage, &chain, 0..2, &NullEventConsumer).await;
        for view in [newest, 3] {
            persist_leaf(&*storage, &chain[view as usize]).await;
        }

        let consumer = LateLeafWrite {
            storage: storage.clone(),
            late: chain[2].clone(),
        };
        storage
            .process_decided_events(ViewNumber::new(newest), &consumer)
            .await
            .unwrap();
        assert_eq!(storage.stored_views().await["anchor_leaf2"], [2, 3, newest]);
    }

    async fn persist_leaf<P: SequencerPersistence>(
        storage: &P,
        (leaf, qc): &(Leaf2, QuorumCertificate2<SeqTypes>),
    ) {
        storage
            .persist_decided_leaves(
                [(
                    &leaf_info(leaf.clone()),
                    CertificatePair::non_epoch_change(qc.clone()),
                )],
                vec![],
                &NullEventConsumer,
            )
            .await
            .unwrap();
    }

    /// Stores the leaf `late` during each decide event.
    #[derive(Debug)]
    struct LateLeafWrite<P> {
        storage: Arc<P>,
        late: (Leaf2, QuorumCertificate2<SeqTypes>),
    }

    #[async_trait]
    impl<P: SequencerPersistence + std::fmt::Debug> EventConsumer for LateLeafWrite<P> {
        async fn handle_event(&self, _: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            persist_leaf(&*self.storage, &self.late).await;
            Ok(())
        }
    }

    /// Takes every decide event up to the one with the leaf of this view.
    #[derive(Clone, Copy, Debug)]
    struct FailAtView(u64);

    #[async_trait]
    impl EventConsumer for FailAtView {
        async fn handle_event(&self, event: &CoordinatorEvent<SeqTypes>) -> anyhow::Result<()> {
            if let CoordinatorEvent::NewDecide { leaf_infos, .. } = event {
                ensure!(
                    leaf_infos
                        .iter()
                        .all(|info| info.leaf.view_number().u64() != self.0),
                    "mock error injection"
                );
            }
            Ok(())
        }
    }

    /// Stores what a node has of the block at `leaf`'s view before it is decided: the proposal and
    /// an epoch's state cert.
    async fn append_proposal_of<P: TestablePersistence>(storage: &P, leaf: &Leaf2) {
        let view = leaf.view_number();
        let (_, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        storage
            .append_quorum_proposal2(&Proposal {
                data: QuorumProposalWrapper {
                    proposal: QuorumProposal2 {
                        block_header: leaf.block_header().clone(),
                        view_number: view,
                        justify_qc: leaf.justify_qc().clone(),
                        upgrade_certificate: None,
                        view_change_evidence: None,
                        next_drb_result: None,
                        next_epoch_justify_qc: None,
                        epoch: None,
                        state_cert: None,
                    },
                },
                signature: BLSPubKey::sign(&privkey, &[], SchemeId::Bls).unwrap(),
                _pd: Default::default(),
            })
            .await
            .unwrap();
        storage
            .add_state_cert(LightClientStateUpdateCertificateV2 {
                epoch: EpochNumber::new(view.u64()),
                light_client_state: LightClientState {
                    view_number: view.u64(),
                    ..Default::default()
                },
                next_stake_table_state: StakeTableState::default(),
                signatures: vec![],
                auth_root: Default::default(),
            })
            .await
            .unwrap();
    }

    async fn append_da_and_vid<P: TestablePersistence>(storage: &P, view: ViewNumber) {
        let da = empty_da_proposal(view);
        let payload = Payload::empty().0;
        let bytes = payload.encode();
        let ns_table = parse_ns_table(payload.byte_len().as_usize(), &payload.ns_table().encode());
        let param = init_avidm_gf2_param(2).unwrap();
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&param, &[1, 1], &bytes, ns_table).unwrap();
        let (recipient_key, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let share = AvidmGf2DisperseShare::<SeqTypes> {
            view_number: view,
            payload_commitment,
            share: shares[0].clone(),
            recipient_key,
            epoch: None,
            target_epoch: None,
            common,
        };
        storage
            .append_da2(&da, VidCommitment::V2(payload_commitment))
            .await
            .unwrap();
        storage
            .append_vid(&convert_proposal(bls_signed_vid_share(share, &privkey)))
            .await
            .unwrap();
    }

    /// Leaves pile up behind a consumer that is down. They must not all be read at once when it is
    /// back.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_decide_backlog_is_read_in_batches<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        let chain = consecutive_height_chain(100).await;
        for (leaf, qc) in &chain {
            storage
                .persist_decided_leaves(
                    [(
                        &leaf_info(leaf.clone()),
                        CertificatePair::non_epoch_change(qc.clone()),
                    )],
                    vec![],
                    &NullEventConsumer,
                )
                .await
                .unwrap();
        }

        let consumer = EventCollector::default();
        let processed = storage
            .process_decided_events(ViewNumber::new(99), &consumer)
            .await
            .unwrap();
        assert_eq!(processed, Some(ViewNumber::new(99)));

        let delivered = consumer
            .leaf_chain()
            .await
            .iter()
            .map(|info| info.leaf.view_number().u64())
            .collect::<Vec<_>>();
        assert_eq!(delivered, (0..100).collect::<Vec<_>>());
        for event in consumer.events.read().await.iter() {
            let CoordinatorEvent::NewDecide { leaf_infos, .. } = event else {
                panic!("unexpected event: {event:?}");
            };
            assert!(leaf_infos.len() <= 32, "{} leaves", leaf_infos.len());
        }
        assert_eq!(storage.stored_views().await["anchor_leaf2"], [99]);
    }

    /// Nothing is consumed while the consumer fails, so only retention bounds the storage.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_failed_decides_are_pruned_to_retention<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) {
        let tmp = P::tmp_storage().await;
        let mut options = P::options(&tmp);
        options.set_view_retention(2);
        let storage = options.create().await.unwrap();

        for (leaf, qc) in consecutive_height_chain(6).await {
            let view = leaf.view_number();
            storage
                .append_da2(&empty_da_proposal(view), leaf.payload_commitment())
                .await
                .unwrap();
            storage
                .persist_decided_leaves(
                    [(&leaf_info(leaf), CertificatePair::non_epoch_change(qc))],
                    vec![],
                    &NullEventConsumer,
                )
                .await
                .unwrap();
            storage
                .process_decided_events(view, &FailConsumer)
                .await
                .unwrap_err();
        }

        let mut kept = vec![];
        for view in 0..6 {
            let da = storage.load_da_proposal(ViewNumber::new(view)).await;
            if da.unwrap().is_some() {
                kept.push(view);
            }
        }
        assert_eq!(kept, [3, 4, 5]);

        // What is left is still delivered once the consumer is back. The file backend takes its
        // oldest leaf for one it already delivered, so it may start one leaf later.
        let consumer = EventCollector::default();
        storage
            .process_decided_events(ViewNumber::new(5), &consumer)
            .await
            .unwrap();
        let delivered = consumer
            .leaf_chain()
            .await
            .iter()
            .map(|info| info.leaf.view_number().u64())
            .collect::<Vec<_>>();
        assert!([3, 4, 5].ends_with(&delivered), "{delivered:?}");
        assert!(delivered.ends_with(&[4, 5]), "{delivered:?}");
    }

    fn cert2_for(leaf: &Leaf2) -> Certificate2<SeqTypes> {
        let data = Vote2Data {
            leaf_commit: Committable::commit(leaf),
            epoch: EpochNumber::new(1),
            block_number: leaf.height(),
        };
        Certificate2::new(
            data.clone(),
            data.commit(),
            leaf.view_number(),
            None,
            PhantomData,
        )
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_pruning<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;

        let mut options = P::options(&tmp);
        options.set_view_retention(1);
        let storage = options.create().await.unwrap();

        // Add some "old" data, from view 0.
        let leaf = Leaf::genesis(
            &ValidatedState::default(),
            &NodeState::mock(),
            MOCK_UPGRADE.base,
        )
        .await;
        let leaf_payload = leaf.block_payload().unwrap();
        let leaf_payload_bytes_arc = leaf_payload.encode();
        let avidm_param = init_avidm_param(2).unwrap();
        let weights = vec![1u32; 2];

        let ns_table = parse_ns_table(
            leaf_payload.byte_len().as_usize(),
            &leaf_payload.ns_table().encode(),
        );
        let (payload_commitment, shares) =
            AvidMScheme::ns_disperse(&avidm_param, &weights, &leaf_payload_bytes_arc, ns_table)
                .unwrap();

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let vid_share = convert_proposal(bls_signed_vid_share(
            AvidMDisperseShare::<SeqTypes> {
                view_number: ViewNumber::new(0),
                payload_commitment,
                share: shares[0].clone(),
                recipient_key: pubkey,
                epoch: None,
                target_epoch: None,
                common: avidm_param,
            },
            &privkey,
        ));

        let quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: leaf.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate::genesis(
                    &ValidatedState::default(),
                    &NodeState::mock(),
                    TEST_VERSIONS.test,
                )
                .await
                .to_qc2(),
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let quorum_proposal_signature = BLSPubKey::sign(
            &privkey,
            &bincode::serialize(&quorum_proposal).unwrap(),
            SchemeId::Bls,
        )
        .expect("Failed to sign quorum proposal");
        let quorum_proposal = Proposal {
            data: quorum_proposal,
            signature: quorum_proposal_signature,
            _pd: Default::default(),
        };

        let block_payload_signature =
            BLSPubKey::sign(&privkey, &leaf_payload_bytes_arc, SchemeId::Bls)
                .expect("Failed to sign block payload");
        let da_proposal = Proposal {
            data: DaProposal2::<SeqTypes> {
                encoded_transactions: leaf_payload_bytes_arc,
                metadata: leaf_payload.ns_table().clone(),
                view_number: ViewNumber::new(0),
                epoch: None,
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            },
            signature: block_payload_signature,
            _pd: Default::default(),
        };

        let leaf2: Leaf2 = leaf.clone().into();
        let vote_data = Vote2Data {
            leaf_commit: leaf2.commit(),
            epoch: EpochNumber::new(0),
            block_number: leaf2.height(),
        };
        let cert2 = Certificate2::new(
            vote_data.clone(),
            vote_data.commit(),
            ViewNumber::new(0),
            None,
            PhantomData,
        );

        storage
            .append_da2(&da_proposal, VidCommitment::V1(payload_commitment))
            .await
            .unwrap();
        storage.append_vid(&vid_share).await.unwrap();
        storage
            .append_quorum_proposal2(&quorum_proposal)
            .await
            .unwrap();
        storage
            .append_cert2(ViewNumber::new(0), cert2)
            .await
            .unwrap();

        // Decide a newer view, view 1.
        storage
            .append_decided_leaves(ViewNumber::new(1), [], &NullEventConsumer)
            .await
            .unwrap();

        // The old data is not more than the retention period (1 view) old, so it should not be
        // GCed.
        assert_eq!(
            storage
                .load_da_proposal(ViewNumber::new(0))
                .await
                .unwrap()
                .unwrap(),
            da_proposal
        );
        assert_eq!(
            storage
                .load_vid_share(ViewNumber::new(0))
                .await
                .unwrap()
                .unwrap(),
            vid_share
        );
        assert_eq!(
            storage
                .load_quorum_proposal(ViewNumber::new(0))
                .await
                .unwrap(),
            quorum_proposal
        );
        assert!(
            storage
                .load_cert2(ViewNumber::new(0))
                .await
                .unwrap()
                .is_some()
        );

        // Decide an even newer view, triggering GC of the old data.
        storage
            .append_decided_leaves(ViewNumber::new(2), [], &NullEventConsumer)
            .await
            .unwrap();
        assert!(
            storage
                .load_da_proposal(ViewNumber::new(0))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            storage
                .load_vid_share(ViewNumber::new(0))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            storage
                .load_quorum_proposal(ViewNumber::new(0))
                .await
                .is_err()
        );
        assert!(
            storage
                .load_cert2(ViewNumber::new(0))
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn assert_events_eq<P: TestablePersistence>(
        persistence: &P,
        block: u64,
        stake_table_fetcher: &Fetcher,
        l1_client: &L1Client,
        stake_table_contract: Address,
    ) -> anyhow::Result<()> {
        // Load persisted events
        let (stored_l1, events) = persistence.load_events(0, block).await?;
        assert!(!events.is_empty());
        assert!(stored_l1.is_some());
        assert!(events.iter().all(|((l1_block, _), _)| *l1_block <= block));
        // Fetch events directly from the contract and compare with persisted data
        let contract_events = Fetcher::fetch_events_from_contract(
            l1_client.clone(),
            stake_table_contract,
            None,
            block,
        )
        .await?;
        assert_eq!(
            contract_events, events,
            "Events from contract and persistence do not match"
        );

        // Fetch events from stake table fetcher and compare with persisted data
        let fetched_events = stake_table_fetcher
            .fetch_and_store_stake_table_events(stake_table_contract, block)
            .await?;
        assert_eq!(fetched_events, events);

        Ok(())
    }

    // test for validating stake table event fetching from persistence,
    // ensuring that persisted data matches the on-chain events and that event fetcher work correctly.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_stake_table_fetching_from_persistence<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let epoch_height = 20;

        let network_config = TestConfigBuilder::default()
            .epoch_height(epoch_height)
            .build();

        let anvil_provider = network_config.anvil().unwrap();

        let query_service_port =
            reserve_tcp_port().expect("OS should have ephemeral ports available");
        let query_api_options = Options::with_port(query_service_port);

        const NODE_COUNT: usize = 2;

        let storage = join_all((0..NODE_COUNT).map(|_| P::tmp_storage())).await;
        let persistence_options: [_; NODE_COUNT] = storage
            .iter()
            .map(P::options)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();

        let persistence = persistence_options[0].clone().create().await.unwrap();

        let l1_url = network_config.l1_url();

        let testnet_config = TestNetworkConfigBuilder::with_num_nodes()
            .api_config(query_api_options)
            .network_config(network_config.clone())
            .persistences(persistence_options.clone())
            .build();

        //start the network
        let test_network = TestNetwork::new(testnet_config, TEST_UPGRADE).await;

        let client: Client<ClientErr, SequencerApiVersion> = Client::new(
            format!("http://localhost:{query_service_port}")
                .parse()
                .unwrap(),
        );
        client.connect(None).await;
        tracing::info!(query_service_port, "server running");

        // wait until we enter in epoch 3
        let _initial_blocks = client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(40)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        // Load initial persisted events and validate they exist.
        let membership_coordinator = test_network.server.node_state().coordinator;

        let l1_client = L1Client::new(vec![l1_url]).unwrap();
        let node_state = test_network.server.node_state();
        let chain_config = node_state.chain_config;
        let stake_table_contract = chain_config.stake_table_contract.unwrap();

        let current_membership = membership_coordinator.membership();
        {
            let membership_state = current_membership;
            let stake_table_fetcher = membership_state.fetcher();

            let block1 = anvil_provider
                .get_block_number()
                .await
                .expect("latest l1 block");

            assert_events_eq(
                &persistence,
                block1,
                stake_table_fetcher,
                &l1_client,
                stake_table_contract,
            )
            .await?;
        }
        let _epoch_4_blocks = client
            .socket("availability/stream/blocks/0")
            .subscribe::<BlockQueryData<SeqTypes>>()
            .await
            .unwrap()
            .take(65)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let block2 = anvil_provider
            .get_block_number()
            .await
            .expect("latest l1 block");

        {
            let membership_state = current_membership;
            let stake_table_fetcher = membership_state.fetcher();

            assert_events_eq(
                &persistence,
                block2,
                stake_table_fetcher,
                &l1_client,
                stake_table_contract,
            )
            .await?;
        }
        Ok(())
    }

    /// Nodes still read the whole event history of mainnet's stake table contract, which went from
    /// V1 to V2 to V3 as the v4 chain's did.
    #[rstest::rstest]
    #[case::postgres(PhantomData::<crate::api::sql::postgres::DataSource>)]
    #[case::sqlite(PhantomData::<crate::api::sql::sqlite::DataSource>)]
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_legacy_stake_table_events<D>(#[case] _d: PhantomData<D>) -> anyhow::Result<()>
    where
        D: TestableSqlDataSource,
        <D::Options as PersistenceOptions>::Persistence: TestablePersistence,
    {
        let chain = LegacyChain::load("v4")?;
        let replay = chain.replay::<D>().await?;
        let node_state = replay.node.node_state();
        let contract = node_state.chain_config.stake_table_contract.unwrap();
        let l1_client = L1Client::new(vec![replay.l1.endpoint_url()])?;
        let block = l1_client.provider.get_block_number().await?;
        let membership = node_state.coordinator.membership();

        assert_events_eq(
            &replay.persistence().await?,
            block,
            membership.fetcher(),
            &l1_client,
            contract,
        )
        .await?;

        let (_, events) = replay.persistence().await?.load_events(0, block).await?;
        let has = |f: fn(&StakeTableEvent) -> bool| events.iter().any(|(_, event)| f(event));
        ensure!(
            has(|e| matches!(e, StakeTableEvent::Register(_))),
            "V1 registrations"
        );
        ensure!(
            has(|e| matches!(e, StakeTableEvent::CommissionUpdate(_))),
            "V2 commissions"
        );
        ensure!(
            has(|e| matches!(e, StakeTableEvent::X25519KeyUpdate(_))),
            "V3 network config"
        );
        Ok(())
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_stake_table_background_fetching<P: TestablePersistence>(
        #[values(
            StakeTableContractVersion::V1,
            StakeTableContractVersion::V2,
            StakeTableContractVersion::V3
        )]
        stake_table_version: StakeTableContractVersion,
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        use espresso_types::v0_3::ChainConfig;
        use hotshot_contract_adapter::stake_table::StakeTableContractVersion;

        let blocks_per_epoch = 10;

        let network_config = TestConfigBuilder::<1>::default()
            .epoch_height(blocks_per_epoch)
            .build();

        let anvil_provider = network_config.anvil().unwrap();

        let (genesis_state, genesis_stake) = light_client_genesis_from_stake_table(
            &network_config.hotshot_config().hotshot_stake_table(),
            STAKE_TABLE_CAPACITY_FOR_TEST,
        )
        .unwrap();

        let (_, priv_keys): (Vec<_>, Vec<_>) = (0..20)
            .map(|i| <PubKey as SignatureKey>::generated_from_seed_indexed([1; 32], i as u64))
            .unzip();
        let state_key_pairs = (0..20)
            .map(|i| StateKeyPair::generate_from_seed_indexed([2; 32], i as u64))
            .collect::<Vec<_>>();

        let validators = staking_priv_keys(&priv_keys, &state_key_pairs, &[], 20);

        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(network_config.signer().clone()))
            .connect_http(network_config.l1_url().clone());

        let mut contracts = Contracts::new();
        let args = DeployerArgsBuilder::default()
            .deployer(deployer.clone())
            .rpc_url(network_config.l1_url().clone())
            .mock_light_client(true)
            .genesis_lc_state(genesis_state)
            .genesis_st_state(genesis_stake)
            .blocks_per_epoch(blocks_per_epoch)
            .epoch_start_block(1)
            .exit_escrow_period(U256::from(max(
                blocks_per_epoch * 15 + 100,
                DEFAULT_EXIT_ESCROW_PERIOD_SECONDS,
            )))
            .multisig_pauser(network_config.signer().address())
            .token_name("Espresso".to_string())
            .token_symbol("ESP".to_string())
            .initial_token_supply(U256::from(3590000000u64))
            .ops_timelock_delay(U256::from(0))
            .ops_timelock_admin(network_config.signer().address())
            .ops_timelock_proposers(vec![network_config.signer().address()])
            .ops_timelock_executors(vec![network_config.signer().address()])
            .safe_exit_timelock_delay(U256::from(10))
            .safe_exit_timelock_admin(network_config.signer().address())
            .safe_exit_timelock_proposers(vec![network_config.signer().address()])
            .safe_exit_timelock_executors(vec![network_config.signer().address()])
            .build()
            .unwrap();

        match stake_table_version {
            StakeTableContractVersion::V1 => args.deploy_to_stake_table_v1(&mut contracts).await,
            StakeTableContractVersion::V2 => args.deploy_to_stake_table_v2(&mut contracts).await,
            StakeTableContractVersion::V3 => args.deploy_to_stake_table_v3(&mut contracts).await,
            StakeTableContractVersion::V4 => Err(anyhow::anyhow!(
                "deploying StakeTableV4 is not supported yet"
            )),
        }
        .expect("contracts deployed");

        let st_addr = contracts
            .address(Contract::StakeTableProxy)
            .expect("StakeTableProxy deployed");
        let l1_url = network_config.l1_url().clone();

        let mut planned_txns = StakingTransactions::create(
            l1_url.clone(),
            &deployer,
            st_addr,
            validators,
            None,
            DelegationConfig::MultipleDelegators,
        )
        .await
        .expect("stake table setup failed");

        planned_txns
            .apply_prerequisites()
            .await
            .expect("prerequisites failed");

        // Ensure we have at least one stake table affecting transaction
        planned_txns.apply_one().await.expect("send tx failed");

        // new block every 1s
        anvil_provider
            .anvil_set_interval_mining(1)
            .await
            .expect("interval mining");

        // spawn a separate task
        // this is going to keep registering validators and multiple delegators
        // the interval mining is set to 1s so each transaction finalization would take atleast 1s
        spawn({
            async move {
                {
                    while let Some(receipt) =
                        planned_txns.apply_one().await.expect("send tx failed")
                    {
                        tracing::debug!(?receipt, "transaction finalized");
                    }
                }
            }
        });

        let storage = P::tmp_storage().await;
        let persistence = P::options(&storage).create().await.unwrap();

        let l1_client = L1ClientOptions {
            stake_table_update_interval: Duration::from_secs(7),
            l1_retry_delay: Duration::from_millis(10),
            l1_events_max_block_range: std::num::NonZeroU64::new(10000).unwrap(),
            ..Default::default()
        }
        .connect(vec![l1_url])
        .unwrap();
        l1_client.spawn_tasks().await;

        let fetcher = Fetcher::new(
            Arc::new(NullStateCatchup::default()),
            Arc::new(Mutex::new(persistence.clone())),
            l1_client.clone(),
            ChainConfig {
                stake_table_contract: Some(st_addr),
                base_fee: 0.into(),
                ..Default::default()
            },
        );

        // sleep so that we have enough events
        sleep(Duration::from_secs(20)).await;

        fetcher.spawn_update_loop().await;
        let mut prev_l1_block = 0;
        let mut prev_events_len = 0;
        for _i in 0..10 {
            // Wait for more than update interval to assert that persistence was updated
            // L1 update interval is 7s in this test

            tokio::time::sleep(std::time::Duration::from_secs(8)).await;

            let block = anvil_provider
                .get_block_number()
                .await
                .expect("latest l1 block");

            let (read_offset, persisted_events) = persistence.load_events(0, block).await?;
            let read_offset = read_offset.unwrap();
            let l1_block = match read_offset {
                EventsPersistenceRead::Complete => block,
                EventsPersistenceRead::UntilL1Block(block) => block,
            };

            tracing::info!("{l1_block:?}, persistence events = {persisted_events:?}.");
            assert!(persisted_events.len() > prev_events_len);

            assert!(l1_block > prev_l1_block, "events not updated");

            let contract_events =
                Fetcher::fetch_events_from_contract(l1_client.clone(), st_addr, None, l1_block)
                    .await?;
            assert_eq!(persisted_events, contract_events);

            prev_l1_block = l1_block;
            prev_events_len = persisted_events.len();
        }

        Ok(())
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_prefetch_stake_table_events<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        use espresso_types::v0_3::ChainConfig;

        let network_config = TestConfigBuilder::<1>::default().build();

        let (_, priv_keys): (Vec<_>, Vec<_>) = (0..1)
            .map(|i| <PubKey as SignatureKey>::generated_from_seed_indexed([1; 32], i as u64))
            .unzip();
        let state_key_pairs = (0..1)
            .map(|i| StateKeyPair::generate_from_seed_indexed([2; 32], i as u64))
            .collect::<Vec<_>>();
        let validators = staking_priv_keys(&priv_keys, &state_key_pairs, &[], 1);

        let (st_addr, mut planned_txns) = deploy_stake_table_v3(&network_config, validators).await;
        // At least one stake-table-affecting event, so the "no events yet" and
        // "events prefetched" states are distinguishable.
        planned_txns
            .apply_one()
            .await
            .expect("send tx failed")
            .expect("at least one registration transaction is queued");

        let storage = P::tmp_storage().await;
        let persistence = P::options(&storage).create().await.unwrap();

        let l1_client = L1ClientOptions {
            l1_retry_delay: Duration::from_millis(10),
            ..Default::default()
        }
        .connect(vec![network_config.l1_url().clone()])
        .unwrap();
        l1_client.spawn_tasks().await;

        let fetcher = Fetcher::new(
            Arc::new(NullStateCatchup::default()),
            Arc::new(Mutex::new(persistence.clone())),
            l1_client.clone(),
            ChainConfig {
                stake_table_contract: Some(st_addr),
                base_fee: 0.into(),
                ..Default::default()
            },
        );

        let (offset, events) = persistence.load_events(0, 0).await?;
        assert_eq!(offset, None);
        assert!(events.is_empty());

        let finalized = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(finalized) = l1_client.snapshot().await.finalized {
                    return finalized;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("l1 client finalized a block");

        prefetch_stake_table_events(&fetcher, &l1_client, &finalized, Some(st_addr)).await?;

        assert_events_eq(
            &persistence,
            finalized.number,
            &fetcher,
            &l1_client,
            st_addr,
        )
        .await?;
        let (offset, _) = persistence.load_events(0, finalized.number).await?;
        assert_eq!(offset, Some(EventsPersistenceRead::Complete));

        // A pre-epoch chain has no stake table contract and must not block startup.
        tokio::time::timeout(
            Duration::from_secs(5),
            prefetch_stake_table_events(&Fetcher::mock(), &l1_client, &finalized, None),
        )
        .await
        .expect("prefetch without a contract must return immediately")?;

        Ok(())
    }

    /// A store that a release without the StakeTableV4 events took past one of them is scanned
    /// again, once, and ends as the store of a node that read the event the first time.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_rescan_skipped_stake_table_events<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        rescan_skipped_stake_table_events::<P>(V4Upgrade::Initialized).await
    }

    /// The StakeTableV4 functions work from the upgrade on, before `initializeV4` is called, so
    /// an event can come before `Initialized(4)`. A rescan that started there would miss it and
    /// record the store as complete.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_rescan_stake_table_event_emitted_before_initialize_v4() -> anyhow::Result<()> {
        rescan_skipped_stake_table_events::<crate::persistence::fs::Persistence>(
            V4Upgrade::InitializedLater,
        )
        .await
    }

    /// When the owner calls `initializeV4`: with the upgrade, or after the first StakeTableV4
    /// event.
    #[derive(Clone, Copy)]
    enum V4Upgrade {
        Initialized,
        InitializedLater,
    }

    async fn rescan_skipped_stake_table_events<P: TestablePersistence>(
        upgrade: V4Upgrade,
    ) -> anyhow::Result<()> {
        let network_config = TestConfigBuilder::<1>::default().build();
        let (_, priv_keys): (Vec<_>, Vec<_>) = (0..1)
            .map(|i| <PubKey as SignatureKey>::generated_from_seed_indexed([1; 32], i as u64))
            .unzip();
        let state_key_pairs = (0..1)
            .map(|i| StateKeyPair::generate_from_seed_indexed([2; 32], i as u64))
            .collect::<Vec<_>>();
        let validators = staking_priv_keys(&priv_keys, &state_key_pairs, &[], 1);
        let validator = validators[0].signer.address();
        let (st_addr, mut planned_txns) = deploy_stake_table_v3(&network_config, validators).await;
        planned_txns.apply_all().await?;
        let l1_client = L1ClientOptions {
            l1_retry_delay: Duration::from_millis(10),
            ..Default::default()
        }
        .connect(vec![network_config.l1_url()])?;

        // The contract is not a StakeTableV4 yet: the blocks scanned hold none of its events.
        let v3_block = l1_client.provider.get_block_number().await?;
        let v3_events =
            Fetcher::fetch_events_from_contract(l1_client.clone(), st_addr, None, v3_block).await?;
        let tmp = P::tmp_storage().await;
        let not_upgraded = store_of_older_release::<P>(&tmp, v3_block, v3_events.clone()).await?;
        let events = fetcher(&not_upgraded, &l1_client, st_addr)
            .fetch_and_store_stake_table_events(st_addr, v3_block)
            .await?;
        assert_eq!(events, v3_events);
        assert_eq!(
            not_upgraded.load_events_scan().await?,
            current_scan(v3_block)
        );

        // An L1 provider behind the cursor has not seen what the contract became by then. Its
        // StakeTableV3 does not say that the blocks scanned hold no StakeTableV4 event.
        let ahead_of_l1 = v3_block + 1000;
        let tmp = P::tmp_storage().await;
        let scanned_ahead =
            store_of_older_release::<P>(&tmp, ahead_of_l1, v3_events.clone()).await?;
        let lagging_l1 = gives_up_at_once(network_config.l1_url())?;
        assert_failed_rescan_keeps_the_store(
            &scanned_ahead,
            &lagging_l1,
            st_addr,
            ahead_of_l1,
            &v3_events,
        )
        .await?;

        let to_block = upgrade_to_v4_and_update_slh_dsa_key(
            &network_config,
            &planned_txns,
            st_addr,
            validator,
            upgrade,
        )
        .await?;
        let tmp = P::tmp_storage().await;
        let fresh = P::options(&tmp).create().await?;
        let fresh_events = fetcher(&fresh, &l1_client, st_addr)
            .fetch_and_store_stake_table_events(st_addr, to_block)
            .await?;
        let without_v4: Vec<_> = fresh_events
            .iter()
            .filter(|(_, event)| !matches!(event, StakeTableEvent::SlhDsaKeyUpdate(_)))
            .cloned()
            .collect();
        assert_eq!(without_v4.len() + 1, fresh_events.len());
        assert_ne!(
            stake_table_hash(&fresh_events)?,
            stake_table_hash(&without_v4)?
        );
        let tmp = P::tmp_storage().await;
        let old = store_of_older_release::<P>(&tmp, to_block, without_v4.clone()).await?;

        let unreachable_l1 = unreachable_l1()?;
        assert_failed_rescan_keeps_the_store(&old, &unreachable_l1, st_addr, to_block, &without_v4)
            .await?;
        assert_rescanned_once(&old, &fresh, &l1_client, st_addr, to_block).await
    }

    /// A rescan that `l1_client` does not answer gives up as the fetch does, by a panic once the
    /// retries are spent. The store is as it was, to be scanned again.
    async fn assert_failed_rescan_keeps_the_store<P: TestablePersistence>(
        old: &P,
        l1_client: &L1Client,
        st_addr: Address,
        to_block: u64,
        stored: &[(EventKey, StakeTableEvent)],
    ) -> anyhow::Result<()> {
        let rescan = fetcher(old, l1_client, st_addr);
        let failed = std::panic::AssertUnwindSafe(
            rescan.fetch_and_store_stake_table_events(st_addr, to_block),
        )
        .catch_unwind()
        .await;
        assert!(failed.is_err());

        let scan = EventsScan {
            last_l1_block: to_block,
            event_set: 1,
        };
        assert_eq!(old.load_events_scan().await?, Some(scan));
        assert_eq!(old.load_events(0, to_block).await?.1, stored);
        Ok(())
    }

    /// The rescan leaves `old` as the store of `fresh`, a node that read every event the first
    /// time. The next start does not scan again: it needs no L1.
    async fn assert_rescanned_once<P: TestablePersistence>(
        old: &P,
        fresh: &P,
        l1_client: &L1Client,
        st_addr: Address,
        to_block: u64,
    ) -> anyhow::Result<()> {
        let events = fetcher(old, l1_client, st_addr)
            .fetch_and_store_stake_table_events(st_addr, to_block)
            .await?;
        let fresh_events = fresh.load_events(0, to_block).await?;
        assert_eq!(events, fresh_events.1);
        assert_eq!(old.load_events(0, to_block).await?, fresh_events);
        assert_eq!(old.load_events_scan().await?, current_scan(to_block));
        assert_eq!(
            old.load_events_scan().await?,
            fresh.load_events_scan().await?
        );

        let events = fetcher(old, &unreachable_l1()?, st_addr)
            .fetch_and_store_stake_table_events(st_addr, to_block)
            .await?;
        assert_eq!(events, fresh_events.1);
        Ok(())
    }

    fn fetcher<P: TestablePersistence>(
        persistence: &P,
        l1_client: &L1Client,
        st_addr: Address,
    ) -> Fetcher {
        Fetcher::new(
            Arc::new(NullStateCatchup::default()),
            Arc::new(Mutex::new(persistence.clone())),
            l1_client.clone(),
            espresso_types::v0_3::ChainConfig {
                stake_table_contract: Some(st_addr),
                base_fee: 0.into(),
                ..Default::default()
            },
        )
    }

    /// An L1 client that nothing answers and that does not retry.
    fn unreachable_l1() -> anyhow::Result<L1Client> {
        let nothing_listens = format!("http://localhost:{}", reserve_tcp_port()?);
        gives_up_at_once(nothing_listens.parse()?)
    }

    /// An L1 client of `url` that does not retry.
    fn gives_up_at_once(url: Url) -> anyhow::Result<L1Client> {
        L1ClientOptions {
            l1_retry_delay: Duration::from_millis(10),
            l1_events_max_retry_duration: Duration::ZERO,
            ..Default::default()
        }
        .connect(vec![url])
    }

    /// The scan of a store that covers the current event set up to `last_l1_block`.
    fn current_scan(last_l1_block: u64) -> Option<EventsScan> {
        Some(EventsScan {
            last_l1_block,
            event_set: Fetcher::EVENT_SET_VERSION,
        })
    }

    fn stake_table_hash(
        events: &[(EventKey, StakeTableEvent)],
    ) -> anyhow::Result<espresso_types::StakeTableHash> {
        let events = events.iter().map(|(_, event)| event.clone());
        Ok(validators_from_l1_events(events)?.1)
    }

    /// A store as a release that knew the first event set left it: `events`, scanned to
    /// `to_block`.
    async fn store_of_older_release<P: TestablePersistence>(
        tmp: &P::Storage,
        to_block: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<P> {
        let persistence = P::options(tmp).create().await?;
        persistence.store_events(to_block, events).await?;
        persistence.store_rescanned_events(1, vec![]).await?;
        Ok(persistence)
    }

    /// Upgrade the stake table to StakeTableV4, which the deployer cannot do yet, and have
    /// `validator` register an SLH-DSA key. Returns the last L1 block this takes.
    async fn upgrade_to_v4_and_update_slh_dsa_key<const N: usize>(
        network_config: &TestConfig<N>,
        planned_txns: &StakingTransactions<HttpProviderWithWallet>,
        st_addr: Address,
        validator: Address,
        upgrade: V4Upgrade,
    ) -> anyhow::Result<u64> {
        let owner = ProviderBuilder::new()
            .wallet(EthereumWallet::from(network_config.signer().clone()))
            .connect_http(network_config.l1_url());
        let implementation = StakeTableV4::deploy(&owner).await?;
        let proxy = StakeTableV4::new(st_addr, &owner);
        let initialize = match upgrade {
            V4Upgrade::Initialized => proxy.initializeV4().calldata().to_owned(),
            V4Upgrade::InitializedLater => Default::default(),
        };
        let upgraded = proxy
            .upgradeToAndCall(*implementation.address(), initialize)
            .send()
            .await?
            .get_receipt()
            .await?;
        ensure!(upgraded.status(), "the upgrade to StakeTableV4 failed");

        let key_update = slh_dsa_key_update(validator, &SlhDsaPrivKey::generate()?);
        let validator = planned_txns.provider(validator).unwrap();
        let key_updated = StakeTableV4::new(st_addr, validator)
            .updateSlhDsaKey(key_update.slhDsaVK, key_update.slhDsaSig)
            .send()
            .await?
            .get_receipt()
            .await?;
        ensure!(key_updated.status(), "the SLH-DSA key update failed");
        if matches!(upgrade, V4Upgrade::Initialized) {
            return Ok(key_updated.block_number.unwrap());
        }

        let initialized = proxy.initializeV4().send().await?.get_receipt().await?;
        ensure!(initialized.status(), "initializeV4 failed");
        Ok(initialized.block_number.unwrap())
    }

    /// A StakeTableV3 on the L1 of `network_config`, and the transactions that register
    /// `validators` and delegate to them, with their prerequisites applied.
    async fn deploy_stake_table_v3<const N: usize>(
        network_config: &TestConfig<N>,
        validators: Vec<StakingKeySet>,
    ) -> (Address, StakingTransactions<HttpProviderWithWallet>) {
        let deployer = ProviderBuilder::new()
            .wallet(EthereumWallet::from(network_config.signer().clone()))
            .connect_http(network_config.l1_url().clone());

        let mut contracts = Contracts::new();
        let (genesis_state, genesis_stake) = light_client_genesis_from_stake_table(
            &network_config.hotshot_config().hotshot_stake_table(),
            STAKE_TABLE_CAPACITY_FOR_TEST,
        )
        .unwrap();
        let args = DeployerArgsBuilder::default()
            .deployer(deployer.clone())
            .rpc_url(network_config.l1_url().clone())
            .mock_light_client(true)
            .genesis_lc_state(genesis_state)
            .genesis_st_state(genesis_stake)
            .blocks_per_epoch(10)
            .epoch_start_block(1)
            .exit_escrow_period(U256::from(DEFAULT_EXIT_ESCROW_PERIOD_SECONDS))
            .multisig_pauser(network_config.signer().address())
            .token_name("Espresso".to_string())
            .token_symbol("ESP".to_string())
            .initial_token_supply(U256::from(3590000000u64))
            .ops_timelock_delay(U256::from(0))
            .ops_timelock_admin(network_config.signer().address())
            .ops_timelock_proposers(vec![network_config.signer().address()])
            .ops_timelock_executors(vec![network_config.signer().address()])
            .safe_exit_timelock_delay(U256::from(10))
            .safe_exit_timelock_admin(network_config.signer().address())
            .safe_exit_timelock_proposers(vec![network_config.signer().address()])
            .safe_exit_timelock_executors(vec![network_config.signer().address()])
            .build()
            .unwrap();
        args.deploy_to_stake_table_v3(&mut contracts)
            .await
            .expect("contracts deployed");
        let st_addr = contracts
            .address(Contract::StakeTableProxy)
            .expect("StakeTableProxy deployed");

        let mut planned_txns = StakingTransactions::create(
            network_config.l1_url().clone(),
            &deployer,
            st_addr,
            validators,
            None,
            DelegationConfig::MultipleDelegators,
        )
        .await
        .expect("stake table setup failed");
        planned_txns
            .apply_prerequisites()
            .await
            .expect("prerequisites failed");
        (st_addr, planned_txns)
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_membership_persistence<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let mut opt = P::options(&tmp);

        let storage = opt.create().await.unwrap();

        let validator = AuthenticatedValidator::mock();
        let mut st = IndexMap::new();
        st.insert(validator.account, validator);

        storage
            .store_stake(EpochNumber::new(10), st.clone(), None, None, SchemeId::Bls)
            .await?;

        let (table, ..) = storage.load_stake(EpochNumber::new(10)).await?.unwrap();
        assert_eq!(st, table);

        let val2 = AuthenticatedValidator::mock();
        let mut st2 = IndexMap::new();
        st2.insert(val2.account, val2);
        storage
            .store_stake(EpochNumber::new(11), st2.clone(), None, None, SchemeId::Bls)
            .await?;

        let tables = storage.load_latest_stake(4).await?.unwrap();
        let mut iter = tables.iter();
        assert_eq!(
            Some(&(
                EpochNumber::new(11),
                (st2.clone(), None),
                None,
                SchemeId::Bls
            )),
            iter.next()
        );
        assert_eq!(
            Some(&(EpochNumber::new(10), (st, None), None, SchemeId::Bls)),
            iter.next()
        );
        assert_eq!(None, iter.next());

        for i in 0..=20 {
            storage
                .store_stake(EpochNumber::new(i), st2.clone(), None, None, SchemeId::Bls)
                .await?;
        }

        let tables = storage.load_latest_stake(5).await?.unwrap();
        let mut iter = tables.iter();
        assert_eq!(
            Some(&(
                EpochNumber::new(20),
                (st2.clone(), None),
                None,
                SchemeId::Bls
            )),
            iter.next()
        );
        assert_eq!(
            Some(&(
                EpochNumber::new(19),
                (st2.clone(), None),
                None,
                SchemeId::Bls
            )),
            iter.next()
        );
        assert_eq!(
            Some(&(
                EpochNumber::new(18),
                (st2.clone(), None),
                None,
                SchemeId::Bls
            )),
            iter.next()
        );
        assert_eq!(
            Some(&(
                EpochNumber::new(17),
                (st2.clone(), None),
                None,
                SchemeId::Bls
            )),
            iter.next()
        );
        assert_eq!(
            Some(&(EpochNumber::new(16), (st2, None), None, SchemeId::Bls)),
            iter.next()
        );
        assert_eq!(None, iter.next());

        Ok(())
    }

    /// Epochs with only a DRB result or an epoch root are not listed; those with a stake table are.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_stored_stake_epochs<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;
        assert!(storage.stored_stake_epochs().await?.is_empty());

        let validator = AuthenticatedValidator::mock();
        let mut stake = IndexMap::new();
        stake.insert(validator.account, validator);

        storage
            .store_drb_result(EpochNumber::new(1), [1; 32])
            .await?;
        let instance_state = NodeState::mock();
        let validated_state = hotshot_types::traits::ValidatedState::genesis(&instance_state).0;
        let leaf: Leaf2 = Leaf::genesis(&validated_state, &instance_state, MOCK_UPGRADE.base)
            .await
            .into();
        storage
            .store_epoch_root(EpochNumber::new(9), leaf.block_header().clone())
            .await?;
        for epoch in [7, 3, 5] {
            storage
                .store_stake(
                    EpochNumber::new(epoch),
                    stake.clone(),
                    None,
                    None,
                    SchemeId::Bls,
                )
                .await?;
        }

        let expected: BTreeSet<_> = [3, 5, 7].into_iter().map(EpochNumber::new).collect();
        assert_eq!(storage.stored_stake_epochs().await?, expected);
        Ok(())
    }

    /// A write without a block reward or stake table hash keeps the stored one; `Some` replaces it.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_stake_keeps_block_reward_and_hash<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let validator = AuthenticatedValidator::mock();
        let mut stake = IndexMap::new();
        stake.insert(validator.account, validator);
        let reward = RewardAmount::from(7u64);
        let hash = Commitment::from_raw([7; 32]);
        let epoch = EpochNumber::new(4);

        storage
            .store_stake(epoch, stake.clone(), None, None, SchemeId::Bls)
            .await?;
        storage
            .store_stake(
                epoch,
                stake.clone(),
                Some(reward),
                Some(hash),
                SchemeId::Bls,
            )
            .await?;
        let loaded = storage.load_stake(epoch).await?.unwrap();
        assert_eq!((loaded.1, loaded.2), (Some(reward), Some(hash)));

        storage
            .store_stake(epoch, stake.clone(), None, None, SchemeId::Bls)
            .await?;
        let loaded = storage.load_stake(epoch).await?.unwrap();
        assert_eq!((loaded.1, loaded.2), (Some(reward), Some(hash)));

        let new_reward = RewardAmount::from(9u64);
        let new_hash = Commitment::from_raw([9; 32]);
        storage
            .store_stake(
                epoch,
                stake.clone(),
                Some(new_reward),
                Some(new_hash),
                SchemeId::Bls,
            )
            .await?;
        let loaded = storage.load_stake(epoch).await?.unwrap();
        assert_eq!((loaded.1, loaded.2), (Some(new_reward), Some(new_hash)));
        Ok(())
    }

    /// A stake table whose validators have SLH-DSA keys keeps them, with its reward and hash.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_stake_keeps_slh_dsa_keys<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let validators = slh_dsa_test_validators().map(|v| RegisteredValidator {
            slh_dsa_key: Some(hotshot_contract_adapter::stake_table::SlhDsaKeyBytes::from(
                [v.account[0]; 32],
            )),
            ..v
        });
        let stake = authenticated_map(validators);
        let reward = Some(RewardAmount(U256::from(54_321)));
        let hash = Some(espresso_types::StakeTableState::default().commit());
        storage
            .store_stake(
                EpochNumber::new(4),
                stake.clone(),
                reward,
                hash,
                SchemeId::Bls,
            )
            .await?;

        let loaded = storage.load_stake(EpochNumber::new(4)).await?.unwrap();
        assert!(loaded.0.values().all(|v| v.slh_dsa_key.is_some()));
        assert_eq!(loaded, (stake.clone(), reward, hash, SchemeId::Bls));

        let latest = storage.load_latest_stake(10).await?.unwrap();
        assert_eq!(
            latest,
            vec![(EpochNumber::new(4), (stake, reward), hash, SchemeId::Bls)]
        );
        Ok(())
    }

    /// A stake table keeps the scheme of the keys that name its validators.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_stake_keeps_scheme<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let stake = authenticated_map(validators_with_both_keys());
        let reward = Some(RewardAmount::from(11u64));
        let hash = Some(Commitment::from_raw([11; 32]));
        let bls_epoch = EpochNumber::new(4);
        let slh_dsa_epoch = EpochNumber::new(5);
        storage
            .store_stake(bls_epoch, stake.clone(), reward, hash, SchemeId::Bls)
            .await?;
        storage
            .store_stake(slh_dsa_epoch, stake.clone(), reward, hash, SchemeId::SlhDsa)
            .await?;

        assert_eq!(
            storage.load_stake(slh_dsa_epoch).await?,
            Some((stake.clone(), reward, hash, SchemeId::SlhDsa))
        );
        assert_eq!(
            storage.load_stake(bls_epoch).await?,
            Some((stake.clone(), reward, hash, SchemeId::Bls))
        );

        let latest = storage.load_latest_stake(10).await?.unwrap();
        assert_eq!(
            latest,
            vec![
                (
                    slh_dsa_epoch,
                    (stake.clone(), reward),
                    hash,
                    SchemeId::SlhDsa
                ),
                (bls_epoch, (stake, reward), hash, SchemeId::Bls),
            ]
        );
        Ok(())
    }

    /// A write without a block reward or stake table hash keeps the stored ones, and stores the
    /// scheme it is given.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_stake_without_reward_and_hash_stores_scheme<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let stake = authenticated_map(validators_with_both_keys());
        let reward = RewardAmount::from(12u64);
        let hash = Commitment::from_raw([12; 32]);
        let epoch = EpochNumber::new(6);
        storage
            .store_stake(
                epoch,
                stake.clone(),
                Some(reward),
                Some(hash),
                SchemeId::Bls,
            )
            .await?;

        storage
            .store_stake(epoch, stake.clone(), None, None, SchemeId::SlhDsa)
            .await?;
        assert_eq!(
            storage.load_stake(epoch).await?,
            Some((stake.clone(), Some(reward), Some(hash), SchemeId::SlhDsa))
        );
        assert_eq!(
            storage.load_latest_stake(10).await?.unwrap(),
            vec![(
                epoch,
                (stake.clone(), Some(reward)),
                Some(hash),
                SchemeId::SlhDsa
            )]
        );

        storage
            .store_stake(epoch, stake.clone(), None, None, SchemeId::Bls)
            .await?;
        assert_eq!(
            storage.load_stake(epoch).await?,
            Some((stake, Some(reward), Some(hash), SchemeId::Bls))
        );
        Ok(())
    }

    /// A validator with an SLH-DSA key and no BLS key is stored and loaded like any other.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_stake_keeps_validator_without_bls_key<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let [both_keys, other] = validators_with_both_keys();
        let without_bls_key = RegisteredValidator {
            stake_table_key: None,
            ..other
        };
        let stake = authenticated_map([without_bls_key.clone(), both_keys]);
        assert_eq!(stake[&without_bls_key.account].stake_table_key, None);
        let reward = Some(RewardAmount::from(13u64));
        let hash = Some(Commitment::from_raw([13; 32]));
        let epoch = EpochNumber::new(7);
        storage
            .store_stake(epoch, stake.clone(), reward, hash, SchemeId::SlhDsa)
            .await?;

        assert_eq!(
            storage.load_stake(epoch).await?,
            Some((stake.clone(), reward, hash, SchemeId::SlhDsa))
        );
        assert_eq!(
            storage.load_latest_stake(10).await?.unwrap(),
            vec![(epoch, (stake, reward), hash, SchemeId::SlhDsa)]
        );
        Ok(())
    }

    /// The validators of [`slh_dsa_test_validators`], each with an SLH-DSA key beside its BLS key.
    pub fn validators_with_both_keys() -> [RegisteredValidator<BLSPubKey>; 2] {
        slh_dsa_test_validators().map(|v| RegisteredValidator {
            slh_dsa_key: Some(hotshot_contract_adapter::stake_table::SlhDsaKeyBytes::from(
                [v.account[0].wrapping_add(50); 32],
            )),
            ..v
        })
    }

    /// `RegisteredValidator<BLSPubKey>` as stored before the SLH-DSA key: the same fields in the same
    /// order, as bincode is order-sensitive.
    #[derive(serde::Serialize)]
    pub struct ValidatorWithoutSlhDsaKey {
        account: Address,
        stake_table_key: Option<BLSPubKey>,
        state_ver_key: Option<hotshot_types::light_client::StateVerKey>,
        stake: alloy::primitives::U256,
        commission: u16,
        delegators: std::collections::HashMap<Address, alloy::primitives::U256>,
        authenticated: bool,
        x25519_key: Option<hotshot_types::x25519::PublicKey>,
        p2p_addr: Option<hotshot_types::addr::NetAddr>,
    }

    impl From<&RegisteredValidator<BLSPubKey>> for ValidatorWithoutSlhDsaKey {
        fn from(v: &RegisteredValidator<BLSPubKey>) -> Self {
            Self {
                account: v.account,
                stake_table_key: v.stake_table_key,
                state_ver_key: v.state_ver_key.clone(),
                stake: v.stake,
                commission: v.commission,
                delegators: v.delegators.clone(),
                authenticated: v.authenticated,
                x25519_key: v.x25519_key,
                p2p_addr: v.p2p_addr.clone(),
            }
        }
    }

    /// Two validators with every field set: one with a hostname and one with an IP address.
    /// They have no SLH-DSA key.
    pub fn slh_dsa_test_validators() -> [RegisteredValidator<BLSPubKey>; 2] {
        [
            slh_dsa_test_validator(
                1,
                hotshot_types::addr::NetAddr::named("validator-1.example.com", 9000),
            ),
            slh_dsa_test_validator(2, "203.0.113.2:9001".parse().unwrap()),
        ]
    }

    fn slh_dsa_test_validator(
        seed: u8,
        p2p_addr: hotshot_types::addr::NetAddr,
    ) -> RegisteredValidator<BLSPubKey> {
        use alloy::primitives::U256;
        use hotshot_types::{
            light_client::StateVerKey, traits::signature_key::StateSignatureKey, x25519,
        };

        RegisteredValidator {
            account: Address::repeat_byte(seed),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
            state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
            stake: U256::from(100 * u64::from(seed)),
            commission: 100 + u16::from(seed),
            delegators: [
                (
                    Address::repeat_byte(seed + 100),
                    U256::from(70 * u64::from(seed)),
                ),
                (
                    Address::repeat_byte(seed + 200),
                    U256::from(30 * u64::from(seed)),
                ),
            ]
            .into_iter()
            .collect(),
            authenticated: true,
            x25519_key: Some(
                x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                    .unwrap()
                    .public_key(),
            ),
            p2p_addr: Some(p2p_addr),
            slh_dsa_key: None,
        }
    }

    pub fn authenticated_map(
        validators: impl IntoIterator<Item = RegisteredValidator<BLSPubKey>>,
    ) -> espresso_types::AuthenticatedValidatorMap {
        validators
            .into_iter()
            .map(|v| (v.account, AuthenticatedValidator::try_from(v).unwrap()))
            .collect()
    }

    // Epoch data is stored piecemeal: `store_drb_result`, `store_epoch_root`
    // and `store_stake` each write only their part (one row in SQL, separate
    // files in FS). A loader must report data another writer created the
    // epoch entry for as absent — regression test for `load_stake` panicking
    // on a DRB-only row's NULL stake column.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_load_partially_stored_epoch_data<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let instance_state = NodeState::mock();
        let validated_state = hotshot_types::traits::ValidatedState::genesis(&instance_state).0;
        let leaf: Leaf2 = Leaf::genesis(&validated_state, &instance_state, MOCK_UPGRADE.base)
            .await
            .into();
        let header = leaf.block_header().clone();

        let validator = AuthenticatedValidator::mock();
        let mut stake = IndexMap::new();
        stake.insert(validator.account, validator);

        // Nothing stored yet.
        let epoch = EpochNumber::new(1);
        assert!(storage.load_stake(epoch).await?.is_none());
        assert!(storage.load_drb_result(epoch).await?.is_none());
        assert!(storage.load_epoch_root(epoch).await?.is_none());

        // A DRB result alone; the other loaders report their data as absent.
        storage.store_drb_result(epoch, [1; 32]).await?;
        assert!(storage.load_stake(epoch).await?.is_none());
        assert_eq!(storage.load_drb_result(epoch).await?, Some([1; 32]));
        assert!(storage.load_epoch_root(epoch).await?.is_none());

        // A stake table alone, likewise.
        let epoch2 = EpochNumber::new(2);
        storage
            .store_stake(epoch2, stake.clone(), None, None, SchemeId::Bls)
            .await?;
        assert!(storage.load_stake(epoch2).await?.is_some());
        assert!(storage.load_drb_result(epoch2).await?.is_none());
        assert!(storage.load_epoch_root(epoch2).await?.is_none());

        // With everything stored for one epoch, each loader returns its
        // value and none has clobbered the others.
        storage.store_epoch_root(epoch, header.clone()).await?;
        storage
            .store_stake(epoch, stake.clone(), None, None, SchemeId::Bls)
            .await?;
        let (table, ..) = storage.load_stake(epoch).await?.unwrap();
        assert_eq!(stake, table);
        assert_eq!(storage.load_drb_result(epoch).await?, Some([1; 32]));
        assert_eq!(storage.load_epoch_root(epoch).await?, Some(header));

        Ok(())
    }

    /// The event set of a stored scan is recorded by the first store, kept by the later ones, and
    /// replaced only with the events of a rescan, which leave the cursor and the stored events.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_stake_table_event_set<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        const CURRENT: u32 = Fetcher::EVENT_SET_VERSION;
        let delegation = |amount: u64| {
            StakeTableEvent::Delegate(Delegated {
                delegator: Address::ZERO,
                validator: Address::ZERO,
                amount: U256::from(amount),
            })
        };
        let key_update: StakeTableEvent =
            slh_dsa_key_update(Address::ZERO, &SlhDsaPrivKey::generate()?).into();
        let scan = |last_l1_block, event_set| {
            Some(EventsScan {
                last_l1_block,
                event_set,
            })
        };

        let tmp = P::tmp_storage().await;
        let storage = P::options(&tmp).create().await.unwrap();
        assert_eq!(storage.load_events_scan().await?, None);

        // A release that knew the first event set scanned past a key update of StakeTableV4.
        let before = ((10, 0), delegation(1));
        let skipped = ((20, 0), key_update);
        let after = ((30, 0), delegation(2));

        // With no scan there are no scanned blocks to add events to.
        storage
            .store_rescanned_events(CURRENT, vec![skipped.clone()])
            .await
            .unwrap_err();
        storage
            .store_events(40, vec![before.clone(), after.clone()])
            .await?;
        assert_eq!(storage.load_events_scan().await?, scan(40, CURRENT));
        storage.store_rescanned_events(1, vec![]).await?;
        assert_eq!(storage.load_events_scan().await?, scan(40, 1));

        // Moving the cursor says nothing about the blocks below it.
        let latest = ((45, 0), delegation(3));
        storage.store_events(50, vec![latest.clone()]).await?;
        assert_eq!(storage.load_events_scan().await?, scan(50, 1));

        // The rescan fetches the stored events of its blocks again, and the one skipped.
        storage
            .store_rescanned_events(CURRENT, vec![skipped.clone(), after.clone()])
            .await?;
        assert_eq!(storage.load_events_scan().await?, scan(50, CURRENT));
        assert_eq!(
            storage.load_events(0, 50).await?,
            (
                Some(EventsPersistenceRead::Complete),
                vec![before, skipped, after, latest]
            )
        );

        // A later release recorded an event set that this one does not ask for. The blocks
        // this release scans are searched for its own.
        storage.store_rescanned_events(CURRENT + 1, vec![]).await?;
        assert_eq!(storage.load_events_scan().await?, scan(50, CURRENT + 1));
        storage.store_events(55, vec![]).await?;
        assert_eq!(storage.load_events_scan().await?, scan(55, CURRENT));

        // A scan that starts over is of this release again.
        storage.delete_stake_tables().await?;
        assert_eq!(storage.load_events_scan().await?, None);
        storage.store_events(60, vec![]).await?;
        assert_eq!(storage.load_events_scan().await?, scan(60, CURRENT));

        Ok(())
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_delete_stake_tables<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let mut opt = P::options(&tmp);
        let storage = opt.create().await.unwrap();

        let event1 = StakeTableEvent::Delegate(Delegated {
            delegator: Address::ZERO,
            validator: Address::ZERO,
            amount: U256::from(100),
        });
        let event2 = StakeTableEvent::Delegate(Delegated {
            delegator: Address::ZERO,
            validator: Address::ZERO,
            amount: U256::from(200),
        });

        // The StakeTableV4 events, each with a signed proof of 17,088 bytes.
        let validator = TestValidator::random();
        let slh_dsa_key = SlhDsaPrivKey::generate()?;
        let registration = register_v4(&validator, &slh_dsa_key);
        let key_update = slh_dsa_key_update(validator.account, &slh_dsa_key);
        let rotation = key_update_v4(&validator, &slh_dsa_key);

        let l1_block = 42u64;
        let events: Vec<(EventKey, StakeTableEvent)> = vec![
            ((l1_block, 0), event1),
            ((l1_block, 1), event2),
            ((l1_block, 2), registration.into()),
            ((l1_block, 3), key_update.into()),
            ((l1_block, 4), rotation.into()),
        ];

        storage.store_events(l1_block, events.clone()).await?;

        let (read_offset, loaded_events) = storage.load_events(0_u64, l1_block).await?;
        assert!(read_offset.is_some());
        assert_eq!(loaded_events.len(), 5);
        assert_eq!(loaded_events, events);

        // Store some validators
        let v = RegisteredValidator::mock();
        let mut vmap = IndexMap::new();
        vmap.insert(v.account, v);
        storage
            .store_all_validators(EpochNumber::new(1), vmap.clone())
            .await?;

        let loaded = storage
            .load_all_validators(EpochNumber::new(1), 0, 10)
            .await?;
        assert_eq!(loaded.len(), 1);

        storage.delete_stake_tables().await?;

        // Events cleared
        let (read_offset, loaded_events) = storage.load_events(0_u64, l1_block).await?;
        assert!(read_offset.is_none());
        assert!(loaded_events.is_empty());

        // Validators cleared
        let loaded = storage
            .load_all_validators(EpochNumber::new(1), 0, 10)
            .await
            .unwrap_or_default();
        assert!(loaded.is_empty());

        let event3 = StakeTableEvent::Delegate(Delegated {
            delegator: Address::ZERO,
            validator: Address::ZERO,
            amount: U256::from(300),
        });
        let new_events: Vec<(EventKey, StakeTableEvent)> = vec![((l1_block, 0), event3)];
        storage.store_events(l1_block, new_events.clone()).await?;

        let (read_offset, loaded_events) = storage.load_events(0_u64, l1_block).await?;
        assert!(read_offset.is_some());
        assert_eq!(loaded_events.len(), 1);
        assert_eq!(loaded_events, new_events);

        Ok(())
    }

    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_store_and_load_all_validators<P: TestablePersistence>(
        _p: PhantomData<P>,
    ) -> anyhow::Result<()> {
        let tmp = P::tmp_storage().await;
        let mut opt = P::options(&tmp);
        let storage = opt.create().await.unwrap();

        let mut vmap1 = IndexMap::new();
        for _i in 0..25 {
            let v = RegisteredValidator::mock();
            vmap1.insert(v.account, v);
        }
        storage
            .store_all_validators(EpochNumber::new(10), vmap1.clone())
            .await?;

        let mut expected_all: Vec<_> = vmap1.clone().into_values().collect();
        expected_all.sort_by_key(|v| v.account);

        // Load all
        let loaded_all = storage
            .load_all_validators(EpochNumber::new(10), 0, 100)
            .await?;
        // SQLite returns a different ordered list even though there is an `ORDER BY address ASC` clause
        assert_eq!(expected_all, loaded_all);

        // Load first 10
        let loaded_first_10 = storage
            .load_all_validators(EpochNumber::new(10), 0, 10)
            .await?;

        assert_eq!(expected_all[..10], loaded_first_10);

        // Load next 10
        let loaded_next_10 = storage
            .load_all_validators(EpochNumber::new(10), 10, 10)
            .await?;

        assert_eq!(expected_all[10..20], loaded_next_10);

        // Load remaining 5
        let loaded_last_5 = storage
            .load_all_validators(EpochNumber::new(10), 20, 10)
            .await?;

        assert_eq!(expected_all[20..], loaded_last_5);

        // offset beyond size should return empty
        let loaded_empty = storage
            .load_all_validators(EpochNumber::new(10), 100, 10)
            .await?;
        assert!(loaded_empty.is_empty());

        // epoch 11
        let validator2 = RegisteredValidator::mock();
        let mut vmap2 = IndexMap::new();
        vmap2.insert(validator2.account, validator2.clone());

        storage
            .store_all_validators(EpochNumber::new(11), vmap2.clone())
            .await?;

        let mut expected_epoch11: Vec<_> = vmap2.clone().into_values().collect();
        expected_epoch11.sort_by_key(|v| v.account);

        let loaded2 = storage
            .load_all_validators(EpochNumber::new(11), 0, 100)
            .await?;

        assert_eq!(expected_epoch11, loaded2);

        // Epoch 10 still there
        let loaded1_again = storage
            .load_all_validators(EpochNumber::new(10), 0, 100)
            .await?;

        assert_eq!(expected_all, loaded1_again);

        Ok(())
    }

    /// Non-consecutive decided leaves are delivered as separate events, and only the event of the
    /// directly finalized leaf carries its cert2.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_non_consecutive_decide<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;
        let storage = P::connect(&tmp).await;

        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let genesis_leaf: Leaf2 =
            Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;
        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                epoch: None,
                block_header: genesis_leaf.block_header().clone(),
                view_number: genesis_leaf.view_number(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_UPGRADE,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                state_cert: None,
            },
        };

        let leaf0 = Leaf2::from_quorum_proposal(&quorum_proposal);

        quorum_proposal.proposal.view_number = ViewNumber::new(2);
        *quorum_proposal.proposal.block_header.height_mut() = 2;
        quorum_proposal.proposal.justify_qc.view_number = ViewNumber::new(1);
        let leaf2 = Leaf2::from_quorum_proposal(&quorum_proposal);

        let newest_view = ViewNumber::new(2 + DECIDE_GAP_FILL_HORIZON);
        quorum_proposal.proposal.view_number = newest_view;
        *quorum_proposal.proposal.block_header.height_mut() = newest_view.u64();
        let newest_leaf = Leaf2::from_quorum_proposal(&quorum_proposal);

        let mut qc0 = leaf0.justify_qc().clone();
        qc0.data.leaf_commit = Committable::commit(&leaf0);

        let mut qc2 = leaf2.justify_qc().clone();
        qc2.view_number += 1;
        qc2.data.leaf_commit = Committable::commit(&leaf2);

        let mut newest_qc = newest_leaf.justify_qc().clone();
        newest_qc.view_number = newest_view;
        newest_qc.data.leaf_commit = Committable::commit(&newest_leaf);

        let cert2 = {
            let data = Vote2Data {
                leaf_commit: Committable::commit(&leaf2),
                epoch: EpochNumber::new(1),
                block_number: leaf2.height(),
            };
            Certificate2::new(
                data.clone(),
                data.commit(),
                leaf2.view_number(),
                None,
                PhantomData,
            )
        };

        // Decide the first leaf, but fail to generate a decide event.
        storage
            .append_decided_leaves(
                ViewNumber::new(0),
                [(
                    &leaf_info(leaf0.clone()),
                    CertificatePair::non_epoch_change(qc0),
                )],
                &FailConsumer,
            )
            .await
            .unwrap();

        // Far enough ahead that the gap below `leaf2` falls outside `DECIDE_GAP_FILL_HORIZON`, so
        // `leaf2` is delivered rather than held for a gap-fill decide.
        storage
            .persist_decided_leaves(
                [(
                    &leaf_info(newest_leaf),
                    CertificatePair::non_epoch_change(newest_qc),
                )],
                vec![],
                &NullEventConsumer,
            )
            .await
            .unwrap();
        storage
            .append_cert2(leaf2.view_number(), cert2.clone())
            .await
            .unwrap();
        let consumer = EventCollector::default();
        storage
            .append_decided_leaves(
                ViewNumber::new(2),
                [(
                    &leaf_info(leaf2.clone()),
                    CertificatePair::non_epoch_change(qc2),
                )],
                &consumer,
            )
            .await
            .unwrap();

        let events = consumer.events.read().await;
        assert_eq!(events.len(), 2, "{events:#?}");

        let CoordinatorEvent::NewDecide {
            leaf_infos: leaf_infos0,
            cert2: cert2_0,
            ..
        } = &events[0]
        else {
            panic!("expected decide event, got {:?}", events[0]);
        };
        assert_eq!(leaf_infos0.len(), 1);
        assert_eq!(leaf_infos0[0].leaf, leaf0);
        assert_eq!(*cert2_0, None);

        let CoordinatorEvent::NewDecide {
            leaf_infos: leaf_infos2,
            cert2: cert2_2,
            ..
        } = &events[1]
        else {
            panic!("expected decide event, got {:?}", events[1]);
        };
        assert_eq!(leaf_infos2.len(), 1);
        assert_eq!(leaf_infos2[0].leaf, leaf2);
        assert_eq!(cert2_2.as_ref(), Some(&cert2));
    }

    /// Without the query module, storage keeps what consensus needs to run and restart, and
    /// drops what only a decide event consumer would read.
    #[rstest_reuse::apply(persistence_types)]
    pub async fn test_consensus_only_decide<P: TestablePersistence>(_p: PhantomData<P>) {
        let tmp = P::tmp_storage().await;

        let node_state = NodeState::mock().with_genesis_version(versions::NEW_PROTOCOL_VERSION);
        let leaf: Leaf2 =
            Leaf2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE.base).await;
        let leaf_payload = leaf.block_payload().unwrap();
        let leaf_payload_bytes_arc = leaf_payload.encode();
        let avidm_param = init_avidm_gf2_param(2).unwrap();
        let weights = Vec::from([1u32; 2]);
        let ns_table = parse_ns_table(
            leaf_payload.byte_len().as_usize(),
            &leaf_payload.ns_table().encode(),
        );
        let (payload_commitment, common, shares) =
            AvidmGf2Scheme::ns_disperse(&avidm_param, &weights, &leaf_payload_bytes_arc, ns_table)
                .unwrap();

        let (pubkey, privkey) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let mut vid = bls_signed_vid_share(
            AvidmGf2DisperseShare::<SeqTypes> {
                view_number: ViewNumber::new(0),
                payload_commitment,
                share: shares[0].clone(),
                recipient_key: pubkey,
                epoch: Some(EpochNumber::new(0)),
                target_epoch: Some(EpochNumber::new(0)),
                common,
            },
            &privkey,
        );
        let mut da_proposal = Proposal {
            data: DaProposal2::<SeqTypes> {
                encoded_transactions: leaf_payload_bytes_arc.clone(),
                metadata: leaf_payload.ns_table().clone(),
                view_number: ViewNumber::new(0),
                epoch: Some(EpochNumber::new(0)),
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            },
            signature: BLSPubKey::sign(&privkey, &leaf_payload_bytes_arc, SchemeId::Bls).unwrap(),
            _pd: Default::default(),
        };
        let vid_commitment = vid_commitment(
            &leaf_payload_bytes_arc,
            &leaf.block_header().metadata().encode(),
            2,
            TEST_UPGRADE.base,
        );
        let mut quorum_proposal = QuorumProposalWrapper::<SeqTypes> {
            proposal: QuorumProposal2::<SeqTypes> {
                block_header: leaf.block_header().clone(),
                view_number: ViewNumber::genesis(),
                justify_qc: QuorumCertificate2::genesis(
                    &ValidatedState::default(),
                    &node_state,
                    TEST_UPGRADE,
                )
                .await,
                upgrade_certificate: None,
                view_change_evidence: None,
                next_drb_result: None,
                next_epoch_justify_qc: None,
                epoch: None,
                state_cert: None,
            },
        };
        let mut qc =
            QuorumCertificate2::genesis(&ValidatedState::default(), &node_state, TEST_UPGRADE)
                .await;

        let mut chain = Vec::new();
        for i in 0..4 {
            quorum_proposal.proposal.view_number = ViewNumber::new(i);
            *quorum_proposal.proposal.block_header.height_mut() = i;
            let leaf = Leaf2::from_quorum_proposal(&quorum_proposal);
            qc.view_number = leaf.view_number();
            qc.data.leaf_commit = Committable::commit(&leaf);
            vid.data.view_number = leaf.view_number();
            da_proposal.data.view_number = leaf.view_number();
            chain.push((
                leaf,
                CertificatePair::non_epoch_change(qc.clone()),
                convert_proposal(vid.clone()),
                da_proposal.clone(),
            ));
        }
        let state_cert = LightClientStateUpdateCertificateV2::<SeqTypes> {
            epoch: EpochNumber::new(1),
            light_client_state: LightClientState {
                view_number: 2,
                ..Default::default()
            },
            next_stake_table_state: StakeTableState::default(),
            signatures: Vec::new(),
            auth_root: Default::default(),
        };

        let mut opt = P::options(&tmp);
        opt.set_consensus_only();
        let storage = opt.create().await.unwrap();
        for (_, _, vid, da) in &chain {
            storage.append_vid(vid).await.unwrap();
            storage.append_da2(da, vid_commitment).await.unwrap();
        }
        storage.add_state_cert(state_cert.clone()).await.unwrap();
        for i in 0..4 {
            assert_eq!(
                storage.load_da_proposal(ViewNumber::new(i)).await.unwrap(),
                None
            );
        }

        let consumer = EventCollector::default();
        let leaf_chain = chain[..3]
            .iter()
            .map(|(leaf, qc, ..)| (leaf_info(leaf.clone()), qc.clone()))
            .collect::<Vec<_>>();
        storage
            .append_decided_leaves(
                ViewNumber::new(2),
                leaf_chain.iter().map(|(info, qc)| (info, qc.clone())),
                &consumer,
            )
            .await
            .unwrap();

        assert!(consumer.leaf_chain().await.is_empty());
        assert_eq!(storage.stored_views().await["anchor_leaf2"], [2]);
        let (anchor_leaf, anchor_qc, ..) = &chain[2];
        assert_eq!(
            storage.load_anchor_leaf().await.unwrap(),
            Some((anchor_leaf.clone(), anchor_qc.clone()))
        );
        assert_eq!(
            storage.get_state_cert_by_epoch(1).await.unwrap(),
            Some(state_cert.clone())
        );
        for i in 0..2 {
            assert_eq!(
                storage.load_vid_share(ViewNumber::new(i)).await.unwrap(),
                None
            );
        }
        // Consensus can still decide view 3, so pruning must not reach past the decided view.
        assert!(
            storage
                .load_vid_share(ViewNumber::new(3))
                .await
                .unwrap()
                .is_some()
        );
        drop(storage);

        let mut opt = P::options(&tmp);
        opt.set_consensus_only();
        let storage = opt.create().await.unwrap();
        let (initializer, anchor_view) = storage
            .load_consensus_state(
                NodeState::mock(),
                Upgrade::trivial(versions::EPOCH_REWARD_VERSION),
            )
            .await
            .unwrap();
        assert_eq!(initializer.anchor_leaf(), anchor_leaf);
        assert_eq!(anchor_view, Some(ViewNumber::new(2)));
        assert_eq!(storage.load_state_cert().await.unwrap(), Some(state_cert));
    }
}
