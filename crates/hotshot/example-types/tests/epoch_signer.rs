//! `Signer::for_epoch`: a signer bound to the scheme of one epoch, read once.
//!
//! A message names the node's key and carries its signature. Both must be of one scheme, or peers
//! reject the message. So the key and the signature of a message come from one `EpochSigner`,
//! which reads the scheme once and keeps it, also when the membership learns more in between.
//!
//! The memberships switch from the BLS keys of their validators to their SLH-DSA keys at
//! [`SWITCH_EPOCH`].

use std::num::NonZeroU64;

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, peer_config, switching_membership},
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusSignature},
    data::EpochNumber,
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    signer::Signer,
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Coordinator = EpochMembershipCoordinator<TestTypesDualKey>;

/// The seed of the quorum validators.
const SEED: [u8; 32] = [9; 32];
/// The stakes of the quorum validators, by index.
const STAKES: [u64; 4] = [300, 100, 400, 200];
/// The indices of the quorum validators in the DA committee, in DA order.
const DA_INDICES: [usize; 2] = [3, 1];
const EPOCH_HEIGHT: u64 = 10;
/// The first epoch. It and the epoch after it hold stake tables from the start.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(3);
/// The epoch from which the stake tables hold SLH-DSA keys.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(6);
/// An epoch above [`SWITCH_EPOCH`] that no test registers before it binds a signer to it.
const UNLOADED_SLH_DSA_EPOCH: EpochNumber = EpochNumber::new(8);
const DATA: &[u8] = b"a consensus message";

/// An epoch, or no epoch, to bind a signer to, and the scheme it must be bound to under
/// [`switched_membership`].
struct Case {
    name: &'static str,
    epoch: Option<EpochNumber>,
    /// Whether the stake table of `epoch` is in memory. Unused for no epoch.
    in_memory: bool,
    scheme: SchemeId,
}

/// `for_epoch(e).scheme()` is the scheme `Signer::scheme(e)` gives: that of a stake table in
/// memory, the first SLH-DSA epoch's rule for an epoch not in memory, the genesis table's for none.
#[test]
fn epoch_signer_is_bound_to_the_scheme_the_signer_gives_for_the_epoch() {
    let coordinator = coordinator(switched_membership());
    let signer = Signer::new(quorum()[2].private_key.clone(), coordinator.clone());

    for case in cases() {
        assert_setup(&coordinator, &case);
        assert_eq!(
            signer.scheme(case.epoch),
            case.scheme,
            "setup: {}: the scheme of the signer",
            case.name
        );

        let epoch_signer = signer.for_epoch(case.epoch);

        assert_eq!(epoch_signer.scheme(), case.scheme, "{}", case.name);
    }
}

/// The key of an `EpochSigner` is the node's key of the bound scheme, and it validates what the
/// `EpochSigner` signs, which is a signature of the bound scheme.
#[test]
fn epoch_signer_id_validates_what_it_signs_with_the_bound_scheme() {
    let coordinator = coordinator(switched_membership());
    let validator = &quorum()[2];
    let signer = Signer::new(validator.private_key.clone(), coordinator.clone());

    for case in cases() {
        assert_setup(&coordinator, &case);
        let epoch_signer = signer.for_epoch(case.epoch);

        assert_eq!(
            *epoch_signer.id(),
            form_key(validator, case.scheme),
            "{}: the key",
            case.name
        );
        let signature = epoch_signer
            .sign(DATA)
            .unwrap_or_else(|err| panic!("{}: the signer signs: {err}", case.name));
        assert_eq!(
            signature_scheme(&signature),
            Some(case.scheme),
            "{}: the scheme of {signature:?}",
            case.name
        );
        assert!(
            epoch_signer.id().validate(&signature, DATA),
            "{}: the key validates the signature",
            case.name
        );
    }
}

/// Bound to SLH-DSA, `sign_or_placeholder` gives the placeholder signature, for an epoch in memory
/// and for one that is not.
#[test]
fn epoch_signer_sign_or_placeholder_is_the_placeholder_when_bound_to_slh_dsa() {
    let coordinator = coordinator(switched_membership());
    let signer = Signer::new(quorum()[2].private_key.clone(), coordinator.clone());

    for case in cases().filter(|case| case.scheme == SchemeId::SlhDsa) {
        assert_setup(&coordinator, &case);
        let epoch_signer = signer.for_epoch(case.epoch);

        let signature = epoch_signer
            .sign_or_placeholder(DATA)
            .unwrap_or_else(|err| panic!("{}: the placeholder: {err}", case.name));

        assert_eq!(
            signature,
            ConsensusPubKey::placeholder_signature(),
            "{}",
            case.name
        );
    }
}

/// Bound to BLS, `sign_or_placeholder` gives the BLS signature that `sign` gives, and the key of
/// the `EpochSigner` validates it.
#[test]
fn epoch_signer_sign_or_placeholder_is_the_bls_signature_of_sign_when_bound_to_bls() {
    let coordinator = coordinator(switched_membership());
    let signer = Signer::new(quorum()[2].private_key.clone(), coordinator.clone());

    for case in cases().filter(|case| case.scheme == SchemeId::Bls) {
        assert_setup(&coordinator, &case);
        let epoch_signer = signer.for_epoch(case.epoch);

        let signature = epoch_signer
            .sign_or_placeholder(DATA)
            .unwrap_or_else(|err| panic!("{}: a signature: {err}", case.name));

        assert!(
            matches!(signature, ConsensusSignature::Bls(_)),
            "{}: {signature:?}",
            case.name
        );
        assert_eq!(
            signature,
            epoch_signer
                .sign(DATA)
                .unwrap_or_else(|err| panic!("{}: the signer signs: {err}", case.name)),
            "{}: the signature of sign",
            case.name
        );
        assert!(
            epoch_signer.id().validate(&signature, DATA),
            "{}: the key validates the signature",
            case.name
        );
    }
}

/// An `EpochSigner` bound to BLS for an epoch not in memory stays bound to BLS after the
/// membership learns an SLH-DSA epoch at or below it: its key and its signature stay BLS.
#[test]
fn epoch_signer_keeps_its_scheme_when_the_membership_learns_an_slh_dsa_epoch() {
    let validator = &quorum()[2];
    let epoch = UNLOADED_SLH_DSA_EPOCH;

    // The membership learns the switch epoch below `epoch`, or `epoch` itself.
    for learned in [SWITCH_EPOCH, epoch] {
        let coordinator = coordinator(membership(SWITCH_EPOCH));
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        assert_eq!(
            coordinator.membership().first_slh_dsa_epoch(),
            None,
            "setup: the membership knows no SLH-DSA epoch"
        );
        assert_not_in_memory(&coordinator, epoch);
        assert_eq!(
            signer.scheme(Some(epoch)),
            SchemeId::Bls,
            "setup: the signer signs epoch {epoch} with BLS"
        );

        let epoch_signer = signer.for_epoch(Some(epoch));
        coordinator
            .membership()
            .register_epoch(learned, INITIAL_DRB_RESULT);

        assert_eq!(
            signer.scheme(Some(epoch)),
            SchemeId::SlhDsa,
            "setup: after epoch {learned} is registered, the signer signs epoch {epoch} with \
             SLH-DSA"
        );
        assert_eq!(
            epoch_signer.scheme(),
            SchemeId::Bls,
            "epoch {learned} learned: the bound scheme"
        );
        assert_eq!(
            *epoch_signer.id(),
            form_key(validator, SchemeId::Bls),
            "epoch {learned} learned: the key"
        );
        let signature = epoch_signer
            .sign(DATA)
            .unwrap_or_else(|err| panic!("epoch {learned} learned: the signer signs: {err}"));
        assert!(
            matches!(signature, ConsensusSignature::Bls(_)),
            "epoch {learned} learned: {signature:?}"
        );
        assert!(
            epoch_signer.id().validate(&signature, DATA),
            "epoch {learned} learned: the key validates the signature"
        );
    }
}

/// Bound to SLH-DSA, a node whose private key holds no SLH-DSA secret names its BLS key, cannot
/// sign, and still gets the placeholder from `sign_or_placeholder`.
#[test]
fn epoch_signer_bound_to_slh_dsa_without_an_slh_dsa_secret_names_the_bls_key_and_cannot_sign() {
    let coordinator = coordinator(switched_membership());
    let validator = &quorum()[2];
    let bls_only = ConsensusPrivKey::from(validator.private_key.bls().clone());
    let signer = Signer::new(bls_only, coordinator.clone());

    for case in cases().filter(|case| case.scheme == SchemeId::SlhDsa) {
        assert_setup(&coordinator, &case);
        let epoch_signer = signer.for_epoch(case.epoch);

        assert_eq!(epoch_signer.scheme(), SchemeId::SlhDsa, "{}", case.name);
        assert_eq!(
            *epoch_signer.id(),
            form_key(validator, SchemeId::Bls),
            "{}: the key",
            case.name
        );
        assert!(
            epoch_signer.sign(DATA).is_err(),
            "{}: a key without an SLH-DSA secret cannot sign with SLH-DSA",
            case.name
        );
        assert_eq!(
            epoch_signer
                .sign_or_placeholder(DATA)
                .unwrap_or_else(|err| panic!("{}: the placeholder: {err}", case.name)),
            ConsensusPubKey::placeholder_signature(),
            "{}: the placeholder",
            case.name
        );
    }
}

/// The epochs a signer is bound to under [`switched_membership`], with the scheme of each.
fn cases() -> impl Iterator<Item = Case> {
    [
        Case {
            name: "epoch 3, in memory, BLS",
            epoch: Some(FIRST_EPOCH),
            in_memory: true,
            scheme: SchemeId::Bls,
        },
        Case {
            name: "epoch 6, in memory, SLH-DSA",
            epoch: Some(SWITCH_EPOCH),
            in_memory: true,
            scheme: SchemeId::SlhDsa,
        },
        Case {
            name: "epoch 8, not in memory, above the first SLH-DSA epoch",
            epoch: Some(UNLOADED_SLH_DSA_EPOCH),
            in_memory: false,
            scheme: SchemeId::SlhDsa,
        },
        Case {
            name: "epoch 50, not in memory, above the first SLH-DSA epoch",
            epoch: Some(EpochNumber::new(50)),
            in_memory: false,
            scheme: SchemeId::SlhDsa,
        },
        Case {
            name: "epoch 5, not in memory, below the first SLH-DSA epoch",
            epoch: Some(SWITCH_EPOCH - 1),
            in_memory: false,
            scheme: SchemeId::Bls,
        },
        Case {
            name: "no epoch, BLS genesis stake table",
            epoch: None,
            in_memory: false,
            scheme: SchemeId::Bls,
        },
    ]
    .into_iter()
}

/// Four quorum validators of [`SEED`] with [`STAKES`].
fn quorum() -> Vec<Validator> {
    (0..STAKES.len())
        .map(|index| {
            dual_key_validator(
                SEED,
                index as u64,
                U256::from(STAKES[index]),
                DA_INDICES.contains(&index),
            )
        })
        .collect()
}

/// A membership of [`quorum`] that switches to SLH-DSA keys at `switch_epoch`. Only the first
/// two epochs hold stake tables.
fn membership(switch_epoch: EpochNumber) -> DualKeyMembership {
    let quorum = quorum();
    let da = DA_INDICES.map(|index| quorum[index].clone()).to_vec();
    switching_membership(&quorum, &da, EPOCH_HEIGHT, FIRST_EPOCH, switch_epoch)
}

/// A membership that switches at [`SWITCH_EPOCH`], with that epoch registered: its first SLH-DSA
/// epoch is [`SWITCH_EPOCH`].
fn switched_membership() -> DualKeyMembership {
    let membership = membership(SWITCH_EPOCH);
    membership.register_epoch(SWITCH_EPOCH, INITIAL_DRB_RESULT);
    membership
}

fn coordinator(membership: DualKeyMembership) -> Coordinator {
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

/// Checks that the stake table of the case's epoch is in memory exactly when the case says so,
/// and that the membership's first SLH-DSA epoch is [`SWITCH_EPOCH`].
fn assert_setup(coordinator: &Coordinator, case: &Case) {
    assert_eq!(
        coordinator.membership().first_slh_dsa_epoch(),
        Some(SWITCH_EPOCH),
        "setup: {}: the first SLH-DSA epoch",
        case.name
    );
    if let Some(epoch) = case.epoch {
        assert_eq!(
            coordinator.membership().snapshot(epoch).is_some(),
            case.in_memory,
            "setup: {}: whether the stake table is in memory",
            case.name
        );
    }
}

fn assert_not_in_memory(coordinator: &Coordinator, epoch: EpochNumber) {
    assert!(
        coordinator.membership().snapshot(epoch).is_none(),
        "setup: epoch {epoch} is not in memory"
    );
}

/// The scheme of `signature`, if it is a signature of one scheme.
fn signature_scheme(signature: &ConsensusSignature) -> Option<SchemeId> {
    match signature {
        ConsensusSignature::Bls(_) => Some(SchemeId::Bls),
        ConsensusSignature::SlhDsa(_) => Some(SchemeId::SlhDsa),
        ConsensusSignature::Dual(..) | ConsensusSignature::Placeholder => None,
    }
}

/// The key that names `validator` in a stake table of `scheme`.
fn form_key(validator: &Validator, scheme: SchemeId) -> ConsensusPubKey {
    peer_config(validator, scheme).stake_table_entry.stake_key
}
