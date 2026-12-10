//! Reproduces the mainnet epoch-catchup wedge of 2026-08-14 against the real
//! production membership (`EpochCommittees`) and the real
//! `EpochMembershipCoordinator`. No production code is modified and no
//! membership is faked — the only test-local piece is a `MembershipPersistence`
//! stand-in for Postgres, and the condition it simulates is a **stalled
//! persistence query**, which is an ordinary production event (connection
//! black-holed, table lock held by a long transaction, pool exhausted).
//!
//! Why that condition wedges the node:
//!
//! * `EpochCommittees::load_stake_table` takes a process-wide
//!   `load_from_storage_lock`, then `fetcher.persistence`, then awaits
//!   `persistence.load_stake(epoch)` — see
//!   `crates/espresso/types/src/v0/impls/committee.rs`.
//! * `EpochMembershipCoordinator::catchup` calls `load_stake_table` from its
//!   walk (`crates/hotshot/types/src/epoch_membership.rs`),
//!   *before* it logs `Fetching stake tables for epochs: …`.
//! * A parked task there never removes its claim and never runs
//!   release its claim. Since a claim makes `stake_table_for_epoch` and
//!   `membership_for_epoch` report a catchup in progress, every later request
//!   for that epoch is
//!   answered `Catchup already in progress` for the life of the process. There
//!   is no timeout, no eviction and no retry.
//!
//! That is exactly what mainnet validator 79anvi logged for three days: only
//! `Stake table for epoch EpochNumber(N) unavailable. Catchup already in
//! progress`, with no `Fetching stake tables`, no success removal and no
//! `catchup for epoch … failed … Canceling catchup`. Every view it was elected
//! to lead timed out until it was restarted.
//!
//! The fix has two independent halves, and each test names the one it pins.
//! The two stalled-query tests exercise `load_stake_table`'s bounded storage
//! phases (the `committee.rs` half): the read times out, the attempt fails
//! over to peers, and its ordinary failure cleanup evicts the entry. The
//! step-timeout test exercises catchup abandonment (the `epoch_membership.rs`
//! half) against the real `EpochCommittees` — the pairing the mainnet wedge
//! actually involved — by making the storage bound too large to help.

use std::{
    collections::{BTreeSet, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy::primitives::{Address, U256};
use async_lock::Mutex as AsyncMutex;
use async_trait::async_trait;
use espresso_types::{
    AuthenticatedValidatorMap, ChainConfig, EpochCommittees, Header, L1Client, SeqTypes,
    StakeTableHash,
    mock::MockStateCatchup,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_3::{EventKey, Fetcher, IndexedStake, RegisteredValidator, RewardAmount, StakeTableEvent},
};
use hotshot_example_types::storage_types::TestStorage;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    data::EpochNumber,
    drb::DrbResult,
    epoch_membership::{CatchupSeedFn, EpochMembershipCoordinator},
    signature_key::BLSPubKey,
    traits::{election::Membership, signature_key::SchemeId},
};
use indexmap::IndexMap;
use parking_lot::Mutex;

/// Blocks per epoch, matching the other `EpochCommittees` tests.
const EPOCH_HEIGHT: u64 = 100;

/// `EpochCommittees::new` seeds stake tables for this epoch and the next, so epochs
/// 1 and 2 resolve locally and everything from 3 up needs catchup.
const FIRST_EPOCH: u64 = 1;

/// Epoch the test asks for. Catchup walks toward it from the seeded pair, so
/// the first thing it does is `load_stake_table` for [`WALK_EPOCH`] — the
/// await that parks.
const TARGET_EPOCH: u64 = 5;

/// The first epoch a walk toward any target has to fetch: the one after the
/// pair `EpochCommittees::new` seeds.
const WALK_EPOCH: u64 = FIRST_EPOCH + 2;

/// A second, unrelated epoch, used to show the blast radius.
const OTHER_EPOCH: u64 = 8;

/// How long a caller waits for the coordinator to notice that an in-flight
/// catchup is making no progress. Far longer than any real catchup here.
const RECOVERY_BUDGET: Duration = Duration::from_secs(3);

/// Stands in for the node's Postgres. `load_stake` never returns for epochs not in
/// `served_epochs`, modelling a stalled query; every other method answers immediately.
#[derive(Debug, Default)]
struct StalledStakeStore {
    /// Epochs `load_stake` has been entered for, in call order.
    load_stake_epochs: Mutex<Vec<u64>>,
    load_stake_calls: AtomicUsize,
    /// Epochs `load_stake` answers with an empty table instead of stalling.
    served_epochs: Mutex<HashSet<u64>>,
}

impl StalledStakeStore {
    /// Makes `load_stake` answer for `epoch`.
    fn serve(&self, epoch: u64) {
        self.served_epochs.lock().insert(epoch);
    }

    fn calls(&self) -> usize {
        self.load_stake_calls.load(Ordering::SeqCst)
    }

    /// The first epoch `load_stake` was entered for.
    fn first_loaded_epoch(&self) -> Option<u64> {
        self.load_stake_epochs.lock().first().copied()
    }

    fn epochs_seen(&self) -> HashSet<u64> {
        self.load_stake_epochs.lock().iter().copied().collect()
    }

    /// How many times `load_stake` was entered for `epoch`. A single catchup
    /// attempt loads each epoch at most once, so a second load of the same
    /// epoch proves a fresh attempt ran.
    fn loads_of(&self, epoch: u64) -> usize {
        self.load_stake_epochs
            .lock()
            .iter()
            .filter(|e| **e == epoch)
            .count()
    }
}

#[async_trait]
impl MembershipPersistence for StalledStakeStore {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        self.load_stake_calls.fetch_add(1, Ordering::SeqCst);
        self.load_stake_epochs.lock().push(*epoch);
        if self.served_epochs.lock().contains(&*epoch) {
            return Ok(Some((Default::default(), None, None, SchemeId::Bls)));
        }
        tracing::info!(%epoch, "load_stake entered; stalling (models a hung DB query)");
        std::future::pending::<anyhow::Result<Option<StakeTuple>>>().await
    }

    async fn load_latest_stake(&self, _limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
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
        _events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn load_events(
        &self,
        _from_l1_block: u64,
        _l1_finalized: u64,
    ) -> anyhow::Result<(
        Option<EventsPersistenceRead>,
        Vec<(EventKey, StakeTableEvent)>,
    )> {
        Ok((None, vec![]))
    }

    async fn delete_stake_tables(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn store_all_validators(
        &self,
        _epoch: EpochNumber,
        _all_validators: IndexMap<Address, RegisteredValidator<BLSPubKey>>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn load_all_validators(
        &self,
        _epoch: EpochNumber,
        _offset: u64,
        _limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        Ok(vec![])
    }
}

/// Real `EpochCommittees` + real coordinator, wired to the stalled
/// persistence. A test-sized storage-read budget (production-sized ones
/// would dominate the test; the stalled query still stalls far longer than a
/// real read takes) and the production catchup timeout, which never fires inside a
/// test budget — recovery in the tests using this setup comes from the
/// bounded storage phases alone.
fn setup() -> (Arc<StalledStakeStore>, EpochMembershipCoordinator<SeqTypes>) {
    setup_with(Duration::from_millis(300), Duration::from_secs(300))
}

/// [`setup`] with explicit budgets for `load_stake_table`'s storage phases
/// and for the catchup step timeout, so a test can disable one recovery
/// mechanism to prove the other.
fn setup_with(
    storage_read_timeout: Duration,
    catchup_timeout: Duration,
) -> (Arc<StalledStakeStore>, EpochMembershipCoordinator<SeqTypes>) {
    let store = Arc::new(StalledStakeStore::default());
    let fetcher = Fetcher::new(
        Arc::new(MockStateCatchup::default()),
        Arc::new(AsyncMutex::new(StoreHandle(Arc::clone(&store)))),
        L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client"),
        ChainConfig::default(),
    );

    let peers: Vec<PeerConfig<SeqTypes>> = (0..4)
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
    // Seeds snapshots for FIRST_EPOCH and FIRST_EPOCH + 1.
    let committees = EpochCommittees::new(
        peers.clone(),
        peers,
        None,
        fetcher,
        EPOCH_HEIGHT,
        EpochNumber::new(FIRST_EPOCH),
    )
    .expect("genesis without duplicate keys")
    .with_storage_read_timeout(storage_read_timeout);

    let coordinator = EpochMembershipCoordinator::new(
        committees,
        std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<SeqTypes>::default(),
    )
    .with_catchup_timeout(catchup_timeout);
    (store, coordinator)
}

/// `Fetcher::new` wants an owned `dyn MembershipPersistence`; this forwards to
/// the shared store so the test can read its counters.
#[derive(Debug)]
struct StoreHandle(Arc<StalledStakeStore>);

#[async_trait]
impl MembershipPersistence for StoreHandle {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        self.0.load_stake(epoch).await
    }
    async fn load_latest_stake(&self, limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        self.0.load_latest_stake(limit).await
    }
    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        self.0.stored_stake_epochs().await
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        self.0.load_drb_result(epoch).await
    }
    async fn load_epoch_root(&self, epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
        self.0.load_epoch_root(epoch).await
    }
    async fn store_epoch_root(
        &self,
        epoch: EpochNumber,
        block_header: Header,
    ) -> anyhow::Result<()> {
        self.0.store_epoch_root(epoch, block_header).await
    }
    async fn store_stake(
        &self,
        epoch: EpochNumber,
        stake: AuthenticatedValidatorMap,
        block_reward: Option<RewardAmount>,
        stake_table_hash: Option<StakeTableHash>,
        scheme: SchemeId,
    ) -> anyhow::Result<()> {
        self.0
            .store_stake(epoch, stake, block_reward, stake_table_hash, scheme)
            .await
    }
    async fn store_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        self.0.store_events(l1_finalized, events).await
    }
    async fn load_events(
        &self,
        from_l1_block: u64,
        l1_finalized: u64,
    ) -> anyhow::Result<(
        Option<EventsPersistenceRead>,
        Vec<(EventKey, StakeTableEvent)>,
    )> {
        self.0.load_events(from_l1_block, l1_finalized).await
    }
    async fn delete_stake_tables(&self) -> anyhow::Result<()> {
        self.0.delete_stake_tables().await
    }
    async fn store_all_validators(
        &self,
        epoch: EpochNumber,
        all_validators: IndexMap<Address, RegisteredValidator<BLSPubKey>>,
    ) -> anyhow::Result<()> {
        self.0.store_all_validators(epoch, all_validators).await
    }
    async fn load_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        self.0.load_all_validators(epoch, offset, limit).await
    }
}

/// Poll `cond` until it holds or `budget` elapses.
async fn wait_until(budget: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// One stalled persistence query pins the epoch's claim forever:
/// the coordinator neither serves the epoch nor abandons the dead attempt, so
/// no retry can ever happen.
///
/// Pins the bounded storage phases: the read times out, the attempt fails
/// over to peers, and its failure cleanup evicts the entry — a step timeout,
/// at its production default, never fires inside this test.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn catchup_retries_after_persistence_query_stalls() {
    let (store, coordinator) = setup();
    let target = EpochNumber::new(TARGET_EPOCH);

    let Err(err) = coordinator.stake_table_for_epoch(target) else {
        panic!("epoch {target} has no local snapshot, so this must not succeed")
    };
    assert!(
        format!("{err:?}").contains("Starting catchup"),
        "first request should have started catchup, got: {err:?}"
    );

    // The spawned catchup task is now parked inside load_stake.
    assert!(
        wait_until(RECOVERY_BUDGET, || store.calls() >= 1).await,
        "catchup never reached the persistence layer"
    );
    let Err(err) = coordinator.stake_table_for_epoch(target) else {
        panic!("epoch {target} must still be unavailable")
    };
    assert!(
        format!("{err:?}").contains("Catchup already in progress"),
        "expected an in-progress error, got: {err:?}"
    );

    // The stalled query will not come back. The attempt must not park on it
    // forever; it has to give up so a fresh attempt can run — a fresh attempt
    // is proven by a *second* load of the same epoch, since one attempt loads
    // each epoch at most once. Otherwise the node is wedged until it is
    // restarted and every view it leads times out.
    let stalled_epoch = WALK_EPOCH;
    let retried = wait_until(RECOVERY_BUDGET, || {
        let _ = coordinator.stake_table_for_epoch(target);
        store.loads_of(stalled_epoch) >= 2
    })
    .await;

    assert!(
        retried,
        "catchup for {target} was never retried in {RECOVERY_BUDGET:?}: the claim is never \
         evicted when load_stake_table parks, so stake_table_for_epoch answers \"Catchup already \
         in progress\" forever (loads of epoch {stalled_epoch} = {})",
        store.loads_of(stalled_epoch)
    );
}

/// Blast radius: `load_stake_table` serializes on a process-wide lock, so a
/// single stalled query would make every *other* epoch permanently
/// unserviceable — no load could even reach storage.
///
/// Driven against the membership rather than through a second catchup, which
/// would share the stalled walk step rather than issue a load of its own.
///
/// Pins the bounded storage phases: the stalled caller's read times out and
/// releases both locks, letting the unrelated epoch's load through.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn unrelated_epoch_still_reaches_storage_while_one_query_stalls() {
    let (store, coordinator) = setup();
    let target = EpochNumber::new(TARGET_EPOCH);
    let other = EpochNumber::new(OTHER_EPOCH);

    assert!(coordinator.stake_table_for_epoch(target).is_err());
    assert!(
        wait_until(RECOVERY_BUDGET, || store.calls() >= 1).await,
        "catchup never reached the persistence layer"
    );
    assert!(
        store.epochs_seen().contains(&WALK_EPOCH),
        "expected the stall on epoch {WALK_EPOCH}, saw {:?}",
        store.epochs_seen()
    );

    // A load for an unrelated epoch, which shares nothing with the stalled one
    // except the storage lock. It must wait only for that query's own bound,
    // not for the query.
    let loaded = tokio::time::timeout(
        RECOVERY_BUDGET,
        coordinator.membership().load_stake_table(other),
    )
    .await;

    assert!(
        loaded.is_ok(),
        "the load for the unrelated epoch {other} never returned in {RECOVERY_BUDGET:?}: one \
         stalled query holds load_from_storage_lock and fetcher.persistence, so every epoch's \
         load is blocked, not just {target}'s (epochs seen = {:?})",
        store.epochs_seen()
    );
    assert!(
        store.epochs_seen().contains(&OTHER_EPOCH),
        "the load for epoch {other} never reached storage (epochs seen = {:?})",
        store.epochs_seen()
    );
}

/// The catchup step timeout paired with the real `EpochCommittees` — the combination the
/// mainnet wedge actually involved. The storage-read budget is set far past
/// the test's horizon, so it can rescue nothing: the attempt parks inside
/// `load_stake` holding both storage locks, it never runs its own cleanup,
/// and only a step timing out can evict its claim. A retry
/// must become startable anyway.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn step_timeout_recovers_catchup_when_storage_bound_cannot() {
    let (store, coordinator) = setup_with(Duration::from_secs(3600), Duration::from_millis(500));
    let target = EpochNumber::new(TARGET_EPOCH);

    let Err(err) = coordinator.stake_table_for_epoch(target) else {
        panic!("epoch {target} has no local snapshot, so this must not succeed")
    };
    assert!(
        format!("{err:?}").contains("Starting catchup"),
        "first request should have started catchup, got: {err:?}"
    );
    // The spawned catchup task is now parked inside load_stake, holding both
    // storage locks; nothing about its read phase will time out here.
    assert!(
        wait_until(RECOVERY_BUDGET, || store.calls() >= 1).await,
        "catchup never reached the persistence layer"
    );

    // A fresh "Starting catchup" answer proves the parked attempt's entry
    // was evicted, and abandonment is the only mechanism left that can do
    // it. The retry then parks behind the same held storage locks, which is
    // fine — the wedge under test is the permanent map entry, not the locks.
    let recovered = wait_until(RECOVERY_BUDGET, || {
        matches!(
            coordinator.stake_table_for_epoch(target),
            Err(e) if format!("{e:?}").contains("Starting catchup")
        )
    })
    .await;
    assert!(
        recovered,
        "a step timeout never abandoned the parked attempt: with the storage reads effectively \
         unbounded no retry can ever be started, and the node stays wedged until restart"
    );
}

/// Seed calls `(target, start)` in order.
type SeedCalls = Arc<Mutex<Vec<(u64, u64)>>>;

/// A seed hook that records its arguments and the peak number of concurrent calls, then answers
/// `answer`.
fn recording_seed(
    answer: impl Fn(EpochNumber) -> anyhow::Result<EpochNumber> + Send + Sync + 'static,
) -> (CatchupSeedFn<SeqTypes>, SeedCalls, Arc<AtomicUsize>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(0));
    let answer = Arc::new(answer);
    let seed: CatchupSeedFn<SeqTypes> = {
        let (calls, peak) = (Arc::clone(&calls), Arc::clone(&peak));
        Arc::new(move |target, start, _coordinator| {
            let (calls, peak, running, answer) = (
                Arc::clone(&calls),
                Arc::clone(&peak),
                Arc::clone(&running),
                Arc::clone(&answer),
            );
            Box::pin(async move {
                calls.lock().push((*target, *start));
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                answer(start)
            })
        })
    };
    (seed, calls, peak)
}

#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn catchup_skips_seed_when_adjacent_ok() {
    let (store, coordinator) = setup();
    let (seed, calls, _) = recording_seed(Ok);
    coordinator.set_catchup_seed(seed);

    // Epoch 3 is one beyond the held pair; the walk starts, the seed does not.
    assert!(
        coordinator
            .stake_table_for_epoch(EpochNumber::new(WALK_EPOCH))
            .is_err()
    );

    assert!(wait_until(RECOVERY_BUDGET, || store.calls() >= 1).await);
    assert!(calls.lock().is_empty());
}

/// A seed error is followed by the walk from the held pair.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn seed_error_is_followed_by_walk_ok() {
    let (store, coordinator) = setup();
    let (seed, calls, _) = recording_seed(|_| Err(anyhow::anyhow!("no peer answered")));
    coordinator.set_catchup_seed(seed);

    assert!(
        coordinator
            .stake_table_for_epoch(EpochNumber::new(TARGET_EPOCH))
            .is_err()
    );

    assert!(wait_until(RECOVERY_BUDGET, || store.calls() >= 1).await);
    assert_eq!(*calls.lock(), vec![(TARGET_EPOCH, FIRST_EPOCH + 1)]);
    assert_eq!(
        store.first_loaded_epoch(),
        Some(WALK_EPOCH),
        "the walk began at the held pair"
    );
}

/// Catchups for different targets seed one after the other.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn seeds_do_not_overlap_ok() {
    let (_store, coordinator) = setup();
    let (seed, calls, peak) = recording_seed(|_| Err(anyhow::anyhow!("not yet")));
    coordinator.set_catchup_seed(seed);

    for target in [TARGET_EPOCH, TARGET_EPOCH + 1, TARGET_EPOCH + 2] {
        let _ = coordinator.stake_table_for_epoch(EpochNumber::new(target));
    }

    assert!(wait_until(RECOVERY_BUDGET, || calls.lock().len() >= 3).await);
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

/// A target more than one epoch beyond the held pair (epochs 1 and 2) calls the seed, and the
/// start it returns moves the walk: it starts above that start, not above the held pair.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn seeded_start_resumes_the_walk_ok() {
    let (store, coordinator) = setup();
    let seeded = EpochNumber::new(TARGET_EPOCH - 1);
    let (seed, calls, _) = recording_seed(move |_| Ok(seeded));
    coordinator.set_catchup_seed(seed);

    assert!(
        coordinator
            .stake_table_for_epoch(EpochNumber::new(TARGET_EPOCH))
            .is_err()
    );

    assert!(wait_until(RECOVERY_BUDGET, || store.loads_of(TARGET_EPOCH) >= 1).await);
    assert_eq!(*calls.lock(), vec![(TARGET_EPOCH, FIRST_EPOCH + 1)]);
    assert_eq!(
        store.first_loaded_epoch(),
        Some(TARGET_EPOCH),
        "the walk began at the held pair"
    );
}

/// A catchup queued on `seed_lock` while a seed installs its pair does not call the seed again.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn queued_catchup_skips_seed_once_pair_is_held_ok() {
    let (store, coordinator) = setup();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let loaded = Arc::new(Mutex::new(Vec::new()));
    let seed: CatchupSeedFn<SeqTypes> = {
        let (store, calls, loaded) = (Arc::clone(&store), Arc::clone(&calls), Arc::clone(&loaded));
        Arc::new(move |target, start, coordinator| {
            let (store, calls, loaded) =
                (Arc::clone(&store), Arc::clone(&calls), Arc::clone(&loaded));
            Box::pin(async move {
                calls.lock().push((*target, *start));
                tokio::time::sleep(Duration::from_millis(300)).await;
                for epoch in [TARGET_EPOCH - 2, TARGET_EPOCH - 1] {
                    store.serve(epoch);
                    let found = coordinator
                        .membership()
                        .load_stake_table(EpochNumber::new(epoch))
                        .await;
                    loaded.lock().push((epoch, found.is_some()));
                }
                Ok(EpochNumber::new(TARGET_EPOCH - 1))
            })
        })
    };
    coordinator.set_catchup_seed(seed);

    let _ = coordinator.stake_table_for_epoch(EpochNumber::new(TARGET_EPOCH));
    assert!(wait_until(RECOVERY_BUDGET, || !calls.lock().is_empty()).await);
    // Pair (TARGET_EPOCH - 3, TARGET_EPOCH - 2) is held once the first seed has installed.
    let _ = coordinator.stake_table_for_epoch(EpochNumber::new(TARGET_EPOCH - 1));
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(*calls.lock(), vec![(TARGET_EPOCH, FIRST_EPOCH + 1)]);
    assert_eq!(
        *loaded.lock(),
        vec![(TARGET_EPOCH - 2, true), (TARGET_EPOCH - 1, true)],
        "the seed did not install its pair"
    );
}

/// A catchup whose pair is adjacent starts its walk while another catchup's seed holds `seed_lock`.
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn adjacent_catchup_does_not_wait_for_a_running_seed_ok() {
    let (store, coordinator) = setup();
    let calls = Arc::new(AtomicUsize::new(0));
    let seed: CatchupSeedFn<SeqTypes> = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        })
    };
    coordinator.set_catchup_seed(seed);

    let _ = coordinator.stake_table_for_epoch(EpochNumber::new(TARGET_EPOCH));
    assert!(wait_until(RECOVERY_BUDGET, || calls.load(Ordering::SeqCst) == 1).await);
    let _ = coordinator.stake_table_for_epoch(EpochNumber::new(WALK_EPOCH));

    assert!(
        wait_until(RECOVERY_BUDGET, || store.loads_of(WALK_EPOCH) >= 1).await,
        "the adjacent catchup waited for the running seed"
    );
}
