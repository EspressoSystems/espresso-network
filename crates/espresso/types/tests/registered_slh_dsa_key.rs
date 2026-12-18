//! The SLH-DSA and BLS keys registered for a member of an epoch's stake table, as the validator
//! records the epoch was selected with hold them. The registered SLH-DSA key is the pair of the
//! validator's SLH-DSA and Ed448 keys. A vote for an upgrade to the signing version is checked
//! against its SLH-DSA half. The network lists a member of an SLH-DSA epoch under the BLS key too.
//!
//! The committees are built from stored stake tables, which keep their validator records, and
//! from the configured genesis table, which keeps none.

use std::{collections::BTreeSet, sync::Arc};

use alloy::primitives::{Address, U256};
use async_lock::Mutex as AsyncMutex;
use async_trait::async_trait;
use espresso_types::{
    AuthenticatedValidatorMap, ChainConfig, EpochCommittees, Header, L1Client, PubKey,
    StakeTableHash,
    mock::MockStateCatchup,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_3::{
        AuthenticatedValidator, EventKey, Fetcher, IndexedStake, RegisteredValidator, RewardAmount,
        StakeTableEvent,
    },
};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    addr::NetAddr,
    data::EpochNumber,
    drb::DrbResult,
    ed448::Ed448PubKey,
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::{
        election::{Membership, MembershipSnapshot},
        signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    },
    x25519,
};
use indexmap::IndexMap;

const EPOCH_HEIGHT: u64 = 100;

/// The first epoch. `EpochCommittees::new` seeds it and the epoch after it with the configured
/// stake table, without validator records.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(1);

/// The epoch whose stake table is stored, with its validator records.
const STORED_EPOCH: EpochNumber = EpochNumber::new(3);

/// The seed of the configured genesis members.
const GENESIS_SEED: u8 = 42;

#[tokio::test]
async fn registered_key_of_a_validator_with_an_slh_dsa_key_is_that_key() {
    let with_key = [validator(60, 3000), validator(61, 1000)];
    let committees = reloaded(
        stored_table(
            with_key
                .clone()
                .into_iter()
                .chain([without_slh_dsa_key(validator(62, 2000))]),
        ),
        SchemeId::Bls,
    )
    .await;
    let snapshot = stored_snapshot(&committees);

    for v in &with_key {
        assert_eq!(
            snapshot.registered_slh_dsa_key(&bls_key(v)),
            Some(slh_dsa_key(v)),
            "validator {}",
            v.account
        );
    }
}

#[tokio::test]
async fn registered_key_of_a_validator_without_an_slh_dsa_key_is_none() {
    let without_key = without_slh_dsa_key(validator(64, 2000));
    let committees = reloaded(
        stored_table([validator(63, 3000), without_key.clone()]),
        SchemeId::Bls,
    )
    .await;
    let snapshot = stored_snapshot(&committees);
    assert!(
        snapshot
            .stake_table()
            .any(|peer| peer.stake_table_entry.stake_key == bls_key(&without_key)),
        "the validator without an SLH-DSA key is a member"
    );

    assert_eq!(
        snapshot.registered_slh_dsa_key(&bls_key(&without_key)),
        None
    );
}

/// Neither key of a validator outside the committee, nor a genesis member's key.
#[tokio::test]
async fn registered_key_of_a_key_outside_the_committee_is_none() {
    let committees = reloaded(
        stored_table([validator(65, 3000), validator(66, 1000)]),
        SchemeId::Bls,
    )
    .await;
    let snapshot = stored_snapshot(&committees);
    let outsider = validator(67, 1000);

    for key in [
        bls_key(&outsider),
        slh_dsa_key(&outsider),
        genesis_peer(0).stake_table_entry.stake_key,
    ] {
        assert_eq!(snapshot.registered_slh_dsa_key(&key), None, "{key}");
    }
}

/// The configured genesis table keeps no validator records, so no member of the first epoch or
/// the epoch after it has a registered key.
#[tokio::test]
async fn registered_key_in_the_genesis_seeded_epochs_is_none() {
    let committees = reloaded(stored_table([validator(68, 3000)]), SchemeId::Bls).await;

    for epoch in [FIRST_EPOCH, FIRST_EPOCH + 1] {
        let snapshot = committees
            .snapshot(epoch)
            .unwrap_or_else(|| panic!("epoch {epoch} is seeded with the genesis table"));
        let keys: Vec<_> = snapshot
            .stake_table()
            .map(|peer| peer.stake_table_entry.stake_key)
            .collect();
        assert!(!keys.is_empty(), "epoch {epoch} has members");
        for key in keys {
            assert_eq!(
                snapshot.registered_slh_dsa_key(&key),
                None,
                "epoch {epoch}, {key}"
            );
        }
    }
}

/// From the signing version a member is named by the pair of its SLH-DSA and Ed448 keys, which
/// is the pair its record holds.
#[tokio::test]
async fn registered_key_of_a_member_of_an_slh_dsa_table_is_its_own_key() {
    let validators = [validator(69, 3000), validator(70, 1000)];
    let committees = reloaded(stored_table(validators.clone()), SchemeId::SlhDsa).await;
    let snapshot = stored_snapshot(&committees);

    for v in &validators {
        assert_eq!(
            snapshot.registered_slh_dsa_key(&slh_dsa_key(v)),
            Some(slh_dsa_key(v)),
            "validator {}",
            v.account
        );
    }
}

/// The membership of a chain over the stored `table` of `scheme` at [`STORED_EPOCH`], after it
/// reloaded its stake tables from storage.
async fn reloaded(table: AuthenticatedValidatorMap, scheme: SchemeId) -> EpochCommittees {
    let mut committees = committees_over(StoredStakes::one(STORED_EPOCH, table, scheme));
    committees.reload_stake(20).await;
    committees
}

fn stored_snapshot(
    committees: &EpochCommittees,
) -> <EpochCommittees as Membership<espresso_types::SeqTypes>>::Snapshot {
    committees
        .snapshot(STORED_EPOCH)
        .unwrap_or_else(|| panic!("epoch {STORED_EPOCH} was reloaded from storage"))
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
        slh_dsa_key: Some(SlhDsaKeyBytes::from(slh_dsa_bytes(seed))),
        ed448_key: Some(Ed448KeyBytes::from(ed448_bytes(seed))),
    }
}

fn without_slh_dsa_key(v: RegisteredValidator<BLSPubKey>) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        slh_dsa_key: None,
        ..v
    }
}

/// The bytes of an SLH-DSA test key, distinct for each seed.
fn slh_dsa_bytes(seed: u8) -> [u8; 32] {
    let mut bytes = [seed; 32];
    bytes[31] = 0xa5;
    bytes
}

/// The bytes of an Ed448 test key, distinct for each seed. Any 57 bytes are an Ed448 public key.
fn ed448_bytes(seed: u8) -> [u8; 57] {
    let mut bytes = [seed; 57];
    bytes[56] = 0x5a;
    bytes
}

fn bls_key(v: &RegisteredValidator<BLSPubKey>) -> PubKey {
    PubKey::Bls(v.stake_table_key.expect("a BLS key"))
}

/// The pair of the validator's SLH-DSA and Ed448 keys, from their raw bytes.
fn slh_dsa_key(v: &RegisteredValidator<BLSPubKey>) -> PubKey {
    let slh_dsa = v.slh_dsa_key.expect("an SLH-DSA key");
    let ed448 = v.ed448_key.expect("an Ed448 key");
    PubKey::SlhDsa(HybridPubKey::new(
        SlhDsaPubKey::try_from(slh_dsa.as_slice()).unwrap(),
        Ed448PubKey::try_from(ed448.as_slice()).unwrap(),
    ))
}

/// The stored table of `validators`, in the given order. Each one is authenticated.
fn stored_table(
    validators: impl IntoIterator<Item = RegisteredValidator<BLSPubKey>>,
) -> AuthenticatedValidatorMap {
    validators
        .into_iter()
        .map(|v| {
            let account = v.account;
            let authenticated = AuthenticatedValidator::try_from(v)
                .unwrap_or_else(|err| panic!("validator {account} was rejected: {err}"));
            (account, authenticated)
        })
        .collect()
}

fn genesis_peer(index: u64) -> PeerConfig<espresso_types::SeqTypes> {
    ValidatorConfig::<espresso_types::SeqTypes>::generated_from_seed_indexed(
        [GENESIS_SEED; 32],
        index,
        U256::from(100 + index),
        true,
    )
    .public_config()
}

/// The membership of a chain whose epochs start at [`FIRST_EPOCH`], with four BLS genesis
/// members, over `store`.
fn committees_over(store: StoredStakes) -> EpochCommittees {
    let fetcher = Fetcher::new(
        Arc::new(MockStateCatchup::default()),
        Arc::new(AsyncMutex::new(store)),
        L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client"),
        ChainConfig::default(),
    );
    let members: Vec<_> = (0..4).map(genesis_peer).collect();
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

/// Persistence whose stored stake tables are `stakes`, each with a DRB result. Every other read
/// finds nothing, and every write is dropped.
struct StoredStakes {
    stakes: Vec<IndexedStake>,
}

impl StoredStakes {
    /// The table of `validators` stored for `epoch` with `scheme`, without reward or hash.
    fn one(epoch: EpochNumber, validators: AuthenticatedValidatorMap, scheme: SchemeId) -> Self {
        Self {
            stakes: vec![(epoch, (validators, None), None, scheme)],
        }
    }
}

#[async_trait]
impl MembershipPersistence for StoredStakes {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        Ok(self
            .stakes
            .iter()
            .find(|(stored, ..)| *stored == epoch)
            .map(|(_, (validators, reward), hash, scheme)| {
                (validators.clone(), *reward, *hash, *scheme)
            }))
    }

    async fn load_latest_stake(&self, _limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        Ok(Some(self.stakes.clone()))
    }

    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        Ok(self.stakes.iter().map(|(epoch, ..)| *epoch).collect())
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        Ok(self
            .stakes
            .iter()
            .any(|(stored, ..)| *stored == epoch)
            .then_some([7; 32]))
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

/// From the signing version a member is named by the pair of its SLH-DSA and Ed448 keys, and the
/// BLS key on its record is how a node behind the switch still names itself. That BLS key carries
/// no stake.
#[tokio::test]
async fn registered_bls_key_of_a_member_of_an_slh_dsa_table_is_the_bls_key_of_its_record() {
    let validators = [validator(71, 3000), validator(72, 1000)];
    let committees = reloaded(stored_table(validators.clone()), SchemeId::SlhDsa).await;
    let snapshot = stored_snapshot(&committees);

    for v in &validators {
        let registered = snapshot.registered_bls_key(&slh_dsa_key(v));
        assert_eq!(registered, Some(bls_key(v)), "validator {}", v.account);
        assert!(
            snapshot.stake(&registered.unwrap()).is_none(),
            "validator {}: the BLS key is not a stake-table key",
            v.account
        );
    }
}

/// An SLH-DSA table does not name a member by its BLS key, so that key has no registered BLS
/// key. Nor has a key of a validator outside the committee, or a genesis member's key.
#[tokio::test]
async fn registered_bls_key_of_a_key_outside_an_slh_dsa_table_is_none() {
    let member = validator(73, 3000);
    let committees = reloaded(
        stored_table([member.clone(), validator(74, 1000)]),
        SchemeId::SlhDsa,
    )
    .await;
    let snapshot = stored_snapshot(&committees);
    let outsider = validator(75, 1000);

    for key in [
        bls_key(&member),
        bls_key(&outsider),
        slh_dsa_key(&outsider),
        genesis_peer(0).stake_table_entry.stake_key,
    ] {
        assert_eq!(snapshot.registered_bls_key(&key), None, "{key}");
    }
}

/// Below the signing version a member is named by its BLS key, which is the key its record
/// holds. This holds also for a member without an SLH-DSA key.
#[tokio::test]
async fn registered_bls_key_of_a_member_of_a_bls_table_is_its_own_key() {
    let validators = [
        validator(76, 3000),
        validator(77, 1000),
        without_slh_dsa_key(validator(78, 2000)),
    ];
    let committees = reloaded(stored_table(validators.clone()), SchemeId::Bls).await;
    let snapshot = stored_snapshot(&committees);

    for v in &validators {
        assert_eq!(
            snapshot.registered_bls_key(&bls_key(v)),
            Some(bls_key(v)),
            "validator {}",
            v.account
        );
    }
}

/// A BLS table does not name a member by the pair of its SLH-DSA and Ed448 keys, so that pair has
/// no registered BLS key. Nor has a key of a validator outside the committee, or a genesis member's key.
#[tokio::test]
async fn registered_bls_key_of_a_key_outside_a_bls_table_is_none() {
    let member = validator(79, 3000);
    let committees = reloaded(
        stored_table([member.clone(), validator(80, 1000)]),
        SchemeId::Bls,
    )
    .await;
    let snapshot = stored_snapshot(&committees);
    let outsider = validator(81, 1000);

    for key in [
        slh_dsa_key(&member),
        bls_key(&outsider),
        slh_dsa_key(&outsider),
        genesis_peer(0).stake_table_entry.stake_key,
    ] {
        assert_eq!(snapshot.registered_bls_key(&key), None, "{key}");
    }
}

/// The configured genesis table keeps no validator records, so no member of the first epoch or
/// the epoch after it has a registered BLS key, not even its own.
#[tokio::test]
async fn registered_bls_key_in_the_genesis_seeded_epochs_is_none() {
    let committees = reloaded(stored_table([validator(82, 3000)]), SchemeId::Bls).await;

    for epoch in [FIRST_EPOCH, FIRST_EPOCH + 1] {
        let snapshot = committees
            .snapshot(epoch)
            .unwrap_or_else(|| panic!("epoch {epoch} is seeded with the genesis table"));
        let keys: Vec<_> = snapshot
            .stake_table()
            .map(|peer| peer.stake_table_entry.stake_key)
            .collect();
        assert!(!keys.is_empty(), "epoch {epoch} has members");
        for key in keys {
            assert_eq!(
                snapshot.registered_bls_key(&key),
                None,
                "epoch {epoch}, {key}"
            );
        }
    }
}

/// From the signing version a validator may register no BLS key. It is a member, named by the
/// pair of its SLH-DSA and Ed448 keys, but it has no registered BLS key.
#[tokio::test]
async fn registered_bls_key_of_an_slh_dsa_member_without_a_bls_key_is_none() {
    let without_key = without_bls_key(validator(84, 2000));
    let committees = reloaded(
        stored_table([validator(83, 3000), without_key.clone()]),
        SchemeId::SlhDsa,
    )
    .await;
    let snapshot = stored_snapshot(&committees);
    assert!(
        snapshot.stake(&slh_dsa_key(&without_key)).is_some(),
        "the validator without a BLS key is a member"
    );

    assert_eq!(
        snapshot.registered_bls_key(&slh_dsa_key(&without_key)),
        None
    );
}

fn without_bls_key(v: RegisteredValidator<BLSPubKey>) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        stake_table_key: None,
        ..v
    }
}
