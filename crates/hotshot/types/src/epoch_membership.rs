use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{Arc, OnceLock},
    time::Duration,
};

use alloy_primitives::U256;
use committable::Commitment;
use futures::future::{BoxFuture, FutureExt, Shared};
use hotshot_utils::anytrace::{self, Wrap};
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use tokio::{spawn, sync::Mutex as AsyncMutex, time::timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use versions::DRB_FIX_VERSION;

use crate::{
    PeerConfig, PeerConnectInfo,
    data::{BlockNumber, EpochNumber, Leaf2, ViewNumber},
    drb::{
        DRB_PROGRESS_LOAD_TIMEOUT, DrbDifficultySelectorFn, DrbInput, DrbResult, Heartbeat,
        compute_drb_result,
    },
    epoch::EpochLength,
    traits::{
        block_contents::BlockHeader,
        election::{Membership, MembershipSnapshot},
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey, StakeTableEntryType},
        storage::{
            LoadDrbProgressFn, Storage, StoreDrbProgressFn, StoreDrbResultFn, load_drb_progress_fn,
            store_drb_progress_fn, store_drb_result_fn,
        },
    },
};

type Result<T> = anytrace::Result<T>;

/// One in-flight attempt, shared by every caller that asks for the same epoch
/// while it runs. Whoever polls it drives it, so it outlives the task that
/// started it as long as somebody is still waiting.
type Attempt = Shared<BoxFuture<'static, Result<()>>>;

/// The in-flight DRB computations, each with the token that stops it. An entry
/// is the claim on its epoch: one computation runs per epoch, and the next may
/// start only once the entry is gone.
///
/// When an external source supplies the DRB result for `epoch` (e.g. a decided
/// leaf carrying `next_drb_result`), `supply_drb` fires the token so the local
/// computation can stop early instead of grinding to completion.
type DrbComputations = Arc<Mutex<HashMap<EpochNumber, CancellationToken>>>;

/// The per-epoch snapshot type associated with `T::Membership`.
type Snapshot<T> = <<T as NodeType>::Membership as Membership<T>>::Snapshot;

/// The stake-table hash type associated with `T::Membership`'s per-epoch
/// snapshot.
type SnapshotStakeTableHash<T> = <Snapshot<T> as MembershipSnapshot<T>>::StakeTableHash;

/// Hook that may install stake tables for `catchup(target)` when the held pair `(start-1, start)` is
/// more than one epoch below `target`. Called with `(target, start, coordinator)`. Returns the walk
/// start `start'`, at or above `start`, or an error, which is logged; the walk then runs from `start`.
/// The pair `(start'-1, start')` is held on return, and so is the table of epoch `start'-2` (the next
/// install's block reward reads it). The hook bounds its own duration (no timeout,
/// `seed_lock` held) and must not await a catchup on this coordinator.
pub type CatchupSeedFn<TYPES> = Arc<
    dyn Fn(
            EpochNumber,
            EpochNumber,
            EpochMembershipCoordinator<TYPES>,
        ) -> BoxFuture<'static, anyhow::Result<EpochNumber>>
        + Send
        + Sync,
>;

/// Consensus components currently resident in memory. This says nothing about
/// reward context, authenticated roots, or persistence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResidentEpochReadiness {
    Unavailable,
    StakeTable,
    Leader,
}

/// A captured membership whose DRB was available when it was captured.
///
/// This guarantees the leader-selection input, not that every leader lookup
/// succeeds (for example, an implementation can have an empty committee).
#[derive(Clone)]
pub struct LeaderMembership<T: NodeType> {
    snapshot: Snapshot<T>,
}

impl<T: NodeType> LeaderMembership<T> {
    pub fn from_snapshot(snapshot: Snapshot<T>) -> Option<Self> {
        snapshot.has_drb().then_some(Self { snapshot })
    }

    pub fn snapshot(&self) -> &Snapshot<T> {
        &self.snapshot
    }

    pub fn leader(&self, view: ViewNumber) -> Result<T::SignatureKey> {
        self.snapshot.leader(view)
    }
}

/// Struct to Coordinate membership catchup
pub struct EpochMembershipCoordinator<TYPES: NodeType> {
    membership: Arc<TYPES::Membership>,
    catchup_map: Attempts,
    /// Walks to a stake table for callers that do not need its DRB result.
    table_walk_map: Attempts,
    stake_table_map: Attempts,
    drb_computations: DrbComputations,
    epoch_length: EpochLength,
    catchup_timeout: Duration,
    store_drb_progress_fn: StoreDrbProgressFn,
    load_drb_progress_fn: LoadDrbProgressFn,
    store_drb_result_fn: StoreDrbResultFn,
    catchup_seed: Arc<OnceLock<CatchupSeedFn<TYPES>>>,
    /// Serves waiters first come, so a seed for an old epoch can run ahead of the node's own catchup.
    seed_lock: Arc<AsyncMutex<()>>,
    drb_difficulty_selector: Arc<RwLock<Option<DrbDifficultySelectorFn>>>,
}

impl<TYPES: NodeType> Clone for EpochMembershipCoordinator<TYPES> {
    fn clone(&self) -> Self {
        Self {
            membership: Arc::clone(&self.membership),
            catchup_map: self.catchup_map.clone(),
            table_walk_map: self.table_walk_map.clone(),
            stake_table_map: self.stake_table_map.clone(),
            drb_computations: Arc::clone(&self.drb_computations),
            epoch_length: self.epoch_length,
            catchup_timeout: self.catchup_timeout,
            store_drb_progress_fn: Arc::clone(&self.store_drb_progress_fn),
            load_drb_progress_fn: Arc::clone(&self.load_drb_progress_fn),
            store_drb_result_fn: self.store_drb_result_fn.clone(),
            drb_difficulty_selector: Arc::clone(&self.drb_difficulty_selector),
            catchup_seed: Arc::clone(&self.catchup_seed),
            seed_lock: Arc::clone(&self.seed_lock),
        }
    }
}

impl<TYPES: NodeType> EpochMembershipCoordinator<TYPES> {
    pub fn new<M, L, S>(membership: M, epoch_length: L, storage: &S) -> Self
    where
        M: Into<Arc<TYPES::Membership>>,
        L: Into<EpochLength>,
        S: Storage<TYPES>,
    {
        Self {
            membership: membership.into(),
            catchup_map: Attempts::default(),
            table_walk_map: Attempts::default(),
            stake_table_map: Attempts::default(),
            drb_computations: Arc::default(),
            epoch_length: epoch_length.into(),
            catchup_timeout: DEFAULT_CATCHUP_TIMEOUT,
            store_drb_progress_fn: store_drb_progress_fn(storage.clone()),
            load_drb_progress_fn: load_drb_progress_fn(storage.clone()),
            store_drb_result_fn: store_drb_result_fn(storage.clone()),
            drb_difficulty_selector: Arc::new(RwLock::new(None)),
            catchup_seed: Arc::default(),
            seed_lock: Arc::default(),
        }
    }

    pub fn epoch_length(&self) -> EpochLength {
        self.epoch_length
    }

    /// The epoch length as a raw block count, for callers not yet on [`EpochLength`].
    pub fn epoch_height(&self) -> BlockNumber {
        BlockNumber::new(self.epoch_length.get())
    }

    /// The bound on a single catchup step.
    pub fn catchup_timeout(&self) -> Duration {
        self.catchup_timeout
    }

    /// Override the bound on a single catchup step. Mostly for tests.
    pub fn with_catchup_timeout(mut self, timeout: Duration) -> Self {
        self.catchup_timeout = timeout;
        self
    }

    /// Override the callback that persists a computed DRB result. For tests.
    pub fn with_store_drb_result_fn(mut self, f: StoreDrbResultFn) -> Self {
        self.store_drb_result_fn = f;
        self
    }

    /// Sets the hook once; all clones share it.
    pub fn set_catchup_seed(&self, f: CatchupSeedFn<TYPES>) {
        assert!(self.catchup_seed.set(f).is_ok(), "catchup seed set twice");
    }

    /// Get a reference to the membership
    pub fn membership(&self) -> &TYPES::Membership {
        &self.membership
    }

    /// Handles notifications that a new epoch root has been created.
    pub async fn add_epoch_root(
        &self,
        header: TYPES::BlockHeader,
    ) -> std::result::Result<(), <TYPES::Membership as Membership<TYPES>>::Error> {
        self.membership.add_epoch_root(header, self).await
    }

    /// Gets the validated block header and epoch number of the epoch root
    /// at the given block height.
    pub async fn get_epoch_root(
        &self,
        epoch: EpochNumber,
    ) -> std::result::Result<Leaf2<TYPES>, <TYPES::Membership as Membership<TYPES>>::Error> {
        self.membership.get_epoch_root(epoch, self).await
    }

    /// Gets the DRB result for the given epoch.
    pub async fn get_epoch_drb(
        &self,
        epoch: EpochNumber,
    ) -> std::result::Result<DrbResult, <TYPES::Membership as Membership<TYPES>>::Error> {
        self.membership.get_epoch_drb(epoch, self).await
    }

    /// Set the DRB difficulty selector
    pub fn set_drb_difficulty_selector(&self, f: DrbDifficultySelectorFn) {
        let mut drb_difficulty_selector_writer = self.drb_difficulty_selector.write();
        *drb_difficulty_selector_writer = Some(f);
    }

    /// Capture leader-selection inputs without starting acquisition.
    pub fn leader_snapshot(&self, epoch: EpochNumber) -> Option<LeaderMembership<TYPES>> {
        LeaderMembership::from_snapshot(self.membership.snapshot(epoch)?)
    }

    /// What is resident for `epoch`, without storage, network or tasks.
    pub fn resident_readiness(&self, epoch: EpochNumber) -> ResidentEpochReadiness {
        match self.membership.snapshot(epoch) {
            None => ResidentEpochReadiness::Unavailable,
            Some(snapshot) if snapshot.has_drb() => ResidentEpochReadiness::Leader,
            Some(_) => ResidentEpochReadiness::StakeTable,
        }
    }

    /// Get a Membership for a given Epoch, which is guaranteed to have a randomized stake
    /// table for the given Epoch
    pub fn membership_for_epoch(&self, epoch: EpochNumber) -> Result<EpochMembership<TYPES>> {
        let first_epoch = self.membership.first_epoch();
        if epoch < first_epoch {
            return Err(anytrace::error!(
                "membership_for_epoch called with epoch {epoch:?} before first_epoch {first_epoch}"
            ));
        }
        if let Some(snapshot) = self.membership.snapshot(epoch)
            && snapshot.has_drb()
        {
            return Ok(EpochMembership {
                epoch,
                snapshot,
                coordinator: self.clone(),
            });
        }
        if self.spawn_catchup(epoch) {
            Err(anytrace::warn!(
                "Randomized stake table for epoch {epoch:?} unavailable. Starting catchup"
            ))
        } else {
            Err(anytrace::warn!(
                "Randomized stake table for epoch {epoch:?} unavailable. Catchup already in \
                 progress"
            ))
        }
    }

    /// Get a Membership for a given Epoch, which is guaranteed to have a stake
    /// table for the given Epoch
    pub fn stake_table_for_epoch(&self, epoch: EpochNumber) -> Result<EpochMembership<TYPES>> {
        let first_epoch = self.membership.first_epoch();
        if epoch < first_epoch {
            return Err(anytrace::error!(
                "stake_table_for_epoch called with epoch {epoch:?} before first_epoch \
                 {first_epoch}"
            ));
        }
        if let Some(membership) = self.epoch_membership(epoch) {
            return Ok(membership);
        }
        if self.spawn_catchup(epoch) {
            Err(anytrace::warn!(
                "Stake table for epoch {epoch:?} unavailable. Starting catchup"
            ))
        } else {
            Err(anytrace::warn!(
                "Stake table for epoch {epoch:?} unavailable. Catchup already in progress"
            ))
        }
    }

    /// Return the union of the stake table and DA committee for `epoch`,
    /// keyed by signature key. Each entry's `Option<PeerConnectInfo>`
    /// reflects whether the peer has connection info registered.
    ///
    /// For a peer in both, `Some` connect info wins over `None`: the snapshot's DA
    /// committee may be a stale bootstrap copy lacking connect info while the stake
    /// table has fresh L1-derived info (e.g. during CLIQUENET cutover), so plain
    /// last-write-wins would clobber the live data.
    ///
    /// Returns `None` if the stake table for `epoch` is unavailable
    /// (e.g. catchup is still in progress).
    pub fn epoch_peers(
        &self,
        epoch: EpochNumber,
    ) -> Option<HashMap<TYPES::SignatureKey, Option<PeerConnectInfo>>> {
        self.epoch_members_by(epoch, |_, key| Some(key))
    }

    /// The BLS entries of `epoch`: for each member of its stake table and DA committee that
    /// they name by another key, the BLS key of its validator record, with its connect info
    /// as in [`Self::epoch_peers`].
    ///
    /// A node behind the switch to SLH-DSA keys still names itself by its BLS key, so its
    /// peers hear its requests and timeout votes under it, and reply to it. The key is not in
    /// the stake table and carries no stake.
    ///
    /// Returns `None` if the stake table for `epoch` is unavailable.
    pub fn epoch_bls_entries(
        &self,
        epoch: EpochNumber,
    ) -> Option<HashMap<TYPES::SignatureKey, Option<PeerConnectInfo>>> {
        self.epoch_members_by(epoch, |membership, key| {
            membership
                .registered_bls_key(&key)
                .filter(|bls_key| *bls_key != key)
        })
    }

    /// The members of `epoch`'s stake table and DA committee under the key `key_of` gives
    /// for their table key, if any, with their connect info as in [`Self::epoch_peers`].
    fn epoch_members_by(
        &self,
        epoch: EpochNumber,
        key_of: impl Fn(&EpochMembership<TYPES>, TYPES::SignatureKey) -> Option<TYPES::SignatureKey>,
    ) -> Option<HashMap<TYPES::SignatureKey, Option<PeerConnectInfo>>> {
        let membership = self.stake_table_for_epoch(epoch).ok()?;
        let mut out: HashMap<TYPES::SignatureKey, Option<PeerConnectInfo>> = HashMap::new();
        let mut merge =
            |key: TYPES::SignatureKey, info: Option<PeerConnectInfo>| match out.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(info);
                },
                Entry::Occupied(mut slot) => {
                    if slot.get().is_none() && info.is_some() {
                        slot.insert(info);
                    }
                },
            };
        for m in membership.stake_table().chain(membership.da_stake_table()) {
            if let Some(key) = key_of(&membership, m.stake_table_entry.public_key()) {
                merge(key, m.connect_info.clone());
            }
        }
        Some(out)
    }

    /// Collect the union of `epoch-1`, `epoch`, and `epoch+1` stake tables
    /// (each merged with its DA committee) as a flat map of peers to dial.
    ///
    /// Newest-wins ordering for `connect_info`: next overrides curr overrides
    /// prev. Entries with no `connect_info` are filtered out.
    ///
    /// Used to seed networks like cliquenet with the same window
    /// `on_epoch_change` would build for `epoch`.
    pub fn window_peers(&self, e: EpochNumber) -> HashMap<TYPES::SignatureKey, PeerConnectInfo> {
        let curr = self.epoch_peers(e).unwrap_or_default();
        let prev = if *e > 0 {
            self.epoch_peers(e - 1).unwrap_or_default()
        } else {
            HashMap::new()
        };
        let next = self.epoch_peers(e + 1).unwrap_or_default();

        // Newest-wins merge: start from prev, overlay curr and next.
        let mut merged: HashMap<TYPES::SignatureKey, Option<PeerConnectInfo>> = prev;
        for (k, v) in curr.into_iter().chain(next) {
            merged.insert(k, v);
        }

        merged
            .into_iter()
            .filter_map(|(k, v)| v.map(|info| (k, info)))
            .collect()
    }

    /// Start a catchup task for `epoch` unless one is already running.
    ///
    /// Returns `true` if this call started one.
    ///
    /// The work runs in its own task. The task spawned here holds the claim on
    /// the epoch and reports a failure nobody happened to be waiting for, so
    /// killing it releases the claim and lets the next caller start again,
    /// while the work itself runs on until its steps time out.
    fn spawn_catchup(&self, epoch: EpochNumber) -> bool {
        if self.stake_table_map.contains_attempt(epoch) {
            return false;
        }
        let (attempt, entry) = self.catchup_map.get_or_insert(epoch, || {
            let coordinator = self.clone();
            async move { coordinator.catchup(epoch).await }.boxed()
        });
        let Some(entry) = entry else {
            return false;
        };
        spawn(async move {
            let _entry = entry; // Dropping the entry removes the attempt.
            if let Err(err) = attempt.await {
                error!(%epoch, %err, "catchup failed");
            }
        });
        true
    }

    /// Bring `epoch` to a usable membership: its stake table, then its DRB.
    async fn catchup(&self, epoch: EpochNumber) -> Result<()> {
        self.catchup_tables(epoch).await?;
        self.drb_ready(epoch).await
    }

    /// Make `epoch`'s stake table present.
    ///
    /// Walks from the latest consecutive pair of stake tables this node holds
    /// to `epoch`, fetching what is missing one epoch at a time. `epoch` is
    /// where the walk stops, not where it starts, so an epoch nobody can serve
    /// costs one fetch attempt at the first gap rather than a probe of every
    /// earlier epoch.
    /// A set catchup seed hook may move the start; it runs under `seed_lock`. An error from the hook
    /// is logged and the walk runs from the held pair.
    ///
    /// Concurrent catchups walk the same epochs and share one attempt per
    /// epoch, so whichever reaches an epoch first fetches it while the others
    /// wait for its result. Every walk awaits attempts in increasing epoch
    /// order and an attempt awaits none, so no two can wait on each other.
    async fn catchup_tables(&self, epoch: EpochNumber) -> Result<()> {
        let seeded = self.membership.first_epoch() + 1;

        if epoch <= seeded {
            return Err(anytrace::error!(
                "catchup requested for epoch {epoch}, which the membership seeds at construction \
                 rather than deriving it from an epoch root"
            ));
        }

        let mut start = self.held_pair_top(epoch, seeded).await?;

        if start + 1 < epoch
            && let Some(seed) = self.catchup_seed.get()
        {
            // One seed at a time; a seed that ran meanwhile may have made this one unnecessary.
            let _seeding = self.seed_lock.lock().await;
            start = self.held_pair_top(epoch, seeded).await?;
            if start + 1 < epoch {
                match seed(epoch, start, self.clone()).await {
                    Ok(seeded_start) => start = seeded_start,
                    Err(err) => warn!(%epoch, %start, "catchup seed failed, walking: {err:#}"),
                }
            }
        }

        info!(target: "announce::catchup", %epoch, %start, "catching up to epoch");

        let mut try_epoch = start + 1;
        while try_epoch <= epoch {
            let (attempt, _entry) = self.stake_table_map.get_or_insert(try_epoch, || {
                let coordinator = self.clone();
                async move {
                    if coordinator.stake_table_present(try_epoch).await? {
                        return Ok(());
                    }
                    coordinator.fetch_stake_table(try_epoch).await
                }
                .boxed()
            });
            attempt.await.map_err(|err| {
                anytrace::error!("catchup for epoch {epoch} failed at epoch {try_epoch}: {err:?}")
            })?;
            try_epoch += 1;
        }

        Ok(())
    }

    /// The top `start` of the highest consecutive held pair `(start-1, start)` with
    /// `start <= epoch - 1`, floored at `seeded`.
    async fn held_pair_top(&self, epoch: EpochNumber, seeded: EpochNumber) -> Result<EpochNumber> {
        let known = self.membership.highest_known_epoch().unwrap_or(seeded);

        let mut start = known
            .min(EpochNumber::new(epoch.saturating_sub(1)))
            .max(seeded);

        while start > seeded {
            if self.stake_table_present(start).await? && self.stake_table_present(start - 1).await?
            {
                break;
            }
            start = start - 1;
        }
        Ok(start)
    }

    /// The membership for `epoch`, if its stake table is in memory.
    pub(crate) fn epoch_membership(&self, epoch: EpochNumber) -> Option<EpochMembership<TYPES>> {
        Some(self.membership_of(epoch, self.membership.snapshot(epoch)?))
    }

    /// The membership for `epoch` over `snapshot`.
    fn membership_of(
        &self,
        epoch: EpochNumber,
        snapshot: Snapshot<TYPES>,
    ) -> EpochMembership<TYPES> {
        EpochMembership {
            epoch,
            snapshot,
            coordinator: self.clone(),
        }
    }

    /// Whether `epoch`'s stake table is in memory.
    ///
    /// It is read from storage if it is not already in RAM.
    async fn stake_table_present(&self, epoch: EpochNumber) -> Result<bool> {
        Ok(self.held_snapshot(epoch).await?.is_some())
    }

    /// The snapshot of `epoch`, read from storage if it is not already in RAM.
    async fn held_snapshot(&self, epoch: EpochNumber) -> Result<Option<Snapshot<TYPES>>> {
        if let Some(snapshot) = self.membership.snapshot(epoch) {
            return Ok(Some(snapshot));
        }
        debug!(%epoch, "loading stake table from storage");
        timeout(
            self.catchup_timeout,
            self.membership.load_stake_table(epoch),
        )
        .await
        .map_err(|_| {
            anytrace::error!(
                "loading the stake table for epoch {epoch} from storage exceeded {:?}",
                self.catchup_timeout
            )
        })
    }

    /// Make `epoch`'s DRB result present.
    ///
    /// From peers if they have it, by computing it locally if they do not.
    async fn drb_ready(&self, epoch: EpochNumber) -> Result<()> {
        if self
            .membership
            .snapshot(epoch)
            .is_some_and(|snapshot| snapshot.has_drb())
        {
            return Ok(());
        }
        debug!(%epoch, "fetching drb result from peers");
        let fetched = timeout(self.catchup_timeout, self.get_epoch_drb(epoch))
            .await
            .map_err(|_| {
                anytrace::error!(
                    "fetching the DRB result for epoch {epoch} from peers exceeded {:?}",
                    self.catchup_timeout
                )
            })?;
        match fetched {
            Ok(drb_result) => {
                info!(
                    target: "announce::catchup",
                    %epoch,
                    ?drb_result,
                    "drb result retrieved from peers"
                );
                self.membership.add_drb_result(epoch, drb_result);
            },
            Err(err) => {
                info!(
                    target: "announce::catchup",
                    %epoch,
                    %err,
                    "recalculating the drb result the peers lack"
                );
                let root_leaf = self.epoch_root_leaf(epoch).await?;
                self.compute_drb_result(epoch, root_leaf).await?;
            },
        }

        if self
            .membership
            .snapshot(epoch)
            .is_some_and(|snapshot| snapshot.has_drb())
        {
            Ok(())
        } else {
            Err(anytrace::error!(
                "the drb result for epoch {epoch} was not stored; its stake table is gone"
            ))
        }
    }

    /// Get the stake table for `epoch`, blocking on the walk to it if necessary.
    ///
    /// Unlike `stake_table_for_epoch`, this returns the result rather than
    /// kicking off catchup and immediately returning an error. It neither
    /// waits for the epoch's DRB result nor starts acquiring it, which
    /// `membership_for_epoch` does: peers lack the DRB result of an epoch at
    /// the tip, and computing it is slow by design.
    pub async fn wait_for_stake_table(&self, epoch: EpochNumber) -> Result<EpochMembership<TYPES>> {
        if let Some(membership) = self.epoch_membership(epoch) {
            return Ok(membership);
        }
        self.table_walk(epoch)
            .await
            .map_err(|err| anytrace::error!("Catchup for epoch {epoch} failed: {err:?}"))?;
        self.epoch_membership(epoch).ok_or_else(|| {
            anytrace::error!("Catchup for epoch {epoch} reported success but left no stake table")
        })
    }

    /// The walk to `epoch`'s stake table, started unless one is already running.
    ///
    /// As in `spawn_catchup`, the work runs in its own task and the task
    /// spawned here holds the claim on the epoch, so a caller that stops
    /// waiting neither cancels the walk nor lets the next caller start a
    /// second one.
    fn table_walk(&self, epoch: EpochNumber) -> Attempt {
        let (attempt, entry) = self.table_walk_map.get_or_insert(epoch, || {
            let coordinator = self.clone();
            async move { coordinator.catchup_tables(epoch).await }.boxed()
        });
        if let Some(entry) = entry {
            let walk = attempt.clone();
            spawn(async move {
                let _entry = entry; // Dropping the entry removes the attempt.
                if let Err(err) = walk.await {
                    warn!(%epoch, %err, "stake table walk failed");
                }
            });
        }
        attempt
    }

    /// Call this method if you think catchup is in progress for a given epoch
    /// and you want to wait for it to finish and get the stake table.
    /// If it's not, it will try to return the stake table if already available.
    /// Returns an error if the catchup failed or the catchup is not in progress
    /// and the stake table is not available.
    pub async fn wait_for_catchup(&self, epoch: EpochNumber) -> Result<EpochMembership<TYPES>> {
        let failed = |err| anytrace::error!("Catchup for epoch {epoch} failed: {err:?}");
        if let Some(attempt) = self.catchup_map.get_attempt(epoch) {
            attempt.await.map_err(failed)?;
        } else if let Some(attempt) = self.table_walk_map.get_attempt(epoch) {
            attempt.await.map_err(failed)?;
        } else if let Some(attempt) = self.stake_table_map.get_attempt(epoch) {
            attempt.await.map_err(failed)?;
        } else if let Some(membership) = self.epoch_membership(epoch) {
            return Ok(membership);
        } else {
            return Err(anytrace::error!(
                "No catchup in progress for epoch {epoch} and we don't have a stake table for it"
            ));
        }
        self.epoch_membership(epoch).ok_or_else(|| {
            anytrace::error!("Catchup for epoch {epoch} reported success but left no stake table")
        })
    }

    /// The epoch root leaf `epoch`'s stake table is derived from.
    ///
    /// Fetched from peers and verified against the stake table of `epoch - 2`,
    /// which must already be present. Also seeds the local DRB computation, so
    /// it is fetched on that path too, without a stake table to install.
    async fn epoch_root_leaf(&self, epoch: EpochNumber) -> Result<Leaf2<TYPES>> {
        let root_epoch = EpochNumber::new(epoch.saturating_sub(2));
        // Snapshot eviction can drop the root epoch from memory while a catchup
        // is in progress, so load it back from local storage. Deliberately not
        // `stake_table_for_epoch`, which on a miss claims the root epoch and
        // spawns a nested catchup for it: that is how one step turns into a
        // cascade.
        let Some(root_snapshot) = self.held_snapshot(root_epoch).await? else {
            return Err(anytrace::error!(
                "the stake table for epoch {epoch} is derived from epoch {root_epoch}, which is \
                 in neither memory nor local storage"
            ));
        };
        let root_membership = self.membership_of(root_epoch, root_snapshot);

        // Verification of the root is handled in get_epoch_root_and_drb
        debug!(%epoch, %root_epoch, "fetching epoch root");
        let fetched = timeout(self.catchup_timeout, root_membership.get_epoch_root())
            .await
            .map_err(|_| {
                anytrace::error!(
                    "fetching the epoch root of epoch {epoch} exceeded {:?}",
                    self.catchup_timeout
                )
            })?;
        fetched.map_err(|err| {
            anytrace::error!("get epoch root leaf failed for epoch {root_epoch:?}: {err:#}")
        })
    }

    /// Fetch `epoch`'s stake table and add it to the membership.
    async fn fetch_stake_table(&self, epoch: EpochNumber) -> Result<()> {
        let root_leaf = self.epoch_root_leaf(epoch).await?;

        debug!(%epoch, "adding epoch root to membership");
        timeout(
            self.catchup_timeout,
            self.add_epoch_root(root_leaf.block_header().clone()),
        )
        .await
        .map_err(|_| {
            anytrace::error!(
                "adding the epoch root of epoch {epoch} to membership exceeded {:?}",
                self.catchup_timeout
            )
        })?
        .map_err(|e| {
            anytrace::error!("Failed to add epoch root for epoch {epoch:?} to membership: {e}")
        })
    }

    /// Compute `epoch`'s DRB result locally, claiming the epoch for the
    /// duration so that only one computation runs per epoch.
    ///
    /// Bounded by progress rather than by time: the hash chain is
    /// purposefully long, so it is given as long as it keeps hashing and
    /// abandoned once it stops, which a chain queued behind a saturated
    /// blocking pool does.
    pub async fn compute_drb_result(
        &self,
        epoch: EpochNumber,
        root_leaf: Leaf2<TYPES>,
    ) -> Result<DrbResult> {
        let cancel_token = {
            let mut computations = self.drb_computations.lock();
            if computations.contains_key(&epoch) {
                return Err(anytrace::debug!(
                    "DRB calculation for epoch {epoch} already in progress"
                ));
            }
            let token = CancellationToken::new();
            computations.insert(epoch, token.clone());
            token
        };
        // The single owner of the bookkeeping inserted above: cleared on drop.
        let _drb_state = DrbStateGuard {
            coordinator: self.clone(),
            epoch,
        };

        let Ok(drb_seed_input_vec) = bincode::serialize(&root_leaf.justify_qc().signatures) else {
            return Err(anytrace::error!(
                "Failed to serialize the QC signature for leaf {root_leaf:?}"
            ));
        };

        let Some(drb_difficulty_selector) = self.drb_difficulty_selector.read().clone() else {
            return Err(anytrace::error!(
                "The DRB difficulty selector is missing from the epoch membership coordinator. \
                 This node will not be able to spawn any DRB calculation tasks from catchup."
            ));
        };

        let drb_difficulty = drb_difficulty_selector(root_leaf.block_header().version()).await;

        let mut drb_seed_input = [0u8; 32];

        if root_leaf.block_header().version() >= DRB_FIX_VERSION {
            drb_seed_input = Sha256::digest(&drb_seed_input_vec).into();
        } else {
            let len = drb_seed_input_vec.len().min(32);
            drb_seed_input[..len].copy_from_slice(&drb_seed_input_vec[..len]);
        }

        let drb_input = DrbInput {
            epoch: *epoch,
            iteration: 0,
            value: drb_seed_input,
            difficulty_level: drb_difficulty,
        };

        let store_drb_progress_fn = self.store_drb_progress_fn.clone();
        let load_drb_progress_fn = self.load_drb_progress_fn.clone();

        let heartbeat = Heartbeat::default();
        let Some(computed) = heartbeat
            .while_alive(
                self.catchup_timeout,
                compute_drb_result(
                    drb_input,
                    store_drb_progress_fn,
                    load_drb_progress_fn,
                    DRB_PROGRESS_LOAD_TIMEOUT,
                    heartbeat.clone(),
                    cancel_token,
                ),
            )
            .await
        else {
            return Err(anytrace::error!(
                "the DRB computation for epoch {epoch} reported no progress for {:?}",
                self.catchup_timeout
            ));
        };
        let drb = match computed {
            Some(drb) => drb,
            None => {
                info!(
                    %epoch,
                    "the local drb computation was cancelled; fetching the externally supplied \
                     result"
                );
                let fetched = timeout(self.catchup_timeout, self.get_epoch_drb(epoch))
                    .await
                    .map_err(|_| {
                        anytrace::error!(
                            "fetching the DRB result for epoch {epoch} from peers after \
                             cancellation exceeded {:?}",
                            self.catchup_timeout
                        )
                    })?;
                return fetched.map_err(|e| {
                    anytrace::error!(
                        "DRB calculation for epoch {epoch} was cancelled but no externally \
                         supplied result is available: {e}"
                    )
                });
            },
        };

        // Publish the result in memory before persisting it, mirroring
        // `supply_drb`.
        self.membership.add_drb_result(epoch, drb);

        // The result is already published in memory, so the epoch resolves
        // whether or not the write gets through.
        info!(%epoch, ?drb, "writing the computed drb result to storage");
        match timeout(self.catchup_timeout, (self.store_drb_result_fn)(epoch, drb)).await {
            Ok(Err(err)) => warn!(%epoch, %err, "failed to store the drb result"),
            Ok(Ok(())) => {},
            Err(_) => warn!(
                %epoch,
                timeout = ?self.catchup_timeout,
                "storing the drb result timed out"
            ),
        }

        Ok(drb)
    }

    /// Supply a DRB result obtained from an external source (e.g. a decided
    /// leaf carrying `next_drb_result`). Adds the result to membership,
    /// persists it to storage, and cancels any in-flight local computation
    /// for `epoch`.
    ///
    /// If the stake table for `epoch` has not yet been loaded (e.g. the async
    /// catchup that registers it is still in flight), this logs an error and
    /// returns; the in-flight catchup will compute the DRB itself once it
    /// completes.
    pub fn supply_drb(&self, epoch: EpochNumber, drb: DrbResult) {
        if self.membership.snapshot(epoch).is_none() {
            error!(
                %epoch,
                "supply_drb called before the stake table is loaded; dropping the externally \
                 supplied drb and relying on the in-flight catchup"
            );
            return;
        }
        self.membership.add_drb_result(epoch, drb);
        // Left in place: the claim belongs to the computation, which clears it
        // on its way out.
        let maybe_token = self.drb_computations.lock().get(&epoch).cloned();
        if let Some(token) = maybe_token {
            token.cancel();
        }
        let store_drb_result_fn = self.store_drb_result_fn.clone();
        spawn(async move {
            info!(%epoch, ?drb, "writing the supplied drb result to storage");
            if let Err(e) = store_drb_result_fn(epoch, drb).await {
                warn!(%epoch, %e, "failed to store the supplied drb result");
            }
        });
    }

    /// The cancel token of the in-flight DRB computation for `epoch`, if one
    /// is running. Test observability: lets a test assert that dropping a
    /// computation's future fires its token.
    pub fn drb_cancel_token(&self, epoch: EpochNumber) -> Option<CancellationToken> {
        self.drb_computations.lock().get(&epoch).cloned()
    }

    /// Cancel all in-flight DRB calculations (e.g. on shutdown).
    pub fn cancel_all_drb(&self) {
        // Claims are left for the computations to release as they unwind, so
        // that none of them is replaced by a fresh one on the way out.
        let tokens: Vec<_> = self.drb_computations.lock().values().cloned().collect();
        for token in tokens {
            token.cancel();
        }
    }
}

/// Owns one computation's entry in `drb_computations`. Dropping it releases
/// the claim and fires the token it held.
struct DrbStateGuard<TYPES: NodeType> {
    coordinator: EpochMembershipCoordinator<TYPES>,
    epoch: EpochNumber,
}

impl<TYPES: NodeType> Drop for DrbStateGuard<TYPES> {
    fn drop(&mut self) {
        let token = self.coordinator.drb_computations.lock().remove(&self.epoch);
        if let Some(token) = token {
            token.cancel();
        }
    }
}

/// Default upper bound on a single catchup step.
const DEFAULT_CATCHUP_TIMEOUT: Duration = Duration::from_secs(300);

/// The in-flight attempts of one kind of work, keyed by the epoch they serve.
#[derive(Clone, Default)]
struct Attempts {
    map: Arc<Mutex<HashMap<EpochNumber, Attempt>>>,
}

impl Attempts {
    fn get_or_insert(
        &self,
        epoch: EpochNumber,
        action: impl FnOnce() -> BoxFuture<'static, Result<()>>,
    ) -> (Attempt, Option<AttemptEntry>) {
        let mut map = self.map.lock();
        if let Some(running) = map.get(&epoch) {
            return (running.clone(), None);
        }
        // The work runs in its own task so that a panic in it is contained by
        // the runtime: a `Shared` whose future panics poisons itself, and every
        // task that later polls a handle panics too, so one panicking step
        // would take down every caller waiting on the epoch. What the `Shared`
        // holds is the join, which cannot panic.
        //
        // TODO: Remove explicit panic calls in drb.rs and committee.rs.
        let task = spawn(action());
        let attempt = async move {
            task.await.unwrap_or_else(|err| {
                Err(anytrace::error!(
                    "the attempt for epoch {epoch} died: {err}"
                ))
            })
        }
        .boxed()
        .shared();
        map.insert(epoch, attempt.clone());
        (
            attempt,
            Some(AttemptEntry {
                attempts: self.clone(),
                epoch,
            }),
        )
    }

    fn contains_attempt(&self, epoch: EpochNumber) -> bool {
        self.map.lock().contains_key(&epoch)
    }

    fn get_attempt(&self, epoch: EpochNumber) -> Option<Attempt> {
        self.map.lock().get(&epoch).cloned()
    }
}

/// Holds an epoch's place in an [`Attempts`] map for as long as its owner is driving it.
struct AttemptEntry {
    attempts: Attempts,
    epoch: EpochNumber,
}

impl Drop for AttemptEntry {
    fn drop(&mut self) {
        self.attempts.map.lock().remove(&self.epoch);
    }
}

/// Wrapper around a membership that holds a captured snapshot for a given
/// epoch. All accessors observe one consistent view because the snapshot is
/// held inline.
pub struct EpochMembership<TYPES: NodeType> {
    epoch: EpochNumber,
    /// The captured snapshot of `epoch`.
    snapshot: <TYPES::Membership as Membership<TYPES>>::Snapshot,
    /// Underlying coordinator, retained so navigation methods like
    /// `next_epoch` can construct fresh snapshots.
    pub coordinator: EpochMembershipCoordinator<TYPES>,
}

impl<TYPES: NodeType> Clone for EpochMembership<TYPES> {
    fn clone(&self) -> Self {
        Self {
            epoch: self.epoch,
            snapshot: self.snapshot.clone(),
            coordinator: self.coordinator.clone(),
        }
    }
}

impl<TYPES: NodeType> EpochMembership<TYPES> {
    pub fn epoch(&self) -> EpochNumber {
        self.epoch
    }

    pub fn next_epoch(&self) -> Result<Self> {
        self.coordinator.membership_for_epoch(self.epoch + 1)
    }

    pub fn next_epoch_stake_table(&self) -> Result<Self> {
        self.coordinator.stake_table_for_epoch(self.epoch + 1)
    }

    async fn get_epoch_root(&self) -> anyhow::Result<Leaf2<TYPES>> {
        let leaf = self.coordinator.get_epoch_root(self.epoch).await?;
        Ok(leaf)
    }

    pub async fn get_epoch_drb(&self) -> Result<DrbResult> {
        self.coordinator.get_epoch_drb(self.epoch).await.wrap()
    }

    /// Borrow the per-epoch snapshot.
    pub fn snapshot(&self) -> &<TYPES::Membership as Membership<TYPES>>::Snapshot {
        &self.snapshot
    }

    /// Add the DRB result for this epoch to the membership.
    pub fn add_drb_result(&self, drb_result: DrbResult) {
        self.coordinator
            .membership
            .add_drb_result(self.epoch, drb_result);
    }

    // ---------------------------------------------------------------------
    // Single-call convenience accessors. Each delegates to the snapshot
    // captured at construction time, so a single accessor
    // call observes one consistent view. For *sequences* of related reads
    // that must observe the same view, take a snapshot via
    // [`Self::snapshot`] and call methods on it directly.
    // ---------------------------------------------------------------------

    pub fn stake_table(&self) -> impl ExactSizeIterator<Item = &PeerConfig<TYPES>> + Send {
        self.snapshot.stake_table()
    }

    pub fn da_stake_table(&self) -> impl ExactSizeIterator<Item = &PeerConfig<TYPES>> + Send {
        self.snapshot.da_stake_table()
    }

    pub fn committee_members(
        &self,
        view: ViewNumber,
    ) -> impl ExactSizeIterator<Item = &TYPES::SignatureKey> + Send {
        self.snapshot.committee_members(view)
    }

    pub fn da_committee_members(
        &self,
        view: ViewNumber,
    ) -> impl ExactSizeIterator<Item = &TYPES::SignatureKey> + Send {
        self.snapshot.da_committee_members(view)
    }

    pub fn stake(&self, key: &TYPES::SignatureKey) -> Option<PeerConfig<TYPES>> {
        self.snapshot.stake(key)
    }

    pub fn da_stake(&self, key: &TYPES::SignatureKey) -> Option<PeerConfig<TYPES>> {
        self.snapshot.da_stake(key)
    }

    pub fn has_stake(&self, key: &TYPES::SignatureKey) -> bool {
        self.snapshot.has_stake(key)
    }

    /// The SLH-DSA key registered for the validator that `key` names in this epoch's stake
    /// table. See [`MembershipSnapshot::registered_slh_dsa_key`].
    pub fn registered_slh_dsa_key(&self, key: &TYPES::SignatureKey) -> Option<TYPES::SignatureKey> {
        self.snapshot.registered_slh_dsa_key(key)
    }

    /// The BLS key registered for the validator that `key` names in this epoch's stake table.
    /// See [`MembershipSnapshot::registered_bls_key`].
    pub fn registered_bls_key(&self, key: &TYPES::SignatureKey) -> Option<TYPES::SignatureKey> {
        self.snapshot.registered_bls_key(key)
    }

    pub fn has_da_stake(&self, key: &TYPES::SignatureKey) -> bool {
        self.snapshot.has_da_stake(key)
    }

    /// The leader for `view`, returning a HotShot-internal error type.
    ///
    /// # Errors
    ///
    /// Returns an error if the leader cannot be calculated.
    pub fn leader(&self, view: ViewNumber) -> Result<TYPES::SignatureKey> {
        self.snapshot.leader(view)
    }

    pub fn total_nodes(&self) -> usize {
        self.snapshot.total_nodes()
    }

    pub fn da_total_nodes(&self) -> usize {
        self.snapshot.da_total_nodes()
    }

    pub fn success_threshold(&self) -> U256 {
        self.snapshot.success_threshold()
    }

    pub fn da_success_threshold(&self) -> U256 {
        self.snapshot.da_success_threshold()
    }

    pub fn failure_threshold(&self) -> U256 {
        self.snapshot.failure_threshold()
    }

    pub fn upgrade_threshold(&self) -> U256 {
        self.snapshot.upgrade_threshold()
    }

    pub fn stake_table_hash(&self) -> Option<Commitment<SnapshotStakeTableHash<TYPES>>> {
        self.snapshot.stake_table_hash()
    }

    /// The signature scheme of the keys in this epoch's quorum stake table.
    /// Every consensus message of the epoch is signed with it.
    ///
    /// The DA committee is not read. It can come from another source than the
    /// stake table (in the node, from its config or from genesis), and its keys
    /// may be of another scheme: nothing verifies a DA vote, so a BLS DA
    /// committee can stay beside an SLH-DSA stake table.
    pub fn signature_scheme(&self) -> SchemeId {
        stake_table_scheme(self.stake_table())
    }
}

/// The signature scheme of the keys in `stake_table`: that of its first key, as
/// a stake table holds keys of one scheme. A stake table without keys reports
/// BLS rather than fail a signer.
pub fn stake_table_scheme<'a, TYPES: NodeType>(
    stake_table: impl Iterator<Item = &'a PeerConfig<TYPES>>,
) -> SchemeId {
    let mut schemes = stake_table.map(|peer| peer.stake_table_entry.public_key().scheme());
    let Some(first) = schemes.next() else {
        return SchemeId::Bls;
    };
    debug_assert!(
        schemes.all(|scheme| scheme == first),
        "a stake table mixes signature schemes"
    );
    first
}
