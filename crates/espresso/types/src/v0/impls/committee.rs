use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound,
    sync::Arc,
    time::Duration,
};

use alloy::primitives::{Address, U256};
use anyhow::{Context, bail, ensure};
use async_lock::Mutex as AsyncMutex;
use committable::Commitment;
use hotshot_types::{
    PeerConfig, PeerConnectInfo,
    data::{BlockNumber, EpochNumber, ViewNumber},
    drb::{
        DrbResult, INITIAL_DRB_RESULT,
        election::{RandomizedCommittee, generate_stake_cdf, select_randomized_leader},
    },
    epoch_membership::{EpochMembershipCoordinator, stake_table_scheme},
    signature_key::BLSPubKey,
    stake_table::StakeTableEntry,
    traits::{
        election::{GenesisStakeTables, Membership, MembershipSnapshot},
        signature_key::{SchemeId, SignatureKey as _, StakeTableEntryType},
    },
    utils::{epoch_from_block_number, root_block_in_epoch, transition_block_for_epoch},
};
#[cfg(feature = "node")]
use hotshot_types::{traits::block_contents::BlockHeader, utils::is_epoch_root};
use indexmap::IndexMap;
use parking_lot::RwLock;
use thiserror::Error;
use tracing::{debug, error, info, warn};
#[cfg(feature = "node")]
use versions::DRB_AND_HEADER_UPGRADE_VERSION;
use versions::EPOCH_VERSION;

#[cfg(feature = "node")]
use super::EventSource;
use super::{
    AuthenticatedValidatorMap, RegisteredValidatorMap, StakeTableHash, StakeTableState,
    compute_block_reward,
};
#[cfg(feature = "node")]
use crate::v0_3::consensus_scheme;
use crate::{
    Header, Leaf2, PubKey, SeqTypes,
    traits::StateCatchup,
    v0_3::{ASSUMED_BLOCK_TIME_SECONDS, AuthenticatedValidator, Fetcher, RewardAmount},
};

/// Number of recent per-epoch stake tables kept in memory.
///
/// `reload_stake` loads this many epochs from persistence on startup and
/// `prune_epochs` evicts anything older as the tip advances, so a
/// long-running node holds the same window as a freshly restarted one.
/// Evicted epochs are recovered on demand via the membership coordinator's
/// catchup.
pub const RECENT_STAKE_TABLES_LIMIT: u64 = 20;

/// Default for how long `load_stake_table` may spend on each of its two
/// phases, and `reload_stake` on its search for the first SLH-DSA epoch.
///
/// Catchup calls `load_stake_table` once per epoch it walks and bounds each
/// call by its own `DEFAULT_CATCHUP_TIMEOUT` (300 s), so this is the tighter
/// of the two and is what a stalled store actually costs per epoch. Neither
/// bounds a walk as a whole.
const DEFAULT_STORAGE_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The L1 account of each validator, by the key a stake table names it by.
pub type ValidatorAccounts = HashMap<PubKey, Address>;

/// Type to describe DA and Stake memberships.
#[derive(Clone, Debug)]
pub struct EpochCommittees {
    inner: Arc<RwLock<Inner>>,
    fetcher: Arc<Fetcher>,
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    update_fixed_block_reward_lock: Arc<AsyncMutex<()>>,
    load_from_storage_lock: Arc<AsyncMutex<()>>,
    storage_read_timeout: Duration,
    epoch_height: BlockNumber,
}

#[derive(Debug)]
struct Inner {
    /// The stake tables of views before the first epoch.
    ///
    /// Built once at constructor time. `add_da_committee` does not change it.
    genesis: GenesisStakeTables<SeqTypes>,

    /// The DA committee of the epochs that no entry of `da_committees` covers.
    genesis_da_committee: Arc<DaCommittee>,

    /// Per-epoch snapshots.
    ///
    /// Each mutator rebuilds the snapshot for its affected epoch(s).
    snapshots: BTreeMap<EpochNumber, EpochSnapshot>,

    /// Holds the full validator candidate sets temporarily, until we store them.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    all_validators: BTreeMap<EpochNumber, RegisteredValidatorMap>,

    /// DA committees, indexed by the first epoch in which they apply.
    ///
    /// Kept separate from `snapshots` because the lookup is a range query.
    da_committees: BTreeMap<EpochNumber, Arc<DaCommittee>>,

    /// Epochs below this have been evicted by `prune_epochs`.
    ///
    /// Only ever moves forward.
    prune_cutoff: EpochNumber,

    /// The lowest epoch whose committee was put in memory with SLH-DSA keys
    /// through `put_epoch_committee`, or whose stored stake table is SLH-DSA by
    /// `reload_stake` or `store_derived_stake_table`. Eviction keeps it. The genesis snapshots that `new` puts
    /// below `first_epoch` do not count, so with an SLH-DSA genesis table it is
    /// `first_epoch`.
    ///
    /// Only ever moves back.
    first_slh_dsa_epoch: Option<EpochNumber>,

    first_epoch: EpochNumber,

    /// Fixed block reward (used only in V3).
    ///
    /// Starting from V4, block reward is dynamic
    fixed_block_reward: Option<RewardAmount>,
}

#[derive(Clone, Debug)]
struct DaCommittee {
    committee: Vec<PeerConfig<SeqTypes>>,
    indexed_committee: HashMap<PubKey, PeerConfig<SeqTypes>>,
}

/// Holds Stake table and da stake
#[derive(Debug)]
struct EpochCommittee {
    /// The nodes eligible for leadership.
    ///
    /// NOTE: This is currently a hack because the DA leader needs to be the quorum
    /// leader but without voting rights.
    eligible_leaders: Vec<PeerConfig<SeqTypes>>,
    /// Keys for nodes participating in the network
    stake_table: IndexMap<PubKey, PeerConfig<SeqTypes>>,
    validators: AuthenticatedValidatorMap,
    address_mapping: HashMap<PubKey, Address>,
    block_reward: Option<RewardAmount>,
    stake_table_hash: Option<StakeTableHash>,
    header: Option<Header>,
    /// The scheme of the keys that name the members.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    scheme: SchemeId,
}

impl EpochCommittee {
    /// Names every validator by its key of `scheme`.
    ///
    /// # Errors
    ///
    /// If a validator has no key of `scheme`. Selection guarantees one, so this only guards
    /// stored and reused tables: leaving the validator out would change the quorum.
    fn new(
        validators: AuthenticatedValidatorMap,
        scheme: SchemeId,
        block_reward: Option<RewardAmount>,
        hash: Option<StakeTableHash>,
        header: Option<Header>,
    ) -> Result<Self, MissingConsensusKey> {
        let mut address_mapping = HashMap::new();
        let stake_table = validators
            .values()
            .map(|v| {
                let key = v.consensus_key(scheme).ok_or(MissingConsensusKey {
                    account: v.account,
                    scheme,
                })?;
                address_mapping.insert(key, v.account);
                Ok((
                    key,
                    PeerConfig {
                        stake_table_entry: key.stake_table_entry(v.stake),
                        state_ver_key: v.state_ver_key().clone(),
                        connect_info: v.x25519_key.and_then(|p| {
                            let a = v.p2p_addr.clone()?;
                            Some(PeerConnectInfo {
                                x25519_key: p,
                                p2p_addr: a,
                            })
                        }),
                    },
                ))
            })
            .collect::<Result<IndexMap<PubKey, PeerConfig<SeqTypes>>, _>>()?;

        let eligible_leaders: Vec<PeerConfig<SeqTypes>> =
            stake_table.iter().map(|(_, l)| l.clone()).collect();

        Ok(Self {
            eligible_leaders,
            stake_table,
            validators,
            address_mapping,
            block_reward,
            stake_table_hash: hash,
            header,
            scheme,
        })
    }
}

/// A validator without a key of its stake table's scheme.
#[derive(Debug, Error)]
#[error("validator {account:#x} has no {scheme:?} key")]
struct MissingConsensusKey {
    account: Address,
    scheme: SchemeId,
}

/// The table of one epoch as its root header defines it.
#[cfg(feature = "node")]
struct DerivedStakeTable {
    /// The nodes eligible for leadership.
    validators: AuthenticatedValidatorMap,
    /// Every registered validator; empty when `validators` came from a held committee.
    all_validators: RegisteredValidatorMap,
    block_reward: Option<RewardAmount>,
    stake_table_hash: Option<StakeTableHash>,
    /// The scheme of the keys that name `validators`: the held committee's, or the one of the
    /// version the set was selected at.
    scheme: SchemeId,
}

impl EpochCommittees {
    pub fn epoch_height(&self) -> BlockNumber {
        self.epoch_height
    }

    pub fn first_epoch(&self) -> EpochNumber {
        self.inner.read().first_epoch
    }

    pub fn fetcher(&self) -> &Fetcher {
        &self.fetcher
    }

    pub fn fixed_block_reward(&self) -> Option<RewardAmount> {
        self.inner.read().fixed_block_reward
    }

    /// Find the most recent stake-table entry for `key`.
    ///
    /// Scanns loaded epochs from highest to lowest and falling back to the
    /// genesis bootstrap committee.
    pub fn latest_peer_config(&self, key: &PubKey) -> Option<PeerConfig<SeqTypes>> {
        let inner = self.inner.read();
        for snap in inner.snapshots.values().rev() {
            if let Some(cfg) = snap.inner.committee.stake_table.get(key) {
                return Some(cfg.clone());
            }
        }
        inner.genesis.stake(key)
    }

    /// The account of the newest loaded epoch that names any of `keys`.
    ///
    /// A node has a key of each scheme, and each epoch names its members by the keys of one scheme.
    pub fn latest_account_for(&self, keys: &[PubKey]) -> Option<Address> {
        let inner = self.inner.read();
        inner.snapshots.values().rev().find_map(|snap| {
            keys.iter()
                .find_map(|key| snap.inner.committee.address_mapping.get(key).copied())
        })
    }

    /// Fetch the fixed block reward and update it if its None.
    /// We used a fixed block reward for version v3
    /// Version v4 uses the dynamic block reward
    /// Assumes the stake table contract proxy address does not change
    #[cfg(feature = "node")]
    async fn fetch_and_update_fixed_block_reward(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<RewardAmount> {
        // Ensure there is only one `fetch_and_update_fixed_block_reward` at a time:
        let _guard = self.update_fixed_block_reward_lock.lock().await;

        // Clippy claims "temporary with significant `Drop` in `if let`
        // scrutinee will live until the end of the `if let` expression",
        // however this is incorrect. The 2024 edition changed the drop
        // scope of `if-let` expressions:
        //
        // https://doc.rust-lang.org/edition-guide/rust-2024/temporary-if-let-scope.html
        //
        // The read guard is dropped before `else`.
        #[allow(clippy::significant_drop_in_scrutinee)]
        if let Some(reward) = self.inner.read().fixed_block_reward {
            Ok(reward)
        } else {
            warn!(%epoch,
                "Block reward is None. attempting to fetch it from L1",
            );
            let block_reward =
                self.fetcher
                    .fetch_fixed_block_reward()
                    .await
                    .inspect_err(|err| {
                        error!(?epoch, ?err, "failed to fetch block_reward");
                    })?;
            self.inner.write().fixed_block_reward = Some(block_reward);
            Ok(block_reward)
        }
    }

    /// Calculates the dynamic block reward for a given block header within an epoch.
    ///
    /// The reward is based on a dynamic inflation rate computed from the current stake ratio (p),
    /// where `p = total_stake / total_supply`. The inflation function R(p) is defined piecewise:
    /// - If `p <= 0.01`: R(p) = 0.03 / sqrt(2 * 0.01)
    /// - Else: R(p) = 0.03 / sqrt(2 * p)
    ///
    /// `preceding_root` is where the timestamp of the epoch root below `header` comes from.
    async fn calculate_dynamic_block_reward(
        &self,
        epoch: EpochNumber,
        header: &Header,
        validators: &AuthenticatedValidatorMap,
        preceding_root: PrecedingRoot<'_>,
    ) -> anyhow::Result<Option<RewardAmount>> {
        let epoch_height = self.epoch_height;
        let current_epoch = epoch_from_block_number(header.height(), *epoch_height);
        let previous_epoch = current_epoch
            .checked_sub(1)
            .context("underflow: cannot get previous epoch when current_epoch is 0")?;
        debug!(?epoch, "previous_epoch={previous_epoch:?}");

        let first_epoch = *self.first_epoch();

        // Return early if previous epoch is not the first two epochs
        // and we don't have the stake table.
        if matches!(preceding_root, PrecedingRoot::Peers(_))
            && previous_epoch > first_epoch + 1
            && self.snapshot(previous_epoch.into()).is_none()
        {
            warn!(?previous_epoch, "missing stake table for previous epoch");
            return Ok(None);
        }

        let previous_reward_distributed = header
            .total_reward_distributed()
            .context("Invalid block header: missing total_reward_distributed field")?;

        // Calculate total stake across all active validators
        let total_stake: U256 = validators.values().map(|v| v.stake).sum();
        let initial_supply = self.fetcher.initial_supply_or_fetch().await?;
        let total_supply = initial_supply
            .checked_add(previous_reward_distributed.0)
            .context("initial_supply + previous_reward_distributed overflow")?;

        // Calculate average block time over the last epoch
        let curr_ts = header.timestamp_millis_internal();
        debug!(?epoch, "curr_ts={curr_ts:?}");

        // If the node starts from epoch version V4, there is no preceding epoch root available.
        // In this case, we assume a fixed average block time of 2000 milli seconds (2s)
        // for the first epoch in which reward id distributed
        let average_block_time_ms = if previous_epoch <= first_epoch + 1 {
            ASSUMED_BLOCK_TIME_SECONDS as u64 * 1000 // 2 seconds in milliseconds
        } else {
            // We are calculating rewards for epoch `epoch`, so the current epoch should be `epoch - 2`.
            // We need to calculate the average block time for the current epoch, so we need to know
            // the preceding epoch root which is stored with epoch `epoch - 1`, i.e. the next epoch.
            let next_epoch = epoch
                .checked_sub(1)
                .context("underflow: cannot get next epoch when epoch is 0")?;
            let root_height = header.height().checked_sub(*epoch_height).context(
                "Epoch height is greater than block height. cannot compute preceding epoch root \
                 height",
            )?;
            let prev_ts = match preceding_root {
                PrecedingRoot::Supplied(Some(preceding_root)) => {
                    ensure!(
                        preceding_root.height() == root_height,
                        "preceding epoch root is at height {}, expected {root_height}",
                        preceding_root.height()
                    );
                    preceding_root.timestamp_millis_internal()
                },
                PrecedingRoot::Supplied(None) => {
                    bail!("no preceding epoch root for the block reward of epoch {epoch}")
                },
                PrecedingRoot::Peers(coordinator) => {
                    match self.map_header(next_epoch, |h| h.timestamp_millis_internal()) {
                        Some(ts) => ts,
                        None => {
                            info!(
                                "Calculating rewards for epoch {}, we have no root leaf header \
                                 for epoch - 1. Fetching from peers",
                                epoch
                            );

                            self.fetcher
                                .peers
                                .fetch_leaf(coordinator.clone(), root_height)
                                .await
                                .context("Epoch root leaf not found")?
                                .block_header()
                                .timestamp_millis_internal()
                        },
                    }
                },
            };

            let time_diff = curr_ts.checked_sub(prev_ts).context(
                "Current timestamp is earlier than previous. underflow in block time calculation",
            )?;

            time_diff
                .checked_div(*epoch_height)
                .context("Epoch height is zero. cannot compute average block time")?
        };
        debug!(?epoch, %total_supply, %total_stake, %average_block_time_ms,
                       "dynamic block reward parameters");

        let block_reward =
            compute_block_reward(epoch, total_supply, total_stake, average_block_time_ms)?;

        Ok(Some(block_reward))
    }

    /// This function just returns the stored block reward in epoch committee
    pub fn epoch_block_reward(&self, epoch: EpochNumber) -> Option<RewardAmount> {
        self.inner
            .read()
            .epoch_committee(epoch)
            .and_then(|committee| committee.block_reward)
    }

    /// Get the index of a validator's BLS key in the epoch's stake table.
    /// Returns None if the validator is not in the stake table for this epoch.
    ///
    /// The index corresponds to the position in the `leader_counts` array in V6 headers.
    pub fn get_validator_index(&self, epoch: EpochNumber, bls_key: &PubKey) -> Option<usize> {
        self.inner
            .read()
            .epoch_committee(epoch)
            .and_then(|committee| committee.stake_table.get_index_of(bls_key))
    }

    pub fn active_validators(&self, e: EpochNumber) -> anyhow::Result<AuthenticatedValidatorMap> {
        self.inner.read().active_validators(e)
    }

    pub fn address(&self, e: EpochNumber, key: &PubKey) -> anyhow::Result<Address> {
        self.inner.read().address(e, key)
    }

    pub fn get_validator_config(
        &self,
        epoch: EpochNumber,
        key: &PubKey,
    ) -> anyhow::Result<AuthenticatedValidator<BLSPubKey>> {
        let inner = self.inner.read();
        let address = inner.address(epoch, key)?;
        let validators = inner.active_validators(epoch)?;
        validators
            .get(&address)
            .context("validator not found")
            .cloned()
    }

    /// The membership of a chain whose epochs start at `first_epoch`.
    ///
    /// `first_epoch` and `first_epoch + 1` run on the genesis stake table,
    /// `committee_members`, with the initial DRB result.
    ///
    /// # Errors
    ///
    /// Returns an error if the staked genesis members or the genesis DA
    /// members hold a key twice.
    pub fn new<B: Into<BlockNumber>>(
        committee_members: Vec<PeerConfig<SeqTypes>>,
        da_members: Vec<PeerConfig<SeqTypes>>,
        fixed_block_reward: Option<RewardAmount>,
        fetcher: Fetcher,
        epoch_height: B,
        first_epoch: EpochNumber,
    ) -> anyhow::Result<Self> {
        // For each member, get the stake table entry
        let stake_table: Vec<_> = committee_members
            .iter()
            .filter(|&peer_config| peer_config.stake_table_entry.stake() > U256::ZERO)
            .cloned()
            .collect();

        let eligible_leaders = stake_table.clone();
        // For each member, get the stake table entry
        let da_members: Vec<_> = da_members
            .iter()
            .filter(|&peer_config| peer_config.stake_table_entry.stake() > U256::ZERO)
            .cloned()
            .collect();

        // Index the stake table by public key
        let indexed_da_members: HashMap<PubKey, _> = da_members
            .iter()
            .map(|peer_config| {
                (
                    PubKey::public_key(&peer_config.stake_table_entry),
                    peer_config.clone(),
                )
            })
            .collect();

        let genesis = GenesisStakeTables::new(stake_table.clone(), da_members.clone())?;
        let da_committee = Arc::new(DaCommittee {
            committee: da_members,
            indexed_committee: indexed_da_members,
        });

        let epoch_committee = Arc::new(EpochCommittee {
            eligible_leaders,
            stake_table: stake_table
                .iter()
                .map(|x| (PubKey::public_key(&x.stake_table_entry), x.clone()))
                .collect(),
            validators: Default::default(),
            address_mapping: HashMap::new(),
            block_reward: Default::default(),
            stake_table_hash: None,
            header: None,
            scheme: stake_table_scheme(stake_table.iter()),
        });

        let mut snapshots = BTreeMap::new();
        snapshots.insert(
            EpochNumber::genesis(),
            EpochSnapshot::new(
                EpochNumber::genesis(),
                first_epoch,
                epoch_committee.clone(),
                None,
                da_committee.clone(),
            ),
        );
        // TODO: remove this, workaround for hotshot asking for stake tables from epoch 1
        snapshots.insert(
            EpochNumber::genesis() + 1u64,
            EpochSnapshot::new(
                EpochNumber::genesis() + 1u64,
                first_epoch,
                epoch_committee,
                None,
                da_committee.clone(),
            ),
        );

        let committees = Self {
            inner: Arc::new(RwLock::new(Inner {
                genesis,
                genesis_da_committee: da_committee,
                da_committees: BTreeMap::new(),
                snapshots,
                all_validators: BTreeMap::new(),
                prune_cutoff: EpochNumber::genesis(),
                first_slh_dsa_epoch: None,
                first_epoch,
                fixed_block_reward,
            })),
            fetcher: Arc::new(fetcher),
            update_fixed_block_reward_lock: Arc::new(AsyncMutex::new(())),
            load_from_storage_lock: Arc::new(AsyncMutex::new(())),
            storage_read_timeout: DEFAULT_STORAGE_READ_TIMEOUT,
            epoch_height: epoch_height.into(),
        };
        committees.seed_first_epoch(first_epoch);
        Ok(committees)
    }

    /// Override how long `load_stake_table` may spend on each of its two
    /// phases, and `reload_stake` on its search for the first SLH-DSA epoch.
    /// Mostly for tests.
    pub fn with_storage_read_timeout(mut self, timeout: Duration) -> Self {
        self.storage_read_timeout = timeout;
        self
    }

    /// Adds the epoch committee and block reward for a given epoch,
    /// either by fetching from L1 or using local state if available.
    /// It also calculates and stores the block reward based on header version.
    ///
    /// `preceding_root` is the source of the timestamp for the block reward.
    #[cfg(feature = "node")]
    async fn install_root(
        &self,
        block_header: Header,
        preceding_root: PrecedingRoot<'_>,
    ) -> Result<(), EpochCommitteesError> {
        let block_number = block_header.block_number();

        let epoch_height = *self.epoch_height;

        let epoch = EpochNumber::new(epoch_from_block_number(block_number, epoch_height) + 2);

        info!(?epoch, "adding epoch root. height={:?}", block_number);

        if !is_epoch_root(block_number, epoch_height) {
            error!(
                "`add_epoch_root` was called with a block header that was not the root block for \
                 an epoch. This should never happen. Header:\n\n{block_header:?}"
            );
            return Err(EpochCommitteesError::NoRootBlock(block_number.into()));
        }

        // Stored ahead of the early return below so a failed write is retried by the next
        // `add_epoch_root` for this epoch. Downstream of `put_epoch_committee` the committee
        // is complete, which arms that early return and also stops catchup from re-entering
        // `fetch_stake_table`, so one dropped error would leave the header unpersisted.
        //
        // Keyed by `epoch`, unlike the previous-epoch stake table stored further down, and
        // not gated behind the stake table consistency check, which doesn't apply here.
        if let Err(e) = self
            .fetcher
            .persistence
            .lock()
            .await
            .store_epoch_root(epoch, block_header.clone())
            .await
        {
            error!(?e, ?epoch, "`add_epoch_root`, error storing epoch root");
        }

        // Update the chain config if the block header contains a newer one.
        self.fetcher
            .update_chain_config(&block_header)
            .await
            .map_err(EpochCommitteesError::Fetcher)?;

        // Runs before the early return below, so a complete committee still fills the cache.
        // `derive_stake_table` calls it again; it is cached after the first success.
        if block_header.version() == EPOCH_VERSION {
            self.fetch_and_update_fixed_block_reward(epoch)
                .await
                .map_err(EpochCommitteesError::Fetcher)?;
        }

        let held = self
            .load_stake_table(epoch)
            .await
            .map(|snapshot| Arc::clone(&snapshot.inner.committee));

        if held.as_ref().is_some_and(|committee| {
            committee.block_reward.is_some()
                && committee.header.is_some()
                && committee.stake_table_hash.is_some()
        }) {
            info!(
                ?epoch,
                "committee already has block reward, header, and stake table hash; skipping \
                 add_epoch_root"
            );
            return Ok(());
        }

        let DerivedStakeTable {
            validators: active_validators,
            all_validators,
            block_reward,
            stake_table_hash,
            scheme,
        } = self
            .derive_stake_table(
                epoch,
                &block_header,
                held.as_deref(),
                preceding_root,
                EventSource::StoredThenL1,
            )
            .await?;

        let committee = EpochCommittee::new(
            active_validators,
            scheme,
            block_reward,
            stake_table_hash,
            Some(block_header.clone()),
        )
        .map_err(|err| {
            EpochCommitteesError::Message(format!("the stake table of epoch {epoch}: {err}"))
        })?;

        let previous_epoch = EpochNumber::new(epoch.saturating_sub(1));
        let decided_hash = block_header.next_stake_table_hash();
        let (previous_committee, previous_validators) = {
            let inner = self.inner.read();
            // Guards the store of the previous epoch's table: the decided hash must match the
            // table in memory, which catches L1 provider issues. Runs before anything is stored.
            if let Some(held_hash) = inner.hash_mismatch(previous_epoch, decided_hash) {
                drop(inner);
                end_process_on_hash_mismatch(decided_hash, Some(held_hash));
            }
            (
                inner.epoch_committee(previous_epoch).cloned(),
                inner.all_validators.get(&previous_epoch).cloned(),
            )
        };

        // Storage is written before `epoch` is put in memory, so an install that is dropped
        // midway leaves storage ahead of memory and a retry completes it.
        if let Some(previous_committee) = previous_committee {
            let persistence_lock = self.fetcher.persistence.lock().await;
            persistence_lock
                .store_stake(
                    previous_epoch,
                    previous_committee.validators.clone(),
                    previous_committee.block_reward,
                    previous_committee.stake_table_hash,
                    previous_committee.scheme,
                )
                .await
                .map_err(EpochCommitteesError::Storage)?;

            if let Some(previous_validators) = previous_validators {
                persistence_lock
                    .store_all_validators(previous_epoch, previous_validators)
                    .await
                    .map_err(EpochCommitteesError::Storage)?;
            }
        }

        {
            let mut inner = self.inner.write();
            // The table below may have changed while storage was written.
            if let Some(held_hash) = inner.hash_mismatch(previous_epoch, decided_hash) {
                drop(inner);
                end_process_on_hash_mismatch(decided_hash, Some(held_hash));
            }
            if committee.block_reward.is_none()
                && inner
                    .epoch_committee(epoch)
                    .is_some_and(|held| held.block_reward.is_some())
            {
                info!(?epoch, "a table with a block reward is held; keeping it");
                return Ok(());
            }
            inner.put_epoch_committee(epoch, Arc::new(committee));
            // garbage collect the validator set, including the previous epoch's, now stored
            inner.all_validators = inner.all_validators.split_off(&previous_epoch);
            inner.all_validators.remove(&previous_epoch);
            inner.all_validators.insert(epoch, all_validators.clone());
            inner.prune_epochs(epoch);
        }

        Ok(())
    }

    /// The table of `epoch` that its root `header` defines, with events from `source`. `held` is
    /// the committee in memory for `epoch`: its reward and validators are reused.
    ///
    /// Writes no committee and no stored table. It sets the cached fixed block reward and, for an
    /// unknown deployment, the cached initial supply; with `EventSource::StoredThenL1` it also stores
    /// the events it fetches from L1.
    #[cfg(feature = "node")]
    async fn derive_stake_table(
        &self,
        epoch: EpochNumber,
        header: &Header,
        held: Option<&EpochCommittee>,
        preceding_root: PrecedingRoot<'_>,
        source: EventSource,
    ) -> Result<DerivedStakeTable, EpochCommitteesError> {
        let version = header.version();
        let mut block_reward = None;
        // Even if the current header is the root of the epoch which falls in the post upgrade
        // we use the fixed block reward
        if version == EPOCH_VERSION {
            let reward = self
                .fetch_and_update_fixed_block_reward(epoch)
                .await
                .map_err(EpochCommitteesError::Fetcher)?;
            block_reward = Some(reward);
        }

        // TODO: If the stake table is missing should it be fetched by an unbounded
        // number of tasks?

        // A held committee keeps its validators, and its hash unless that is missing; without a
        // held committee, or without its hash, the validators are derived from events.
        let (active_validators, all_validators, stake_table_hash, scheme) = match held {
            Some(committee) => {
                if let Some(reward) = committee.block_reward {
                    block_reward = Some(reward);
                }

                if let Some(hash) = committee.stake_table_hash {
                    (
                        committee.validators.clone(),
                        Default::default(),
                        Some(hash),
                        committee.scheme,
                    )
                } else {
                    // if stake table hash is missing then recalculate from events
                    info!("Stake table hash missing for epoch {epoch}. recalculating from events.");
                    let set = self
                        .fetcher
                        .fetch(epoch, header, source)
                        .await
                        .map_err(EpochCommitteesError::Fetcher)?;
                    let scheme = consensus_scheme(set.protocol_version());
                    (
                        set.active_validators,
                        set.all_validators,
                        set.stake_table_hash,
                        scheme,
                    )
                }
            },

            None => {
                debug!("Stake table missing for epoch {epoch}. Deriving it from events.");
                let set = self
                    .fetcher
                    .fetch(epoch, header, source)
                    .await
                    .map_err(EpochCommitteesError::Fetcher)?;
                let scheme = consensus_scheme(set.protocol_version());
                (
                    set.active_validators,
                    set.all_validators,
                    set.stake_table_hash,
                    scheme,
                )
            },
        };

        // If we are past the DRB+Header upgrade point,
        // and don't have block reward
        // calculate the dynamic block reward based on validator info and block header.
        if block_reward.is_none() && version >= DRB_AND_HEADER_UPGRADE_VERSION {
            debug!(?epoch, "calculating dynamic block reward");
            let reward = self
                .calculate_dynamic_block_reward(epoch, header, &active_validators, preceding_root)
                .await
                .map_err(EpochCommitteesError::Reward)?;

            debug!(?epoch, "calculated dynamic block reward = {reward:?}");
            block_reward = reward;
        }

        // A table from supplied roots (a seed or the backfill) without a reward is not stored.
        if preceding_root.is_supplied() && block_reward.is_none() {
            return Err(EpochCommitteesError::Reward(anyhow::anyhow!(
                "no block reward for the table of epoch {epoch}"
            )));
        }

        Ok(DerivedStakeTable {
            validators: active_validators,
            all_validators,
            block_reward,
            stake_table_hash,
            scheme,
        })
    }

    /// Installs `roots` in ascending order, each under the coordinator's catchup timeout.
    /// `preceding_root` is the root below the first (`None` near genesis). A failed batch keeps the
    /// tables it installed.
    #[cfg(feature = "node")]
    pub async fn install_epoch_roots(
        &self,
        preceding_root: Option<Header>,
        roots: Vec<Header>,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
    ) -> Result<(), EpochCommitteesError> {
        let mut preceding = preceding_root;
        for header in roots {
            let height = header.height();
            tokio::time::timeout(
                coordinator.catchup_timeout(),
                self.install_root(header.clone(), PrecedingRoot::Supplied(preceding.as_ref())),
            )
            .await
            .map_err(|_| {
                EpochCommitteesError::Message(format!(
                    "installing the epoch root at height {height} exceeded {:?}",
                    coordinator.catchup_timeout()
                ))
            })??;
            preceding = Some(header);
        }
        Ok(())
    }

    /// The epochs that have a stake table in storage.
    pub async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        self.fetcher
            .persistence
            .lock()
            .await
            .stored_stake_epochs()
            .await
    }

    /// Derives the table of the epoch `root` defines from the stored stake table events and
    /// writes it to storage, without putting it in memory or touching the chain config.
    /// `preceding_root` is the root one epoch below `root` (read by the dynamic block reward) and
    /// `next_root` the root one epoch above it, whose `next_stake_table_hash` decides the table's
    /// hash. A table that differs from the decided hash is not stored. Makes no L1 event request:
    /// events that storage lacks are an error.
    ///
    /// The live path's later store of the same epoch overwrites the table, validators and hash,
    /// and keeps this block reward when its own is missing. A stored SLH-DSA table lowers the
    /// first SLH-DSA epoch.
    #[cfg(feature = "node")]
    pub async fn store_derived_stake_table(
        &self,
        root: &Header,
        preceding_root: Option<&Header>,
        next_root: &Header,
    ) -> Result<StakeTableStoreOutcome, EpochCommitteesError> {
        let epoch_height = *self.epoch_height;
        if !is_epoch_root(root.height(), epoch_height) {
            return Err(EpochCommitteesError::NoRootBlock(root.height().into()));
        }
        let epoch = EpochNumber::new(epoch_from_block_number(root.height(), epoch_height) + 2);
        if next_root.height() != root.height() + epoch_height {
            return Err(EpochCommitteesError::Message(format!(
                "the next epoch root is at height {}, expected {}",
                next_root.height(),
                root.height() + epoch_height
            )));
        }

        let derived = self
            .derive_stake_table(
                epoch,
                root,
                None,
                PrecedingRoot::Supplied(preceding_root),
                EventSource::StoredOnly,
            )
            .await?;
        // Headers of old versions carry no decided hash: stored without comparison.
        if let Some((decided, derived_hash)) = next_root
            .next_stake_table_hash()
            .zip(derived.stake_table_hash)
            && decided != derived_hash
        {
            return Ok(StakeTableStoreOutcome::HashMismatch {
                decided,
                derived: derived_hash,
            });
        }

        self.store_derived_table(epoch, root, derived).await?;
        Ok(StakeTableStoreOutcome::Stored)
    }

    /// Writes `derived`, the table of `epoch` that `root` defines, to storage. Once an SLH-DSA
    /// table is stored, it lowers the first SLH-DSA epoch, as `reload_stake` would find it there.
    #[cfg(feature = "node")]
    async fn store_derived_table(
        &self,
        epoch: EpochNumber,
        root: &Header,
        derived: DerivedStakeTable,
    ) -> Result<(), EpochCommitteesError> {
        let scheme = derived.scheme;
        let persistence = self.fetcher.persistence.lock().await;
        persistence
            .store_epoch_root(epoch, root.clone())
            .await
            .map_err(EpochCommitteesError::Storage)?;
        persistence
            .store_all_validators(epoch, derived.all_validators)
            .await
            .map_err(EpochCommitteesError::Storage)?;
        // Last: the epoch counts as stored once its stake table is, so an interrupted store is
        // repeated.
        persistence
            .store_stake(
                epoch,
                derived.validators,
                derived.block_reward,
                derived.stake_table_hash,
                scheme,
            )
            .await
            .map_err(EpochCommitteesError::Storage)?;
        drop(persistence);
        if scheme == SchemeId::SlhDsa {
            self.inner.write().note_slh_dsa_epoch(epoch);
        }
        Ok(())
    }

    #[cfg(feature = "node")]
    pub async fn reload_stake(&mut self, limit: u64) {
        match self.fetcher.fetch_fixed_block_reward().await {
            Ok(block_reward) => {
                info!("Fetched block reward: {block_reward}");
                self.inner.write().fixed_block_reward = Some(block_reward);
            },
            Err(err) => {
                warn!("Failed to fetch the block reward when reloading the stake tables: {err}");
            },
        }

        // Load the `limit` latest stored stake tables
        let loaded_stake = match self
            .fetcher
            .persistence
            .lock()
            .await
            .load_latest_stake(limit)
            .await
        {
            Ok(Some(loaded)) => loaded,
            Ok(None) => {
                warn!("No stake table history found in persistence!");
                return;
            },
            Err(e) => {
                error!("Failed to load stake table history from persistence: {e}");
                return;
            },
        };

        let first_slh_dsa_epoch = self.first_stored_slh_dsa_epoch(&loaded_stake).await;
        if let Some(epoch) = first_slh_dsa_epoch {
            self.inner.write().note_slh_dsa_epoch(epoch);
        }

        let first_epoch = self.inner.read().first_epoch;
        for (epoch, (validators, block_reward), stake_table_hash, scheme) in loaded_stake {
            // `new` seeded the epochs up to `first_epoch + 1` with the genesis stake table.
            if epoch <= first_epoch + 1 {
                continue;
            }
            let committee =
                match EpochCommittee::new(validators, scheme, block_reward, stake_table_hash, None)
                {
                    Ok(committee) => committee,
                    Err(err) => {
                        error!(%epoch, "not reloading the stored stake table: {err}");
                        continue;
                    },
                };
            self.inner
                .write()
                .put_epoch_committee(epoch, Arc::new(committee));
        }
    }

    /// The lowest stored epoch whose stake table is SLH-DSA, from the reloaded
    /// tables `reloaded` and, when the oldest of them is already SLH-DSA, from
    /// the older stored tables. The search of the older tables holds the
    /// storage lock, so it is bounded by `storage_read_timeout`; when it runs
    /// out, the answer is the lowest reloaded SLH-DSA epoch.
    #[cfg(feature = "node")]
    async fn first_stored_slh_dsa_epoch(
        &self,
        reloaded: &[crate::v0_3::IndexedStake],
    ) -> Option<EpochNumber> {
        let oldest = reloaded.iter().map(|(epoch, ..)| *epoch).min()?;
        let first_reloaded = reloaded
            .iter()
            .filter(|(.., scheme)| *scheme == SchemeId::SlhDsa)
            .map(|(epoch, ..)| *epoch)
            .min()?;
        if first_reloaded > oldest {
            return Some(first_reloaded);
        }
        let search = self.search_stored_slh_dsa_epoch(first_reloaded);
        match tokio::time::timeout(self.storage_read_timeout, search).await {
            Ok(first) => Some(first),
            Err(_) => {
                warn!(
                    timeout = ?self.storage_read_timeout,
                    "the search for the first stored SLH-DSA epoch timed out"
                );
                Some(first_reloaded)
            },
        }
    }

    /// The lowest stored epoch with an SLH-DSA stake table, where the stored
    /// table of `known` is SLH-DSA.
    ///
    /// The switch has no way back, so the stored tables are BLS up to some epoch
    /// and SLH-DSA from it on, and a binary search reads about log2 of their count.
    /// A failed read ends the search at the lowest SLH-DSA epoch found so far,
    /// which is never below the real switch.
    #[cfg(feature = "node")]
    async fn search_stored_slh_dsa_epoch(&self, known: EpochNumber) -> EpochNumber {
        let persistence = self.fetcher.persistence.lock().await;
        let below: Vec<EpochNumber> = match persistence.stored_stake_epochs().await {
            Ok(stored) => stored.range(..known).copied().collect(),
            Err(err) => {
                warn!(%err, "cannot list the stored stake tables below epoch {known}");
                return known;
            },
        };
        // `below[..low]` is BLS, `below[high..]` and `first` are SLH-DSA.
        let (mut low, mut high, mut first) = (0, below.len(), known);
        while low < high {
            let middle = low + (high - low) / 2;
            match persistence.load_stake(below[middle]).await {
                Ok(Some((.., SchemeId::SlhDsa))) => (first, high) = (below[middle], middle),
                Ok(Some(_)) => low = middle + 1,
                Ok(None) | Err(_) => {
                    warn!(epoch = %below[middle], "cannot read a stored stake table's scheme");
                    break;
                },
            }
        }
        first
    }

    /// Get root leaf header for a given epoch
    fn map_header<E, F, R>(&self, epoch: E, f: F) -> Option<R>
    where
        E: Into<EpochNumber>,
        F: FnMut(&Header) -> R,
    {
        self.inner
            .read()
            .epoch_committee(epoch.into())
            .and_then(|committee| committee.header.as_ref().map(f))
    }

    /// Run `epoch` and `epoch + 1` on the genesis stake table with the initial DRB result.
    fn seed_first_epoch(&self, epoch: EpochNumber) {
        let rand_comm = Arc::new(
            self.randomized_committee(EpochNumber::genesis(), INITIAL_DRB_RESULT)
                .expect("committee exist at genesis"),
        );

        let mut inner = self.inner.write();
        let epoch_committee = inner
            .epoch_committee(EpochNumber::genesis())
            .expect("committee exists at genesis")
            .clone();

        // Build snapshots for `epoch` and `epoch + 1` with the genesis
        // stake table and the initial DRB result.
        inner.put_epoch_committee(epoch, epoch_committee.clone());
        inner.put_randomized_committee(epoch, rand_comm.clone());
        inner.put_epoch_committee(epoch + 1, epoch_committee);
        inner.put_randomized_committee(epoch + 1, rand_comm);
    }

    fn randomized_committee(
        &self,
        epoch: EpochNumber,
        drb: DrbResult,
    ) -> Option<RandomizedCommittee<StakeTableEntry<PubKey>>> {
        let inner = self.inner.read();
        let Some(raw_stake_table) = inner.epoch_committee(epoch) else {
            error!(
                "randomized_committee({epoch}, {drb:?}) was called, but we do not yet have the \
                 stake table for epoch {epoch}"
            );
            return None;
        };

        let leaders = raw_stake_table
            .eligible_leaders
            .clone()
            .into_iter()
            .map(|peer_config| peer_config.stake_table_entry)
            .collect::<Vec<_>>();

        Some(generate_stake_cdf(leaders, drb))
    }
}

/// returns the block reward for the given epoch.
///
/// Reward depends on the epoch root header version:
/// V3: Returns the fixed block reward as V3 only supports fixed reward
/// >= V4 : Returns the dynamic block reward
///
/// It also attempts catchup for the root header if not present in the committee,
/// and also for the stake table of the previous epoch
/// before computing the dynamic block reward
pub async fn fetch_and_calculate_block_reward(
    coordinator: EpochMembershipCoordinator<SeqTypes>,
    current_epoch: EpochNumber,
) -> anyhow::Result<RewardAmount> {
    let committee;
    let first_epoch;
    let fixed_block_reward;
    {
        let membership = coordinator.membership().inner.read();
        fixed_block_reward = membership.fixed_block_reward;

        committee = membership
            .epoch_committee(current_epoch)
            .context(format!("committee not found for epoch={current_epoch:?}"))?
            .clone();

        // Return early if committee has a reward already
        if let Some(reward) = committee.block_reward {
            return Ok(reward);
        }

        first_epoch = membership.first_epoch;
    }

    if *current_epoch <= *first_epoch + 1 {
        bail!(
            "epoch is in first two epochs: current_epoch={current_epoch}, \
             first_epoch={first_epoch}"
        );
    }

    let header = match committee.header.clone() {
        Some(header) => header,
        None => {
            let root_epoch = current_epoch.checked_sub(2).context(format!(
                "Epoch calculation underflow (current_epoch={current_epoch})"
            ))?;

            info!(?root_epoch, "catchup epoch root header");

            let leaf = coordinator
                .get_epoch_root(EpochNumber::new(root_epoch))
                .await
                .with_context(|| format!("Failed to get epoch root for root_epoch={root_epoch}"))?;
            leaf.block_header().clone()
        },
    };

    if header.version() <= EPOCH_VERSION {
        return fixed_block_reward.context(format!(
            "Fixed block reward not found for current_epoch={current_epoch}"
        ));
    }

    let prev_epoch_u64 = current_epoch.checked_sub(1).context(format!(
        "Underflow: cannot compute previous epoch when current_epoch={current_epoch}"
    ))?;

    let prev_epoch = EpochNumber::new(prev_epoch_u64);

    // If the previous epoch is not in the first two epochs,
    // there should be a stake table for it
    if *prev_epoch > *first_epoch + 1
        && let Err(err) = coordinator.stake_table_for_epoch(prev_epoch)
    {
        info!("failed to get membership for epoch={prev_epoch:?}: {err:#}");

        coordinator
            .wait_for_catchup(prev_epoch)
            .await
            .context(format!("failed to catch up for epoch={prev_epoch}"))?;
    }

    coordinator
        .membership()
        .calculate_dynamic_block_reward(
            current_epoch,
            &header,
            &committee.validators,
            PrecedingRoot::Peers(&coordinator),
        )
        .await
        .with_context(|| {
            format!("dynamic block reward calculation failed for epoch={current_epoch}")
        })?
        .with_context(|| format!("dynamic block reward returned None. epoch={current_epoch}"))
}

impl Membership<SeqTypes> for EpochCommittees {
    type Error = EpochCommitteesError;
    type Snapshot = EpochSnapshot;

    fn snapshot(&self, epoch: EpochNumber) -> Option<Self::Snapshot> {
        self.inner.read().snapshots.get(&epoch).cloned()
    }

    /// Load the committee for `epoch` from storage.
    ///
    /// Everything persisted for the epoch is restored: the stake table, the
    /// epoch root header, and the randomized committee (rebuilt from the DRB
    /// result).
    async fn load_stake_table(&self, epoch: EpochNumber) -> Option<Self::Snapshot> {
        if let Some(snapshot) = self.snapshot(epoch) {
            return Some(snapshot);
        }
        let locks = tokio::time::timeout(self.storage_read_timeout, async {
            // Ensure there is only one `load_stake_table` at a time:
            let guard = self.load_from_storage_lock.lock().await;
            // Check if someone else won the race while we queued.
            if let Some(snapshot) = self.snapshot(epoch) {
                return Err(snapshot);
            }
            let persistence = self.fetcher.persistence.lock().await;
            Ok((guard, persistence))
        })
        .await;
        let (_guard, persistence) = match locks {
            Ok(Ok(locks)) => locks,
            // Someone else loaded the epoch while we queued for the first lock.
            Ok(Err(snapshot)) => return Some(snapshot),
            Err(_) => {
                // A timeout can also mean a won race.
                if let Some(snapshot) = self.snapshot(epoch) {
                    return Some(snapshot);
                }
                warn!(
                    %epoch,
                    timeout = ?self.storage_read_timeout,
                    "timed out queueing for the storage locks; treating the epoch as not persisted"
                );
                return None;
            },
        };
        // Check if someone else won the race:
        if let Some(snapshot) = self.snapshot(epoch) {
            return Some(snapshot);
        }
        // Bound the reads so a stalled query cannot pin the locks held above.
        let read = tokio::time::timeout(self.storage_read_timeout, async {
            let stake = match persistence.load_stake(epoch).await {
                Ok(Some(stake)) => stake,
                Ok(None) => return None,
                Err(err) => {
                    warn!(%err, "failed to load stake table for epoch {epoch} from persistence");
                    return None;
                },
            };
            let drb = match persistence.load_drb_result(epoch).await {
                Ok(drb) => drb,
                Err(err) => {
                    warn!(%err, "failed to load drb result for epoch {epoch} from persistence");
                    None
                },
            };
            let header = match persistence.load_epoch_root(epoch).await {
                Ok(header) => header,
                Err(err) => {
                    warn!(%err, "failed to load epoch root for epoch {epoch} from persistence");
                    None
                },
            };
            Some((stake, drb, header))
        })
        .await;
        let ((validators, block_reward, stake_table_hash, scheme), drb, header) = match read {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return None,
            Err(_) => {
                if let Some(snapshot) = self.snapshot(epoch) {
                    return Some(snapshot);
                }
                warn!(
                    %epoch,
                    timeout = ?self.storage_read_timeout,
                    "storage reads for the stake table timed out; treating the epoch as not \
                     persisted"
                );
                return None;
            },
        };
        drop(persistence);
        info!(
            %epoch,
            has_drb = drb.is_some(),
            has_header = header.is_some(),
            "stake table loaded from persistence"
        );
        let committee =
            match EpochCommittee::new(validators, scheme, block_reward, stake_table_hash, header) {
                Ok(committee) => Arc::new(committee),
                Err(err) => {
                    warn!(%epoch, "the stored stake table cannot be used: {err}");
                    return None;
                },
            };
        let randomized = drb.map(|drb| {
            let leaders = committee
                .eligible_leaders
                .iter()
                .map(|peer_config| peer_config.stake_table_entry.clone())
                .collect();
            Arc::new(generate_stake_cdf(leaders, drb))
        });
        let mut inner = self.inner.write();
        inner.put_epoch_committee(epoch, committee);
        if let Some(randomized) = randomized {
            inner.put_randomized_committee(epoch, randomized);
        }
        inner.snapshots.get(&epoch).cloned()
    }

    fn genesis_stake_tables(&self) -> GenesisStakeTables<SeqTypes> {
        self.inner.read().genesis.clone()
    }

    /// Adds the epoch committee and block reward for a given epoch,
    /// either by fetching from L1 or using local state if available.
    /// It also calculates and stores the block reward based on header version.
    #[cfg(not(feature = "node"))]
    async fn add_epoch_root(
        &self,
        _block_header: Header,
        _coordinator: &EpochMembershipCoordinator<SeqTypes>,
    ) -> Result<(), Self::Error> {
        // Fetching stake table events for the new epoch requires an L1 client.
        unimplemented!("add_epoch_root requires the node feature");
    }

    /// Adds the epoch committee and block reward for a given epoch,
    /// either by fetching from L1 or using local state if available.
    /// It also calculates and stores the block reward based on header version.
    #[cfg(feature = "node")]
    async fn add_epoch_root(
        &self,
        block_header: Header,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
    ) -> Result<(), Self::Error> {
        self.install_root(block_header, PrecedingRoot::Peers(coordinator))
            .await
    }

    async fn get_epoch_root(
        &self,
        epoch: EpochNumber,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
    ) -> Result<Leaf2, Self::Error> {
        let block_height = root_block_in_epoch(*epoch, *self.epoch_height());
        let peers = self.fetcher.peers.clone();

        // the root block may not exist anywhere yet
        // Each attempt tries all peers once
        // `retry` only scales the per peer timeout
        for retry in 0..3 {
            match peers
                .try_fetch_leaf(retry, coordinator.clone(), block_height)
                .await
            {
                Ok(leaf) => return Ok(leaf),
                Err(err) => {
                    warn!(%epoch, block_height, retry, "failed to fetch epoch root leaf: {err:#}");
                },
            }
        }
        Err(Self::Error::Catchup(anyhow::anyhow!(
            "failed to fetch epoch root leaf for epoch {epoch} (block {block_height}) from peers"
        )))
    }

    async fn get_epoch_drb(
        &self,
        epoch: EpochNumber,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
    ) -> Result<DrbResult, Self::Error> {
        let peers = self.fetcher.peers.clone();

        // Try to retrieve the DRB result from an existing snapshot's randomized committee.
        if let Some(snap) = self.snapshot(epoch)
            && let Some(rand) = &snap.inner.randomized
        {
            return Ok(rand.drb_result());
        }

        // Otherwise, we try to fetch the epoch root leaf
        let previous_epoch = match epoch.checked_sub(1) {
            Some(epoch) => EpochNumber::new(epoch),
            None => {
                return self
                    .snapshot(epoch)
                    .and_then(|s| s.inner.randomized.as_ref().map(|r| r.drb_result()))
                    .ok_or_else(|| {
                        Self::Error::Message(format!(
                            "Missing randomized committee for epoch {epoch}"
                        ))
                    });
            },
        };

        let block_height = transition_block_for_epoch(*previous_epoch, *self.epoch_height());

        debug!(
            "Getting DRB for epoch {}, block height {}",
            epoch, block_height
        );
        let drb_leaf = peers
            .try_fetch_leaf(1, coordinator.clone(), block_height)
            .await
            .map_err(Self::Error::Catchup)?;

        let Some(drb) = drb_leaf.next_drb_result else {
            error!(
                "We received a leaf that should contain a DRB result, but the DRB result is \
                 missing: {:?}",
                drb_leaf
            );

            return Err(Self::Error::Message(
                "DRB leaf is missing the DRB result.".to_string(),
            ));
        };

        Ok(drb)
    }

    fn add_drb_result(&self, epoch: EpochNumber, drb: DrbResult) {
        info!("Adding DRB result {drb:?} to epoch {epoch}");
        if let Some(committee) = self.randomized_committee(epoch, drb) {
            self.inner
                .write()
                .put_randomized_committee(epoch, Arc::new(committee));
        }
    }

    fn first_epoch(&self) -> EpochNumber {
        self.inner.read().first_epoch
    }

    fn highest_known_epoch(&self) -> Option<EpochNumber> {
        self.inner.read().snapshots.keys().max().copied()
    }

    fn first_slh_dsa_epoch(&self) -> Option<EpochNumber> {
        self.inner.read().first_slh_dsa_epoch
    }

    fn add_da_committee(&self, first_epoch: EpochNumber, committee: Vec<PeerConfig<SeqTypes>>) {
        let indexed_committee: HashMap<PubKey, _> = committee
            .iter()
            .map(|peer_config| {
                (
                    PubKey::public_key(&peer_config.stake_table_entry),
                    peer_config.clone(),
                )
            })
            .collect();

        let da_committee = Arc::new(DaCommittee {
            committee,
            indexed_committee,
        });

        let mut inner = self.inner.write();
        inner
            .da_committees
            .insert(first_epoch, da_committee.clone());

        // The DA committee inserted at `first_epoch` applies to every epoch
        // up to (but not including) the next `da_committees` key. Snapshots
        // for those epochs were built with whatever DA was current at the
        // time and must be rebuilt so reads of `da_stake_table()` etc.
        // reflect the new committee.
        let upper = inner
            .da_committees
            .range((Bound::Excluded(first_epoch), Bound::Unbounded))
            .next()
            .map(|(k, _)| *k);

        let range = if let Some(u) = upper {
            (Bound::Included(first_epoch), Bound::Excluded(u))
        } else {
            (Bound::Included(first_epoch), Bound::Unbounded)
        };

        let affected: Vec<EpochNumber> = inner.snapshots.range(range).map(|(k, _)| *k).collect();
        let first_epoch_field = inner.first_epoch;

        for epoch in affected {
            let Some(existing) = inner.snapshots.get(&epoch) else {
                continue;
            };
            let new_snapshot = EpochSnapshot::new(
                epoch,
                first_epoch_field,
                existing.inner.committee.clone(),
                existing.inner.randomized.clone(),
                da_committee.clone(),
            );
            inner.snapshots.insert(epoch, new_snapshot);
        }
    }
}

/// What `EpochCommittees::store_derived_stake_table` did.
#[cfg(feature = "node")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StakeTableStoreOutcome {
    /// The table was written to storage.
    Stored,
    /// The derived table's hash differs from the decided one; nothing was written.
    HashMismatch {
        decided: StakeTableHash,
        derived: StakeTableHash,
    },
}

#[derive(Error, Debug)]
pub enum EpochCommitteesError {
    #[error("could not lookup leader")]
    LeaderLookupError,

    #[error("block {0} is not the root block for an epoch")]
    NoRootBlock(BlockNumber),

    #[error("fetcher error: {0}")]
    Fetcher(#[source] anyhow::Error),

    #[error("{0}")]
    Message(String),

    #[error("state catchup error: {0}")]
    Catchup(#[source] anyhow::Error),

    #[error("reward calculation error: {0}")]
    Reward(#[source] anyhow::Error),

    /// A stake table or validator set write failed.
    #[error("storage error: {0}")]
    Storage(#[source] anyhow::Error),
}

/// Where the block reward of an installed table takes the timestamp of the root below its header.
#[cfg_attr(not(feature = "node"), allow(dead_code))]
#[derive(Clone, Copy)]
enum PrecedingRoot<'a> {
    /// The held committee below, else a leaf through the coordinator; a missing reward is stored
    /// as such.
    Peers(&'a EpochMembershipCoordinator<SeqTypes>),
    /// The given header (`None` where the reward assumes the block time), for a seed or the
    /// backfill: no held header, no peer fetch; a missing reward is an error.
    Supplied(Option<&'a Header>),
}

#[cfg(feature = "node")]
impl PrecedingRoot<'_> {
    /// Whether the root comes from the caller, as in a seed or the backfill.
    fn is_supplied(self) -> bool {
        matches!(self, Self::Supplied(_))
    }
}

impl Inner {
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    /// The held stake table hash of `epoch`, when both it and `decided` are set and differ. A held
    /// table without a hash is not compared; that logs a warning.
    fn hash_mismatch(
        &self,
        epoch: EpochNumber,
        decided: Option<StakeTableHash>,
    ) -> Option<StakeTableHash> {
        let decided = decided?;
        let Some(held) = self.epoch_committee(epoch)?.stake_table_hash else {
            warn!(
                ?epoch,
                "stake table has no stored hash, skipping the hash comparison"
            );
            return None;
        };
        (decided != held).then_some(held)
    }

    /// The DA committee that applies to `epoch`, or the genesis DA committee
    /// when no explicit DA committee covers it.
    fn resolve_da_committee(&self, epoch: EpochNumber) -> Arc<DaCommittee> {
        // The greatest key ≤ `epoch` is the DA committee that applies.
        self.da_committees
            .range((Bound::Included(0.into()), Bound::Included(epoch)))
            .last()
            .map(|(_, committee)| committee.clone())
            .unwrap_or_else(|| self.genesis_da_committee.clone())
    }

    /// Borrow the per-epoch `EpochCommittee` if loaded.
    fn epoch_committee(&self, e: EpochNumber) -> Option<&Arc<EpochCommittee>> {
        self.snapshots.get(&e).map(|s| &s.inner.committee)
    }

    fn address(&self, e: EpochNumber, key: &PubKey) -> anyhow::Result<Address> {
        self.epoch_committee(e)
            .context("state for found")?
            .address_mapping
            .get(key)
            .copied()
            .context(format!(
                "failed to get ethereum address for bls key {key}. epoch={e}"
            ))
    }

    fn active_validators(&self, e: EpochNumber) -> anyhow::Result<AuthenticatedValidatorMap> {
        Ok(self
            .epoch_committee(e)
            .context("state not found")?
            .validators
            .clone())
    }

    /// Rebuild (or insert) the snapshot for `epoch` carrying forward
    /// `randomized` from any existing snapshot for that epoch.
    fn put_epoch_committee(&mut self, epoch: EpochNumber, committee: Arc<EpochCommittee>) {
        if committee.scheme == SchemeId::SlhDsa {
            self.note_slh_dsa_epoch(epoch);
        }
        let randomized = self
            .snapshots
            .get(&epoch)
            .and_then(|s| s.inner.randomized.clone());
        let da_committee = self.resolve_da_committee(epoch);
        let first_epoch = self.first_epoch;
        self.snapshots.insert(
            epoch,
            EpochSnapshot::new(epoch, first_epoch, committee, randomized, da_committee),
        );
    }

    /// Lower the first SLH-DSA epoch to `epoch`, if `epoch` is below it.
    fn note_slh_dsa_epoch(&mut self, epoch: EpochNumber) {
        self.first_slh_dsa_epoch = Some(
            self.first_slh_dsa_epoch
                .map_or(epoch, |first| first.min(epoch)),
        );
    }

    /// Rebuild the snapshot for `epoch` with a new randomized committee,
    /// carrying forward the existing committee/da. No-op if no snapshot
    /// for `epoch` exists yet.
    fn put_randomized_committee(
        &mut self,
        epoch: EpochNumber,
        randomized: Arc<RandomizedCommittee<StakeTableEntry<PubKey>>>,
    ) {
        let Some(existing) = self.snapshots.get(&epoch).cloned() else {
            return;
        };
        let committee = existing.inner.committee.clone();
        let da_committee = existing.inner.da_committee.clone();
        let first_epoch = self.first_epoch;
        self.snapshots.insert(
            epoch,
            EpochSnapshot::new(
                epoch,
                first_epoch,
                committee,
                Some(randomized),
                da_committee,
            ),
        );
    }

    /// Evict snapshots more than [`RECENT_STAKE_TABLES_LIMIT`] epochs below
    /// `added`. Below `prune_cutoff` only a table whose successor is held goes, as the successor
    /// install is what stores it.
    ///
    /// `prune_cutoff` only ever moves forward: `add_epoch_root` also runs for old
    /// epochs during catchup, and a lagging insert must neither evict newer
    /// state nor evict itself before its readers had a chance to observe it.
    /// An insert below `prune_cutoff`, a walk below a seeded window, evicts
    /// below its own cutoff and leaves everything above it. A contiguous walk keeps its
    /// last `RECENT_STAKE_TABLES_LIMIT + 1` tables.
    ///
    /// `da_committees` is exempt: it holds one entry per configured DA
    /// committee (seeded from config at startup and on upgrade certificates),
    /// so it is bounded, and `resolve_da_committee`'s greatest-key-below
    /// lookup needs the full history for re-inserted old epochs.
    #[cfg_attr(not(feature = "node"), allow(dead_code))]
    fn prune_epochs(&mut self, added: EpochNumber) {
        let cutoff = EpochNumber::new(added.saturating_sub(RECENT_STAKE_TABLES_LIMIT));
        let below_cutoff = cutoff < self.prune_cutoff;
        self.prune_cutoff = self.prune_cutoff.max(cutoff);
        // The snapshots for `first_epoch` and `first_epoch + 1` (seeded by
        // `new`) are never evicted:
        let keep = self.first_epoch + 1u64;
        let evict: Vec<_> = self
            .snapshots
            .keys()
            .filter(|e| {
                **e > keep
                    && **e < cutoff
                    && (!below_cutoff || self.snapshots.contains_key(&(**e + 1)))
            })
            .copied()
            .collect();
        for epoch in evict {
            self.snapshots.remove(&epoch);
        }
    }
}

/// A consistent per-epoch view of `EpochCommittees`.
///
/// Returned by [`Membership::snapshot`].
#[derive(Clone, Debug)]
pub struct EpochSnapshot {
    inner: Arc<EpochSnapshotInner>,
}

#[derive(Debug)]
struct EpochSnapshotInner {
    epoch: EpochNumber,
    first_epoch: EpochNumber,
    committee: Arc<EpochCommittee>,
    randomized: Option<Arc<RandomizedCommittee<StakeTableEntry<PubKey>>>>,
    da_committee: Arc<DaCommittee>,
}

impl EpochSnapshot {
    fn new(
        epoch: EpochNumber,
        first_epoch: EpochNumber,
        committee: Arc<EpochCommittee>,
        randomized: Option<Arc<RandomizedCommittee<StakeTableEntry<PubKey>>>>,
        da_committee: Arc<DaCommittee>,
    ) -> Self {
        Self {
            inner: Arc::new(EpochSnapshotInner {
                epoch,
                first_epoch,
                committee,
                randomized,
                da_committee,
            }),
        }
    }
}

impl EpochSnapshot {
    /// Index of `key` in this epoch's stake table, if present.
    pub fn validator_index(&self, key: &PubKey) -> Option<usize> {
        self.inner.committee.stake_table.get_index_of(key)
    }

    /// The full validator record (account, stake, delegators, etc.) for `key`.
    pub fn validator_config(
        &self,
        key: &PubKey,
    ) -> anyhow::Result<&AuthenticatedValidator<BLSPubKey>> {
        let address = self
            .inner
            .committee
            .address_mapping
            .get(key)
            .context(format!(
                "failed to get ethereum address for bls key {key}. epoch={}",
                self.inner.epoch
            ))?;
        self.inner
            .committee
            .validators
            .get(address)
            .context("validator not found")
    }

    pub fn epoch_block_reward(&self) -> Option<RewardAmount> {
        self.inner.committee.block_reward
    }

    pub fn validators(&self) -> &AuthenticatedValidatorMap {
        &self.inner.committee.validators
    }

    /// The L1 account of each validator, by the key this epoch's stake table names it by.
    ///
    /// Empty for a stake table that was configured and not selected from L1.
    pub fn accounts(&self) -> &ValidatorAccounts {
        &self.inner.committee.address_mapping
    }
}

impl MembershipSnapshot<SeqTypes> for EpochSnapshot {
    type Error = EpochCommitteesError;
    type StakeTableHash = StakeTableState;

    fn epoch(&self) -> EpochNumber {
        self.inner.epoch
    }

    fn first_epoch(&self) -> EpochNumber {
        self.inner.first_epoch
    }

    fn has_drb(&self) -> bool {
        self.inner.randomized.is_some()
    }

    fn stake_table(&self) -> impl ExactSizeIterator<Item = &PeerConfig<SeqTypes>> + Send {
        self.inner.committee.stake_table.values()
    }

    fn da_stake_table(&self) -> impl ExactSizeIterator<Item = &PeerConfig<SeqTypes>> + Send {
        self.inner.da_committee.committee.iter()
    }

    fn committee_members(&self, _: ViewNumber) -> impl ExactSizeIterator<Item = &PubKey> + Send {
        self.inner.committee.stake_table.keys()
    }

    fn da_committee_members(&self, _: ViewNumber) -> impl ExactSizeIterator<Item = &PubKey> + Send {
        self.inner.da_committee.indexed_committee.keys()
    }

    fn stake(&self, key: &PubKey) -> Option<PeerConfig<SeqTypes>> {
        self.inner.committee.stake_table.get(key).cloned()
    }

    fn da_stake(&self, key: &PubKey) -> Option<PeerConfig<SeqTypes>> {
        self.inner.da_committee.indexed_committee.get(key).cloned()
    }

    /// Read from the validator record the committee was selected with. The genesis committee,
    /// which runs the first two epochs, keeps no records.
    fn registered_slh_dsa_key(&self, key: &PubKey) -> Option<PubKey> {
        let committee = &self.inner.committee;
        let address = committee.address_mapping.get(key)?;
        committee
            .validators
            .get(address)?
            .consensus_key(SchemeId::SlhDsa)
    }

    /// Read from the validator record the committee was selected with, like
    /// `registered_slh_dsa_key`.
    fn registered_bls_key(&self, key: &PubKey) -> Option<PubKey> {
        let committee = &self.inner.committee;
        let address = committee.address_mapping.get(key)?;
        committee
            .validators
            .get(address)?
            .consensus_key(SchemeId::Bls)
    }

    fn has_stake(&self, key: &PubKey) -> bool {
        self.stake(key)
            .map(|x| x.stake_table_entry.stake() > U256::ZERO)
            .unwrap_or_default()
    }

    fn has_da_stake(&self, key: &PubKey) -> bool {
        self.da_stake(key)
            .map(|x| x.stake_table_entry.stake() > U256::ZERO)
            .unwrap_or_default()
    }

    /// Returns the leader's public key for a given view number in this epoch.
    ///
    /// # Errors
    ///
    /// Returns `LeaderLookupError` if the snapshot's epoch is before
    /// `first_epoch`, the randomized committee is missing, or the epoch has
    /// no eligible leader.
    fn lookup_leader(&self, view: ViewNumber) -> Result<PubKey, Self::Error> {
        let inner = &self.inner;
        let first_epoch = inner.first_epoch;
        if inner.epoch < first_epoch {
            error!(
                "leader requested for epoch {} before first epoch {first_epoch}",
                inner.epoch,
            );
            return Err(EpochCommitteesError::LeaderLookupError);
        }
        let Some(rand) = inner.randomized.as_deref() else {
            error!(
                "missing randomized committee for epoch {} in snapshot",
                inner.epoch,
            );
            return Err(EpochCommitteesError::LeaderLookupError);
        };
        // `select_randomized_leader` panics on an empty committee. `new` seeds
        // one when the genesis stake table has no staked member.
        if inner.committee.eligible_leaders.is_empty() {
            error!("no eligible leader for epoch {}", inner.epoch);
            return Err(EpochCommitteesError::LeaderLookupError);
        }
        Ok(PubKey::public_key(&select_randomized_leader(rand, *view)))
    }

    fn stake_table_hash(&self) -> Option<Commitment<Self::StakeTableHash>> {
        self.inner.committee.stake_table_hash
    }
}

/// Ends the process, as a retry cannot fix a hash mismatch. Panics under test.
#[cfg(feature = "node")]
fn end_process_on_hash_mismatch(
    decided: Option<StakeTableHash>,
    actual: Option<StakeTableHash>,
) -> ! {
    let message = format!(
        "The decided block header's `next_stake_table_hash` does not match the hash of the stake \
         table we have. This is an unrecoverable error likely due to issues with your L1 RPC \
         provider. Decided:\n\n{decided:?}Actual:\n\n{actual:?}"
    );
    if cfg!(test) {
        panic!("{message}");
    }
    error!("{message}");
    // Lets the batched log exporter send the line.
    std::thread::sleep(Duration::from_secs(2));
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use committable::Committable;
    use hotshot_query_service::testing::mocks::MOCK_UPGRADE;
    use hotshot_types::{
        ValidatorConfig,
        traits::{BlockPayload, block_contents::BlockHeader},
    };
    use rstest::rstest;
    use tokio::{task::JoinSet, time::Duration};

    use super::*;
    use crate::{
        NodeState, Payload, Transaction,
        traits::{EventsPersistenceRead, MembershipPersistence},
    };

    /// Wall-clock target each concurrency test runs for. Long enough to
    /// catch flaky races that one-shot tests would miss; short enough to
    /// be tolerable in CI.
    const TEST_DURATION: Duration = Duration::from_secs(5);

    fn build_committees(num_peers: u64) -> EpochCommittees {
        build_committees_with_fetcher(num_peers, Fetcher::mock(), EpochNumber::genesis())
    }

    fn build_committees_with_fetcher(
        num_peers: u64,
        fetcher: Fetcher,
        first_epoch: EpochNumber,
    ) -> EpochCommittees {
        let peers: Vec<PeerConfig<SeqTypes>> = (0..num_peers)
            .map(|i| {
                ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [42u8; 32],
                    i,
                    U256::from(100),
                    true,
                )
                .public_config()
            })
            .collect();
        EpochCommittees::new(peers.clone(), peers, None, fetcher, 100u64, first_epoch)
            .expect("genesis without duplicate keys")
    }

    /// Keep the registered records fixed across the upgrade. Only the root version
    /// selects the key, and each root may install only its R+2 committee.
    #[tokio::test]
    async fn signing_roots_select_the_committee_two_epochs_later() {
        use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
        use hotshot_types::{addr::NetAddr, slh_dsa::SlhDsaPubKey, x25519};

        use crate::v0_3::RegisteredValidator;

        let slh_bytes = [7u8; 32];
        let validator = RegisteredValidator {
            slh_dsa_key: Some(SlhDsaKeyBytes::from(slh_bytes)),
            x25519_key: Some(
                x25519::Keypair::generated_from_seed_indexed([5; 32], 0)
                    .unwrap()
                    .public_key(),
            ),
            p2p_addr: Some(NetAddr::named("validator.test".to_owned(), 9000)),
            ..RegisteredValidator::<BLSPubKey>::mock()
        };
        let bls = PubKey::Bls(validator.stake_table_key.unwrap());
        let slh = PubKey::SlhDsa(SlhDsaPubKey::try_from(slh_bytes.as_slice()).unwrap());
        let state = StakeTableState::new(
            [(validator.account, validator)].into_iter().collect(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let hash = state.commit();
        let mut fetcher = Fetcher::mock();
        fetcher.replayed_state = Some(Arc::new(state));
        *fetcher.initial_supply.write().await = Some(U256::from(1_000_000_000u64));
        let committees = build_committees_with_fetcher(1, fetcher, EpochNumber::new(1));
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(100).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );

        for (json, height, selected_epoch, expected_key) in [
            (
                include_str!("../../../../../../data/v7/header.json"),
                95,
                3,
                bls,
            ),
            (
                include_str!("../../../../../../data/v8/header.json"),
                195,
                4,
                slh,
            ),
        ] {
            let mut root: Header = serde_json::from_str(json).unwrap();
            *root.height_mut() = height;
            root.set_next_stake_table_hash(hash);
            coordinator.add_epoch_root(root).await.unwrap();
            let epoch = EpochNumber::new(selected_epoch);
            let membership = coordinator.stake_table_for_epoch(epoch).unwrap();
            assert_eq!(
                membership
                    .stake_table()
                    .map(|peer| peer.stake_table_entry.stake_key)
                    .collect::<Vec<_>>(),
                [expected_key]
            );
            assert!(committees.snapshot(epoch + 1).is_none());
        }
        assert!(
            coordinator
                .stake_table_for_epoch(EpochNumber::new(3))
                .unwrap()
                .stake(&bls)
                .is_some()
        );
    }

    /// Persistence stub holding stake tables for epochs 7 and 8, plus a DRB
    /// result and an epoch root header for epoch 7 only. `stored_headers`
    /// records headers written via `store_epoch_root`, independent of
    /// `header`. `fail_next_store` makes the next `store_epoch_root` fail
    /// once, then clears itself.
    #[derive(Debug)]
    struct MockStakeStore {
        header: Header,
        stored_headers: std::sync::Mutex<HashMap<EpochNumber, Header>>,
        fail_next_store: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::traits::MembershipPersistence for MockStakeStore {
        async fn load_stake(
            &self,
            epoch: EpochNumber,
        ) -> anyhow::Result<Option<crate::traits::StakeTuple>> {
            Ok((*epoch == 7 || *epoch == 8)
                .then(|| (Default::default(), None, None, SchemeId::Bls)))
        }

        async fn load_latest_stake(
            &self,
            _limit: u64,
        ) -> anyhow::Result<Option<Vec<crate::v0_3::IndexedStake>>> {
            Ok(None)
        }

        async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
            Ok(BTreeSet::new())
        }

        async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
            Ok((*epoch == 7).then_some([7; 32]))
        }

        async fn load_epoch_root(&self, epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
            if let Some(header) = self.stored_headers.lock().unwrap().get(&epoch) {
                return Ok(Some(header.clone()));
            }
            Ok((*epoch == 7).then(|| self.header.clone()))
        }

        async fn store_epoch_root(
            &self,
            epoch: EpochNumber,
            block_header: Header,
        ) -> anyhow::Result<()> {
            if self.fail_next_store.swap(false, Ordering::SeqCst) {
                anyhow::bail!("injected store_epoch_root failure");
            }
            self.stored_headers
                .lock()
                .unwrap()
                .insert(epoch, block_header);
            Ok(())
        }

        async fn store_stake(
            &self,
            _epoch: EpochNumber,
            _stake: AuthenticatedValidatorMap,
            _block_reward: Option<RewardAmount>,
            _stake_table_hash: Option<StakeTableHash>,
            _scheme: SchemeId,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_events(
            &self,
            _l1_finalized: u64,
            _events: Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load_events(
            &self,
            _from_l1_block: u64,
            _l1_finalized: u64,
        ) -> anyhow::Result<(
            Option<crate::traits::EventsPersistenceRead>,
            Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        )> {
            Ok((None, vec![]))
        }

        async fn delete_stake_tables(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_all_validators(
            &self,
            _epoch: EpochNumber,
            _all_validators: IndexMap<Address, crate::v0_3::RegisteredValidator<BLSPubKey>>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load_all_validators(
            &self,
            _epoch: EpochNumber,
            _offset: u64,
            _limit: u64,
        ) -> anyhow::Result<Vec<crate::v0_3::RegisteredValidator<BLSPubKey>>> {
            Ok(vec![])
        }
    }

    // `load_stake_table` materializes a snapshot from the persisted stake
    // table (e.g. after eviction by `prune_epochs`) without network catchup,
    // including the randomized committee and the epoch root header when
    // they are persisted.
    #[tokio::test]
    async fn restore_stake_table_from_persistence() {
        let store = MockStakeStore {
            header: build_epoch_root_header().await,
            stored_headers: Default::default(),
            fail_next_store: Default::default(),
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());

        // Epoch 7 has a stake table, a DRB result and a root header in storage.
        let seven = EpochNumber::new(7);
        assert!(committees.snapshot(seven).is_none());
        assert!(committees.load_stake_table(seven).await.is_some());
        let snapshot = committees.snapshot(seven).unwrap();
        assert!(snapshot.has_drb());
        assert!(snapshot.inner.committee.header.is_some());
        // A second call is satisfied by the in-memory snapshot.
        assert!(committees.load_stake_table(seven).await.is_some());
        // Epoch 8 has a stake table but no DRB result and no root header.
        let eight = EpochNumber::new(8);
        assert!(committees.load_stake_table(eight).await.is_some());
        let snapshot = committees.snapshot(eight).unwrap();
        assert!(!snapshot.has_drb());
        assert!(snapshot.inner.committee.header.is_none());
        // Nothing persisted for epoch 9.
        assert!(
            committees
                .load_stake_table(EpochNumber::new(9))
                .await
                .is_none()
        );
    }

    // A caller that times out queueing for the storage locks must still
    // answer `true` when the epoch was loaded by someone else while it
    // queued: `load_stake_table`'s contract is "is a snapshot available",
    // and a false here sends catchup to peers for an epoch already in
    // memory. The held lock models the persistence lock's other users (the
    // L1 event fetcher) keeping it busy past the lock-phase budget.
    #[tokio::test]
    async fn won_race_reported_loaded_when_lock_phase_times_out() {
        let store = MockStakeStore {
            header: build_epoch_root_header().await,
            stored_headers: Default::default(),
            fail_next_store: Default::default(),
        };
        let persistence = Arc::new(AsyncMutex::new(store));
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::clone(&persistence) as Arc<AsyncMutex<dyn MembershipPersistence>>,
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis())
            .with_storage_read_timeout(Duration::from_millis(400));

        // Hold the persistence lock for the whole test, well past the
        // lock-phase budget.
        let _busy = persistence.lock().await;

        // The loader passes its entry checks (epoch 7 not loaded yet) and
        // parks queueing on the held persistence lock.
        let seven = EpochNumber::new(7);
        let loader = tokio::spawn({
            let committees = committees.clone();
            async move { committees.load_stake_table(seven).await }
        });
        // Give the loader time to run its entry checks and park; inserting
        // before it enters would satisfy the entry check and prove nothing.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Another task wins the race: epoch 7's snapshot appears while the
        // loader is still queued.
        {
            let mut inner = committees.inner.write();
            let template = inner
                .epoch_committee(EpochNumber::genesis())
                .expect("genesis committee exists")
                .clone();
            inner.put_epoch_committee(seven, template);
        }

        let loaded = loader.await.expect("loader panicked");
        assert!(
            loaded.is_some(),
            "load_stake_table returned false for an epoch whose snapshot was loaded while it \
             queued for the persistence lock: catchup would re-fetch from peers what is already \
             in memory"
        );
    }

    // `prune_epochs` keeps a bounded window behind the newest decided epoch
    // plus the first-epoch seeds (catchup anchors), and its cutoff never
    // regresses when an older epoch is (re-)inserted during catchup.
    #[test]
    fn prune_epochs_keeps_recent_window() {
        let committees = build_committees(4);
        let mut inner = committees.inner.write();
        inner.first_epoch = EpochNumber::new(1);
        let template = inner
            .epoch_committee(EpochNumber::genesis())
            .expect("genesis committee exists")
            .clone();

        for e in 2..=50 {
            inner.put_epoch_committee(EpochNumber::new(e), template.clone());
            inner.prune_epochs(EpochNumber::new(e));
        }

        // The seeds for `first_epoch` and `first_epoch + 1` survive, then
        // nothing until the cutoff.
        let cutoff = EpochNumber::new(50 - RECENT_STAKE_TABLES_LIMIT);
        let expected: Vec<EpochNumber> = [1, 2]
            .into_iter()
            .chain(*cutoff..=50)
            .map(EpochNumber::new)
            .collect();
        assert_eq!(
            inner.snapshots.keys().copied().collect::<Vec<_>>(),
            expected
        );

        // A catchup insert below the cutoff is not evicted by its own
        // insertion; it goes once the tip advances past it.
        inner.put_epoch_committee(EpochNumber::new(5), template);
        inner.prune_epochs(EpochNumber::new(5));
        assert!(inner.snapshots.contains_key(&EpochNumber::new(5)));
        inner.prune_epochs(EpochNumber::new(51));
        assert!(!inner.snapshots.contains_key(&EpochNumber::new(5)));
    }

    // Evicting the snapshots of every SLH-DSA epoch from the first one on, as the tip advances,
    // neither clears nor raises the first SLH-DSA epoch the membership knows.
    #[tokio::test]
    async fn eviction_keeps_the_first_slh_dsa_epoch() {
        let mut validator = crate::v0_3::RegisteredValidator::mock();
        validator.slh_dsa_key = Some(hotshot_contract_adapter::stake_table::SlhDsaKeyBytes::from(
            [0x5a; 32],
        ));
        let validator =
            AuthenticatedValidator::try_from(validator).expect("an authenticated validator");
        let table: AuthenticatedValidatorMap =
            [(validator.account, validator)].into_iter().collect();
        let first_slh_dsa = EpochNumber::new(3);
        let newest = EpochNumber::new(10);
        let stakes = (*first_slh_dsa..=*newest)
            .map(|epoch| {
                let epoch = EpochNumber::new(epoch);
                (epoch, (table.clone(), None), None, SchemeId::SlhDsa)
            })
            .collect();
        let mut committees =
            committees_from_first_epoch(EpochNumber::new(1), fetcher_with_latest_stake(stakes));
        committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;
        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(first_slh_dsa),
            "setup: after the restart"
        );

        let tip = newest + RECENT_STAKE_TABLES_LIMIT + 1;
        {
            let mut inner = committees.inner.write();
            let committee = inner
                .epoch_committee(newest)
                .expect("setup: the newest stored table is in memory")
                .clone();
            inner.put_epoch_committee(tip, committee);
            inner.prune_epochs(tip);
        }
        for epoch in *first_slh_dsa..=*newest {
            assert!(
                committees.snapshot(EpochNumber::new(epoch)).is_none(),
                "setup: epoch {epoch} is evicted"
            );
        }

        assert_eq!(committees.first_slh_dsa_epoch(), Some(first_slh_dsa));
    }

    // Concurrent reads must not panic or deadlock while a writer drives
    // real mutations on the same `Inner` lock.
    //
    // Per-call invariants (within a single method invocation) are
    // checked. Cross-call invariants are *not*: each public method
    // takes its own short-lived lock, so a sequence of two read calls
    // observes two snapshots in time and the writer can run between
    // them. See the `EpochCommittees` doc-comment for the rationale.
    //
    // To make the contention real, we pre-populate `inner.state` for
    // several extra epochs so the writer's `add_drb_result` calls
    // actually take the write lock. Without this they would early-exit
    // on the missing-state branch and never contend.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reads_during_mutations() {
        let committees = build_committees(8);

        // Pre-populate snapshots for epochs 2..6 by cloning the genesis
        // committee. `add_drb_result(e)` is a no-op when no snapshot for
        // `e` exists, so without this the writer never takes the write
        // lock for those epochs.
        {
            let mut inner = committees.inner.write();
            let template = inner
                .epoch_committee(EpochNumber::genesis())
                .expect("genesis committee exists")
                .clone();
            for e in 2..6 {
                inner.put_epoch_committee(EpochNumber::new(e), template.clone());
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut tasks = JoinSet::new();

        for _ in 0..8 {
            let c = committees.clone();
            let stop = Arc::clone(&stop);
            tasks.spawn(async move {
                let stable = EpochNumber::new(1);
                let mutating = EpochNumber::new(3);
                let view = ViewNumber::new(0);
                while !stop.load(Ordering::Relaxed) {
                    // Stable epoch — the writer never touches
                    // `inner.state[1]` or `inner.randomized_committees[1]`
                    // (both were set by `new` before this
                    // loop and stay unchanged thereafter), so the
                    // assertions below hold even across separate snapshots.
                    let stable_snap = c.snapshot(stable).expect("stable snapshot");
                    let len = stable_snap.stake_table().len();
                    assert_eq!(len, stable_snap.total_nodes());
                    let leader = stable_snap.lookup_leader(view).expect("leader");
                    assert!(
                        stable_snap.committee_members(view).any(|p| p == &leader),
                        "leader {leader:?} not in committee_members for stable epoch",
                    );
                    assert_eq!(c.first_epoch(), stable);

                    // Mutating epoch — the writer churns
                    // `randomized_committees[3]`. Just exercise the API
                    // path; the value can vary or be transiently absent
                    // between calls and that is the documented
                    // behaviour, not a bug.
                    let _ = c.snapshot(mutating);
                    if let Some(s) = c.snapshot(mutating) {
                        let _ = s.lookup_leader(view);
                    }
                    tokio::task::yield_now().await;
                }
            });
        }

        // Writer driving real mutations against fields the readers see.
        // Loops until the test signals stop, so the contention window
        // matches `TEST_DURATION`.
        tasks.spawn({
            let c = committees.clone();
            let stop = Arc::clone(&stop);
            async move {
                let extra: Vec<PeerConfig<SeqTypes>> = (0..3)
                    .map(|i| {
                        ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                            [99u8; 32],
                            i,
                            U256::from(50),
                            true,
                        )
                        .public_config()
                    })
                    .collect();
                let mut i: u64 = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Pre-populated epochs 2..5 — these acquire the
                    // write lock and contend with reader read locks.
                    c.add_drb_result(EpochNumber::new(2 + (i % 4)), [(i % 256) as u8; 32]);
                    // Non-existent epoch — exercises the read-then-no-op
                    // branch of `add_drb_result` (read lock only).
                    c.add_drb_result(EpochNumber::new(10_000 + i), [0xAB; 32]);
                    if i.is_multiple_of(50) {
                        c.add_da_committee(i.into(), extra.clone());
                    }
                    if i.is_multiple_of(16) {
                        tokio::task::yield_now().await;
                    }
                    i += 1;
                }
            }
        });

        tokio::time::sleep(TEST_DURATION).await;
        stop.store(true, Ordering::Relaxed);
        while let Some(res) = tasks.join_next().await {
            res.expect("task panicked");
        }
    }

    // Many writer tasks hammer `add_drb_result` for the same epoch with
    // distinct DRBs. While they do, reader tasks call `lookup_leader`,
    // which must always succeed once the randomized committee is set —
    // the writer overwrites the entry but never removes it. After the
    // writers drain, the entry must still be present and queryable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_add_drb_result_same_epoch() {
        let committees = build_committees(4);
        let epoch = EpochNumber::new(1);

        let stop = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicUsize::new(0));
        let lookups = Arc::new(AtomicUsize::new(0));

        let mut writers = JoinSet::new();
        let mut readers = JoinSet::new();

        // Readers: lookup_leader must always succeed for an epoch
        // whose randomized committee has been populated, even while it
        // is being overwritten.
        for _ in 0..4 {
            let c = committees.clone();
            let stop = Arc::clone(&stop);
            let lookups = Arc::clone(&lookups);
            readers.spawn(async move {
                let view = ViewNumber::new(0);
                while !stop.load(Ordering::Relaxed) {
                    c.snapshot(epoch)
                        .expect("snapshot")
                        .lookup_leader(view)
                        .expect("randomized committee must remain present once set");
                    lookups.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            });
        }

        // Writers: each task overwrites the randomized committee with
        // a unique DRB derived from its task id and iteration. Loops
        // until stop so the contention window matches `TEST_DURATION`.
        for tid in 0..8u8 {
            let c = committees.clone();
            let stop = Arc::clone(&stop);
            let writes = Arc::clone(&writes);
            writers.spawn(async move {
                let mut i: u64 = 0;
                while !stop.load(Ordering::Relaxed) {
                    let mut drb = [tid; 32];
                    drb[0] = (i & 0xFF) as u8;
                    c.add_drb_result(epoch, drb);
                    writes.fetch_add(1, Ordering::Relaxed);
                    if i.is_multiple_of(16) {
                        tokio::task::yield_now().await;
                    }
                    i += 1;
                }
            });
        }

        tokio::time::sleep(TEST_DURATION).await;
        stop.store(true, Ordering::Relaxed);
        while let Some(res) = writers.join_next().await {
            res.expect("writer panicked");
        }
        while let Some(res) = readers.join_next().await {
            res.expect("reader panicked");
        }

        assert!(writes.load(Ordering::Relaxed) > 0, "writers never advanced",);
        assert!(
            lookups.load(Ordering::Relaxed) > 0,
            "readers never observed the randomized committee",
        );
        let snap = committees
            .snapshot(epoch)
            .expect("randomized committee must survive concurrent writes");
        assert!(snap.has_drb(), "randomized committee must remain present");
        let view = ViewNumber::new(0);
        let _leader = snap
            .lookup_leader(view)
            .expect("lookup_leader succeeds when randomized committee is present");
    }

    // Build an epoch-root header for `epoch_height = 100`. Block height
    // 95 satisfies `is_epoch_root(95, 100)` and produces target epoch 3
    // when passed to `add_epoch_root`.
    async fn build_epoch_root_header() -> Header {
        let instance = NodeState::mock_v2();
        let tx = Transaction::of_size(10);
        let (payload, _) = Payload::from_transactions(&[tx], &instance.genesis_state, &instance)
            .await
            .expect("payload");
        let metadata = payload.ns_table().clone();
        let header = Header::genesis(&instance, payload, &metadata, MOCK_UPGRADE.base);
        match header {
            Header::V2(mut h) => {
                h.height = 95;
                Header::V2(h)
            },
            other => panic!("expected V2 header from NodeState::mock_v2, got {other:?}"),
        }
    }

    // `add_epoch_root` mutates `state[epoch]` and `all_validators[epoch]`
    // inside one `inner.write()` block. A reader observing both fields
    // under one read lock must see them flip together: pre-state
    // (`state[epoch].header == None`, `all_validators[epoch]` absent)
    // or post-state (`header == Some(_)`, `all_validators[epoch]`
    // present). A torn snapshot in either direction would indicate the
    // mutations leaked outside the single write lock.
    //
    // We pre-populate `state[epoch]` with `block_reward` and
    // `stake_table_hash` set so `add_epoch_root` reuses the validators
    // already in memory and skips the L1 fetch (the mock fetcher
    // points at a non-existent RPC endpoint and would fail). This
    // still drives the inner.write block we want to verify.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn add_epoch_root_is_atomic() {
        let header = build_epoch_root_header().await;
        let target = EpochNumber::new(3);

        fn snapshot(c: &EpochCommittees, e: EpochNumber) -> (bool, bool) {
            let inner = c.inner.read();
            let header_set = inner
                .snapshots
                .get(&e)
                .map(|s| s.inner.committee.header.is_some())
                .unwrap_or(false);
            let all_validators_present = inner.all_validators.contains_key(&e);
            (header_set, all_validators_present)
        }

        // Each round is one race attempt against `add_epoch_root`. Loop
        // for `TEST_DURATION` to widen the window for catching a torn
        // observation across the inner.write block.
        let test_start = tokio::time::Instant::now();
        let mut round: u64 = 0;
        while test_start.elapsed() < TEST_DURATION {
            let committees = build_committees(4);

            // Pre-populate the snapshot for `target` with block_reward and
            // stake_table_hash but no header. This lands `add_epoch_root`
            // on the second match arm (no L1 fetch) but still drives
            // the inner.write() mutation.
            {
                let mut inner = committees.inner.write();
                let template = inner
                    .epoch_committee(EpochNumber::genesis())
                    .expect("genesis committee exists");
                let prefilled = EpochCommittee {
                    block_reward: Some(RewardAmount::default()),
                    stake_table_hash: Some(StakeTableState::default().commit()),
                    header: None,
                    eligible_leaders: template.eligible_leaders.clone(),
                    stake_table: template.stake_table.clone(),
                    validators: template.validators.clone(),
                    address_mapping: template.address_mapping.clone(),
                    scheme: template.scheme,
                };
                inner.put_epoch_committee(target, Arc::new(prefilled));
            }

            let stop = Arc::new(AtomicBool::new(false));
            let post = Arc::new(AtomicUsize::new(0));

            let reader = {
                let c = committees.clone();
                let stop = Arc::clone(&stop);
                let post = Arc::clone(&post);
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        match snapshot(&c, target) {
                            (false, false) => {}, // pre-state
                            (true, true) => {
                                post.fetch_add(1, Ordering::Relaxed);
                            },
                            torn => panic!(
                                "round {round}: torn snapshot for epoch {target}: header_set={}, \
                                 all_validators_present={}",
                                torn.0, torn.1,
                            ),
                        }
                        tokio::task::yield_now().await;
                    }
                })
            };

            // Brief warmup so the reader is in its loop before the
            // mutation lands.
            tokio::time::sleep(Duration::from_millis(2)).await;
            let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
                committees.clone(),
                std::num::NonZeroU64::new(*committees.epoch_height()).unwrap(),
                &hotshot_example_types::storage_types::TestStorage::default(),
            );
            coordinator
                .add_epoch_root(header.clone())
                .await
                .expect("add_epoch_root should succeed for the prefilled state");

            let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
            while tokio::time::Instant::now() < deadline && post.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
            stop.store(true, Ordering::Relaxed);
            reader.await.expect("reader panicked");
            assert!(
                post.load(Ordering::Relaxed) > 0,
                "round {round}: reader never observed post-state",
            );
            round += 1;
        }
        assert!(round > 0, "test loop never executed a round");
    }

    /// Build an `add_epoch_root` fixture for `header`'s target epoch. The
    /// epoch committee is prefilled so the call reuses the cached validators
    /// and skips the L1 fetch; `cached_header` decides whether that committee
    /// is already complete, i.e. whether the call takes the early return.
    fn epoch_root_fixture(
        header: &Header,
        cached_header: bool,
    ) -> (
        EpochCommittees,
        EpochMembershipCoordinator<SeqTypes>,
        EpochNumber,
        Arc<AtomicBool>,
    ) {
        let fail_next_store = Arc::<AtomicBool>::default();
        let store = MockStakeStore {
            header: header.clone(),
            stored_headers: Default::default(),
            fail_next_store: fail_next_store.clone(),
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());
        let epoch_height = *committees.epoch_height();
        let epoch = EpochNumber::new(epoch_from_block_number(header.height(), epoch_height) + 2);

        {
            let mut inner = committees.inner.write();
            let template = inner
                .epoch_committee(EpochNumber::genesis())
                .expect("genesis committee exists");
            let prefilled = EpochCommittee {
                block_reward: Some(RewardAmount::default()),
                stake_table_hash: Some(StakeTableState::default().commit()),
                header: cached_header.then(|| header.clone()),
                eligible_leaders: template.eligible_leaders.clone(),
                stake_table: template.stake_table.clone(),
                validators: template.validators.clone(),
                address_mapping: template.address_mapping.clone(),
                scheme: template.scheme,
            };
            inner.put_epoch_committee(epoch, Arc::new(prefilled));
        }

        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(epoch_height).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );
        (committees, coordinator, epoch, fail_next_store)
    }

    // `add_epoch_root` is the only path by which a V0_6-native node (which
    // never calls the legacy `decide_epoch_root`/`Storage::store_epoch_root`)
    // persists the epoch root header. Regression test for that header being
    // silently dropped. The header version is irrelevant: the store happens
    // before any version-dependent branch. A cached header makes the committee
    // complete, which takes the early return; that path must persist too.
    #[rstest]
    #[case::incomplete_committee(false)]
    #[case::complete_committee(true)]
    #[tokio::test]
    async fn add_epoch_root_persists_epoch_root_header(#[case] cached_header: bool) {
        let header = build_epoch_root_header().await;
        let (committees, coordinator, epoch, _) = epoch_root_fixture(&header, cached_header);

        coordinator
            .add_epoch_root(header.clone())
            .await
            .expect("add_epoch_root should succeed for the prefilled state");

        let persistence = committees.fetcher.persistence.lock().await;
        assert_eq!(
            persistence.load_epoch_root(epoch).await.unwrap(),
            Some(header)
        );
    }

    // A failed `store_epoch_root` must be retried by the next `add_epoch_root`
    // for the epoch. The first call leaves the in-memory committee complete, so
    // the second takes the early return; a store placed after that return would
    // leave the header unpersisted for good.
    #[tokio::test]
    async fn add_epoch_root_retries_a_failed_store() {
        let header = build_epoch_root_header().await;
        let (committees, coordinator, epoch, fail_next_store) = epoch_root_fixture(&header, false);

        fail_next_store.store(true, Ordering::SeqCst);

        coordinator
            .add_epoch_root(header.clone())
            .await
            .expect("a dropped store must not fail `add_epoch_root`");
        assert_eq!(
            committees
                .fetcher
                .persistence
                .lock()
                .await
                .load_epoch_root(epoch)
                .await
                .unwrap(),
            None,
            "the injected failure should have dropped the write"
        );

        coordinator
            .add_epoch_root(header.clone())
            .await
            .expect("add_epoch_root should succeed for the complete committee");
        assert_eq!(
            committees
                .fetcher
                .persistence
                .lock()
                .await
                .load_epoch_root(epoch)
                .await
                .unwrap(),
            Some(header)
        );
    }

    // `add_da_committee` updates the per-epoch `da_committees` map and
    // must retroactively rebuild every loaded snapshot whose epoch
    // resolves to the new committee. Without the rebuild, snapshots
    // baked the old DA at construction time and reads would silently
    // observe stale data until `add_epoch_root` rebuilt them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_da_committee_rebuilds_affected_snapshots() {
        fn da_keys(c: &EpochCommittees, e: EpochNumber) -> Vec<PubKey> {
            c.snapshot(e)
                .expect("snapshot")
                .da_stake_table()
                .map(|p| PubKey::public_key(&p.stake_table_entry))
                .collect()
        }

        // `EpochNumber::genesis()` is 1, so `new` keeps snapshots for
        // epochs 1 and 2, and seeds epochs 2 and 3 for `first_epoch = 2`,
        // all with the bootstrap DA.
        let committees = build_committees_with_fetcher(4, Fetcher::mock(), EpochNumber::new(2));

        let initial_e2 = da_keys(&committees, EpochNumber::new(2));
        let initial_e3 = da_keys(&committees, EpochNumber::new(3));

        let new_da: Vec<PeerConfig<SeqTypes>> = (0..2)
            .map(|i| {
                ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [123u8; 32],
                    i,
                    U256::from(50),
                    true,
                )
                .public_config()
            })
            .collect();
        let new_da_keys: Vec<PubKey> = new_da
            .iter()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();
        assert_ne!(
            new_da_keys, initial_e2,
            "test setup: new DA must differ from initial"
        );

        // Apply the new DA starting at epoch 2. Snapshot(2) and
        // snapshot(3) were seeded with the bootstrap DA; both must
        // observe the new DA after this call. Snapshot(1) lies before
        // `first_epoch=2`, so it stays on the bootstrap DA.
        committees.add_da_committee(EpochNumber::new(2), new_da);

        assert_eq!(
            da_keys(&committees, EpochNumber::new(2)),
            new_da_keys,
            "snapshot(2) must reflect the new DA",
        );
        assert_eq!(
            da_keys(&committees, EpochNumber::new(3)),
            new_da_keys,
            "snapshot(3) must reflect the new DA",
        );
        assert_eq!(
            da_keys(&committees, EpochNumber::new(1)),
            initial_e2,
            "snapshot(1) lies before first_epoch=2 and must keep the bootstrap DA",
        );
        // Sanity: the original epoch-2 and epoch-3 snapshots both used
        // the bootstrap DA before the call. If a future change to
        // `new` makes these diverge, this assertion will
        // catch it so the test setup can be revisited.
        assert_eq!(initial_e2, initial_e3);
    }

    // A `add_da_committee` call with a `first_epoch` greater than every
    // entry in an existing layered map must only rebuild snapshots in
    // its own range, not earlier ranges owned by other committees.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_da_committee_layered_does_not_rebuild_earlier_ranges() {
        fn da_keys(c: &EpochCommittees, e: EpochNumber) -> Vec<PubKey> {
            c.snapshot(e)
                .expect("snapshot")
                .da_stake_table()
                .map(|p| PubKey::public_key(&p.stake_table_entry))
                .collect()
        }

        let committees = build_committees(4);

        // Pre-populate snapshots for epochs 2..6 (`new` only seeds 1
        // and 2, but the range query needs more epochs to
        // exercise the layered case).
        {
            let mut inner = committees.inner.write();
            let template = inner
                .epoch_committee(EpochNumber::genesis())
                .expect("genesis committee exists")
                .clone();
            for e in 3..6 {
                inner.put_epoch_committee(EpochNumber::new(e), template.clone());
            }
        }

        let da_b: Vec<PeerConfig<SeqTypes>> = (0..2)
            .map(|i| {
                ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [200u8; 32],
                    i,
                    U256::from(50),
                    true,
                )
                .public_config()
            })
            .collect();
        let da_b_keys: Vec<PubKey> = da_b
            .iter()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();

        let da_c: Vec<PeerConfig<SeqTypes>> = (0..2)
            .map(|i| {
                ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                    [201u8; 32],
                    i,
                    U256::from(50),
                    true,
                )
                .public_config()
            })
            .collect();
        let da_c_keys: Vec<PubKey> = da_c
            .iter()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();

        // Insert C first at epoch 5, then B at epoch 3. Range [3, 5)
        // must be rebuilt with B; [5, ∞) must keep C.
        committees.add_da_committee(EpochNumber::new(5), da_c);
        committees.add_da_committee(EpochNumber::new(3), da_b);

        assert_eq!(da_keys(&committees, EpochNumber::new(3)), da_b_keys);
        assert_eq!(da_keys(&committees, EpochNumber::new(4)), da_b_keys);
        assert_eq!(
            da_keys(&committees, EpochNumber::new(5)),
            da_c_keys,
            "epoch 5 must keep C — it is outside B's range",
        );
    }

    fn peer(seed: u8, index: u64, stake: u64) -> PeerConfig<SeqTypes> {
        ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
            [seed; 32],
            index,
            U256::from(stake),
            true,
        )
        .public_config()
    }

    /// Genesis committee members: four with stake, and one without stake in
    /// the middle, which no stake table may hold. Returns all members and the
    /// staked ones.
    fn genesis_members() -> (Vec<PeerConfig<SeqTypes>>, Vec<PeerConfig<SeqTypes>>) {
        let staked: Vec<_> = (0..4).map(|i| peer(42, i, 100)).collect();
        let mut all = staked.clone();
        all.insert(2, peer(42, 4, 0));
        (all, staked)
    }

    fn committees_from_first_epoch(first_epoch: EpochNumber, fetcher: Fetcher) -> EpochCommittees {
        let (members, _) = genesis_members();
        EpochCommittees::new(members.clone(), members, None, fetcher, 100u64, first_epoch)
            .expect("genesis without duplicate keys")
    }

    /// Asserts that `epoch` runs on exactly the `staked` committee, has a DRB
    /// result, and picks its leaders from `staked`.
    fn assert_runs_on_committee(
        committees: &EpochCommittees,
        epoch: EpochNumber,
        staked: &[PeerConfig<SeqTypes>],
    ) {
        let snapshot = committees
            .snapshot(epoch)
            .unwrap_or_else(|| panic!("no snapshot for epoch {epoch}"));

        assert_eq!(
            snapshot.stake_table().len(),
            staked.len(),
            "epoch {epoch}: stake table size"
        );
        for peer in staked {
            let key = PubKey::public_key(&peer.stake_table_entry);
            assert_eq!(
                snapshot.stake(&key).as_ref(),
                Some(peer),
                "epoch {epoch}: stake table entry of {key}"
            );
        }

        assert!(snapshot.has_drb(), "epoch {epoch}: no DRB result");

        let keys: std::collections::HashSet<PubKey> = staked
            .iter()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();
        for view in 0..64 {
            let leader = snapshot
                .lookup_leader(ViewNumber::new(view))
                .unwrap_or_else(|err| panic!("epoch {epoch}, view {view}: no leader: {err}"));
            assert!(
                keys.contains(&leader),
                "epoch {epoch}, view {view}: leader {leader} is not in the committee"
            );
        }
    }

    // The constructor seeds `first_epoch` and `first_epoch + 1` with the
    // genesis committee and the initial DRB result, also when the chain does
    // not start its epochs at genesis.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[case::mainnet(275)]
    fn new_seeds_first_two_epochs_with_genesis_committee(#[case] first_epoch: u64) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (_, staked) = genesis_members();
        let committees = committees_from_first_epoch(first_epoch, Fetcher::mock());

        assert_runs_on_committee(&committees, first_epoch, &staked);
        assert_runs_on_committee(&committees, first_epoch + 1, &staked);
    }

    // A snapshot rebuilt after construction must still know the first epoch:
    // without it, `lookup_leader` fails.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    fn add_da_committee_keeps_leaders_of_first_two_epochs(#[case] first_epoch: u64) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (_, staked) = genesis_members();
        let committees = committees_from_first_epoch(first_epoch, Fetcher::mock());

        let other_da: Vec<_> = (0..2).map(|i| peer(123, i, 50)).collect();
        committees.add_da_committee(first_epoch, other_da.clone());

        for epoch in [first_epoch, first_epoch + 1] {
            assert_runs_on_committee(&committees, epoch, &staked);
            let da: Vec<_> = committees
                .snapshot(epoch)
                .expect("snapshot")
                .da_stake_table()
                .cloned()
                .collect();
            assert_eq!(da, other_da, "epoch {epoch}: DA committee");
        }
    }

    // A node adds the configured DA committees at startup, before it builds
    // the snapshots of later epochs. Each such snapshot takes the DA committee
    // with the greatest start epoch at or below its epoch, or the genesis DA
    // committee when no added committee starts at or below it.
    #[tokio::test]
    async fn snapshots_built_after_add_da_committee_take_the_da_committee_of_their_epoch() {
        let (_, staked) = genesis_members();
        let stored = AuthenticatedValidator::mock();
        let stored_table: AuthenticatedValidatorMap =
            [(stored.account, stored)].into_iter().collect();
        let fetcher = fetcher_with_latest_stake(
            (3..=8)
                .map(|e| {
                    (
                        EpochNumber::new(e),
                        (stored_table.clone(), None),
                        None,
                        SchemeId::Bls,
                    )
                })
                .collect(),
        );
        let mut committees = committees_from_first_epoch(EpochNumber::genesis(), fetcher);

        let da_from_4: Vec<_> = (0..2).map(|i| peer(61, i, 50)).collect();
        let da_from_6: Vec<_> = (0..3).map(|i| peer(62, i, 50)).collect();
        let da_from_9: Vec<_> = (0..2).map(|i| peer(63, i, 50)).collect();
        committees.add_da_committee(EpochNumber::new(6), da_from_6.clone());
        committees.add_da_committee(EpochNumber::new(4), da_from_4.clone());
        committees.add_da_committee(EpochNumber::new(9), da_from_9);
        committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;

        for (epoch, expected) in [
            (3, &staked),
            (4, &da_from_4),
            (5, &da_from_4),
            (6, &da_from_6),
            (7, &da_from_6),
            (8, &da_from_6),
        ] {
            let da: Vec<_> = committees
                .snapshot(EpochNumber::new(epoch))
                .unwrap_or_else(|| panic!("stored stake table for epoch {epoch} was not loaded"))
                .da_stake_table()
                .cloned()
                .collect();
            assert_eq!(&da, expected, "epoch {epoch}: DA committee");
        }
    }

    /// `count` committee members, none of them with stake.
    fn unstaked_members(count: u64) -> Vec<PeerConfig<SeqTypes>> {
        (0..count).map(|i| peer(42, i, 0)).collect()
    }

    // Without a staked member, the seeded first two epochs have no leader
    // candidates. A leader lookup there must fail, not panic.
    #[rstest]
    #[case::empty_from_genesis(0, EpochNumber::genesis())]
    #[case::empty_from_later(0, EpochNumber::new(5))]
    #[case::zero_stake_from_genesis(3, EpochNumber::genesis())]
    #[case::zero_stake_from_later(3, EpochNumber::new(5))]
    fn lookup_leader_errors_without_staked_members(
        #[case] members: u64,
        #[case] first_epoch: EpochNumber,
    ) {
        let members = unstaked_members(members);
        let committees = EpochCommittees::new(
            members.clone(),
            members,
            None,
            Fetcher::mock(),
            100u64,
            first_epoch,
        )
        .expect("genesis without duplicate keys");

        for epoch in [first_epoch, first_epoch + 1] {
            let snapshot = committees
                .snapshot(epoch)
                .unwrap_or_else(|| panic!("no snapshot for epoch {epoch}"));
            for view in [0, 1, 7, 1000] {
                let result = snapshot.lookup_leader(ViewNumber::new(view));
                assert!(
                    matches!(result, Err(EpochCommitteesError::LeaderLookupError)),
                    "epoch {epoch}, view {view}: expected LeaderLookupError, got {result:?}"
                );
            }
        }
    }

    // `NodeState::mock()` builds its membership without a staked member.
    #[tokio::test]
    async fn mock_coordinator_leader_errors_without_staked_members() {
        let coordinator = NodeState::mock().coordinator;
        let first_epoch = coordinator.membership().first_epoch();

        for epoch in [first_epoch, first_epoch + 1] {
            let membership = coordinator
                .membership_for_epoch(epoch)
                .unwrap_or_else(|err| panic!("epoch {epoch} is not seeded: {err:#}"));
            for view in [0, 1, 7, 1000] {
                let result = membership.leader(ViewNumber::new(view));
                assert!(
                    result.is_err(),
                    "epoch {epoch}, view {view}: expected an error, got {result:?}"
                );
            }
        }
    }

    /// Persistence stub whose `load_latest_stake` returns `stakes`. Every
    /// other read finds nothing, and every write is dropped.
    struct LatestStakeStore {
        stakes: Vec<crate::v0_3::IndexedStake>,
    }

    #[async_trait::async_trait]
    impl crate::traits::MembershipPersistence for LatestStakeStore {
        async fn load_stake(
            &self,
            _epoch: EpochNumber,
        ) -> anyhow::Result<Option<crate::traits::StakeTuple>> {
            Ok(None)
        }

        async fn load_latest_stake(
            &self,
            _limit: u64,
        ) -> anyhow::Result<Option<Vec<crate::v0_3::IndexedStake>>> {
            Ok(Some(self.stakes.clone()))
        }

        async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
            Ok(BTreeSet::new())
        }

        async fn load_drb_result(&self, _epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
            Ok(None)
        }

        async fn load_epoch_root(&self, _epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
            Ok(None)
        }

        async fn store_epoch_root(
            &self,
            _epoch: EpochNumber,
            _block_header: Header,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_stake(
            &self,
            _epoch: EpochNumber,
            _stake: AuthenticatedValidatorMap,
            _block_reward: Option<RewardAmount>,
            _stake_table_hash: Option<StakeTableHash>,
            _scheme: SchemeId,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_events(
            &self,
            _l1_finalized: u64,
            _events: Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load_events(
            &self,
            _from_l1_block: u64,
            _l1_finalized: u64,
        ) -> anyhow::Result<(
            Option<crate::traits::EventsPersistenceRead>,
            Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        )> {
            Ok((None, vec![]))
        }

        async fn delete_stake_tables(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_all_validators(
            &self,
            _epoch: EpochNumber,
            _all_validators: IndexMap<Address, crate::v0_3::RegisteredValidator<BLSPubKey>>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load_all_validators(
            &self,
            _epoch: EpochNumber,
            _offset: u64,
            _limit: u64,
        ) -> anyhow::Result<Vec<crate::v0_3::RegisteredValidator<BLSPubKey>>> {
            Ok(vec![])
        }
    }

    // On restart, storage can hold stake tables for the first two epochs.
    // They must not replace the genesis committee those epochs run on. A
    // stored table for a later epoch is loaded, and its snapshot knows the
    // first epoch once its DRB result arrives.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[tokio::test]
    async fn reload_stake_keeps_genesis_committee_of_first_two_epochs(#[case] first_epoch: u64) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (_, staked) = genesis_members();

        let stored = AuthenticatedValidator::mock();
        let stored_key = PubKey::from(stored.stake_table_key.unwrap());
        let stored_table: AuthenticatedValidatorMap =
            [(stored.account, stored)].into_iter().collect();
        let store = LatestStakeStore {
            stakes: [first_epoch, first_epoch + 1, first_epoch + 2]
                .into_iter()
                .map(|epoch| (epoch, (stored_table.clone(), None), None, SchemeId::Bls))
                .collect(),
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let mut committees = committees_from_first_epoch(first_epoch, fetcher);

        committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;

        assert_runs_on_committee(&committees, first_epoch, &staked);
        assert_runs_on_committee(&committees, first_epoch + 1, &staked);

        let later = first_epoch + 2;
        let loaded: Vec<PubKey> = committees
            .snapshot(later)
            .unwrap_or_else(|| panic!("stored stake table for epoch {later} was not loaded"))
            .stake_table()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();
        assert_eq!(loaded, vec![stored_key], "epoch {later}: stake table");

        committees.add_drb_result(later, [7u8; 32]);
        let leader = committees
            .snapshot(later)
            .expect("snapshot")
            .lookup_leader(ViewNumber::new(0))
            .unwrap_or_else(|err| panic!("epoch {later}: no leader: {err}"));
        assert_eq!(leader, stored_key, "epoch {later}: leader");
    }

    // The coordinator serves stake tables from the first epoch on, and
    // rejects epochs before it.
    #[rstest]
    #[case::later(5)]
    #[case::mainnet(275)]
    #[tokio::test]
    async fn coordinator_serves_stake_tables_from_first_epoch(#[case] first_epoch: u64) {
        let before = EpochNumber::new(first_epoch - 1);
        let first_epoch = EpochNumber::new(first_epoch);
        let committees = committees_from_first_epoch(first_epoch, Fetcher::mock());
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees,
            std::num::NonZeroU64::new(100).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );

        for epoch in [first_epoch, first_epoch + 1] {
            coordinator
                .stake_table_for_epoch(epoch)
                .unwrap_or_else(|err| panic!("epoch {epoch}: no stake table: {err}"));
            coordinator
                .membership_for_epoch(epoch)
                .unwrap_or_else(|err| panic!("epoch {epoch}: no randomized stake table: {err}"));
        }
        assert!(
            coordinator.stake_table_for_epoch(before).is_err(),
            "epoch {before} is before the first epoch {first_epoch}"
        );
    }

    // A table without a DRB result is resident for the stake table only. The
    // leader capability appears once the DRB result does.
    #[tokio::test]
    async fn resident_readiness_follows_table_and_drb() {
        use hotshot_types::epoch_membership::ResidentEpochReadiness;

        let first_epoch = EpochNumber::new(5);
        let epoch = first_epoch + 2;
        let stored = AuthenticatedValidator::mock();
        let stored_key = PubKey::from(stored.stake_table_key.unwrap());
        let stored_table: AuthenticatedValidatorMap =
            [(stored.account, stored)].into_iter().collect();
        let store = LatestStakeStore {
            stakes: vec![(epoch, (stored_table, None), None, SchemeId::Bls)],
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let mut committees = committees_from_first_epoch(first_epoch, fetcher);
        committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;
        let coordinator = coordinator_for(committees);

        assert_eq!(
            coordinator.resident_readiness(epoch + 1),
            ResidentEpochReadiness::Unavailable
        );
        assert_eq!(
            coordinator.resident_readiness(epoch),
            ResidentEpochReadiness::StakeTable
        );
        assert!(coordinator.leader_snapshot(epoch).is_none());

        coordinator.membership().add_drb_result(epoch, [7u8; 32]);
        assert_eq!(
            coordinator.resident_readiness(epoch),
            ResidentEpochReadiness::Leader
        );
        let leader = coordinator
            .leader_snapshot(epoch)
            .expect("the DRB result is resident");
        assert!(leader.snapshot().has_drb());
        assert_eq!(leader.leader(ViewNumber::new(0)).unwrap(), stored_key);
    }

    type SeqEpochMembership = hotshot_types::epoch_membership::EpochMembership<SeqTypes>;

    fn coordinator_for(committees: EpochCommittees) -> EpochMembershipCoordinator<SeqTypes> {
        EpochMembershipCoordinator::<SeqTypes>::new(
            committees,
            std::num::NonZeroU64::new(100).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        )
    }

    /// The membership of `epoch`, read once with each lookup of the
    /// coordinator. Panics if a lookup fails.
    fn lookups(
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
        epoch: EpochNumber,
    ) -> [(&'static str, SeqEpochMembership); 2] {
        [
            (
                "stake_table_for_epoch",
                coordinator.stake_table_for_epoch(epoch),
            ),
            (
                "membership_for_epoch",
                coordinator.membership_for_epoch(epoch),
            ),
        ]
        .map(|(lookup, result)| {
            let membership = result.unwrap_or_else(|err| panic!("{lookup}({epoch:?}): {err}"));
            (lookup, membership)
        })
    }

    /// Genesis members in an order sorted neither by index nor by stake, with
    /// unequal stakes and two members without stake. Returns all members and
    /// the staked ones, in the given order.
    fn unordered_genesis_members() -> (Vec<PeerConfig<SeqTypes>>, Vec<PeerConfig<SeqTypes>>) {
        let all: Vec<_> = [
            (5, 300),
            (0, 0),
            (7, 100),
            (2, 500),
            (6, 0),
            (1, 200),
            (3, 400),
        ]
        .into_iter()
        .map(|(index, stake)| peer(42, index, stake))
        .collect();
        let staked = all
            .iter()
            .filter(|p| p.stake_table_entry.stake() > U256::ZERO)
            .cloned()
            .collect();
        (all, staked)
    }

    /// A fetcher whose persistence returns `stakes` as the latest stored
    /// stake tables.
    fn fetcher_with_latest_stake(stakes: Vec<crate::v0_3::IndexedStake>) -> Fetcher {
        Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(LatestStakeStore { stakes })),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        )
    }

    // Views before epochs were enabled run on the genesis stake table, as the
    // first epoch does.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[case::mainnet(275)]
    #[tokio::test]
    async fn genesis_stake_tables_match_first_epoch_stake_table(#[case] first_epoch: u64) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (members, staked) = genesis_members();
        let committees = committees_from_first_epoch(first_epoch, Fetcher::mock());

        assert_genesis_reads_first_epoch(&committees, first_epoch, &members);
        // The genesis DA members are the genesis members, and `new` drops the
        // ones without stake.
        assert_genesis_da_committee(&committees.genesis_stake_tables(), &staked);
    }

    // VID shares and the light client stake table commitment depend on the
    // order of the stake table.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[case::mainnet(275)]
    #[tokio::test]
    async fn genesis_stake_tables_stake_table_is_staked_genesis_members_in_order(
        #[case] first_epoch: u64,
    ) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (all, staked) = unordered_genesis_members();
        let unstaked: Vec<PubKey> = all
            .iter()
            .filter(|p| p.stake_table_entry.stake() == U256::ZERO)
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();
        let committees =
            EpochCommittees::new(all.clone(), all, None, Fetcher::mock(), 100u64, first_epoch)
                .expect("genesis without duplicate keys");
        let genesis = committees.genesis_stake_tables();

        let stake_table: Vec<_> = genesis.stake_table().cloned().collect();
        assert_eq!(stake_table, staked, "genesis stake table");
        for key in &unstaked {
            assert!(
                genesis.stake(key).is_none(),
                "member {key} without stake is in the genesis stake table"
            );
        }
    }

    // Before epochs were enabled, the DA committee was the genesis one. A DA
    // committee that starts at the first epoch does not change that.
    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[case::mainnet(275)]
    #[tokio::test]
    async fn genesis_stake_tables_keep_genesis_da_committee_when_first_epoch_has_another(
        #[case] first_epoch: u64,
    ) {
        let first_epoch = EpochNumber::new(first_epoch);
        let (members, staked) = genesis_members();
        let committees = committees_from_first_epoch(first_epoch, Fetcher::mock());
        let other_da: Vec<_> = (0..2).map(|i| peer(123, i, 50)).collect();
        committees.add_da_committee(first_epoch, other_da.clone());

        let first = committees
            .snapshot(first_epoch)
            .unwrap_or_else(|| panic!("no snapshot for epoch {first_epoch}"));
        assert_snapshot_da_committee(first_epoch, &first, &other_da);
        assert_genesis_da_committee(&committees.genesis_stake_tables(), &staked);
        assert_genesis_reads_first_epoch(&committees, first_epoch, &members);
    }

    #[rstest]
    #[case::genesis(1)]
    #[case::later(5)]
    #[case::mainnet(275)]
    #[tokio::test]
    async fn genesis_stake_tables_ignore_stake_table_and_da_committee_of_later_epoch(
        #[case] first_epoch: u64,
    ) {
        let first_epoch = EpochNumber::new(first_epoch);
        let later = first_epoch + 2;
        let (_, staked) = genesis_members();

        let stored = AuthenticatedValidator::mock();
        let stored_key = PubKey::from(stored.stake_table_key.unwrap());
        let stored_table: AuthenticatedValidatorMap =
            [(stored.account, stored)].into_iter().collect();
        let fetcher =
            fetcher_with_latest_stake(vec![(later, (stored_table, None), None, SchemeId::Bls)]);
        let mut committees = committees_from_first_epoch(first_epoch, fetcher);
        committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;
        let later_da: Vec<_> = (0..2).map(|i| peer(77, i, 50)).collect();
        committees.add_da_committee(later, later_da.clone());

        let loaded = committees
            .snapshot(later)
            .unwrap_or_else(|| panic!("epoch {later}: no stake table"));
        let loaded_keys: Vec<PubKey> = loaded
            .stake_table()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect();
        assert_eq!(loaded_keys, vec![stored_key], "epoch {later}: stake table");
        let loaded_da: Vec<_> = loaded.da_stake_table().cloned().collect();
        assert_eq!(loaded_da, later_da, "epoch {later}: DA committee");

        // The genesis DA members are all staked, so the genesis DA committee
        // is `staked` as well.
        let genesis = committees.genesis_stake_tables();
        let stake_table: Vec<_> = genesis.stake_table().cloned().collect();
        assert_eq!(stake_table, staked, "genesis stake table");
        let da: Vec<_> = genesis.da_stake_table().cloned().collect();
        assert_eq!(da, staked, "genesis DA committee");
    }

    // The DA committee is normally a subset of the stake table, so the other
    // table holds the repeated key once, which is fine.
    #[rstest]
    #[case::stake_table(false)]
    #[case::da_stake_table(true)]
    fn genesis_stake_tables_reject_key_twice(#[case] twice_in_da: bool) {
        let (_, staked) = genesis_members();
        let (twice, key) = with_key_twice(staked.clone());
        let (stake_table, da) = if twice_in_da {
            (staked, twice)
        } else {
            (twice, staked)
        };

        let Err(err) = GenesisStakeTables::<SeqTypes>::new(stake_table, da) else {
            panic!("accepted a table with key {key} twice");
        };
        let message = format!("{err:#}");
        assert!(
            message.contains(&key.to_string()),
            "error {message:?} does not name the key {key}"
        );
    }

    // `new` drops the members without stake before it builds the genesis
    // tables, so both entries of the repeated key have stake.
    #[rstest]
    #[case::stake_table(false)]
    #[case::da_stake_table(true)]
    #[tokio::test]
    async fn epoch_committees_reject_staked_genesis_key_twice(#[case] twice_in_da: bool) {
        let (all, _) = genesis_members();
        let (twice, key) = with_key_twice(all.clone());
        let (members, da) = if twice_in_da {
            (all, twice)
        } else {
            (twice, all)
        };

        let result = EpochCommittees::new(
            members,
            da,
            None,
            Fetcher::mock(),
            100u64,
            EpochNumber::new(5),
        );
        assert!(result.is_err(), "accepted a genesis with key {key} twice");
    }

    /// `members` with the key of `members[1]` once more at the end, with more
    /// stake. So the two entries differ, are not neighbours, and only their
    /// keys match. Returns the table and the repeated key.
    fn with_key_twice(
        mut members: Vec<PeerConfig<SeqTypes>>,
    ) -> (Vec<PeerConfig<SeqTypes>>, PubKey) {
        let mut twice = members[1].clone();
        twice.stake_table_entry.stake_amount += U256::from(200);
        let key = PubKey::public_key(&twice.stake_table_entry);
        members.push(twice);
        (members, key)
    }

    /// Asserts that every read of the genesis stake table gives the same
    /// answer as the snapshot of `first_epoch`. `members` are the keys to
    /// check `stake` for, next to one key that is not a member.
    fn assert_genesis_reads_first_epoch(
        committees: &EpochCommittees,
        first_epoch: EpochNumber,
        members: &[PeerConfig<SeqTypes>],
    ) {
        let genesis = committees.genesis_stake_tables();
        let first = committees
            .snapshot(first_epoch)
            .unwrap_or_else(|| panic!("no snapshot for epoch {first_epoch}"));
        let context = format!("genesis vs epoch {first_epoch}");

        let genesis_table: Vec<_> = genesis.stake_table().cloned().collect();
        let first_table: Vec<_> = first.stake_table().cloned().collect();
        assert_eq!(genesis_table, first_table, "{context}: stake table");
        assert_eq!(
            genesis.success_threshold(),
            first.success_threshold(),
            "{context}: success threshold"
        );

        let outsider = peer(99, 0, 100);
        for member in members.iter().chain(std::iter::once(&outsider)) {
            let key = PubKey::public_key(&member.stake_table_entry);
            let stake = genesis.stake(&key);
            assert_eq!(stake, first.stake(&key), "{context}: stake({key})");
        }
    }

    /// Asserts that the genesis DA stake table is `expected`, in order.
    fn assert_genesis_da_committee(
        genesis: &GenesisStakeTables<SeqTypes>,
        expected: &[PeerConfig<SeqTypes>],
    ) {
        let da: Vec<_> = genesis.da_stake_table().cloned().collect();
        assert_eq!(da, expected, "genesis DA stake table");
    }

    /// Asserts that every read of the DA committee of the snapshot of `epoch`
    /// gives `expected`, in order, and nothing else.
    fn assert_snapshot_da_committee(
        epoch: EpochNumber,
        snapshot: &EpochSnapshot,
        expected: &[PeerConfig<SeqTypes>],
    ) {
        let da: Vec<_> = snapshot.da_stake_table().cloned().collect();
        assert_eq!(da, expected, "epoch {epoch}: DA stake table");
        assert_eq!(
            snapshot.da_total_nodes(),
            expected.len(),
            "epoch {epoch}: DA total nodes"
        );
        let members: std::collections::HashSet<PubKey> = snapshot
            .da_committee_members(ViewNumber::new(0))
            .copied()
            .collect();
        assert_eq!(
            members,
            keys_of(expected),
            "epoch {epoch}: DA committee members"
        );

        for peer in expected {
            let key = PubKey::public_key(&peer.stake_table_entry);
            let da_stake = snapshot.da_stake(&key);
            assert_eq!(
                da_stake.as_ref(),
                Some(peer),
                "epoch {epoch}: da_stake({key})"
            );
            assert!(
                snapshot.has_da_stake(&key),
                "epoch {epoch}: has_da_stake({key})"
            );
        }
        let outsider = PubKey::public_key(&peer(99, 0, 100).stake_table_entry);
        assert!(
            !snapshot.has_da_stake(&outsider),
            "epoch {epoch}: has_da_stake of a key outside the DA committee"
        );
    }

    fn keys_of(peers: &[PeerConfig<SeqTypes>]) -> std::collections::HashSet<PubKey> {
        peers
            .iter()
            .map(|p| PubKey::public_key(&p.stake_table_entry))
            .collect()
    }

    /// One member for each of `stakes`, in order, with keys from `seed`.
    fn members_with_stakes(seed: u8, stakes: &[u64]) -> Vec<PeerConfig<SeqTypes>> {
        (0..)
            .zip(stakes)
            .map(|(index, &stake)| peer(seed, index, stake))
            .collect()
    }

    /// A member with `stake`, given in hexadecimal, so it may not fit in a
    /// `u64`.
    fn member_with_hex_stake(seed: u8, stake: &str) -> PeerConfig<SeqTypes> {
        ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
            [seed; 32],
            0,
            hex_u256(stake),
            true,
        )
        .public_config()
    }

    fn hex_u256(hex: &str) -> U256 {
        U256::from_str_radix(hex, 16).unwrap_or_else(|err| panic!("{hex}: {err}"))
    }

    /// Asserts the failure threshold and the DA success threshold of the
    /// first two epochs of a chain whose genesis stake table is `quorum` and
    /// whose genesis DA committee is `da`. Reads both from the epoch snapshot
    /// and from each lookup of the coordinator.
    fn assert_epoch_thresholds(
        quorum: Vec<PeerConfig<SeqTypes>>,
        da: Vec<PeerConfig<SeqTypes>>,
        failure: U256,
        da_success: U256,
    ) {
        let first_epoch = EpochNumber::new(5);
        let committees =
            EpochCommittees::new(quorum, da, None, Fetcher::mock(), 100u64, first_epoch)
                .expect("genesis without duplicate keys");
        let coordinator = coordinator_for(committees);

        for epoch in [first_epoch, first_epoch + 1] {
            let snapshot = coordinator
                .membership()
                .snapshot(epoch)
                .unwrap_or_else(|| panic!("no snapshot for epoch {epoch}"));
            assert_eq!(
                snapshot.failure_threshold(),
                failure,
                "snapshot({epoch}): failure threshold"
            );
            assert_eq!(
                snapshot.da_success_threshold(),
                da_success,
                "snapshot({epoch}): DA success threshold"
            );

            for (lookup, membership) in lookups(&coordinator, epoch) {
                assert_eq!(
                    membership.failure_threshold(),
                    failure,
                    "{lookup}({epoch}): failure threshold"
                );
                assert_eq!(
                    membership.da_success_threshold(),
                    da_success,
                    "{lookup}({epoch}): DA success threshold"
                );
            }
        }
    }

    // The failure threshold is one third of the quorum stake, rounded down,
    // plus one. The DA success threshold is two thirds of the DA stake,
    // rounded down, plus one. The quorum and DA totals differ in most cases,
    // so a threshold read from the wrong table fails the test.
    #[rstest]
    #[case::empty(&[], &[], 1, 1)]
    #[case::quorum_1_da_100(&[1], &[40, 60], 1, 67)]
    #[case::quorum_2_da_10(&[1, 1], &[1, 2, 3, 4], 1, 7)]
    #[case::quorum_3_da_4(&[1, 1, 1], &[4], 2, 3)]
    #[case::quorum_4_da_3(&[1, 3], &[1, 1, 1], 2, 3)]
    #[case::quorum_7_da_5(&[7], &[2, 3], 3, 4)]
    #[case::quorum_10_da_2(&[1, 2, 3, 4], &[2], 4, 2)]
    #[case::quorum_100_da_1(&[10, 20, 30, 40], &[1], 34, 1)]
    #[case::quorum_1000_da_11(&[100, 200, 300, 400], &[5, 6], 334, 8)]
    #[tokio::test]
    async fn epoch_failure_and_da_success_thresholds(
        #[case] quorum: &[u64],
        #[case] da: &[u64],
        #[case] failure: u64,
        #[case] da_success: u64,
    ) {
        assert_epoch_thresholds(
            members_with_stakes(42, quorum),
            members_with_stakes(123, da),
            U256::from(failure),
            U256::from(da_success),
        );
    }

    // Totals of at least `U256::MAX / 2` take another branch of the DA
    // success threshold, because doubling them overflows.
    #[rstest]
    // Quorum `U256::MAX`, DA `U256::MAX / 2 - 1`.
    #[case::da_just_below_half_of_max(
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "7ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe",
        "5555555555555555555555555555555555555555555555555555555555555556",
        "5555555555555555555555555555555555555555555555555555555555555555"
    )]
    // Quorum `U256::MAX / 2 - 1`, DA `U256::MAX / 2`.
    #[case::da_half_of_max(
        "7ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe",
        "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "2aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab",
        "5555555555555555555555555555555555555555555555555555555555555556"
    )]
    // Quorum 1, DA `U256::MAX`.
    #[case::da_max(
        "1",
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "1",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaac"
    )]
    #[tokio::test]
    async fn epoch_failure_and_da_success_thresholds_near_u256_max(
        #[case] quorum: &str,
        #[case] da: &str,
        #[case] failure: &str,
        #[case] da_success: &str,
    ) {
        assert_epoch_thresholds(
            vec![member_with_hex_stake(42, quorum)],
            vec![member_with_hex_stake(123, da)],
            hex_u256(failure),
            hex_u256(da_success),
        );
    }

    /// Puts a committee for `epoch` carrying a reward and `hash`, so `add_epoch_root` skips the
    /// L1 fetch.
    fn put_prefilled(committees: &EpochCommittees, epoch: u64, hash: Option<StakeTableHash>) {
        put_committee_with_header(committees, epoch, hash, Some(RewardAmount::default()), None);
    }

    /// Puts a committee for `epoch` carrying `block_reward` and `hash`.
    fn put_committee(
        committees: &EpochCommittees,
        epoch: u64,
        hash: StakeTableHash,
        block_reward: Option<RewardAmount>,
    ) {
        put_committee_with_header(committees, epoch, Some(hash), block_reward, None);
    }

    /// Puts a committee for `epoch` carrying `block_reward`, `hash` and the epoch root `header`.
    fn put_committee_with_header(
        committees: &EpochCommittees,
        epoch: u64,
        hash: Option<StakeTableHash>,
        block_reward: Option<RewardAmount>,
        header: Option<Header>,
    ) {
        let mut inner = committees.inner.write();
        let template = inner
            .epoch_committee(EpochNumber::genesis())
            .expect("genesis committee exists")
            .clone();
        let prefilled = EpochCommittee {
            block_reward,
            stake_table_hash: hash,
            header,
            eligible_leaders: template.eligible_leaders.clone(),
            stake_table: template.stake_table.clone(),
            validators: template.validators.clone(),
            address_mapping: template.address_mapping.clone(),
            scheme: template.scheme,
        };
        inner.put_epoch_committee(EpochNumber::new(epoch), Arc::new(prefilled));
    }

    /// An epoch root header at `height` whose `next_stake_table_hash` is `decided`.
    async fn header_deciding(height: u64, decided: StakeTableHash) -> Header {
        let mut instance = NodeState::mock_v2();
        instance.genesis_version = versions::version(0, 4);
        let (payload, metadata) =
            Payload::from_transactions(&[], &instance.genesis_state, &instance)
                .await
                .expect("payload");
        match Header::genesis(&instance, payload, &metadata, MOCK_UPGRADE.base) {
            Header::V4(mut h) => {
                h.height = height;
                h.next_stake_table_hash = Some(decided);
                Header::V4(h)
            },
            other => panic!("expected a V4 header, got {other:?}"),
        }
    }

    /// A complete held committee does not skip the fixed block reward fetch for an `EPOCH_VERSION`
    /// root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_epoch_root_fetches_fixed_reward_for_complete_committee() {
        let fetcher = Fetcher::mock();
        *fetcher.initial_supply.write().await = Some(U256::from(1_000_000u64));
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());
        let header = {
            let mut instance = NodeState::mock_v2();
            instance.genesis_version = EPOCH_VERSION;
            let (payload, metadata) =
                Payload::from_transactions(&[], &instance.genesis_state, &instance)
                    .await
                    .expect("payload");
            match Header::genesis(&instance, payload, &metadata, MOCK_UPGRADE.base) {
                Header::V3(mut h) => {
                    h.height = 95;
                    Header::V3(h)
                },
                other => panic!("expected a V3 header, got {other:?}"),
            }
        };
        put_committee_with_header(
            &committees,
            3,
            Some(StakeTableState::default().commit()),
            Some(RewardAmount::default()),
            Some(header.clone()),
        );
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(*committees.epoch_height()).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );
        assert_eq!(committees.fixed_block_reward(), None);

        committees
            .add_epoch_root(header, &coordinator)
            .await
            .unwrap();

        assert!(committees.fixed_block_reward().is_some());
    }

    fn mismatch_setup() -> (EpochCommittees, EpochMembershipCoordinator<SeqTypes>) {
        let committees = build_committees(4);
        put_prefilled(&committees, 2, Some(StakeTableState::default().commit()));
        put_prefilled(&committees, 3, Some(StakeTableState::default().commit()));
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(*committees.epoch_height()).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );
        (committees, coordinator)
    }

    fn other_hash() -> StakeTableHash {
        Commitment::from_raw([7; 32])
    }

    /// A matching hash installs the root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_epoch_root_matching_hash_ok() {
        let (committees, coordinator) = mismatch_setup();
        let header = header_deciding(95, StakeTableState::default().commit()).await;

        committees
            .add_epoch_root(header, &coordinator)
            .await
            .unwrap();

        let inner = committees.inner.read();
        let committee = inner.epoch_committee(EpochNumber::new(3)).unwrap();
        assert!(committee.header.is_some());
    }

    /// A held table without a hash is not compared: the root is installed and nothing aborts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_epoch_root_skips_comparison_without_held_hash() {
        let (committees, coordinator) = mismatch_setup();
        put_prefilled(&committees, 2, None);
        let header = header_deciding(95, other_hash()).await;

        committees
            .add_epoch_root(header, &coordinator)
            .await
            .unwrap();

        let inner = committees.inner.read();
        let committee = inner.epoch_committee(EpochNumber::new(3)).unwrap();
        assert!(committee.header.is_some());
    }

    /// A mismatch with the held table of the epoch below panics before the new epoch is put in
    /// memory or any validator set is dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_epoch_root_panics_on_hash_mismatch() {
        let (committees, coordinator) = mismatch_setup();
        let header = header_deciding(95, other_hash()).await;
        {
            let mut inner = committees.inner.write();
            inner
                .all_validators
                .insert(EpochNumber::new(1), Default::default());
            inner
                .all_validators
                .insert(EpochNumber::new(2), Default::default());
        }

        let task = tokio::spawn({
            let committees = committees.clone();
            async move { committees.add_epoch_root(header, &coordinator).await }
        });
        let err = task.await.expect_err("the hash mismatch panics");
        assert!(err.is_panic(), "task failed without a panic: {err:?}");
        let payload = err.into_panic();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .expect("panic payload is a string");
        assert!(
            message.contains("next_stake_table_hash"),
            "unexpected panic message: {message}"
        );

        let inner = committees.inner.read();
        let committee = inner
            .epoch_committee(EpochNumber::new(3))
            .expect("prefilled committee stays");
        assert!(
            committee.header.is_none(),
            "the mismatching root replaced the committee"
        );
        let held: Vec<_> = inner.all_validators.keys().copied().collect();
        assert_eq!(held, [EpochNumber::new(1), EpochNumber::new(2)]);
    }

    /// Runs `install_epoch_roots` on its own task and asserts that it panics.
    async fn install_epoch_roots_panics(
        committees: &EpochCommittees,
        coordinator: &EpochMembershipCoordinator<SeqTypes>,
        roots: Vec<Header>,
    ) {
        let (committees, coordinator) = (committees.clone(), coordinator.clone());
        let task = tokio::spawn(async move {
            committees
                .install_epoch_roots(None, roots, &coordinator)
                .await
        });
        assert!(task.await.unwrap_err().is_panic());
    }

    /// A mismatch on the second root panics and the epochs held before stay, whether or not the
    /// first root was already installed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_mismatch_keeps_held_epochs() {
        let (committees, coordinator) = mismatch_setup();
        put_prefilled(&committees, 4, Some(other_hash()));
        let matching = header_deciding(95, StakeTableState::default().commit()).await;
        // Epoch 4's previous table (epoch 3) holds the default hash, not this one.
        let mismatching = header_deciding(195, other_hash()).await;

        install_epoch_roots_panics(&committees, &coordinator, vec![matching, mismatching]).await;

        let inner = committees.inner.read();
        for epoch in [2, 3, 4] {
            assert!(inner.epoch_committee(EpochNumber::new(epoch)).is_some());
        }
    }

    /// Committees for a seed window far from genesis: epochs `from ..= to` are held without a
    /// reward, as the L1-derived tables of a seed are.
    async fn seed_window_setup(
        from: u64,
        to: u64,
    ) -> (EpochCommittees, EpochMembershipCoordinator<SeqTypes>) {
        let fetcher = Fetcher::mock();
        *fetcher.initial_supply.write().await = Some(U256::from(1_000_000u64));
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());
        for epoch in from..=to {
            put_committee(
                &committees,
                epoch,
                StakeTableState::default().commit(),
                None,
            );
        }
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(*committees.epoch_height()).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        );
        (committees, coordinator)
    }

    /// The epoch root at `height`, stamped two seconds per block.
    async fn timed_root(height: u64) -> Header {
        timed_root_spaced(height, 2_000).await
    }

    /// The epoch root at `height`, stamped `block_millis` per block.
    async fn timed_root_spaced(height: u64, block_millis: u64) -> Header {
        match header_deciding(height, StakeTableState::default().commit()).await {
            Header::V4(mut fields) => {
                fields.next_stake_table_hash = None;
                fields.timestamp_millis =
                    crate::v0::TimestampMillis::from_millis(height * block_millis);
                Header::V4(fields)
            },
            other => panic!("expected a V4 header, got {other:?}"),
        }
    }

    /// The roots of a seed window `first ..= last`: the root below the window and the root that
    /// defines each table.
    async fn seed_window_roots(first: u64, last: u64) -> (Header, Vec<Header>) {
        seed_window_roots_spaced(first, last, 2_000).await
    }

    /// [`seed_window_roots`] stamped `block_millis` per block.
    async fn seed_window_roots_spaced(
        first: u64,
        last: u64,
        block_millis: u64,
    ) -> (Header, Vec<Header>) {
        let preceding = timed_root_spaced(100 * (first - 3) - 5, block_millis).await;
        let mut roots = Vec::new();
        for epoch in first..=last {
            roots.push(timed_root_spaced(100 * (epoch - 2) - 5, block_millis).await);
        }
        (preceding, roots)
    }

    /// A walk below a seeded window keeps a bounded number of snapshots in memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn walk_below_seeded_window_bounds_memory() {
        let (committees, coordinator) = seed_window_setup(60, 64).await;
        let (preceding, roots) = seed_window_roots(60, 64).await;
        committees
            .install_epoch_roots(Some(preceding), roots, &coordinator)
            .await
            .unwrap();

        put_prefilled(&committees, 2, Some(StakeTableState::default().commit()));
        for epoch in 3..=40 {
            put_prefilled(
                &committees,
                epoch,
                Some(StakeTableState::default().commit()),
            );
            let root =
                header_deciding(100 * (epoch - 2) - 5, StakeTableState::default().commit()).await;
            committees.add_epoch_root(root, &coordinator).await.unwrap();
        }

        let held = committees.inner.read().snapshots.len();
        // The walked window, the seeded window and the first two epochs.
        let bound = RECENT_STAKE_TABLES_LIMIT as usize + 1 + 5 + 2;
        assert!(held <= bound, "{held} snapshots held, bound {bound}");
        let inner = committees.inner.read();
        for epoch in (60..=64).chain([40]) {
            assert!(
                inner.snapshots.contains_key(&EpochNumber::new(epoch)),
                "epoch {epoch} was evicted"
            );
        }
    }

    /// A write to storage that `StalledStakeStore` completed.
    #[derive(Clone, Debug, PartialEq)]
    enum StoredWrite {
        EpochRoot(u64),
        AllValidators(
            u64,
            IndexMap<Address, crate::v0_3::RegisteredValidator<BLSPubKey>>,
        ),
        Stake(u64, Option<RewardAmount>, Option<StakeTableHash>),
    }

    /// Persistence of a seed test: `events` are the complete stake table events, `load_stake`
    /// counts its calls and finds nothing, and `store_stake` counts its entries, then waits while
    /// `stall_store_stake` is set, fails while `fail_store_stake` is set, else records its epoch.
    #[derive(Debug)]
    struct StalledStakeStore {
        events: Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        load_stake_calls: Arc<AtomicUsize>,
        stall_store_stake: Arc<AtomicBool>,
        fail_store_stake: Arc<AtomicBool>,
        store_stake_entries: Arc<AtomicUsize>,
        writes: Arc<parking_lot::Mutex<Vec<StoredWrite>>>,
        stored_epochs: Arc<parking_lot::Mutex<Vec<u64>>>,
        events_read: Arc<parking_lot::Mutex<Option<crate::traits::EventsPersistenceRead>>>,
    }

    #[async_trait::async_trait]
    impl crate::traits::MembershipPersistence for StalledStakeStore {
        async fn load_stake(
            &self,
            _epoch: EpochNumber,
        ) -> anyhow::Result<Option<crate::traits::StakeTuple>> {
            self.load_stake_calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        async fn load_latest_stake(
            &self,
            _limit: u64,
        ) -> anyhow::Result<Option<Vec<crate::v0_3::IndexedStake>>> {
            Ok(None)
        }

        async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
            Ok(BTreeSet::new())
        }

        async fn load_drb_result(&self, _epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
            Ok(None)
        }

        async fn load_epoch_root(&self, _epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
            Ok(None)
        }

        async fn store_epoch_root(
            &self,
            epoch: EpochNumber,
            _block_header: Header,
        ) -> anyhow::Result<()> {
            self.writes.lock().push(StoredWrite::EpochRoot(*epoch));
            Ok(())
        }

        async fn store_stake(
            &self,
            epoch: EpochNumber,
            _stake: AuthenticatedValidatorMap,
            block_reward: Option<RewardAmount>,
            stake_table_hash: Option<StakeTableHash>,
            _scheme: SchemeId,
        ) -> anyhow::Result<()> {
            self.store_stake_entries.fetch_add(1, Ordering::SeqCst);
            while self.stall_store_stake.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::ensure!(
                !self.fail_store_stake.load(Ordering::SeqCst),
                "injected store_stake failure"
            );
            self.stored_epochs.lock().push(*epoch);
            self.writes
                .lock()
                .push(StoredWrite::Stake(*epoch, block_reward, stake_table_hash));
            Ok(())
        }

        async fn store_events(
            &self,
            _l1_finalized: u64,
            _events: Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load_events(
            &self,
            _from_l1_block: u64,
            _l1_finalized: u64,
        ) -> anyhow::Result<(
            Option<crate::traits::EventsPersistenceRead>,
            Vec<(crate::v0_3::EventKey, crate::v0_3::StakeTableEvent)>,
        )> {
            Ok((*self.events_read.lock(), self.events.clone()))
        }

        async fn delete_stake_tables(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn store_all_validators(
            &self,
            epoch: EpochNumber,
            all_validators: IndexMap<Address, crate::v0_3::RegisteredValidator<BLSPubKey>>,
        ) -> anyhow::Result<()> {
            self.writes
                .lock()
                .push(StoredWrite::AllValidators(*epoch, all_validators));
            Ok(())
        }

        async fn load_all_validators(
            &self,
            _epoch: EpochNumber,
            _offset: u64,
            _limit: u64,
        ) -> anyhow::Result<Vec<crate::v0_3::RegisteredValidator<BLSPubKey>>> {
            Ok(vec![])
        }
    }

    /// Roots that skip an epoch fail the preceding root check, and the table after the gap gets no
    /// reward.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_skipping_an_epoch_fails() {
        let (committees, coordinator) = seed_window_setup(60, 64).await;
        let (preceding, mut roots) = seed_window_roots(60, 64).await;
        roots.remove(2);

        let err = committees
            .install_epoch_roots(Some(preceding), roots, &coordinator)
            .await
            .unwrap_err();

        assert!(matches!(err, EpochCommitteesError::Reward(_)), "{err:#}");
        assert!(
            format!("{err:#}").contains("preceding epoch root is at height"),
            "{err:#}"
        );
        let snapshot = committees.snapshot(EpochNumber::new(63)).unwrap();
        assert!(snapshot.epoch_block_reward().is_none());
    }

    /// A preceding root not one epoch below the first root fails the check, and the first table
    /// gets no reward.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_wrong_preceding_root_fails() {
        let (committees, coordinator) = seed_window_setup(60, 64).await;
        let (_, roots) = seed_window_roots(60, 64).await;
        let preceding = timed_root(100 * (60 - 4) - 5).await;

        let err = committees
            .install_epoch_roots(Some(preceding), roots, &coordinator)
            .await
            .unwrap_err();

        assert!(matches!(err, EpochCommitteesError::Reward(_)), "{err:#}");
        assert!(
            format!("{err:#}").contains("preceding epoch root is at height"),
            "{err:#}"
        );
        let snapshot = committees.snapshot(EpochNumber::new(60)).unwrap();
        assert!(snapshot.epoch_block_reward().is_none());
    }

    /// A table whose reward needs a preceding root that is not given is an error, with no held header
    /// or peer fetch in its place, and the held committee stays as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_without_reward_fails() {
        let (committees, coordinator) = seed_window_setup(20, 22).await;
        let roots = vec![timed_root(100 * 18 - 5).await];

        let err = committees
            .install_epoch_roots(None, roots, &coordinator)
            .await
            .unwrap_err();

        assert!(matches!(err, EpochCommitteesError::Reward(_)), "{err:#}");
        assert!(
            format!("{err:#}").contains("no preceding epoch root"),
            "{err:#}"
        );
        let snapshot = committees.snapshot(EpochNumber::new(20)).unwrap();
        assert!(snapshot.epoch_block_reward().is_none());
    }

    /// A seed of epoch 21 whose `store_stake` waits until `stall_store_stake` is cleared.
    struct StalledInstall {
        /// Committees holding epoch 20.
        committees: EpochCommittees,
        /// Coordinator over `committees`, with the setup's catchup timeout.
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        /// The root that defines epoch 21.
        root: Header,
        /// The root below `root`.
        preceding: Header,
        /// Calls of `load_stake` so far.
        load_stake_calls: Arc<AtomicUsize>,
        /// While set, `store_stake` waits.
        stall_store_stake: Arc<AtomicBool>,
        /// While set, `store_stake` fails.
        fail_store_stake: Arc<AtomicBool>,
        /// Entries of `store_stake` so far.
        store_stake_entries: Arc<AtomicUsize>,
        /// Epochs `store_stake` completed for, in order.
        stored_epochs: Arc<parking_lot::Mutex<Vec<u64>>>,
        /// Every write storage completed, in order.
        writes: Arc<parking_lot::Mutex<Vec<StoredWrite>>>,
        /// What `load_events` reports about the stored events; complete at the start.
        events_read: Arc<parking_lot::Mutex<Option<crate::traits::EventsPersistenceRead>>>,
    }

    /// The epoch root at `height` of the [`StalledInstall`] setup: it names the stake table
    /// contract and an L1 block, so its table is derived from the store's events.
    async fn events_root(height: u64) -> Header {
        let mut root = timed_root(height).await;
        *root.l1_finalized_mut() = Some(crate::L1BlockInfo::default());
        let Header::V4(fields) = &mut root else {
            unreachable!("timed_root builds V4 headers");
        };
        fields.chain_config = crate::ChainConfig {
            stake_table_contract: Some(Address::ZERO),
            ..Default::default()
        }
        .into();
        root
    }

    /// The [`StalledInstall`] setup, with `catchup_timeout` on the coordinator.
    async fn stalled_install_setup(catchup_timeout: Duration) -> StalledInstall {
        let load_stake_calls = Arc::new(AtomicUsize::new(0));
        let stall_store_stake = Arc::new(AtomicBool::new(true));
        let fail_store_stake = Arc::<AtomicBool>::default();
        let store_stake_entries = Arc::<AtomicUsize>::default();
        let stored_epochs = Arc::<parking_lot::Mutex<Vec<u64>>>::default();
        let writes = Arc::<parking_lot::Mutex<Vec<StoredWrite>>>::default();
        let events_read = Arc::new(parking_lot::Mutex::new(Some(
            crate::traits::EventsPersistenceRead::Complete,
        )));
        let validator = super::super::stake_table::testing::TestValidator::random();
        let events = vec![
            (
                (1, 0),
                crate::v0_3::StakeTableEvent::RegisterV3((&validator).into()),
            ),
            (
                (1, 1),
                crate::v0_3::StakeTableEvent::Delegate(
                    hotshot_contract_adapter::sol_types::StakeTableV4::Delegated {
                        delegator: Address::ZERO,
                        validator: validator.account,
                        amount: U256::from(100),
                    },
                ),
            ),
        ];
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(StalledStakeStore {
                events,
                load_stake_calls: Arc::clone(&load_stake_calls),
                stall_store_stake: Arc::clone(&stall_store_stake),
                fail_store_stake: Arc::clone(&fail_store_stake),
                store_stake_entries: Arc::clone(&store_stake_entries),
                stored_epochs: Arc::clone(&stored_epochs),
                writes: Arc::clone(&writes),
                events_read: Arc::clone(&events_read),
            })),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig {
                stake_table_contract: Some(Address::ZERO),
                ..Default::default()
            },
        );
        *fetcher.initial_supply.write().await = Some(U256::from(1_000_000u64));
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());
        put_prefilled(&committees, 20, Some(StakeTableState::default().commit()));
        let coordinator = EpochMembershipCoordinator::<SeqTypes>::new(
            committees.clone(),
            std::num::NonZeroU64::new(*committees.epoch_height()).unwrap(),
            &hotshot_example_types::storage_types::TestStorage::default(),
        )
        .with_catchup_timeout(catchup_timeout);
        let root = events_root(100 * 19 - 5).await;
        let preceding = timed_root(100 * 18 - 5).await;
        StalledInstall {
            committees,
            coordinator,
            root,
            preceding,
            load_stake_calls,
            stall_store_stake,
            fail_store_stake,
            store_stake_entries,
            stored_epochs,
            writes,
            events_read,
        }
    }

    /// Runs `install_epoch_roots` on the setup's root.
    async fn install_setup_root(setup: &StalledInstall) -> Result<(), EpochCommitteesError> {
        setup
            .committees
            .install_epoch_roots(
                Some(setup.preceding.clone()),
                vec![setup.root.clone()],
                &setup.coordinator,
            )
            .await
    }

    /// [`install_setup_root`] while `store_stake` stalls: it fails with the catchup timeout.
    async fn install_stalled_root(setup: &StalledInstall) -> EpochCommitteesError {
        install_setup_root(setup).await.unwrap_err()
    }

    /// A root that exceeds the catchup timeout is an error and is not put in memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_timeout_fails() {
        let setup = stalled_install_setup(Duration::from_millis(500)).await;

        let err = install_stalled_root(&setup).await;

        assert!(
            matches!(&err, EpochCommitteesError::Message(message) if message.contains("exceeded")),
            "{err:#}"
        );
        assert!(
            setup
                .committees
                .inner
                .read()
                .epoch_committee(EpochNumber::new(21))
                .is_none()
        );
    }

    /// An install cut off before the table below it is stored stores that table when retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_retry_after_timeout_stores_previous_table() {
        let setup = stalled_install_setup(Duration::from_millis(500)).await;
        install_stalled_root(&setup).await;
        setup.stall_store_stake.store(false, Ordering::SeqCst);

        install_setup_root(&setup).await.unwrap();

        assert_eq!(*setup.stored_epochs.lock(), vec![20]);
    }

    /// A failed write of the table below fails the install and leaves the epoch out of memory,
    /// so the retry stores that table.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_fails_on_a_failed_previous_table_write() {
        let setup = stalled_install_setup(Duration::from_secs(60)).await;
        setup.stall_store_stake.store(false, Ordering::SeqCst);
        setup.fail_store_stake.store(true, Ordering::SeqCst);

        let err = install_setup_root(&setup).await.unwrap_err();

        assert!(format!("{err:#}").contains("injected store_stake failure"));
        assert!(
            setup
                .committees
                .inner
                .read()
                .epoch_committee(EpochNumber::new(21))
                .is_none()
        );
        setup.fail_store_stake.store(false, Ordering::SeqCst);
        install_setup_root(&setup).await.unwrap();
        assert_eq!(*setup.stored_epochs.lock(), vec![20]);
    }

    /// The [`StalledInstall`] setup with `store_stake` free. Its `root` defines epoch 21.
    async fn derive_setup() -> StalledInstall {
        let setup = stalled_install_setup(Duration::from_secs(60)).await;
        setup.stall_store_stake.store(false, Ordering::SeqCst);
        setup
    }

    /// The stake table hash that `setup.root` derives for epoch 21.
    async fn derived_hash(setup: &StalledInstall) -> StakeTableHash {
        let set = setup
            .committees
            .fetcher()
            .fetch(EpochNumber::new(21), &setup.root, EventSource::StoredOnly)
            .await
            .unwrap();
        set.stake_table_hash.expect("derived tables have a hash")
    }

    /// Complete storage gives the validator set that `validator_set_at` gives for the same block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validator_set_from_stored_events_equals_validator_set_at() {
        let setup = derive_setup().await;
        let fetcher = setup.committees.fetcher();
        let version = setup.root.version();

        let stored = fetcher
            .validator_set_from_stored_events(1, version)
            .await
            .unwrap();
        let fetched = fetcher.validator_set_at(1, version).await.unwrap();

        assert!(!stored.active_validators.is_empty());
        assert_eq!(stored.active_validators, fetched.active_validators);
        assert_eq!(stored.all_validators, fetched.all_validators);
        assert_eq!(stored.stake_table_hash, fetched.stake_table_hash);
    }

    /// Storage that does not cover the block is an error with no L1 request (the L1 client points
    /// at an unroutable address), also through `store_derived_stake_table`, which stores nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_events_not_covering_the_block_fail_without_l1_request() {
        let setup = derive_setup().await;
        let next_root = timed_root(100 * 20 - 5).await;
        let version = setup.root.version();
        for read in [None, Some(EventsPersistenceRead::UntilL1Block(0))] {
            *setup.events_read.lock() = read;

            let set = tokio::time::timeout(
                Duration::from_secs(5),
                setup
                    .committees
                    .fetcher()
                    .validator_set_from_stored_events(1, version),
            )
            .await
            .expect("an L1 request was made");
            assert!(
                format!("{:#}", set.unwrap_err()).contains("do not cover L1 block 1"),
                "{read:?}"
            );

            let stored = tokio::time::timeout(
                Duration::from_secs(5),
                setup.committees.store_derived_stake_table(
                    &setup.root,
                    Some(&setup.preceding),
                    &next_root,
                ),
            )
            .await
            .expect("an L1 request was made");
            assert!(matches!(stored, Err(EpochCommitteesError::Fetcher(_))));
            assert!(setup.writes.lock().is_empty());
        }
    }

    /// A table is written to storage and not put in memory; a next root without a hash is not a
    /// mismatch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_derived_stake_table_stores_but_installs_nothing() {
        let setup = derive_setup().await;
        let next_root = timed_root(100 * 20 - 5).await;

        let outcome = setup
            .committees
            .store_derived_stake_table(&setup.root, Some(&setup.preceding), &next_root)
            .await
            .unwrap();

        assert_eq!(outcome, StakeTableStoreOutcome::Stored);
        let hash = derived_hash(&setup).await;
        let writes = setup.writes.lock().clone();
        assert!(
            matches!(
                writes.as_slice(),
                [
                    StoredWrite::EpochRoot(21),
                    StoredWrite::AllValidators(21, _),
                    StoredWrite::Stake(21, Some(_), Some(stored_hash)),
                ] if *stored_hash == hash
            ),
            "{writes:?}"
        );
        let inner = setup.committees.inner.read();
        assert!(inner.epoch_committee(EpochNumber::new(21)).is_none());
        assert!(!inner.all_validators.contains_key(&EpochNumber::new(21)));
    }

    /// A next root deciding the derived hash lets the table be stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_derived_stake_table_stores_on_matching_hash() {
        let setup = derive_setup().await;
        let next_root = header_deciding(100 * 20 - 5, derived_hash(&setup).await).await;

        let outcome = setup
            .committees
            .store_derived_stake_table(&setup.root, Some(&setup.preceding), &next_root)
            .await
            .unwrap();

        assert_eq!(outcome, StakeTableStoreOutcome::Stored);
        assert_eq!(setup.writes.lock().len(), 3);
    }

    /// A next root deciding another hash stores nothing and does not end the process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_derived_stake_table_skips_on_hash_mismatch() {
        let setup = derive_setup().await;
        let next_root = header_deciding(100 * 20 - 5, other_hash()).await;

        let outcome = setup
            .committees
            .store_derived_stake_table(&setup.root, Some(&setup.preceding), &next_root)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            StakeTableStoreOutcome::HashMismatch {
                decided: other_hash(),
                derived: derived_hash(&setup).await,
            }
        );
        assert!(setup.writes.lock().is_empty());
    }

    /// Inputs that are not consecutive epoch roots, or lack the root the reward reads, are
    /// errors and write nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_derived_stake_table_rejects_bad_inputs() {
        let setup = derive_setup().await;
        let next_root = timed_root(100 * 20 - 5).await;
        let not_a_root = timed_root(100 * 19 - 4).await;
        let skipped_next_root = timed_root(100 * 21 - 5).await;

        let committees = &setup.committees;
        let preceding = Some(&setup.preceding);
        let errors = [
            committees
                .store_derived_stake_table(&not_a_root, preceding, &next_root)
                .await,
            committees
                .store_derived_stake_table(&setup.root, preceding, &skipped_next_root)
                .await,
            committees
                .store_derived_stake_table(&setup.root, None, &next_root)
                .await,
        ];

        assert!(matches!(
            errors[0],
            Err(EpochCommitteesError::NoRootBlock(_))
        ));
        assert!(matches!(errors[1], Err(EpochCommitteesError::Message(_))));
        assert!(matches!(errors[2], Err(EpochCommitteesError::Reward(_))));
        assert!(setup.writes.lock().is_empty());
    }

    /// The table stored for epoch 21 equals the one the live installs store for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn store_derived_stake_table_equals_the_installed_table() {
        let setup = derive_setup().await;
        let next_root = events_root(100 * 20 - 5).await;
        setup
            .committees
            .install_epoch_roots(
                Some(setup.preceding.clone()),
                vec![setup.root.clone(), next_root.clone()],
                &setup.coordinator,
            )
            .await
            .unwrap();
        let live = setup.writes.lock().clone();

        setup
            .committees
            .store_derived_stake_table(&setup.root, Some(&setup.preceding), &next_root)
            .await
            .unwrap();

        let writes = setup.writes.lock().clone();
        let backfilled = &writes[live.len()..];
        for kind in [
            |write: &&StoredWrite| matches!(write, StoredWrite::Stake(21, ..)),
            |write: &&StoredWrite| matches!(write, StoredWrite::AllValidators(21, _)),
        ] {
            let live_write = live.iter().find(kind).expect("live path stored epoch 21");
            let backfilled_write = backfilled.iter().find(kind).unwrap();
            assert_eq!(live_write, backfilled_write);
        }
    }

    /// Stores an empty `scheme` table of epoch 21, defined by `setup.root`, through
    /// `store_derived_table`.
    async fn store_empty_table_of_epoch_21(
        setup: &StalledInstall,
        scheme: SchemeId,
    ) -> Result<(), EpochCommitteesError> {
        let derived = DerivedStakeTable {
            validators: AuthenticatedValidatorMap::default(),
            all_validators: RegisteredValidatorMap::default(),
            block_reward: None,
            stake_table_hash: None,
            scheme,
        };
        setup
            .committees
            .store_derived_table(EpochNumber::new(21), &setup.root, derived)
            .await
    }

    /// A stored SLH-DSA table of epoch 21 sets the first SLH-DSA epoch to 21 when it was unset
    /// or higher.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_slh_dsa_table_lowers_the_first_slh_dsa_epoch() {
        for start in [None, Some(EpochNumber::new(30))] {
            let setup = derive_setup().await;
            setup.committees.inner.write().first_slh_dsa_epoch = start;

            store_empty_table_of_epoch_21(&setup, SchemeId::SlhDsa)
                .await
                .unwrap();

            assert_eq!(
                setup.committees.first_slh_dsa_epoch(),
                Some(EpochNumber::new(21)),
                "start {start:?}"
            );
        }
    }

    /// A stored SLH-DSA table of epoch 21 keeps a first SLH-DSA epoch that is already 21 or
    /// lower.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_slh_dsa_table_keeps_a_lower_first_slh_dsa_epoch() {
        for start in [EpochNumber::new(10), EpochNumber::new(21)] {
            let setup = derive_setup().await;
            setup.committees.inner.write().first_slh_dsa_epoch = Some(start);

            store_empty_table_of_epoch_21(&setup, SchemeId::SlhDsa)
                .await
                .unwrap();

            assert_eq!(setup.committees.first_slh_dsa_epoch(), Some(start));
        }
    }

    /// A stored BLS table leaves the first SLH-DSA epoch as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_bls_table_keeps_the_first_slh_dsa_epoch() {
        for start in [None, Some(EpochNumber::new(30))] {
            let setup = derive_setup().await;
            setup.committees.inner.write().first_slh_dsa_epoch = start;

            store_empty_table_of_epoch_21(&setup, SchemeId::Bls)
                .await
                .unwrap();

            assert_eq!(setup.committees.first_slh_dsa_epoch(), start);
        }
    }

    /// A failed store of an SLH-DSA table is an error and leaves the first SLH-DSA epoch as it
    /// was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_slh_dsa_table_store_keeps_the_first_slh_dsa_epoch() {
        for start in [None, Some(EpochNumber::new(30))] {
            let setup = derive_setup().await;
            setup.fail_store_stake.store(true, Ordering::SeqCst);
            setup.committees.inner.write().first_slh_dsa_epoch = start;

            let err = store_empty_table_of_epoch_21(&setup, SchemeId::SlhDsa)
                .await
                .unwrap_err();

            assert!(
                format!("{err:#}").contains("injected store_stake failure"),
                "{err:#}"
            );
            assert_eq!(setup.committees.first_slh_dsa_epoch(), start);
        }
    }

    /// Epoch 21 is held without a block reward, and `root` is installed by the walk while its
    /// `store_stake` of epoch 20 waits. Returns the install task once it waits.
    async fn parked_walk_install(
        setup: &StalledInstall,
        root: Header,
    ) -> tokio::task::JoinHandle<Result<(), EpochCommitteesError>> {
        put_committee(
            &setup.committees,
            21,
            StakeTableState::default().commit(),
            None,
        );
        let (committees, coordinator) = (setup.committees.clone(), setup.coordinator.clone());
        let task = tokio::spawn(async move { committees.add_epoch_root(root, &coordinator).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while setup.store_stake_entries.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the install did not reach store_stake within 10 s");
        task
    }

    /// A table with a block reward that appears while a walk install computed none is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn walk_install_keeps_a_table_with_a_reward_ok() {
        let setup = stalled_install_setup(Duration::from_secs(60)).await;
        let task = parked_walk_install(&setup, setup.root.clone()).await;
        put_committee(
            &setup.committees,
            21,
            StakeTableState::default().commit(),
            Some(RewardAmount::default()),
        );
        setup.stall_store_stake.store(false, Ordering::SeqCst);

        task.await.unwrap().unwrap();

        assert!(
            setup
                .committees
                .epoch_block_reward(EpochNumber::new(21))
                .is_some()
        );
    }

    /// The hash comparison runs again under the write lock: a table below that changed while the
    /// install waited for storage ends the process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_compares_the_hash_again_before_the_insert() {
        let setup = stalled_install_setup(Duration::from_secs(60)).await;
        let root = header_deciding(100 * 19 - 5, StakeTableState::default().commit()).await;
        let task = parked_walk_install(&setup, root).await;
        put_prefilled(&setup.committees, 20, Some(other_hash()));
        setup.stall_store_stake.store(false, Ordering::SeqCst);

        assert!(task.await.unwrap_err().is_panic());
    }

    /// The mismatch is the held hash of a table below, only when both it and a decided hash are set
    /// and differ.
    #[test]
    fn hash_mismatch_cases() {
        let held = StakeTableState::default().commit();
        let committees = build_committees(4);
        put_prefilled(&committees, 5, Some(held));
        put_prefilled(&committees, 7, None);
        let inner = committees.inner.read();
        let epoch = EpochNumber::new(5);

        assert_eq!(inner.hash_mismatch(epoch, None), None);
        assert_eq!(inner.hash_mismatch(epoch, Some(held)), None);
        assert_eq!(inner.hash_mismatch(epoch, Some(other_hash())), Some(held));
        assert_eq!(
            inner.hash_mismatch(EpochNumber::new(6), Some(other_hash())),
            None
        );
        assert_eq!(
            inner.hash_mismatch(EpochNumber::new(7), Some(other_hash())),
            None
        );
    }

    /// The snapshot `load_stake_table` returns carries the stored table, header and DRB result
    /// without a second lookup, so an eviction right after the load does not change it.
    #[tokio::test]
    async fn load_stake_table_returns_the_loaded_snapshot() {
        let store = MockStakeStore {
            header: build_epoch_root_header().await,
            stored_headers: Default::default(),
            fail_next_store: Default::default(),
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::genesis());
        let seven = EpochNumber::new(7);

        let snapshot = committees.load_stake_table(seven).await.unwrap();
        committees.inner.write().snapshots.remove(&seven);

        assert!(committees.snapshot(seven).is_none());
        assert!(snapshot.has_drb());
        assert!(snapshot.inner.committee.header.is_some());
    }

    /// `wait_for_stake_table` returns a stored table whose DRB result cannot be acquired: storage
    /// holds none for epoch 8, no peer serves one, and the coordinator has no difficulty selector
    /// to compute one with.
    #[tokio::test]
    async fn wait_for_stake_table_does_not_wait_for_the_drb() {
        use hotshot_types::epoch_membership::ResidentEpochReadiness;

        let store = MockStakeStore {
            header: build_epoch_root_header().await,
            stored_headers: Default::default(),
            fail_next_store: Default::default(),
        };
        let fetcher = Fetcher::new(
            Arc::new(crate::mock::MockStateCatchup::default()),
            Arc::new(AsyncMutex::new(store)),
            crate::L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
                .expect("Failed to create L1 client"),
            crate::ChainConfig::default(),
        );
        // Epochs 6 and 7 are seeded, so the walk to epoch 8 is one storage read.
        let committees = build_committees_with_fetcher(4, fetcher, EpochNumber::new(6));
        let coordinator = coordinator_for(committees);
        let epoch = EpochNumber::new(8);

        coordinator
            .wait_for_stake_table(epoch)
            .await
            .expect("the stake table of epoch 8 is stored");

        assert_eq!(
            coordinator.resident_readiness(epoch),
            ResidentEpochReadiness::StakeTable
        );
    }

    /// A prune below the cutoff keeps a table until the table above it is held, which is when it
    /// is stored, however far another install stream is ahead.
    #[test]
    fn prune_below_cutoff_keeps_tables_not_yet_stored() {
        let committees = build_committees(4);
        let mut inner = committees.inner.write();
        inner.first_epoch = EpochNumber::new(1);
        inner.prune_cutoff = EpochNumber::new(200);
        let template = inner
            .epoch_committee(EpochNumber::genesis())
            .expect("genesis committee exists")
            .clone();

        for added in [100, 130] {
            inner.put_epoch_committee(EpochNumber::new(added), template.clone());
            inner.prune_epochs(EpochNumber::new(added));
        }
        assert!(inner.snapshots.contains_key(&EpochNumber::new(100)));

        inner.put_epoch_committee(EpochNumber::new(101), template);
        inner.prune_epochs(EpochNumber::new(131));
        assert!(!inner.snapshots.contains_key(&EpochNumber::new(100)));
        assert!(inner.snapshots.contains_key(&EpochNumber::new(101)));
    }

    /// Requests epoch 25 with a seed hook that records `(target, start)` and fails. Returns the
    /// recorded calls and the storage loads made by the catchup before the hook ran.
    async fn catchup_seed_calls(setup: &StalledInstall) -> (Vec<(u64, u64)>, usize) {
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let hook_calls = Arc::clone(&calls);
        let loads_before = setup.load_stake_calls.load(Ordering::SeqCst);
        let loads_at_hook = Arc::new(AtomicUsize::new(0));
        let (hook_loads, hook_total) = (
            Arc::clone(&loads_at_hook),
            Arc::clone(&setup.load_stake_calls),
        );
        setup
            .coordinator
            .set_catchup_seed(Arc::new(move |target, start, _coordinator| {
                hook_loads.store(
                    hook_total.load(Ordering::SeqCst) - loads_before,
                    Ordering::SeqCst,
                );
                hook_calls.lock().push((*target, *start));
                Box::pin(async { Err(anyhow::anyhow!("no seed in this test")) })
            }));

        let _ = setup
            .coordinator
            .stake_table_for_epoch(EpochNumber::new(25));
        tokio::time::timeout(Duration::from_secs(10), async {
            while calls.lock().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the catchup did not call the seed hook within 10 s");

        (calls.lock().clone(), loads_at_hook.load(Ordering::SeqCst))
    }

    /// After a batch that completed on retry, the next catchup finds the held pair and calls the
    /// seed with its top, without reading storage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catchup_after_retried_batch_starts_at_held_pair_ok() {
        let setup = stalled_install_setup(Duration::from_millis(500)).await;
        install_stalled_root(&setup).await;
        setup.stall_store_stake.store(false, Ordering::SeqCst);
        install_setup_root(&setup).await.unwrap();

        let (calls, loads) = catchup_seed_calls(&setup).await;

        assert_eq!(calls, vec![(25, 21)]);
        assert_eq!(loads, 0, "a pair held in memory needs no storage load");
    }

    /// A successful batch sets the block reward of every table, prunes old epochs and keeps the
    /// window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_success_sets_rewards_and_prunes() {
        let (committees, coordinator) = seed_window_setup(60, 64).await;
        put_prefilled(&committees, 5, Some(StakeTableState::default().commit()));
        let (preceding, roots) = seed_window_roots(60, 64).await;

        committees
            .install_epoch_roots(Some(preceding), roots, &coordinator)
            .await
            .unwrap();

        let inner = committees.inner.read();
        assert_eq!(
            inner.prune_cutoff,
            EpochNumber::new(64 - RECENT_STAKE_TABLES_LIMIT)
        );
        assert!(inner.epoch_committee(EpochNumber::new(5)).is_none());
        for epoch in 60..=64 {
            let committee = inner.epoch_committee(EpochNumber::new(epoch)).unwrap();
            assert!(
                committee.block_reward.is_some(),
                "no block reward for epoch {epoch}"
            );
        }
    }

    /// A window installed below `prune_cutoff` is not evicted by its own batch, and the epochs
    /// above it stay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_epoch_roots_below_prune_cutoff_keeps_window() {
        let (committees, coordinator) = seed_window_setup(60, 64).await;
        put_prefilled(&committees, 100, Some(StakeTableState::default().commit()));
        committees.inner.write().prune_cutoff = EpochNumber::new(100 - RECENT_STAKE_TABLES_LIMIT);
        let (preceding, roots) = seed_window_roots(60, 64).await;

        committees
            .install_epoch_roots(Some(preceding), roots, &coordinator)
            .await
            .unwrap();

        let inner = committees.inner.read();
        for epoch in (60..=64).chain([100]) {
            assert!(
                inner.epoch_committee(EpochNumber::new(epoch)).is_some(),
                "epoch {epoch} was evicted"
            );
        }
        assert_eq!(
            inner.prune_cutoff,
            EpochNumber::new(100 - RECENT_STAKE_TABLES_LIMIT)
        );
    }

    /// The block reward of a seeded table equals the one the walk computes for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeded_block_reward_equals_walked_block_reward() {
        let epoch = 30;
        // Differs from the 2 s the reward assumes, so the preceding root's timestamp matters.
        let (preceding, mut roots) = seed_window_roots_spaced(epoch, epoch, 3_000).await;
        let root = roots.remove(0);

        let (walked, walked_coordinator) = seed_window_setup(epoch, epoch).await;
        put_prefilled(
            &walked,
            epoch - 3,
            Some(StakeTableState::default().commit()),
        );
        put_committee_with_header(
            &walked,
            epoch - 1,
            Some(StakeTableState::default().commit()),
            Some(RewardAmount::default()),
            Some(preceding.clone()),
        );
        walked
            .add_epoch_root(root.clone(), &walked_coordinator)
            .await
            .unwrap();

        let (seeded, seeded_coordinator) = seed_window_setup(epoch, epoch).await;
        seeded
            .install_epoch_roots(Some(preceding), vec![root], &seeded_coordinator)
            .await
            .unwrap();

        let walked_reward = walked.epoch_block_reward(EpochNumber::new(epoch));
        assert!(walked_reward.is_some());
        assert_eq!(
            seeded.epoch_block_reward(EpochNumber::new(epoch)),
            walked_reward
        );
    }

    /// A node holds a key of each scheme, and each epoch names its members by the keys of one
    /// scheme: `latest_account_for` takes the newest epoch that names the node by either key.
    mod latest_account_for {
        use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
        use hotshot_types::{
            light_client::StateVerKey, slh_dsa::SlhDsaPubKey,
            traits::signature_key::StateSignatureKey,
        };

        use super::*;
        use crate::v0_3::{IndexedStake, RegisteredValidator};

        /// The older stored epoch, whose table names its members by BLS key.
        const BLS_EPOCH: EpochNumber = EpochNumber::new(3);
        /// The newer stored epoch, whose table names its members by SLH-DSA key.
        const SLH_DSA_EPOCH: EpochNumber = EpochNumber::new(4);

        /// The key seed of the node under test.
        const NODE: u8 = 7;

        #[tokio::test]
        async fn newest_epoch_wins_whatever_the_order_of_the_keys() {
            let committees = committees_with_stored(two_epochs_naming_the_node()).await;
            let older = Address::repeat_byte(0xa1);
            let newer = Address::repeat_byte(0xa2);
            // Each epoch names the node by its key of the epoch's scheme only.
            assert_eq!(committees.latest_account_for(&[bls_key(NODE)]), Some(older));
            assert_eq!(
                committees.latest_account_for(&[slh_dsa_key(NODE)]),
                Some(newer)
            );

            assert_eq!(
                committees.latest_account_for(&[slh_dsa_key(NODE), bls_key(NODE)]),
                Some(newer),
                "SLH-DSA key first"
            );
            assert_eq!(
                committees.latest_account_for(&[bls_key(NODE), slh_dsa_key(NODE)]),
                Some(newer),
                "BLS key first"
            );
        }

        #[tokio::test]
        async fn older_bls_epoch_finds_a_node_the_newer_epoch_does_not_name() {
            let committees = committees_with_stored(vec![
                stored(
                    BLS_EPOCH,
                    [validator(0xa1, NODE), validator(0xb1, 8)],
                    SchemeId::Bls,
                ),
                stored(
                    SLH_DSA_EPOCH,
                    [validator(0xb2, 8), validator(0xc2, 9)],
                    SchemeId::SlhDsa,
                ),
            ])
            .await;
            let older = Address::repeat_byte(0xa1);
            assert!(
                committees.snapshot(SLH_DSA_EPOCH).is_some(),
                "the SLH-DSA epoch was not loaded"
            );

            assert_eq!(committees.latest_account_for(&[bls_key(NODE)]), Some(older));
            assert_eq!(
                committees.latest_account_for(&[slh_dsa_key(NODE), bls_key(NODE)]),
                Some(older)
            );
        }

        #[tokio::test]
        async fn keys_no_loaded_epoch_names_give_none() {
            let committees = committees_with_stored(two_epochs_naming_the_node()).await;
            let unnamed = 99;
            assert!(committees.latest_account_for(&[bls_key(NODE)]).is_some());

            assert_eq!(
                committees.latest_account_for(&[bls_key(unnamed), slh_dsa_key(unnamed)]),
                None
            );
        }

        #[tokio::test]
        async fn no_keys_give_none() {
            let committees = committees_with_stored(two_epochs_naming_the_node()).await;
            assert!(committees.latest_account_for(&[bls_key(NODE)]).is_some());

            assert_eq!(committees.latest_account_for(&[]), None);
        }

        /// The BLS epoch names the node by its BLS key under the account `0xa1..`, the newer
        /// SLH-DSA epoch by its SLH-DSA key under the account `0xa2..`.
        fn two_epochs_naming_the_node() -> Vec<IndexedStake> {
            vec![
                stored(
                    BLS_EPOCH,
                    [validator(0xa1, NODE), validator(0xb1, 8)],
                    SchemeId::Bls,
                ),
                stored(
                    SLH_DSA_EPOCH,
                    [validator(0xa2, NODE), validator(0xb2, 8)],
                    SchemeId::SlhDsa,
                ),
            ]
        }

        /// The membership of a chain whose epochs start at 1, after it reloads `stakes` from
        /// storage.
        async fn committees_with_stored(stakes: Vec<IndexedStake>) -> EpochCommittees {
            let mut committees =
                committees_from_first_epoch(EpochNumber::new(1), fetcher_with_latest_stake(stakes));
            committees.reload_stake(RECENT_STAKE_TABLES_LIMIT).await;
            committees
        }

        fn stored<const N: usize>(
            epoch: EpochNumber,
            validators: [AuthenticatedValidator<BLSPubKey>; N],
            scheme: SchemeId,
        ) -> IndexedStake {
            let table: AuthenticatedValidatorMap =
                validators.into_iter().map(|v| (v.account, v)).collect();
            (epoch, (table, None), None, scheme)
        }

        /// A validator under the account of `account`, with the BLS key and the SLH-DSA key of
        /// `key_seed`.
        fn validator(account: u8, key_seed: u8) -> AuthenticatedValidator<BLSPubKey> {
            RegisteredValidator {
                account: Address::repeat_byte(account),
                stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([key_seed; 32], 0).0),
                state_ver_key: Some(StateVerKey::generated_from_seed_indexed([key_seed; 32], 0).0),
                stake: U256::from(1000),
                commission: 500,
                delegators: Default::default(),
                authenticated: true,
                x25519_key: None,
                p2p_addr: None,
                slh_dsa_key: Some(SlhDsaKeyBytes::from(slh_dsa_bytes(key_seed))),
                ed448_key: None,
            }
            .try_into()
            .expect("an authenticated validator with keys")
        }

        fn bls_key(key_seed: u8) -> PubKey {
            PubKey::Bls(BLSPubKey::generated_from_seed_indexed([key_seed; 32], 0).0)
        }

        fn slh_dsa_key(key_seed: u8) -> PubKey {
            PubKey::SlhDsa(SlhDsaPubKey::try_from(slh_dsa_bytes(key_seed).as_slice()).unwrap())
        }

        fn slh_dsa_bytes(key_seed: u8) -> [u8; 32] {
            let mut bytes = [key_seed; 32];
            bytes[31] = 0x5a;
            bytes
        }
    }
}
