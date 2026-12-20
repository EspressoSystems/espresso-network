//! The first SLH-DSA epoch that `EpochCommittees` knows: the lowest epoch whose stake table it
//! has held with SLH-DSA keys, in memory now or earlier, or found in storage at a restart.
//!
//! The switch from BLS to SLH-DSA keys has no way back, so the stored stake tables of a chain are
//! BLS below some epoch and SLH-DSA from it on. A restart (`reload_stake`) puts only the latest
//! tables in memory, so the switch epoch can lie below them.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    ops::RangeInclusive,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy::primitives::{Address, U256};
use anyhow::anyhow;
use async_lock::Mutex as AsyncMutex;
use async_trait::async_trait;
use espresso_types::{
    AuthenticatedValidatorMap, ChainConfig, EpochCommittees, Header, L1Client, PubKey, SeqTypes,
    StakeTableHash,
    mock::MockStateCatchup,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_3::{
        AuthenticatedValidator, EventKey, Fetcher, IndexedStake, RegisteredValidator, RewardAmount,
        StakeTableEvent,
    },
};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_example_types::storage_types::TestStorage;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    addr::NetAddr,
    consensus_signature::ConsensusPrivKey,
    data::EpochNumber,
    drb::DrbResult,
    ed448::{Ed448PrivKey, Ed448PubKey},
    epoch_membership::EpochMembershipCoordinator,
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    signer::Signer,
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaPubKey},
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    },
    x25519,
};
use indexmap::IndexMap;

/// Blocks per epoch, as in the other `EpochCommittees` tests.
const EPOCH_HEIGHT: u64 = 100;

/// The first epoch of the chains under test. `EpochCommittees::new` seeds it and the epoch after
/// it with the configured stake table.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(1);

/// The first epoch that takes its stake table from storage.
const FIRST_STORED: u64 = 3;

/// How many of the latest stored stake tables a restart puts in memory.
const LIMIT: u64 = 20;

/// The newest stored epoch of most tests: with [`LIMIT`], a restart puts epochs
/// [`LOWEST_IN_MEMORY`] to it in memory.
const NEWEST_STORED: u64 = 40;

/// The lowest stored epoch that a restart puts in memory when [`NEWEST_STORED`] is the newest.
const LOWEST_IN_MEMORY: u64 = NEWEST_STORED - LIMIT + 1;

/// With a configured BLS stake table, `new` knows no SLH-DSA epoch.
#[test]
fn new_with_a_bls_genesis_table_knows_no_slh_dsa_epoch() {
    for first_epoch in [FIRST_EPOCH, EpochNumber::new(5)] {
        let members = bls_peers(42, 4);
        let committees = EpochCommittees::new(
            members.clone(),
            members,
            None,
            Fetcher::mock(),
            EPOCH_HEIGHT,
            first_epoch,
        )
        .expect("configured tables of one scheme");

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            None,
            "first epoch {first_epoch}"
        );
    }
}

/// With a configured SLH-DSA stake table, `new` answers the first epoch, which runs on it.
#[test]
fn new_with_an_slh_dsa_genesis_table_answers_the_first_epoch() {
    for first_epoch in [FIRST_EPOCH, EpochNumber::new(5)] {
        let members = slh_dsa_peers(50, 4);
        let committees = EpochCommittees::new(
            members.clone(),
            members,
            None,
            Fetcher::mock(),
            EPOCH_HEIGHT,
            first_epoch,
        )
        .expect("configured tables of one scheme");

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(first_epoch),
            "first epoch {first_epoch}"
        );
    }
}

/// A restart with no stored stake tables knows no SLH-DSA epoch.
#[tokio::test]
async fn reload_without_stored_tables_knows_no_slh_dsa_epoch() {
    let storage = Storage::default();

    let committees = reloaded(&storage).await;

    assert_eq!(committees.first_slh_dsa_epoch(), None);
}

/// A restart over stored BLS stake tables only, more than it puts in memory, knows no SLH-DSA
/// epoch.
#[tokio::test]
async fn reload_of_bls_tables_only_knows_no_slh_dsa_epoch() {
    let storage = Storage::default();
    storage.store(FIRST_STORED..=NEWEST_STORED, SchemeId::Bls);

    let committees = reloaded(&storage).await;

    assert_eq!(committees.first_slh_dsa_epoch(), None);
}

/// A restart over stored SLH-DSA stake tables only answers the first stored epoch, also when it
/// lies below the tables the restart puts in memory.
#[tokio::test]
async fn reload_of_slh_dsa_tables_only_answers_the_first_stored_epoch() {
    for stored in [
        FIRST_STORED..=12,
        FIRST_STORED..=NEWEST_STORED,
        7..=NEWEST_STORED,
    ] {
        let storage = Storage::default();
        storage.store(stored.clone(), SchemeId::Hybrid);

        let committees = reloaded(&storage).await;

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(EpochNumber::new(*stored.start())),
            "stored SLH-DSA epochs {stored:?}"
        );
    }
}

/// A restart answers the switch epoch when the restart puts it in memory.
#[tokio::test]
async fn reload_answers_a_switch_epoch_among_the_tables_in_memory() {
    for switch_epoch in [LOWEST_IN_MEMORY, 26, NEWEST_STORED] {
        let storage = switched_storage(switch_epoch);

        let committees = reloaded(&storage).await;

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(EpochNumber::new(switch_epoch)),
            "switch at epoch {switch_epoch}"
        );
    }
}

/// A restart answers the switch epoch also when it lies below the tables the restart puts in
/// memory: it finds it in storage.
#[tokio::test]
async fn reload_answers_a_switch_epoch_below_the_tables_in_memory() {
    for switch_epoch in [FIRST_STORED + 1, 10, LOWEST_IN_MEMORY - 1] {
        let storage = switched_storage(switch_epoch);

        let committees = reloaded(&storage).await;

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(EpochNumber::new(switch_epoch)),
            "switch at epoch {switch_epoch}"
        );
    }
}

/// When every stake table read below the tables in memory fails, a restart still answers an
/// SLH-DSA epoch, at or above the switch epoch and no higher than the lowest one in memory.
#[tokio::test]
async fn reload_with_failing_reads_below_memory_answers_an_slh_dsa_epoch() {
    let switch_epoch = 10;
    let storage = switched_storage(switch_epoch);
    storage.fail_stake_reads(0..LOWEST_IN_MEMORY);

    let committees = reloaded(&storage).await;

    assert_slh_dsa_epoch_up_to(
        committees.first_slh_dsa_epoch(),
        switch_epoch,
        LOWEST_IN_MEMORY,
    );
}

/// When the read of the switch epoch's table, or of the BLS table just below it, fails, a restart
/// still answers an SLH-DSA epoch, at or above the switch epoch and no higher than the lowest one
/// in memory.
#[tokio::test]
async fn reload_with_a_failing_read_next_to_the_switch_answers_an_slh_dsa_epoch() {
    let switch_epoch = 10;
    for failing in [switch_epoch - 1, switch_epoch] {
        let storage = switched_storage(switch_epoch);
        storage.fail_stake_reads([failing]);

        let committees = reloaded(&storage).await;

        assert_slh_dsa_epoch_up_to(
            committees.first_slh_dsa_epoch(),
            switch_epoch,
            LOWEST_IN_MEMORY,
        );
    }
}

/// When the list of stored epochs cannot be read, a restart still answers an SLH-DSA epoch, at or
/// above the switch epoch and no higher than the lowest one in memory.
#[tokio::test]
async fn reload_with_a_failing_list_of_stored_epochs_answers_an_slh_dsa_epoch() {
    let switch_epoch = 10;
    let storage = switched_storage(switch_epoch);
    storage.fail_epoch_list();

    let committees = reloaded(&storage).await;

    assert_slh_dsa_epoch_up_to(
        committees.first_slh_dsa_epoch(),
        switch_epoch,
        LOWEST_IN_MEMORY,
    );
}

/// When a stake table read below the tables in memory never returns, a restart still finishes
/// within the storage read timeout and answers an SLH-DSA epoch, at or above the switch epoch and
/// no higher than the lowest one in memory.
#[tokio::test]
async fn reload_with_a_stalled_read_below_memory_finishes_and_answers_an_slh_dsa_epoch() {
    let switch_epoch = 10;
    let storage = switched_storage(switch_epoch);
    storage.stall_stake_reads(0..LOWEST_IN_MEMORY);
    let mut committees =
        committees_over(&storage).with_storage_read_timeout(Duration::from_millis(200));

    tokio::time::timeout(Duration::from_secs(10), committees.reload_stake(LIMIT))
        .await
        .expect("the restart finishes although a stored stake table read stalls");

    assert_slh_dsa_epoch_up_to(
        committees.first_slh_dsa_epoch(),
        switch_epoch,
        LOWEST_IN_MEMORY,
    );
}

/// Loading a stored SLH-DSA table of an epoch below the answer lowers the answer to that epoch.
#[tokio::test]
async fn loading_a_stored_slh_dsa_table_below_the_answer_lowers_it() {
    let storage = Storage::default();
    storage.store(LOWEST_IN_MEMORY..=NEWEST_STORED, SchemeId::Hybrid);
    let committees = reloaded(&storage).await;
    assert_eq!(
        committees.first_slh_dsa_epoch(),
        Some(EpochNumber::new(LOWEST_IN_MEMORY)),
        "setup: after the restart"
    );
    // A catchup stores an older table after the restart.
    storage.store(15..=15, SchemeId::Hybrid);

    load(&committees, 15).await;

    assert_eq!(committees.first_slh_dsa_epoch(), Some(EpochNumber::new(15)));
}

/// Loading a stored SLH-DSA table above the answer, or a stored BLS table below it, leaves the
/// answer as it is.
#[tokio::test]
async fn loading_a_stored_table_that_is_not_a_lower_slh_dsa_table_leaves_the_answer() {
    let storage = Storage::default();
    storage.store(LOWEST_IN_MEMORY..=NEWEST_STORED, SchemeId::Hybrid);
    let committees = reloaded(&storage).await;
    storage.store(15..=15, SchemeId::Hybrid);
    storage.store(18..=18, SchemeId::Hybrid);
    storage.store(5..=5, SchemeId::Bls);
    load(&committees, 15).await;
    assert_eq!(
        committees.first_slh_dsa_epoch(),
        Some(EpochNumber::new(15)),
        "setup: after epoch 15 is loaded"
    );

    for (epoch, scheme) in [(18, "SLH-DSA"), (5, "BLS")] {
        load(&committees, epoch).await;

        assert_eq!(
            committees.first_slh_dsa_epoch(),
            Some(EpochNumber::new(15)),
            "after {scheme} epoch {epoch} is loaded"
        );
    }
}

/// Without a restart, loading a stored SLH-DSA table makes its epoch the answer.
#[tokio::test]
async fn loading_a_stored_slh_dsa_table_without_a_restart_answers_its_epoch() {
    let storage = Storage::default();
    storage.store(15..=15, SchemeId::Hybrid);
    let committees = committees_over(&storage);
    assert_eq!(committees.first_slh_dsa_epoch(), None, "before the load");

    load(&committees, 15).await;

    assert_eq!(committees.first_slh_dsa_epoch(), Some(EpochNumber::new(15)));
}

/// After a restart whose switch epoch lies below the tables in memory, a signer's key for an
/// epoch not in memory is the pair of its SLH-DSA and Ed448 keys from the switch epoch on, and
/// its BLS key below it.
#[tokio::test]
async fn signer_id_for_an_epoch_not_in_memory_follows_the_switch_epoch_found_at_restart() {
    let storage = switched_storage(10);
    let coordinator = coordinator_for(reloaded(&storage).await);
    let (private_key, bls_key, slh_dsa_key) = signer_keys();
    let signer = Signer::new(private_key, coordinator.clone());

    for (epoch, expected) in [
        (5, bls_key),
        (9, bls_key),
        (10, slh_dsa_key),
        (15, slh_dsa_key),
        (NEWEST_STORED + 5, slh_dsa_key),
    ] {
        let epoch = EpochNumber::new(epoch);
        assert!(
            coordinator.membership().snapshot(epoch).is_none(),
            "setup: epoch {epoch} is not in memory"
        );
        assert_eq!(*signer.id(Some(epoch)), expected, "epoch {epoch}");
    }
}

/// Asserts that `answer` is an SLH-DSA epoch of a chain that switched at `switch_epoch`, no
/// higher than `highest`.
fn assert_slh_dsa_epoch_up_to(answer: Option<EpochNumber>, switch_epoch: u64, highest: u64) {
    let Some(epoch) = answer else {
        panic!("no SLH-DSA epoch, expected one from {switch_epoch} to {highest}");
    };
    assert!(
        (switch_epoch..=highest).contains(&*epoch),
        "epoch {epoch}, expected one from {switch_epoch} to {highest}"
    );
}

/// Storage with BLS stake tables from [`FIRST_STORED`] to below `switch_epoch`, and SLH-DSA
/// stake tables from `switch_epoch` to [`NEWEST_STORED`].
fn switched_storage(switch_epoch: u64) -> Storage {
    let storage = Storage::default();
    storage.store(FIRST_STORED..=switch_epoch - 1, SchemeId::Bls);
    storage.store(switch_epoch..=NEWEST_STORED, SchemeId::Hybrid);
    storage
}

/// The membership over `storage` after a restart that puts the [`LIMIT`] latest stored stake
/// tables in memory.
async fn reloaded(storage: &Storage) -> EpochCommittees {
    let mut committees = committees_over(storage);
    committees.reload_stake(LIMIT).await;
    committees
}

/// Loads the stored stake table of `epoch`, which is not in memory.
async fn load(committees: &EpochCommittees, epoch: u64) {
    let epoch = EpochNumber::new(epoch);
    assert!(
        committees.snapshot(epoch).is_none(),
        "setup: epoch {epoch} is not in memory before the load"
    );
    assert!(
        committees.load_stake_table(epoch).await.is_some(),
        "setup: epoch {epoch} loads from storage"
    );
}

/// The membership of a chain whose epochs start at [`FIRST_EPOCH`], with four BLS genesis
/// members, over `storage`.
fn committees_over(storage: &Storage) -> EpochCommittees {
    let fetcher = Fetcher::new(
        Arc::new(MockStateCatchup::default()),
        Arc::new(AsyncMutex::new(storage.clone())),
        L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client"),
        ChainConfig::default(),
    );
    let members = bls_peers(42, 4);
    EpochCommittees::new(
        members.clone(),
        members,
        None,
        fetcher,
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    )
    .expect("genesis without duplicate keys")
}

fn coordinator_for(committees: EpochCommittees) -> EpochMembershipCoordinator<SeqTypes> {
    EpochMembershipCoordinator::new(
        committees,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<SeqTypes>::default(),
    )
}

/// A private key with a BLS secret, an SLH-DSA secret and an Ed448 secret, its BLS key and the
/// pair of its SLH-DSA and Ed448 keys.
fn signer_keys() -> (ConsensusPrivKey, PubKey, PubKey) {
    let (bls_key, bls_private_key) = BLSPubKey::generated_from_seed_indexed([60; 32], 0);
    let slh_dsa = SlhDsaPrivKey::from_seed(&[61; ConsensusParameterSet::SEED_LEN])
        .expect("an SLH-DSA key from a seed");
    let ed448 = Ed448PrivKey::try_from([62; Ed448PrivKey::LEN].as_slice())
        .expect("an Ed448 key from 57 bytes");
    let slh_dsa_key = PubKey::Hybrid(HybridPubKey::new(slh_dsa.public_key(), ed448.public_key()));
    let private_key =
        ConsensusPrivKey::new(bls_private_key.bls().clone(), Some(slh_dsa)).with_ed448(Some(ed448));
    (private_key, PubKey::Bls(bls_key), slh_dsa_key)
}

/// The stake table that [`Storage::store`] stores for every epoch.
fn stored_table() -> AuthenticatedValidatorMap {
    [
        validator(20, 3000),
        validator(21, 1000),
        validator(22, 2000),
    ]
    .into_iter()
    .map(|v| (v.account, authenticated(v)))
    .collect()
}

/// An authenticated validator with stake, a delegator, an x25519 key, a valid p2p address, a
/// BLS key, an SLH-DSA key and an Ed448 key: eligible at every version.
fn validator(seed: u8, stake: u64) -> RegisteredValidator<BLSPubKey> {
    let delegator = Address::repeat_byte(seed.wrapping_add(100));
    RegisteredValidator {
        account: Address::repeat_byte(seed),
        stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0),
        state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
        stake: U256::from(stake),
        commission: 500,
        delegators: [(delegator, U256::from(stake))].into_iter().collect(),
        authenticated: true,
        x25519_key: Some(
            x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        ),
        p2p_addr: Some(NetAddr::named(
            format!("validator-{seed}.example.com"),
            9000,
        )),
        slh_dsa_key: Some(SlhDsaKeyBytes::from(slh_dsa_bytes(seed, 0))),
        ed448_key: Some(Ed448KeyBytes::from(ed448_bytes(seed, 0))),
    }
}

fn authenticated(v: RegisteredValidator<BLSPubKey>) -> AuthenticatedValidator<BLSPubKey> {
    let account = v.account;
    AuthenticatedValidator::try_from(v)
        .unwrap_or_else(|err| panic!("validator {account} was rejected: {err}"))
}

/// The bytes of an SLH-DSA test key, distinct for each seed and index.
fn slh_dsa_bytes(seed: u8, index: u8) -> [u8; 32] {
    let mut bytes = [seed; 32];
    bytes[0] = index;
    bytes[31] = 0xa5;
    bytes
}

/// The bytes of an Ed448 test key, distinct for each seed and index. Any 57 bytes are an Ed448
/// public key.
fn ed448_bytes(seed: u8, index: u8) -> [u8; 57] {
    let mut bytes = [seed; 57];
    bytes[0] = index;
    bytes[56] = 0x5a;
    bytes
}

/// `count` peers of `seed` named by their BLS keys, each with stake.
fn bls_peers(seed: u8, count: u64) -> Vec<PeerConfig<SeqTypes>> {
    (0..count).map(|index| bls_peer(seed, index)).collect()
}

/// `count` peers of `seed` named by pairs of SLH-DSA and Ed448 keys, each with stake.
fn slh_dsa_peers(seed: u8, count: u64) -> Vec<PeerConfig<SeqTypes>> {
    (0..count)
        .map(|index| {
            let peer = bls_peer(seed, index);
            let slh_dsa = slh_dsa_bytes(seed, index as u8);
            let ed448 = ed448_bytes(seed, index as u8);
            let key = PubKey::Hybrid(HybridPubKey::new(
                SlhDsaPubKey::try_from(slh_dsa.as_slice()).unwrap(),
                Ed448PubKey::try_from(ed448.as_slice()).unwrap(),
            ));
            PeerConfig {
                stake_table_entry: key.stake_table_entry(peer.stake_table_entry.stake_amount),
                ..peer
            }
        })
        .collect()
}

fn bls_peer(seed: u8, index: u64) -> PeerConfig<SeqTypes> {
    ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
        [seed; 32],
        index,
        U256::from(100 + index),
        true,
    )
    .public_config()
}

/// Persistence over stake tables that a test stores, and can add to later, each with a DRB
/// result. Stake table reads of chosen epochs fail, and so can the list of stored epochs. Every
/// other read finds nothing, and every write is dropped.
#[derive(Clone, Default)]
struct Storage {
    tables: Arc<Mutex<BTreeMap<EpochNumber, SchemeId>>>,
    failing_stake_reads: Arc<Mutex<BTreeSet<EpochNumber>>>,
    failing_epoch_list: Arc<AtomicBool>,
    stalled_stake_reads: Arc<Mutex<BTreeSet<EpochNumber>>>,
}

impl Storage {
    /// Stores [`stored_table`] for each of `epochs`, with `scheme`.
    fn store(&self, epochs: RangeInclusive<u64>, scheme: SchemeId) {
        let mut tables = self.tables.lock().unwrap();
        for epoch in epochs {
            tables.insert(EpochNumber::new(epoch), scheme);
        }
    }

    /// Makes the stake table reads of `epochs` fail.
    fn fail_stake_reads(&self, epochs: impl IntoIterator<Item = u64>) {
        self.failing_stake_reads
            .lock()
            .unwrap()
            .extend(epochs.into_iter().map(EpochNumber::new));
    }

    /// Makes the stake table reads of `epochs` never return.
    fn stall_stake_reads(&self, epochs: impl IntoIterator<Item = u64>) {
        self.stalled_stake_reads
            .lock()
            .unwrap()
            .extend(epochs.into_iter().map(EpochNumber::new));
    }

    /// Makes the reads of the list of stored epochs fail.
    fn fail_epoch_list(&self) {
        self.failing_epoch_list.store(true, Ordering::SeqCst);
    }

    fn scheme(&self, epoch: EpochNumber) -> Option<SchemeId> {
        self.tables.lock().unwrap().get(&epoch).copied()
    }
}

#[async_trait]
impl MembershipPersistence for Storage {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        if self.stalled_stake_reads.lock().unwrap().contains(&epoch) {
            std::future::pending::<()>().await;
        }
        if self.failing_stake_reads.lock().unwrap().contains(&epoch) {
            return Err(anyhow!("injected read failure of epoch {epoch}"));
        }
        Ok(self
            .scheme(epoch)
            .map(|scheme| (stored_table(), None, None, scheme)))
    }

    /// The latest `limit` stored stake tables, newest first.
    async fn load_latest_stake(&self, limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        let tables = self.tables.lock().unwrap();
        Ok(Some(
            tables
                .iter()
                .rev()
                .take(limit as usize)
                .map(|(epoch, scheme)| (*epoch, (stored_table(), None), None, *scheme))
                .collect(),
        ))
    }

    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        if self.failing_epoch_list.load(Ordering::SeqCst) {
            return Err(anyhow!("injected read failure of the stored epochs"));
        }
        Ok(self.tables.lock().unwrap().keys().copied().collect())
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        Ok(self.scheme(epoch).map(|_| [7; 32]))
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
