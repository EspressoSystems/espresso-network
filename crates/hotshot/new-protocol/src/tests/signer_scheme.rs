//! `hotshot_types::signer::Signer` signs with the scheme of the message
//! epoch's stake table, against its public API.
//!
//! The signer reads that stake table from memory only. For an epoch whose
//! stake table is not in memory it signs with BLS, as every key is BLS until a
//! stake table can hold another scheme, and starts no catchup. A message of no
//! epoch signs with the scheme of the genesis stake table. The stake tables
//! here hold BLS keys, so every signature is the BLS signature, and every id is
//! the BLS key.

use std::{num::NonZeroU64, sync::Arc, time::Duration};

use futures::{FutureExt, future::BoxFuture};
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestMetadata},
    membership::{
        TestableMembership, static_committee::StaticStakeTable, strict_membership::StrictMembership,
    },
    node_stake::{TestNodeStakes, gen_node_lists},
    node_types::TestTypes,
    storage_types::TestStorage,
};
use hotshot_types::{
    PeerConfig,
    consensus_signature::ConsensusPrivKey,
    data::{EpochNumber, VidCommitment},
    drb::DrbResult,
    epoch_membership::{EpochMembershipCoordinator, ResidentEpochReadiness},
    signature_key::{BLSPubKey, SchnorrPubKey},
    signer::Signer,
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey, StakeTableEntryType},
    },
    utils::BuilderCommitment,
};
use parking_lot::Mutex;
use vbs::version::Version;

type TestMembership = StrictMembership<TestTypes, StaticStakeTable<BLSPubKey, SchnorrPubKey>>;

const EPOCH_HEIGHT: u64 = 10;

/// The DRB result of the epochs a test registers.
const DRB: DrbResult = [0; 32];

/// Data of the size of a commitment, as consensus signs.
const DATA: &[u8] = &[7; 32];
const OTHER_DATA: &[u8] = &[8; 32];

/// The epochs of [`memberships`] whose stake tables and DRB results are in
/// memory: the first epoch and the one after it, which run on the genesis
/// stake table, and two later epochs with other members.
const LEADER_EPOCHS: [u64; 4] = [1, 2, 3, 4];

/// The epoch of [`memberships`] whose stake table is in memory, but not its
/// DRB result.
const STAKE_TABLE_EPOCH: u64 = 5;

/// Epochs at or after the first epoch whose stake tables [`memberships`] does
/// not hold.
const MISSING_EPOCHS: [u64; 3] = [7, 50, u64::MAX];

/// How long a test lets a catchup that a call started run, before it checks
/// that none did.
const CATCHUP_GRACE: Duration = Duration::from_millis(200);

/// Test node indices of the signers: a member of the genesis stake table, a
/// member of the later stake tables only, and a key in no stake table.
const SIGNERS: [u64; 3] = [3, 12, 99];

/// For each epoch whose stake table is in memory, with or without its DRB
/// result, `sign` makes the signature of the scheme of that stake table, which
/// is BLS here.
#[tokio::test]
async fn sign_for_an_epoch_in_memory_uses_the_scheme_of_its_stake_table() {
    let memberships = memberships().await;

    for i in SIGNERS {
        let (public_key, private_key) = key_pair(i);
        let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

        for epoch in epochs_in_memory() {
            let signature = signer
                .sign(Some(epoch), DATA)
                .unwrap_or_else(|err| panic!("key {i}, epoch {epoch}: the signer signs: {err}"));

            let scheme = memberships.scheme_of(epoch);
            assert_eq!(scheme, SchemeId::Bls, "setup: epoch {epoch} holds BLS keys");
            assert_eq!(
                signature,
                BLSPubKey::sign(&private_key, DATA, scheme).expect("the key signs"),
                "key {i}, epoch {epoch}: the signature of the epoch's scheme"
            );
            assert!(
                public_key.validate(&signature, DATA),
                "key {i}, epoch {epoch}"
            );
            assert!(
                !public_key.validate(&signature, OTHER_DATA),
                "key {i}, epoch {epoch}: not valid over other data"
            );
        }
    }
}

/// An epoch whose stake table is in memory but holds no keys signs with BLS.
#[tokio::test]
async fn sign_for_an_epoch_with_an_empty_stake_table_uses_bls() {
    let empty = EpochNumber::new(3);
    let membership = new_membership(EpochNumber::genesis());
    membership.add_quorum_committee(empty, vec![]);
    membership.add_da_committee(empty, vec![]);
    membership.register_epoch(empty, DRB);
    let memberships = Memberships::new(membership);
    let stake_table = memberships
        .coordinator
        .stake_table_for_epoch(empty)
        .expect("setup: the stake table is in memory");
    assert_eq!(stake_table.stake_table().len(), 0, "setup: no keys");
    let (public_key, private_key) = key_pair(3);
    let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

    let signature = signer
        .sign(Some(empty), DATA)
        .unwrap_or_else(|err| panic!("the signer signs: {err}"));

    assert_eq!(
        signature,
        BLSPubKey::sign(&private_key, DATA, SchemeId::Bls).expect("the key signs")
    );
    assert!(public_key.validate(&signature, DATA));
}

/// For an epoch whose stake table is not in memory, `sign` makes the BLS
/// signature, and the id for that epoch checks it.
#[tokio::test]
async fn sign_for_an_epoch_not_in_memory_signs_with_bls() {
    let memberships = memberships().await;
    let private_key = key_pair(3).1;
    let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

    for epoch in MISSING_EPOCHS.map(EpochNumber::new) {
        for data in [DATA, &[][..]] {
            let signature = signer.sign(Some(epoch), data).expect("the signer signs");

            assert_eq!(
                signature,
                BLSPubKey::sign(&private_key, data, SchemeId::Bls).expect("the key signs"),
                "epoch {epoch}, data {data:?}"
            );
            assert!(
                signer.id(Some(epoch)).validate(&signature, data),
                "epoch {epoch}, data {data:?}"
            );
        }
    }
}

/// `sign` for an epoch whose stake table is not in memory starts no catchup:
/// the catchup seed hook is never called, and the epoch's stake table stays out
/// of memory.
#[tokio::test]
async fn sign_for_an_epoch_not_in_memory_starts_no_catchup() {
    let memberships = memberships().await;
    let signer = Signer::new(key_pair(3).1, memberships.coordinator.clone());

    for epoch in MISSING_EPOCHS.map(EpochNumber::new) {
        let _ = signer.sign(Some(epoch), DATA);

        memberships.assert_no_catchup(epoch).await;
    }
}

/// For an epoch below the first epoch, `sign` makes the BLS signature, and the
/// epoch stays out of memory. Both for epoch 0 of a chain whose first epoch is
/// 1, and for the epochs before a later first epoch.
#[tokio::test]
async fn sign_for_an_epoch_below_the_first_epoch_signs_with_bls() {
    let cases = [
        (EpochNumber::genesis(), vec![0]),
        (EpochNumber::new(5), vec![0, 1, 2, 3, 4]),
    ];
    for (first_epoch, below) in cases {
        let memberships = Memberships::new(new_membership(first_epoch));
        let private_key = key_pair(3).1;
        let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

        for epoch in below.into_iter().map(EpochNumber::new) {
            let signature = signer.sign(Some(epoch), DATA).expect("the signer signs");

            assert_eq!(
                signature,
                BLSPubKey::sign(&private_key, DATA, SchemeId::Bls).expect("the key signs"),
                "first epoch {first_epoch}, epoch {epoch}"
            );
            memberships.assert_no_catchup(epoch).await;
        }
    }
}

/// For a message of no epoch, `sign` makes the signature of the scheme of the
/// genesis stake table, BLS here, also for empty data and when the first
/// epoch comes later.
#[tokio::test]
async fn sign_for_no_epoch_uses_the_scheme_of_the_genesis_stake_table() {
    for first_epoch in [EpochNumber::genesis(), EpochNumber::new(5)] {
        let memberships = Memberships::new(new_membership(first_epoch));
        memberships.assert_genesis_keys_report(SchemeId::Bls);

        for i in SIGNERS {
            let (public_key, private_key) = key_pair(i);
            let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

            for data in [DATA, &[][..]] {
                let signature = signer.sign(None, data).unwrap_or_else(|err| {
                    panic!("first epoch {first_epoch}, key {i}: the signer signs: {err}")
                });

                assert_eq!(
                    signature,
                    BLSPubKey::sign(&private_key, data, SchemeId::Bls).expect("the key signs"),
                    "first epoch {first_epoch}, key {i}, data {data:?}"
                );
                assert!(
                    public_key.validate(&signature, data),
                    "first epoch {first_epoch}, key {i}, data {data:?}"
                );
            }
        }
    }
}

/// With a genesis stake table that holds no keys, a message of no epoch signs
/// with BLS, and the id for no epoch is the BLS key of the private key.
#[tokio::test]
async fn sign_and_id_for_no_epoch_use_bls_when_the_genesis_stake_table_is_empty() {
    for first_epoch in [EpochNumber::genesis(), EpochNumber::new(5)] {
        let membership =
            TestMembership::new(vec![], vec![], key_pair(0).0, EPOCH_HEIGHT, first_epoch);
        let memberships = Memberships::new(membership);
        let genesis = memberships.coordinator.membership().genesis_stake_tables();
        assert_eq!(genesis.stake_table().len(), 0, "setup: no genesis keys");

        for i in SIGNERS {
            let (public_key, private_key) = key_pair(i);
            let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

            for data in [DATA, &[][..]] {
                let signature = signer.sign(None, data).unwrap_or_else(|err| {
                    panic!("first epoch {first_epoch}, key {i}: the signer signs: {err}")
                });

                assert_eq!(
                    signature,
                    BLSPubKey::sign(&private_key, data, SchemeId::Bls).expect("the key signs"),
                    "first epoch {first_epoch}, key {i}, data {data:?}"
                );
                assert!(
                    signer.id(None).validate(&signature, data),
                    "first epoch {first_epoch}, key {i}, data {data:?}"
                );
            }
            assert_eq!(
                *signer.id(None),
                BLSPubKey::from_private(&private_key),
                "first epoch {first_epoch}, key {i}: the BLS key of the private key"
            );
            assert_eq!(
                *signer.id(None),
                public_key,
                "first epoch {first_epoch}, key {i}"
            );
        }
    }
}

/// The id is the BLS key of the private key for no epoch and for every epoch,
/// whether its stake table is in memory or not. Asking for it starts no
/// catchup.
#[tokio::test]
async fn id_is_the_bls_key_in_every_epoch_in_memory_or_not() {
    let memberships = memberships().await;
    let missing: Vec<_> = std::iter::once(0)
        .chain(MISSING_EPOCHS)
        .map(EpochNumber::new)
        .collect();
    let epochs: Vec<_> = std::iter::once(None)
        .chain(epochs_in_memory().into_iter().map(Some))
        .chain(missing.iter().copied().map(Some))
        .collect();

    for i in SIGNERS {
        let (public_key, private_key) = key_pair(i);
        let signer = Signer::new(private_key.clone(), memberships.coordinator.clone());

        for &epoch in &epochs {
            let id = signer.id(epoch);

            assert_eq!(*id, public_key, "key {i}, epoch {epoch:?}");
            assert_eq!(
                *id,
                BLSPubKey::from_private(&private_key),
                "key {i}, epoch {epoch:?}: the BLS key of the private key"
            );
        }
    }
    for epoch in missing {
        memberships.assert_no_catchup(epoch).await;
    }
}

/// What `sign` signs for no epoch, or for an epoch whose stake table is in
/// memory, verifies under the id for the same epoch, and only over the data
/// that was signed.
#[tokio::test]
async fn id_verifies_what_sign_signs_for_the_same_epoch() {
    let memberships = memberships().await;
    let epochs = std::iter::once(None).chain(epochs_in_memory().into_iter().map(Some));

    for epoch in epochs {
        for i in SIGNERS {
            let signer = Signer::new(key_pair(i).1, memberships.coordinator.clone());

            let signature = signer
                .sign(epoch, DATA)
                .unwrap_or_else(|err| panic!("key {i}, epoch {epoch:?}: the signer signs: {err}"));

            let id = signer.id(epoch);
            assert!(id.validate(&signature, DATA), "key {i}, epoch {epoch:?}");
            assert!(
                !id.validate(&signature, OTHER_DATA),
                "key {i}, epoch {epoch:?}: not valid over other data"
            );
        }
    }
}

/// `scheme` reports the scheme of the stake table of an epoch in memory, and
/// of the genesis stake table for no epoch, both BLS here. For an epoch whose
/// stake table is not in memory it reports BLS and starts no catchup.
#[tokio::test]
async fn scheme_reads_memory_and_is_bls_for_an_epoch_not_in_memory() {
    let memberships = memberships().await;
    let signer = Signer::new(key_pair(3).1, memberships.coordinator.clone());

    memberships.assert_genesis_keys_report(SchemeId::Bls);
    assert_eq!(signer.scheme(None), SchemeId::Bls);
    for epoch in epochs_in_memory() {
        assert_eq!(
            signer.scheme(Some(epoch)),
            memberships.scheme_of(epoch),
            "epoch {epoch}"
        );
    }
    let missing = std::iter::once(0)
        .chain(MISSING_EPOCHS)
        .map(EpochNumber::new);
    for epoch in missing {
        assert_eq!(signer.scheme(Some(epoch)), SchemeId::Bls, "epoch {epoch}");
        memberships.assert_no_catchup(epoch).await;
    }
}

/// A coordinator over a test membership, which records each catchup that
/// starts on it.
struct Memberships {
    coordinator: EpochMembershipCoordinator<TestTypes>,
    /// The target epoch of each catchup that reached the catchup seed hook.
    catchups: Arc<Mutex<Vec<EpochNumber>>>,
}

impl Memberships {
    /// A coordinator over `membership`, with a catchup seed hook that records
    /// the target epoch and puts its stake table in memory. So a catchup that
    /// starts for an epoch far enough above the epochs in memory shows twice:
    /// in [`Self::catchups`], and in the epoch's readiness.
    fn new(membership: TestMembership) -> Self {
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            NonZeroU64::new(EPOCH_HEIGHT).expect("a non-zero epoch height"),
            &TestStorage::<TestTypes>::default(),
        );
        let catchups = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&catchups);
        coordinator.set_catchup_seed(Arc::new(
            move |target: EpochNumber,
                  _start: EpochNumber,
                  coordinator: EpochMembershipCoordinator<TestTypes>|
                  -> BoxFuture<'static, anyhow::Result<EpochNumber>> {
                seen.lock().push(target);
                for epoch in [target - 2, target - 1, target] {
                    coordinator.membership().register_epoch(epoch, DRB);
                }
                async move { Ok(target) }.boxed()
            },
        ));
        Self {
            coordinator,
            catchups,
        }
    }

    /// The scheme of the stake table of `epoch`, which is in memory.
    fn scheme_of(&self, epoch: EpochNumber) -> SchemeId {
        self.coordinator
            .stake_table_for_epoch(epoch)
            .unwrap_or_else(|err| panic!("setup: epoch {epoch} is in memory: {err}"))
            .signature_scheme()
    }

    /// Asserts that every key of the genesis stake tables reports `scheme`.
    fn assert_genesis_keys_report(&self, scheme: SchemeId) {
        let genesis = self.coordinator.membership().genesis_stake_tables();
        assert_ne!(genesis.stake_table().len(), 0, "setup: genesis keys");
        for peer in genesis.stake_table().chain(genesis.da_stake_table()) {
            let key = peer.stake_table_entry.public_key();
            assert_eq!(key.scheme(), scheme, "setup: genesis key {key}");
        }
    }

    /// Lets any catchup that started run, then asserts that none started and
    /// that the stake table of `epoch` is still not in memory.
    async fn assert_no_catchup(&self, epoch: EpochNumber) {
        tokio::time::sleep(CATCHUP_GRACE).await;

        let catchups = self.catchups.lock().clone();
        assert!(
            catchups.is_empty(),
            "epoch {epoch}: catchup started for {catchups:?}"
        );
        assert_eq!(
            self.coordinator.resident_readiness(epoch),
            ResidentEpochReadiness::Unavailable,
            "epoch {epoch}: its stake table is not in memory"
        );
    }
}

/// Memberships with first epoch 1 that hold the stake tables of
/// [`LEADER_EPOCHS`] with their DRB results, and of [`STAKE_TABLE_EPOCH`]
/// without it. From epoch 3 on, the stake tables hold other test nodes than
/// the genesis members.
async fn memberships() -> Memberships {
    let nodes = nodes();
    let membership = new_membership(EpochNumber::genesis());
    let later = EpochNumber::new(3);
    membership.add_quorum_committee(later, nodes[10..16].to_vec());
    membership.add_da_committee(later, nodes[12..15].to_vec());
    for epoch in [3, 4] {
        membership.register_epoch(EpochNumber::new(epoch), DRB);
    }
    let memberships = Memberships::new(membership);
    memberships
        .coordinator
        .add_epoch_root(epoch_root_header(STAKE_TABLE_EPOCH))
        .await
        .expect("setup: the epoch root registers");

    let readiness = |epoch| memberships.coordinator.resident_readiness(epoch);
    for epoch in LEADER_EPOCHS.map(EpochNumber::new) {
        assert_eq!(readiness(epoch), ResidentEpochReadiness::Leader, "{epoch}");
    }
    let stake_table_epoch = EpochNumber::new(STAKE_TABLE_EPOCH);
    assert_eq!(
        readiness(stake_table_epoch),
        ResidentEpochReadiness::StakeTable,
        "setup: epoch {stake_table_epoch}"
    );
    for epoch in std::iter::once(0)
        .chain(MISSING_EPOCHS)
        .map(EpochNumber::new)
    {
        assert_eq!(
            readiness(epoch),
            ResidentEpochReadiness::Unavailable,
            "setup: epoch {epoch}"
        );
    }
    memberships
}

/// The epochs whose stake tables [`memberships`] holds.
fn epochs_in_memory() -> Vec<EpochNumber> {
    LEADER_EPOCHS
        .into_iter()
        .chain([STAKE_TABLE_EPOCH])
        .map(EpochNumber::new)
        .collect()
}

/// A header at the end of epoch `epoch - 2`, the epoch root that puts the
/// stake table of `epoch` in memory.
fn epoch_root_header(epoch: u64) -> TestBlockHeader {
    TestBlockHeader {
        block_number: (epoch - 2) * EPOCH_HEIGHT,
        payload_commitment: VidCommitment::default(),
        builder_commitment: BuilderCommitment::from_bytes([]),
        metadata: TestMetadata {
            num_transactions: 0,
        },
        timestamp: 0,
        timestamp_millis: 0,
        random: 0,
        version: Version { major: 0, minor: 1 },
        parent_leaf_commitment: [0; 32],
    }
}

/// A membership whose genesis members are the first ten test nodes.
fn new_membership(first_epoch: EpochNumber) -> TestMembership {
    let members = nodes()[..10].to_vec();
    let (public_key, _) = key_pair(0);
    TestMembership::new(
        members.clone(),
        members,
        public_key,
        EPOCH_HEIGHT,
        first_epoch,
    )
}

/// Twenty test nodes, whose keys are BLS. Node `i` has the key pair
/// [`key_pair`]`(i)`.
fn nodes() -> Vec<PeerConfig<TestTypes>> {
    gen_node_lists(20, 20, &TestNodeStakes::default()).0
}

/// The key pair of the test node with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}
