//! The key form of a stake table: from `SLH_DSA_VERSION` on, the members of an epoch's stake
//! table are named by the pairs of their SLH-DSA and Ed448 keys, below it by their BLS keys.
//!
//! The tests cover the scheme of a protocol version, the validators that may lack a BLS key, the
//! committees that `EpochCommittees` builds from stored and configured tables, and the rule that
//! a configured table holds keys of one scheme.
//!
//! No block header can carry `SLH_DSA_VERSION` yet, so the committees are built from stored
//! stake tables and configured tables, not from epoch root headers.

use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy::primitives::{Address, U256};
use async_lock::Mutex as AsyncMutex;
use async_trait::async_trait;
use committable::Committable;
use espresso_types::{
    AuthenticatedValidatorMap, ChainConfig, EpochCommittees, Header, L1Client, NodeState, Payload,
    PubKey, RegisteredValidatorMap, SeqTypes, StakeTableHash, StakeTableState, ValidatorSet,
    mock::MockStateCatchup,
    traits::{EventsPersistenceRead, MembershipPersistence, StakeTuple},
    v0_3::{
        AuthenticatedValidator, EventKey, Fetcher, IndexedStake, IneligibleValidator,
        RegisteredValidator, RewardAmount, StakeTableEvent, consensus_scheme,
    },
};
use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
use hotshot_example_types::storage_types::TestStorage;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    addr::NetAddr,
    data::EpochNumber,
    drb::DrbResult,
    ed448::Ed448PubKey,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    hybrid::HybridPubKey,
    light_client::StateVerKey,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey,
    traits::{
        block_contents::{BlockHeader, BlockPayload},
        election::Membership,
        signature_key::{SchemeId, SignatureKey, StateSignatureKey},
    },
    utils::root_block_in_epoch,
    x25519,
};
use indexmap::IndexMap;
use versions::{MAX_SUPPORTED_VERSION, NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, Version, version};

/// Blocks per epoch, as in the other `EpochCommittees` tests.
const EPOCH_HEIGHT: u64 = 100;

/// The first epoch of the chains under test. `EpochCommittees::new` seeds it and the epoch after
/// it with the configured stake table.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(1);

/// The first epoch that takes its stake table from storage.
const STORED_EPOCH: EpochNumber = EpochNumber::new(3);

/// How long the coordinator may take to load a stored stake table.
const LOAD_BUDGET: Duration = Duration::from_secs(10);

// A. The key form of a stake table.

#[test]
fn consensus_scheme_is_slh_dsa_from_slh_dsa_version() {
    for protocol_version in [SLH_DSA_VERSION, version(0, 9)] {
        assert_eq!(
            consensus_scheme(protocol_version),
            SchemeId::Hybrid,
            "version {protocol_version}"
        );
    }
}

#[test]
fn consensus_scheme_is_bls_below_slh_dsa_version() {
    for protocol_version in [version(0, 3), NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION] {
        assert_eq!(
            consensus_scheme(protocol_version),
            SchemeId::Bls,
            "version {protocol_version}"
        );
    }
}

// B. Validators without a BLS key.

#[test]
fn try_from_accepts_validator_with_slh_dsa_key_and_no_bls_key() {
    let v = without_bls_key(validator(1, 1000));

    let by_ref = AuthenticatedValidator::try_from(&v);
    assert!(by_ref.is_ok(), "by reference: expected Ok, got {by_ref:?}");
    assert_eq!(*by_ref.unwrap(), v, "by reference");

    let by_value = AuthenticatedValidator::try_from(v.clone());
    assert!(by_value.is_ok(), "by value: expected Ok, got {by_value:?}");
    assert_eq!(*by_value.unwrap(), v, "by value");
}

#[test]
fn try_from_rejects_validator_without_consensus_key_schnorr_key_or_authentication() {
    let no_consensus_key = without_slh_dsa_key(without_bls_key(validator(2, 1000)));
    let no_schnorr_key = RegisteredValidator {
        state_ver_key: None,
        ..without_bls_key(validator(3, 1000))
    };
    let no_schnorr_key_with_both_keys = RegisteredValidator {
        state_ver_key: None,
        ..validator(4, 1000)
    };
    let unauthenticated = RegisteredValidator {
        authenticated: false,
        ..without_bls_key(validator(5, 1000))
    };
    let unauthenticated_with_both_keys = RegisteredValidator {
        authenticated: false,
        ..validator(6, 1000)
    };

    for (label, v) in [
        ("neither consensus key", no_consensus_key),
        ("no Schnorr key, SLH-DSA key only", no_schnorr_key),
        ("no Schnorr key, both keys", no_schnorr_key_with_both_keys),
        ("unauthenticated, SLH-DSA key only", unauthenticated),
        ("unauthenticated, both keys", unauthenticated_with_both_keys),
    ] {
        assert!(
            AuthenticatedValidator::try_from(&v).is_err(),
            "{label}: by reference"
        );
        assert!(
            AuthenticatedValidator::try_from(v).is_err(),
            "{label}: by value"
        );
    }
}

#[test]
fn deserialize_accepts_validator_with_slh_dsa_key_and_no_bls_key() {
    let v = without_bls_key(validator(7, 1000));

    let json = serde_json::to_string(&v).unwrap();
    let from_json = serde_json::from_str::<AuthenticatedValidator<BLSPubKey>>(&json);
    assert!(from_json.is_ok(), "JSON: expected Ok, got {from_json:?}");
    assert_eq!(*from_json.unwrap(), v, "JSON");

    let bytes = bincode::serialize(&v).unwrap();
    let from_bincode = bincode::deserialize::<AuthenticatedValidator<BLSPubKey>>(&bytes);
    assert!(
        from_bincode.is_ok(),
        "bincode: expected Ok, got {from_bincode:?}"
    );
    assert_eq!(*from_bincode.unwrap(), v, "bincode");
}

#[test]
fn deserialize_rejects_validator_without_consensus_key() {
    let v = without_slh_dsa_key(without_bls_key(validator(8, 1000)));

    let json = serde_json::to_string(&v).unwrap();
    let from_json = serde_json::from_str::<AuthenticatedValidator<BLSPubKey>>(&json);
    assert!(from_json.is_err(), "JSON: expected Err, got {from_json:?}");

    let bytes = bincode::serialize(&v).unwrap();
    let from_bincode = bincode::deserialize::<AuthenticatedValidator<BLSPubKey>>(&bytes);
    assert!(
        from_bincode.is_err(),
        "bincode: expected Err, got {from_bincode:?}"
    );
}

#[test]
fn consensus_key_of_bls_scheme_is_the_bls_key() {
    let v = validator(9, 1000);
    let bls_key = v.stake_table_key.unwrap();

    assert_eq!(
        authenticated(v).consensus_key(SchemeId::Bls),
        Some(PubKey::Bls(bls_key))
    );
}

#[test]
fn consensus_key_of_slh_dsa_scheme_is_the_slh_dsa_key() {
    let v = validator(10, 1000);
    let slh_dsa_key = v.slh_dsa_key.unwrap();
    let ed448_key = v.ed448_key.unwrap();

    let key = authenticated(v).consensus_key(SchemeId::Hybrid);
    let Some(PubKey::Hybrid(key)) = key else {
        panic!("expected an SLH-DSA and Ed448 key pair, got {key:?}");
    };
    assert_eq!(key.slh_dsa().as_bytes(), slh_dsa_key.as_slice());
    assert_eq!(key.ed448().as_bytes(), ed448_key.as_slice());
}

#[test]
fn consensus_key_is_none_without_key_of_the_scheme() {
    let bls_only = authenticated(without_slh_dsa_key(validator(11, 1000)));
    assert_eq!(
        bls_only.consensus_key(SchemeId::Hybrid),
        None,
        "BLS key only"
    );

    let slh_dsa_only = authenticated(without_bls_key(validator(12, 1000)));
    assert_eq!(
        slh_dsa_only.consensus_key(SchemeId::Bls),
        None,
        "SLH-DSA key only"
    );
}

#[test]
fn ensure_eligible_without_bls_key_is_missing_bls_key_below_slh_dsa_version() {
    let v = authenticated(without_bls_key(validator(13, 1000)));
    for protocol_version in [
        version(0, 3),
        version(0, 5),
        NEW_PROTOCOL_VERSION,
        MAX_SUPPORTED_VERSION,
    ] {
        let result = v.ensure_eligible(protocol_version);
        assert!(
            matches!(result, Err(IneligibleValidator::MissingBlsKey)),
            "version {protocol_version}: expected MissingBlsKey, got {result:?}"
        );
    }
}

#[test]
fn ensure_eligible_without_bls_key_is_ok_from_slh_dsa_version() {
    let v = authenticated(without_bls_key(validator(14, 1000)));
    for protocol_version in [SLH_DSA_VERSION, version(0, 9)] {
        let result = v.ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}: expected Ok, got {result:?}"
        );
    }
}

#[test]
fn ensure_eligible_with_both_keys_is_ok_at_every_version() {
    let v = authenticated(validator(15, 1000));
    for protocol_version in [
        version(0, 3),
        version(0, 5),
        NEW_PROTOCOL_VERSION,
        MAX_SUPPORTED_VERSION,
        SLH_DSA_VERSION,
    ] {
        let result = v.ensure_eligible(protocol_version);
        assert!(
            result.is_ok(),
            "version {protocol_version}: expected Ok, got {result:?}"
        );
    }
}

#[test]
fn active_set_excludes_validator_without_bls_key_below_slh_dsa_version() {
    let (with_both, without_bls) = validators_with_one_without_bls_key();
    let state = state_of(with_both.iter().chain([&without_bls]));
    let expected: BTreeSet<_> = with_both.iter().map(|v| v.account).collect();

    for protocol_version in [NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION] {
        assert_eq!(
            active_accounts(&state, protocol_version),
            expected,
            "version {protocol_version}"
        );
    }
}

#[test]
fn active_set_includes_validator_without_bls_key_at_slh_dsa_version() {
    let (with_both, without_bls) = validators_with_one_without_bls_key();
    let state = state_of(with_both.iter().chain([&without_bls]));
    let expected: BTreeSet<_> = with_both
        .iter()
        .chain([&without_bls])
        .map(|v| v.account)
        .collect();

    assert_eq!(active_accounts(&state, SLH_DSA_VERSION), expected);
}

#[test]
fn validator_without_bls_key_leaves_stakes_and_order_of_others_below_slh_dsa_version() {
    let (with_both, without_bls) = validators_with_one_without_bls_key();
    let with_it = state_of(with_both.iter().chain([&without_bls]));
    let without_it = state_of(with_both.iter());

    for protocol_version in [NEW_PROTOCOL_VERSION, MAX_SUPPORTED_VERSION] {
        assert_eq!(
            active_stakes(&with_it, protocol_version),
            active_stakes(&without_it, protocol_version),
            "version {protocol_version}"
        );
    }
}

// C. Committees named by the key form.

#[tokio::test]
async fn reloaded_slh_dsa_table_names_members_by_slh_dsa_key() {
    let table = stored_table([
        validator(20, 3000),
        validator(21, 1000),
        validator(22, 2000),
    ]);
    let mut committees = committees_over(StoredStakes::one(
        STORED_EPOCH,
        table.clone(),
        SchemeId::Hybrid,
    ));

    committees.reload_stake(20).await;
    let membership = stake_table_of(coordinator_for(committees), STORED_EPOCH);

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Hybrid)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Hybrid);
}

#[tokio::test]
async fn reloaded_bls_table_names_members_by_bls_key() {
    let table = stored_table([
        validator(23, 3000),
        validator(24, 1000),
        validator(25, 2000),
    ]);
    let mut committees = committees_over(StoredStakes::one(
        STORED_EPOCH,
        table.clone(),
        SchemeId::Bls,
    ));

    committees.reload_stake(20).await;
    let membership = stake_table_of(coordinator_for(committees), STORED_EPOCH);

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Bls)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Bls);
}

#[tokio::test]
async fn loaded_slh_dsa_table_names_members_by_slh_dsa_key() {
    let table = stored_table([
        validator(26, 3000),
        validator(27, 1000),
        validator(28, 2000),
    ]);
    let committees = committees_over(StoredStakes::one(
        STORED_EPOCH,
        table.clone(),
        SchemeId::Hybrid,
    ));

    let membership = load_through_coordinator(coordinator_for(committees), STORED_EPOCH).await;

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Hybrid)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Hybrid);
}

#[tokio::test]
async fn loaded_bls_table_names_members_by_bls_key() {
    let table = stored_table([
        validator(29, 3000),
        validator(30, 1000),
        validator(31, 2000),
    ]);
    let committees = committees_over(StoredStakes::one(
        STORED_EPOCH,
        table.clone(),
        SchemeId::Bls,
    ));

    let membership = load_through_coordinator(coordinator_for(committees), STORED_EPOCH).await;

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Bls)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Bls);
}

#[tokio::test]
async fn reloaded_slh_dsa_table_with_member_without_slh_dsa_key_is_not_installed() {
    let table = stored_table([
        validator(32, 3000),
        without_slh_dsa_key(validator(33, 1000)),
        validator(34, 2000),
    ]);
    let mut committees = committees_over(StoredStakes::one(STORED_EPOCH, table, SchemeId::Hybrid));

    committees.reload_stake(20).await;

    let installed = committees.snapshot(STORED_EPOCH);
    assert!(
        installed.is_none(),
        "a table without the member that lacks an SLH-DSA key was installed: {:?}",
        installed.map(|snapshot| snapshot_keys(&snapshot))
    );
}

#[tokio::test]
async fn loaded_slh_dsa_table_with_member_without_slh_dsa_key_is_not_installed() {
    let table = stored_table([
        validator(35, 3000),
        without_slh_dsa_key(validator(36, 1000)),
        validator(37, 2000),
    ]);
    let committees = committees_over(StoredStakes::one(STORED_EPOCH, table, SchemeId::Hybrid));

    let loaded = committees.load_stake_table(STORED_EPOCH).await;
    assert!(
        loaded.is_none(),
        "load_stake_table returned a table without the member that lacks an SLH-DSA key: {:?}",
        loaded.map(|snapshot| snapshot_keys(&snapshot))
    );
    let installed = committees.snapshot(STORED_EPOCH);
    assert!(
        installed.is_none(),
        "a table without the member that lacks an SLH-DSA key was installed: {:?}",
        installed.map(|snapshot| snapshot_keys(&snapshot))
    );
}

#[tokio::test]
async fn reloaded_slh_dsa_table_names_member_without_bls_key_by_slh_dsa_key() {
    let table = stored_table([
        validator(38, 3000),
        without_bls_key(validator(39, 1000)),
        validator(40, 2000),
    ]);
    let mut committees = committees_over(StoredStakes::one(
        STORED_EPOCH,
        table.clone(),
        SchemeId::Hybrid,
    ));

    committees.reload_stake(20).await;
    let membership = stake_table_of(coordinator_for(committees), STORED_EPOCH);

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Hybrid)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Hybrid);
}

/// `add_epoch_root` keeps the scheme of the table held for the epoch: a held SLH-DSA table stays
/// named by SLH-DSA keys, though the root header is below `SLH_DSA_VERSION`.
#[tokio::test]
async fn added_root_keeps_the_scheme_of_a_held_slh_dsa_table() {
    let table = stored_table([
        validator(60, 3000),
        validator(61, 1000),
        validator(62, 2000),
    ]);
    let mut committees = committees_over(stored_with_reward_and_hash(
        [(STORED_EPOCH, table.clone())],
        SchemeId::Hybrid,
    ));

    committees.reload_stake(20).await;
    let coordinator = coordinator_for(committees);
    add_root(&coordinator, STORED_EPOCH).await;
    let membership = stake_table_of(coordinator, STORED_EPOCH);

    assert_eq!(
        entries(&membership),
        expected_entries(&table, SchemeId::Hybrid)
    );
    assert_eq!(membership.signature_scheme(), SchemeId::Hybrid);
}

/// `add_epoch_root` stores the table of the epoch below with that table's own scheme, not the
/// scheme of the root header's version.
#[tokio::test]
async fn added_root_stores_the_previous_slh_dsa_table_with_its_scheme() {
    let previous = stored_table([
        validator(63, 3000),
        validator(64, 1000),
        validator(65, 2000),
    ]);
    let held = stored_table([
        validator(66, 3000),
        validator(67, 1000),
        validator(68, 2000),
    ]);
    let epoch = STORED_EPOCH + 1;
    let (mut committees, stores) = committees_recording(stored_with_reward_and_hash(
        [(STORED_EPOCH, previous.clone()), (epoch, held)],
        SchemeId::Hybrid,
    ));

    committees.reload_stake(20).await;
    add_root(&coordinator_for(committees), epoch).await;

    let stored = tables_stored_for(&stores, STORED_EPOCH);
    assert!(
        !stored.is_empty(),
        "the table of epoch {STORED_EPOCH} was not stored"
    );
    for (validators, scheme) in stored {
        assert_eq!(scheme, SchemeId::Hybrid);
        assert_eq!(validators, previous);
    }
}

#[tokio::test]
async fn configured_slh_dsa_tables_run_the_first_two_epochs() {
    let members = slh_dsa_peers(50, 4);
    let committees = EpochCommittees::new(
        members.clone(),
        members.clone(),
        None,
        Fetcher::mock(),
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    )
    .expect("configured tables of one scheme");
    let coordinator = coordinator_for(committees);

    let expected: Vec<_> = members.iter().map(entry).collect();
    for epoch in [FIRST_EPOCH, FIRST_EPOCH + 1] {
        let membership = stake_table_of(coordinator.clone(), epoch);
        assert_eq!(entries(&membership), expected, "epoch {epoch}: stake table");
        assert_eq!(
            membership.da_stake_table().map(entry).collect::<Vec<_>>(),
            expected,
            "epoch {epoch}: DA committee"
        );
        assert_eq!(
            membership.signature_scheme(),
            SchemeId::Hybrid,
            "epoch {epoch}"
        );
    }
}

#[test]
fn configured_stake_table_mixing_schemes_is_rejected() {
    let mut members = bls_peers(51, 2);
    members.extend(slh_dsa_peers(52, 2));
    let da = bls_peers(53, 2);

    let result = EpochCommittees::new(
        members,
        da,
        None,
        Fetcher::mock(),
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    );
    assert!(
        result.is_err(),
        "a stake table that mixes schemes was accepted"
    );
}

#[test]
fn configured_da_committee_mixing_schemes_is_rejected() {
    for (label, members) in [
        ("BLS stake table", bls_peers(54, 4)),
        ("SLH-DSA stake table", slh_dsa_peers(55, 4)),
    ] {
        let mut da = bls_peers(56, 2);
        da.extend(slh_dsa_peers(57, 2));

        let result = EpochCommittees::new(
            members,
            da,
            None,
            Fetcher::mock(),
            EPOCH_HEIGHT,
            FIRST_EPOCH,
        );
        assert!(
            result.is_err(),
            "{label}: a DA committee that mixes schemes was accepted"
        );
    }
}

#[test]
fn configured_slh_dsa_stake_table_with_bls_da_committee_is_accepted() {
    let result = EpochCommittees::new(
        slh_dsa_peers(58, 4),
        bls_peers(59, 2),
        None,
        Fetcher::mock(),
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    );
    assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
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

fn without_bls_key(v: RegisteredValidator<BLSPubKey>) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        stake_table_key: None,
        ..v
    }
}

fn without_slh_dsa_key(v: RegisteredValidator<BLSPubKey>) -> RegisteredValidator<BLSPubKey> {
    RegisteredValidator {
        slh_dsa_key: None,
        ..v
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

/// Three validators with every key and distinct stakes, and one with a larger stake and no BLS
/// key.
fn validators_with_one_without_bls_key() -> (
    Vec<RegisteredValidator<BLSPubKey>>,
    RegisteredValidator<BLSPubKey>,
) {
    let with_both = vec![
        validator(16, 3000),
        validator(17, 1000),
        validator(18, 2000),
    ];
    let without_bls = without_bls_key(validator(19, 5000));
    (with_both, without_bls)
}

fn state_of<'a>(
    validators: impl Iterator<Item = &'a RegisteredValidator<BLSPubKey>>,
) -> StakeTableState {
    let validators: RegisteredValidatorMap = validators.map(|v| (v.account, v.clone())).collect();
    StakeTableState::new(
        validators,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn active_accounts(state: &StakeTableState, protocol_version: Version) -> BTreeSet<Address> {
    ValidatorSet::from_state(state, protocol_version)
        .unwrap()
        .active_validators()
        .keys()
        .copied()
        .collect()
}

/// The active validators and their stakes, in their order in the active set.
fn active_stakes(state: &StakeTableState, protocol_version: Version) -> Vec<(Address, U256)> {
    ValidatorSet::from_state(state, protocol_version)
        .unwrap()
        .active_validators()
        .iter()
        .map(|(account, v)| (*account, v.stake))
        .collect()
}

/// The stored table of `validators`, in the given order. Each one is authenticated.
fn stored_table(
    validators: impl IntoIterator<Item = RegisteredValidator<BLSPubKey>>,
) -> AuthenticatedValidatorMap {
    validators
        .into_iter()
        .map(|v| (v.account, authenticated(v)))
        .collect()
}

/// The key and stake of each validator of `table`, in table order, with the key of `scheme`.
///
/// Built from the raw keys, not from the code under test.
fn expected_entries(table: &AuthenticatedValidatorMap, scheme: SchemeId) -> Vec<(PubKey, U256)> {
    table
        .values()
        .map(|v| {
            let key = match scheme {
                SchemeId::Bls => PubKey::Bls(v.stake_table_key.expect("a BLS key")),
                SchemeId::Hybrid => {
                    let slh_dsa = v.slh_dsa_key.expect("an SLH-DSA key");
                    let ed448 = v.ed448_key.expect("an Ed448 key");
                    PubKey::Hybrid(HybridPubKey::new(
                        SlhDsaPubKey::try_from(slh_dsa.as_slice()).unwrap(),
                        Ed448PubKey::try_from(ed448.as_slice()).unwrap(),
                    ))
                },
            };
            (key, v.stake)
        })
        .collect()
}

fn entry(peer: &PeerConfig<SeqTypes>) -> (PubKey, U256) {
    (
        peer.stake_table_entry.stake_key,
        peer.stake_table_entry.stake_amount,
    )
}

/// The key and stake of each member of the epoch's stake table, in stake-table order.
fn entries(membership: &EpochMembership<SeqTypes>) -> Vec<(PubKey, U256)> {
    membership.stake_table().map(entry).collect()
}

fn snapshot_keys(
    snapshot: &<EpochCommittees as Membership<SeqTypes>>::Snapshot,
) -> Vec<(PubKey, U256)> {
    use hotshot_types::traits::election::MembershipSnapshot;
    snapshot.stake_table().map(entry).collect()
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

/// The membership of `epoch`, whose stake table is already in memory.
fn stake_table_of(
    coordinator: EpochMembershipCoordinator<SeqTypes>,
    epoch: EpochNumber,
) -> EpochMembership<SeqTypes> {
    coordinator
        .stake_table_for_epoch(epoch)
        .unwrap_or_else(|err| panic!("epoch {epoch} has no stake table: {err}"))
}

/// The membership of `epoch` after the coordinator asks for it. It is not in memory, so the
/// coordinator's catchup loads it from storage.
async fn load_through_coordinator(
    coordinator: EpochMembershipCoordinator<SeqTypes>,
    epoch: EpochNumber,
) -> EpochMembership<SeqTypes> {
    assert!(
        coordinator.membership().snapshot(epoch).is_none(),
        "epoch {epoch} is in memory before the coordinator asks for it"
    );
    tokio::time::timeout(LOAD_BUDGET, coordinator.wait_for_stake_table(epoch))
        .await
        .unwrap_or_else(|_| panic!("epoch {epoch} was not loaded in {LOAD_BUDGET:?}"))
        .unwrap_or_else(|err| panic!("epoch {epoch} has no stake table: {err}"))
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

/// The tables of `tables` stored with `scheme`, each with a block reward and a stake table hash,
/// so `add_epoch_root` reads no stake table events from L1 and computes no block reward.
fn stored_with_reward_and_hash(
    tables: impl IntoIterator<Item = (EpochNumber, AuthenticatedValidatorMap)>,
    scheme: SchemeId,
) -> StoredStakes {
    let reward = Some(RewardAmount::from(1000u64));
    let hash = Some(StakeTableState::default().commit());
    StoredStakes {
        stakes: tables
            .into_iter()
            .map(|(epoch, validators)| (epoch, (validators, reward), hash, scheme))
            .collect(),
    }
}

/// The membership of [`committees_over`], over `stored`, and the tables it writes with
/// `store_stake`.
fn committees_recording(stored: StoredStakes) -> (EpochCommittees, Arc<Mutex<Vec<IndexedStake>>>) {
    let stores = Arc::<Mutex<Vec<IndexedStake>>>::default();
    let store = RecordingStakes {
        stored,
        stores: Arc::clone(&stores),
    };
    let fetcher = Fetcher::new(
        Arc::new(MockStateCatchup::default()),
        Arc::new(AsyncMutex::new(store)),
        L1Client::new(vec!["http://localhost:3331".parse().unwrap()])
            .expect("Failed to create L1 client"),
        ChainConfig::default(),
    );
    let members = bls_peers(42, 4);
    let committees = EpochCommittees::new(
        members.clone(),
        members,
        None,
        fetcher,
        EPOCH_HEIGHT,
        FIRST_EPOCH,
    )
    .expect("genesis without duplicate keys");
    (committees, stores)
}

/// The validators and scheme of each table of `epoch` in `stores`, in write order.
fn tables_stored_for(
    stores: &Mutex<Vec<IndexedStake>>,
    epoch: EpochNumber,
) -> Vec<(AuthenticatedValidatorMap, SchemeId)> {
    stores
        .lock()
        .unwrap()
        .iter()
        .filter(|(stored, ..)| *stored == epoch)
        .map(|(_, (validators, _), _, scheme)| (validators.clone(), *scheme))
        .collect()
}

/// Runs `add_epoch_root` with the root header of `epoch`.
async fn add_root(coordinator: &EpochMembershipCoordinator<SeqTypes>, epoch: EpochNumber) {
    coordinator
        .membership()
        .add_epoch_root(root_header_of(epoch), coordinator)
        .await
        .unwrap_or_else(|err| panic!("add_epoch_root for epoch {epoch} failed: {err}"));
}

/// The epoch root header that defines the stake table of `epoch`. It decides no stake table hash,
/// and its version is the newest one a test can build, below `SLH_DSA_VERSION`.
fn root_header_of(epoch: EpochNumber) -> Header {
    let instance = NodeState::mock_v2().with_genesis_version(MAX_SUPPORTED_VERSION);
    let (payload, metadata) = Payload::empty();
    let mut header = Header::genesis(&instance, payload, &metadata, MAX_SUPPORTED_VERSION);
    *header.height_mut() = root_block_in_epoch(*epoch - 2, EPOCH_HEIGHT);
    header
}

/// Persistence that serves `stored` and records each table that `store_stake` writes in `stores`.
/// Every other write is dropped.
struct RecordingStakes {
    stored: StoredStakes,
    stores: Arc<Mutex<Vec<IndexedStake>>>,
}

#[async_trait]
impl MembershipPersistence for RecordingStakes {
    async fn load_stake(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTuple>> {
        self.stored.load_stake(epoch).await
    }

    async fn load_latest_stake(&self, limit: u64) -> anyhow::Result<Option<Vec<IndexedStake>>> {
        self.stored.load_latest_stake(limit).await
    }

    async fn stored_stake_epochs(&self) -> anyhow::Result<BTreeSet<EpochNumber>> {
        self.stored.stored_stake_epochs().await
    }

    async fn load_drb_result(&self, epoch: EpochNumber) -> anyhow::Result<Option<DrbResult>> {
        self.stored.load_drb_result(epoch).await
    }

    async fn load_epoch_root(&self, epoch: EpochNumber) -> anyhow::Result<Option<Header>> {
        self.stored.load_epoch_root(epoch).await
    }

    async fn store_epoch_root(
        &self,
        epoch: EpochNumber,
        block_header: Header,
    ) -> anyhow::Result<()> {
        self.stored.store_epoch_root(epoch, block_header).await
    }

    async fn store_stake(
        &self,
        epoch: EpochNumber,
        stake: AuthenticatedValidatorMap,
        block_reward: Option<RewardAmount>,
        stake_table_hash: Option<StakeTableHash>,
        scheme: SchemeId,
    ) -> anyhow::Result<()> {
        self.stores
            .lock()
            .unwrap()
            .push((epoch, (stake, block_reward), stake_table_hash, scheme));
        Ok(())
    }

    async fn store_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        self.stored.store_events(l1_finalized, events).await
    }

    async fn load_events(
        &self,
        from_l1_block: u64,
        l1_finalized: u64,
    ) -> anyhow::Result<(
        Option<EventsPersistenceRead>,
        Vec<(EventKey, StakeTableEvent)>,
    )> {
        self.stored.load_events(from_l1_block, l1_finalized).await
    }

    async fn delete_stake_tables(&self) -> anyhow::Result<()> {
        self.stored.delete_stake_tables().await
    }

    async fn store_all_validators(
        &self,
        epoch: EpochNumber,
        all_validators: IndexMap<Address, RegisteredValidator<BLSPubKey>>,
    ) -> anyhow::Result<()> {
        self.stored
            .store_all_validators(epoch, all_validators)
            .await
    }

    async fn load_all_validators(
        &self,
        epoch: EpochNumber,
        offset: u64,
        limit: u64,
    ) -> anyhow::Result<Vec<RegisteredValidator<BLSPubKey>>> {
        self.stored.load_all_validators(epoch, offset, limit).await
    }
}
