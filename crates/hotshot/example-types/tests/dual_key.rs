//! Test validators whose keys have a BLS form and an SLH-DSA form, and the
//! membership that switches a network from the BLS form to the SLH-DSA form at
//! an epoch.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    num::NonZeroU64,
};

use alloy::primitives::U256;
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, peer_config, switching_membership},
    node_types::{TestTypes, TestTypesDualKey},
    storage_types::TestStorage,
};
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    addr::NetAddr,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusQc, ConsensusSignature},
    data::{EpochNumber, ViewNumber},
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    signature_key::BLSPubKey,
    signer::Signer,
    traits::{
        election::{Membership, MembershipSnapshot},
        signature_key::{SchemeId, SignatureKey},
    },
    x25519::Keypair,
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Peer = PeerConfig<TestTypesDualKey>;

/// The seed of the quorum validators.
const SEED: [u8; 32] = [7; 32];
/// The stakes of the quorum validators, by index: distinct, and in no order.
const STAKES: [u64; 4] = [300, 100, 400, 200];
/// The indices of the quorum validators in the DA committee, in DA order.
const DA_INDICES: [usize; 2] = [3, 1];
/// A threshold the quorum's 1000 stake meets. The certificate tests collect all
/// four signatures: thresholds and certificates of the wrong form are tested in
/// hotshot-types.
const THRESHOLD: u64 = 700;
const EPOCH_HEIGHT: u64 = 10;
const FIRST_EPOCH: EpochNumber = EpochNumber::new(3);
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(5);
/// The last epoch the tests register: two past the switch.
const LAST_EPOCH: EpochNumber = EpochNumber::new(7);
const DATA: &[u8] = b"a consensus message";
/// What a certificate signs: a commitment of 32 bytes, the only length the
/// BLS certificate check takes.
const COMMITMENT: &[u8] = &[0x5a; 32];

/// The same arguments give the same validator config.
#[test]
fn dual_key_validator_is_deterministic() {
    let first = dual_key_validator(SEED, 2, U256::from(500), true);
    let second = dual_key_validator(SEED, 2, U256::from(500), true);

    assert_eq!(first.public_key, second.public_key);
    assert_eq!(first.private_key, second.private_key);
    assert!(first.state_public_key == second.state_public_key);
    assert!(first.state_private_key == second.state_private_key);
}

/// The public key is the BLS key, and the BLS secret is the one a `TestTypes`
/// node of the same seed and index has.
#[test]
fn dual_key_validator_has_the_bls_key_of_a_test_types_node() {
    for (seed, index) in [(SEED, 0), (SEED, 3), ([8; 32], 1)] {
        let validator = dual_key_validator(seed, index, U256::from(100), false);
        let (bls_key, bls_private_key) = BLSPubKey::generated_from_seed_indexed(seed, index);
        let test_types =
            ValidatorConfig::<TestTypes>::generated_from_seed_indexed(seed, index, U256::ONE, true);

        assert_eq!(validator.public_key, ConsensusPubKey::Bls(bls_key));
        assert_eq!(
            validator.public_key,
            ConsensusPubKey::Bls(test_types.public_key)
        );
        assert_eq!(validator.private_key.bls(), bls_private_key.bls());
        assert_eq!(validator.private_key.bls(), test_types.private_key.bls());
    }
}

/// The private key holds an SLH-DSA secret.
#[test]
fn dual_key_validator_holds_an_slh_dsa_secret() {
    for index in 0..4 {
        let validator = dual_key_validator(SEED, index, U256::from(100), false);
        assert!(validator.private_key.slh_dsa().is_some(), "index {index}");
    }
}

/// Stake and DA flag are the given ones, the state key pair is a `TestTypes`
/// node's, and there is no connect info.
#[test]
fn dual_key_validator_keeps_stake_da_flag_and_test_state_keys() {
    for (index, stake, is_da) in [(0, 123, true), (1, 456, false)] {
        let validator = dual_key_validator(SEED, index, U256::from(stake), is_da);
        let test_types = ValidatorConfig::<TestTypes>::generated_from_seed_indexed(
            SEED,
            index,
            U256::from(stake),
            is_da,
        );

        assert_eq!(validator.stake_value, U256::from(stake), "index {index}");
        assert_eq!(validator.is_da, is_da, "index {index}");
        assert!(
            validator.state_public_key == test_types.state_public_key,
            "index {index}: state public key"
        );
        assert!(
            validator.state_private_key == test_types.state_private_key,
            "index {index}: state private key"
        );
        assert!(validator.x25519_keypair.is_none(), "index {index}");
        assert!(validator.p2p_addr.is_none(), "index {index}");
    }
}

/// SLH-DSA keys differ between the indices of one seed and between the seeds
/// of one index.
#[test]
fn slh_dsa_keys_differ_between_indices_and_seeds() {
    let by_index: BTreeSet<_> = (0..4)
        .map(|index| slh_dsa_key(&dual_key_validator(SEED, index, U256::ONE, false)))
        .collect();
    assert_eq!(by_index.len(), 4, "keys of indices 0 to 3 of one seed");

    for index in [0, 1] {
        let first = slh_dsa_key(&dual_key_validator([7; 32], index, U256::ONE, false));
        let second = slh_dsa_key(&dual_key_validator([8; 32], index, U256::ONE, false));
        assert_ne!(first, second, "keys of index {index} of two seeds");
    }
}

/// The SLH-DSA form validates an SLH-DSA signature, and the BLS form rejects
/// it.
#[test]
fn slh_dsa_form_signs_and_its_bls_form_rejects_the_signature() {
    let validator = dual_key_validator(SEED, 1, U256::from(100), false);
    let slh_dsa_form = ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa);
    assert!(
        matches!(slh_dsa_form, Some(ConsensusPubKey::SlhDsa(_))),
        "SLH-DSA form: {slh_dsa_form:?}"
    );
    let slh_dsa_form = slh_dsa_form.unwrap();

    let signature = ConsensusPubKey::sign(&validator.private_key, DATA, SchemeId::SlhDsa)
        .expect("an SLH-DSA signature");

    assert!(matches!(signature, ConsensusSignature::SlhDsa(_)));
    assert!(slh_dsa_form.validate(&signature, DATA));
    assert!(!validator.public_key.validate(&signature, DATA));
}

/// The BLS form validates a BLS signature, and the SLH-DSA form rejects it.
#[test]
fn bls_form_signs_and_its_slh_dsa_form_rejects_the_signature() {
    let validator = dual_key_validator(SEED, 1, U256::from(100), false);

    let signature = ConsensusPubKey::sign(&validator.private_key, DATA, SchemeId::Bls)
        .expect("a BLS signature");

    assert!(matches!(signature, ConsensusSignature::Bls(_)));
    assert!(validator.public_key.validate(&signature, DATA));
    assert!(!slh_dsa_key(&validator).validate(&signature, DATA));
}

/// The BLS peer config is the validator's public config.
#[test]
fn bls_peer_config_is_the_public_config() {
    for validator in [
        dual_key_validator(SEED, 0, U256::from(300), true),
        with_connect_info(dual_key_validator(SEED, 1, U256::from(100), false)),
    ] {
        assert_eq!(
            peer_config(&validator, SchemeId::Bls),
            validator.public_config()
        );
    }
}

/// The SLH-DSA peer config names the SLH-DSA key with the validator's stake,
/// and keeps the state key and connect info of the public config.
#[test]
fn slh_dsa_peer_config_names_the_slh_dsa_key_with_the_validators_stake() {
    for validator in [
        dual_key_validator(SEED, 0, U256::from(300), true),
        with_connect_info(dual_key_validator(SEED, 1, U256::from(100), false)),
    ] {
        let public = validator.public_config();
        let peer = peer_config(&validator, SchemeId::SlhDsa);

        assert_eq!(peer.stake_table_entry.stake_key, slh_dsa_key(&validator));
        assert_eq!(peer.stake_table_entry.stake_amount, validator.stake_value);
        assert!(peer.state_ver_key == public.state_ver_key, "state key");
        assert_eq!(peer.connect_info, public.connect_info);
    }
}

/// The SLH-DSA peer config of a validator without an SLH-DSA secret panics.
#[test]
#[should_panic(expected = "SLH-DSA secret")]
fn slh_dsa_peer_config_of_a_validator_without_an_slh_dsa_secret_panics() {
    let validator =
        ValidatorConfig::<TestTypesDualKey>::generated_from_seed_indexed(SEED, 0, U256::ONE, true);
    peer_config(&validator, SchemeId::SlhDsa);
}

/// The genesis stake tables are the BLS form of the quorum and DA members, in
/// order.
#[test]
fn genesis_stake_tables_are_the_bls_form_of_the_members() {
    let (quorum, da) = members();
    let membership = new_membership(&quorum, &da, SWITCH_EPOCH);

    let genesis = membership.genesis_stake_tables();
    let stake_table: Vec<_> = genesis.stake_table().cloned().collect();
    let da_stake_table: Vec<_> = genesis.da_stake_table().cloned().collect();
    assert_eq!(stake_table, forms(&quorum, SchemeId::Bls));
    assert_eq!(da_stake_table, forms(&da, SchemeId::Bls));
}

/// At the start only the first epoch and the next one have snapshots; another
/// epoch has one once it is registered.
#[test]
fn only_the_first_epoch_and_the_next_have_snapshots_at_the_start() {
    let (quorum, da) = members();
    let membership = new_membership(&quorum, &da, SWITCH_EPOCH);

    assert_eq!(membership.first_epoch(), FIRST_EPOCH);
    assert_eq!(membership.highest_known_epoch(), Some(FIRST_EPOCH + 1));
    for epoch in [FIRST_EPOCH, FIRST_EPOCH + 1] {
        assert!(membership.snapshot(epoch).is_some(), "epoch {epoch}");
    }
    for epoch in [0, 2, 5, 6].map(EpochNumber::new) {
        assert!(membership.snapshot(epoch).is_none(), "epoch {epoch}");
    }

    membership.register_epoch(SWITCH_EPOCH, INITIAL_DRB_RESULT);
    assert!(membership.snapshot(SWITCH_EPOCH).is_some());
}

/// The stake tables and committees are of the BLS form before the switch
/// epoch, and of the SLH-DSA form from it on.
#[test]
fn stake_tables_switch_from_bls_to_slh_dsa_form_at_the_switch_epoch() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);

    for epoch in epochs() {
        assert_tables_of_form(
            &membership,
            epoch,
            &quorum,
            &da,
            scheme_of(epoch, SWITCH_EPOCH),
        );
    }
}

/// The leader of a view is the same validator in both forms, named by its key
/// of the epoch's form.
#[test]
fn leader_of_a_view_is_the_same_validator_in_both_forms() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);

    for epoch in epochs() {
        let snapshot = snapshot(&membership, epoch);
        let scheme = scheme_of(epoch, SWITCH_EPOCH);
        for view in 0..2 * quorum.len() as u64 {
            let leader = snapshot
                .lookup_leader(ViewNumber::new(view))
                .unwrap_or_else(|err| panic!("epoch {epoch}, view {view}: {err}"));
            let expected = form_key(&quorum[view as usize % quorum.len()], scheme);
            assert_eq!(leader, expected, "epoch {epoch}, view {view}");
        }
    }
}

/// A validator's stake and DA stake are on its BLS key before the switch epoch
/// and on its SLH-DSA key from it on.
#[test]
fn stake_moves_from_the_bls_key_to_the_slh_dsa_key_at_the_switch_epoch() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);

    for epoch in epochs() {
        let snapshot = snapshot(&membership, epoch);
        let active = scheme_of(epoch, SWITCH_EPOCH);
        let inactive = other_scheme(active);
        for (index, validator) in quorum.iter().enumerate() {
            let label = format!("epoch {epoch}, validator {index}");
            let active_key = form_key(validator, active);
            let inactive_key = form_key(validator, inactive);

            assert_eq!(
                stake_of(snapshot.stake(&active_key)),
                Some(validator.stake_value),
                "{label}: stake of the {active:?} key"
            );
            assert!(snapshot.has_stake(&active_key), "{label}");
            assert_eq!(snapshot.stake(&inactive_key), None, "{label}");
            assert!(!snapshot.has_stake(&inactive_key), "{label}");

            let da_stake = DA_INDICES.contains(&index).then_some(validator.stake_value);
            assert_eq!(
                stake_of(snapshot.da_stake(&active_key)),
                da_stake,
                "{label}: DA stake of the {active:?} key"
            );
            assert_eq!(
                snapshot.has_da_stake(&active_key),
                da_stake.is_some(),
                "{label}"
            );
            assert_eq!(snapshot.da_stake(&inactive_key), None, "{label}");
            assert!(!snapshot.has_da_stake(&inactive_key), "{label}");
        }
    }
}

/// A switch at the first epoch makes every epoch SLH-DSA, and the genesis
/// stake tables stay BLS.
#[test]
fn switch_at_the_first_epoch_makes_every_epoch_slh_dsa_and_keeps_genesis_bls() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, FIRST_EPOCH);

    for epoch in epochs() {
        assert_tables_of_form(&membership, epoch, &quorum, &da, SchemeId::SlhDsa);
    }
    let genesis = membership.genesis_stake_tables();
    let stake_table: Vec<_> = genesis.stake_table().cloned().collect();
    let da_stake_table: Vec<_> = genesis.da_stake_table().cloned().collect();
    assert_eq!(stake_table, forms(&quorum, SchemeId::Bls));
    assert_eq!(da_stake_table, forms(&da, SchemeId::Bls));
}

/// A switch past every registered epoch keeps every epoch BLS.
#[test]
fn switch_past_every_registered_epoch_keeps_every_epoch_bls() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, EpochNumber::new(1000));

    for epoch in epochs() {
        assert_tables_of_form(&membership, epoch, &quorum, &da, SchemeId::Bls);
    }
}

/// Through the coordinator, an epoch signs with BLS before the switch epoch and
/// with SLH-DSA from it on: the scheme of every key in its stake tables.
#[test]
fn every_epoch_signs_with_the_scheme_of_its_stake_table_keys() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));

    for epoch in epochs() {
        let membership = coordinator
            .membership_for_epoch(epoch)
            .unwrap_or_else(|err| panic!("epoch {epoch} has a randomized stake table: {err}"));
        let expected = scheme_of(epoch, SWITCH_EPOCH);
        assert_eq!(membership.signature_scheme(), expected, "epoch {epoch}");

        assert_ne!(membership.stake_table().len(), 0, "epoch {epoch}: stake");
        assert_ne!(membership.da_stake_table().len(), 0, "epoch {epoch}: DA");
        for peer in membership.stake_table().chain(membership.da_stake_table()) {
            let key = peer.stake_table_entry.stake_key;
            assert_eq!(key.scheme(), expected, "epoch {epoch}: key {key}");
        }
    }
}

/// A signer's key for no epoch is its BLS key, as the genesis stake tables are
/// BLS.
#[test]
fn signer_id_without_epoch_is_the_bls_key() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));

    for (index, validator) in quorum.iter().enumerate() {
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        assert_eq!(
            *signer.id(None),
            form_key(validator, SchemeId::Bls),
            "validator {index}"
        );
    }
}

/// A signer's key for an epoch is of the form of that epoch's stake table.
#[test]
fn signer_id_follows_the_form_of_the_epochs_stake_table() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));

    for (index, validator) in quorum.iter().enumerate() {
        let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
        for epoch in epochs() {
            assert_eq!(
                *signer.id(Some(epoch)),
                form_key(validator, scheme_of(epoch, SWITCH_EPOCH)),
                "validator {index}, epoch {epoch}"
            );
        }
    }
}

/// From the switch epoch on a signer signs with SLH-DSA: its key for the epoch
/// validates the signature and its BLS key rejects it.
#[test]
fn signer_signs_with_slh_dsa_from_the_switch_epoch() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));
    let validator = &quorum[2];
    let signer = Signer::new(validator.private_key.clone(), coordinator);

    for epoch in [SWITCH_EPOCH, LAST_EPOCH] {
        let signature = signer.sign(Some(epoch), DATA).expect("a signature");
        assert!(
            matches!(signature, ConsensusSignature::SlhDsa(_)),
            "epoch {epoch}"
        );
        assert!(
            signer.id(Some(epoch)).validate(&signature, DATA),
            "epoch {epoch}"
        );
        assert!(
            !form_key(validator, SchemeId::Bls).validate(&signature, DATA),
            "epoch {epoch}"
        );
    }
}

/// Before the switch epoch a signer signs with BLS, and its key for the epoch
/// validates the signature.
#[test]
fn signer_signs_with_bls_before_the_switch_epoch() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));
    let validator = &quorum[2];
    let signer = Signer::new(validator.private_key.clone(), coordinator);

    for epoch in [FIRST_EPOCH, SWITCH_EPOCH - 1] {
        let signature = signer.sign(Some(epoch), DATA).expect("a signature");
        assert!(
            matches!(signature, ConsensusSignature::Bls(_)),
            "epoch {epoch}"
        );
        assert!(
            signer.id(Some(epoch)).validate(&signature, DATA),
            "epoch {epoch}"
        );
        assert!(
            !form_key(validator, SchemeId::SlhDsa).validate(&signature, DATA),
            "epoch {epoch}"
        );
    }
}

/// In an SLH-DSA epoch the quorum's signatures assemble into an SLH-DSA
/// certificate that checks, signed by the SLH-DSA keys.
#[test]
fn quorum_signatures_assemble_into_an_slh_dsa_certificate_in_an_slh_dsa_epoch() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));

    let (entries, certificate) = certificate(&coordinator, &quorum, SWITCH_EPOCH);
    let params = ConsensusPubKey::public_parameter(&entries, U256::from(THRESHOLD));

    assert!(matches!(certificate, ConsensusQc::SlhDsa(_)));
    ConsensusPubKey::check(&params, COMMITMENT, &certificate).expect("the certificate checks");
    let signers = ConsensusPubKey::signers(&params, &certificate).expect("signers");
    assert_eq!(signers, keys(&forms(&quorum, SchemeId::SlhDsa)));
}

/// In a BLS epoch the quorum's signatures assemble into a BLS certificate that
/// checks, signed by the BLS keys.
#[test]
fn quorum_signatures_assemble_into_a_bls_certificate_in_a_bls_epoch() {
    let (quorum, da) = members();
    let coordinator = coordinator(registered_membership(&quorum, &da, SWITCH_EPOCH));

    let (entries, certificate) = certificate(&coordinator, &quorum, FIRST_EPOCH);
    let params = ConsensusPubKey::public_parameter(&entries, U256::from(THRESHOLD));

    assert!(matches!(certificate, ConsensusQc::Bls(..)));
    ConsensusPubKey::check(&params, COMMITMENT, &certificate).expect("the certificate checks");
    let signers = ConsensusPubKey::signers(&params, &certificate).expect("signers");
    assert_eq!(signers, keys(&forms(&quorum, SchemeId::Bls)));
}

/// An SLH-DSA key that two BLS keys registered names neither of them, also
/// where it has stake: the reverse lookup has no single answer. The forward
/// lookups of both BLS keys still give the key.
#[test]
fn slh_dsa_key_registered_for_two_bls_keys_has_no_registered_bls_key() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);
    let shared = slh_dsa_key(&quorum[0]);
    let first_bls = form_key(&quorum[0], SchemeId::Bls);
    let second_bls = form_key(&quorum[1], SchemeId::Bls);

    membership.register_slh_dsa_key(second_bls, shared);

    let bls_epoch = snapshot(&membership, FIRST_EPOCH);
    assert_eq!(bls_epoch.registered_slh_dsa_key(&first_bls), Some(shared));
    assert_eq!(bls_epoch.registered_slh_dsa_key(&second_bls), Some(shared));
    let slh_dsa_epoch = snapshot(&membership, SWITCH_EPOCH);
    assert!(slh_dsa_epoch.has_stake(&shared), "the shared key has stake");
    assert_eq!(slh_dsa_epoch.registered_bls_key(&shared), None);
}

/// Registering the pair a BLS key already holds again is no conflict. Both
/// lookups still give that pair.
#[test]
fn registering_the_same_pair_again_keeps_it() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);
    let bls = form_key(&quorum[0], SchemeId::Bls);
    let slh_dsa = slh_dsa_key(&quorum[0]);

    membership.register_slh_dsa_key(bls, slh_dsa);

    let bls_epoch = snapshot(&membership, FIRST_EPOCH);
    assert_eq!(bls_epoch.registered_slh_dsa_key(&bls), Some(slh_dsa));
    let slh_dsa_epoch = snapshot(&membership, SWITCH_EPOCH);
    assert_eq!(slh_dsa_epoch.registered_bls_key(&slh_dsa), Some(bls));
}

/// A new SLH-DSA key for a BLS key replaces the old one. The old key no longer
/// names the BLS key, and the new key names it in a stake table that holds it.
#[test]
fn registering_a_new_slh_dsa_key_replaces_the_old_one() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);
    let bls = form_key(&quorum[0], SchemeId::Bls);
    let old = slh_dsa_key(&quorum[0]);
    let new = slh_dsa_key(&outsider());

    membership.register_slh_dsa_key(bls, new);
    let mut committee = forms(&quorum, SchemeId::SlhDsa);
    committee[0].stake_table_entry.stake_key = new;
    membership.add_quorum_committee(LAST_EPOCH, committee);

    let bls_epoch = snapshot(&membership, FIRST_EPOCH);
    assert_eq!(bls_epoch.registered_slh_dsa_key(&bls), Some(new));
    let old_key_epoch = snapshot(&membership, SWITCH_EPOCH);
    assert!(old_key_epoch.has_stake(&old), "the old key has stake");
    assert_eq!(old_key_epoch.registered_bls_key(&old), None);
    let new_key_epoch = snapshot(&membership, LAST_EPOCH);
    assert!(new_key_epoch.has_stake(&new), "the new key has stake");
    assert_eq!(new_key_epoch.registered_bls_key(&new), Some(bls));
}

/// Once a BLS key has moved to a new SLH-DSA key, another BLS key may register
/// the old one. The old key then names that other BLS key.
#[test]
fn slh_dsa_key_given_up_may_be_registered_by_another_bls_key() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);
    let old = slh_dsa_key(&quorum[0]);
    let other_bls = form_key(&quorum[1], SchemeId::Bls);

    membership.register_slh_dsa_key(
        form_key(&quorum[0], SchemeId::Bls),
        slh_dsa_key(&outsider()),
    );
    membership.register_slh_dsa_key(other_bls, old);

    let bls_epoch = snapshot(&membership, FIRST_EPOCH);
    assert_eq!(bls_epoch.registered_slh_dsa_key(&other_bls), Some(old));
    let slh_dsa_epoch = snapshot(&membership, SWITCH_EPOCH);
    assert_eq!(slh_dsa_epoch.registered_bls_key(&old), Some(other_bls));
}

/// When one of two BLS keys that share an SLH-DSA key moves to another key,
/// the shared key names the BLS key that still holds it again.
#[test]
fn shared_slh_dsa_key_names_the_remaining_bls_key_once_the_other_moves() {
    let (quorum, da) = members();
    let membership = registered_membership(&quorum, &da, SWITCH_EPOCH);
    let shared = slh_dsa_key(&quorum[0]);
    let remaining_bls = form_key(&quorum[1], SchemeId::Bls);

    membership.register_slh_dsa_key(remaining_bls, shared);
    membership.register_slh_dsa_key(
        form_key(&quorum[0], SchemeId::Bls),
        slh_dsa_key(&outsider()),
    );

    let slh_dsa_epoch = snapshot(&membership, SWITCH_EPOCH);
    assert!(slh_dsa_epoch.has_stake(&shared), "the shared key has stake");
    assert_eq!(
        slh_dsa_epoch.registered_bls_key(&shared),
        Some(remaining_bls)
    );
}

/// Four quorum validators of [`SEED`] with [`STAKES`], and the DA members among
/// them, at [`DA_INDICES`].
fn members() -> (Vec<Validator>, Vec<Validator>) {
    let quorum: Vec<_> = (0..STAKES.len())
        .map(|index| {
            dual_key_validator(
                SEED,
                index as u64,
                U256::from(STAKES[index]),
                DA_INDICES.contains(&index),
            )
        })
        .collect();
    let da = DA_INDICES.map(|index| quorum[index].clone()).to_vec();
    (quorum, da)
}

fn new_membership(
    quorum: &[Validator],
    da: &[Validator],
    switch_epoch: EpochNumber,
) -> DualKeyMembership {
    switching_membership(quorum, da, EPOCH_HEIGHT, FIRST_EPOCH, switch_epoch)
}

/// A membership with a stake table for every epoch of [`epochs`].
fn registered_membership(
    quorum: &[Validator],
    da: &[Validator],
    switch_epoch: EpochNumber,
) -> DualKeyMembership {
    let membership = new_membership(quorum, da, switch_epoch);
    for epoch in *FIRST_EPOCH + 2..=*LAST_EPOCH {
        membership.register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
    membership
}

fn coordinator(membership: DualKeyMembership) -> EpochMembershipCoordinator<TestTypesDualKey> {
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

/// The epochs from the first one to two past the switch.
fn epochs() -> impl Iterator<Item = EpochNumber> {
    (*FIRST_EPOCH..=*LAST_EPOCH).map(EpochNumber::new)
}

fn snapshot(
    membership: &DualKeyMembership,
    epoch: EpochNumber,
) -> impl MembershipSnapshot<TestTypesDualKey> {
    membership
        .snapshot(epoch)
        .unwrap_or_else(|| panic!("epoch {epoch} has a snapshot"))
}

/// Asserts that the stake tables and committees of `epoch` are the `scheme`
/// form of `quorum` and `da`, in order.
fn assert_tables_of_form(
    membership: &DualKeyMembership,
    epoch: EpochNumber,
    quorum: &[Validator],
    da: &[Validator],
    scheme: SchemeId,
) {
    let snapshot = snapshot(membership, epoch);
    let view = ViewNumber::new(*epoch * EPOCH_HEIGHT);
    let label = format!("epoch {epoch}, {scheme:?} form");

    let stake_table: Vec<_> = snapshot.stake_table().cloned().collect();
    let da_stake_table: Vec<_> = snapshot.da_stake_table().cloned().collect();
    assert_eq!(stake_table, forms(quorum, scheme), "{label}: stake table");
    assert_eq!(da_stake_table, forms(da, scheme), "{label}: DA stake table");

    let committee: Vec<_> = snapshot.committee_members(view).copied().collect();
    let da_committee: Vec<_> = snapshot.da_committee_members(view).copied().collect();
    assert_eq!(
        committee,
        keys(&forms(quorum, scheme)),
        "{label}: committee"
    );
    assert_eq!(
        da_committee,
        keys(&forms(da, scheme)),
        "{label}: DA committee"
    );
}

/// The certificate of all of `quorum` over [`COMMITMENT`] for `epoch`, and the
/// stake table entries of the epoch it was assembled for.
fn certificate(
    coordinator: &EpochMembershipCoordinator<TestTypesDualKey>,
    quorum: &[Validator],
    epoch: EpochNumber,
) -> (
    Vec<<ConsensusPubKey as SignatureKey>::StakeTableEntry>,
    ConsensusQc,
) {
    let membership = coordinator
        .membership_for_epoch(epoch)
        .unwrap_or_else(|err| panic!("epoch {epoch} has a randomized stake table: {err}"));
    let entries: Vec<_> = membership
        .stake_table()
        .map(|peer| peer.stake_table_entry.clone())
        .collect();

    let signatures: BTreeMap<usize, ConsensusSignature> = quorum
        .iter()
        .map(|validator| {
            let signer = Signer::new(validator.private_key.clone(), coordinator.clone());
            let index = entries
                .iter()
                .position(|entry| entry.stake_key == *signer.id(Some(epoch)))
                .expect("the signer is in the stake table");
            let signature = signer.sign(Some(epoch), COMMITMENT).expect("a signature");
            (index, signature)
        })
        .collect();

    let params = ConsensusPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let certificate = ConsensusPubKey::assemble(&params, &signatures).expect("a certificate");
    (entries, certificate)
}

/// The `scheme` form of each of `validators`, in order.
fn forms(validators: &[Validator], scheme: SchemeId) -> Vec<Peer> {
    validators
        .iter()
        .map(|validator| peer_config(validator, scheme))
        .collect()
}

fn keys(peers: &[Peer]) -> Vec<ConsensusPubKey> {
    peers
        .iter()
        .map(|peer| peer.stake_table_entry.stake_key)
        .collect()
}

/// The key that names `validator` in a stake table of `scheme`.
fn form_key(validator: &Validator, scheme: SchemeId) -> ConsensusPubKey {
    peer_config(validator, scheme).stake_table_entry.stake_key
}

fn slh_dsa_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa)
        .expect("the validator has an SLH-DSA key")
}

fn scheme_of(epoch: EpochNumber, switch_epoch: EpochNumber) -> SchemeId {
    if epoch < switch_epoch {
        SchemeId::Bls
    } else {
        SchemeId::SlhDsa
    }
}

fn other_scheme(scheme: SchemeId) -> SchemeId {
    match scheme {
        SchemeId::Bls => SchemeId::SlhDsa,
        SchemeId::SlhDsa => SchemeId::Bls,
    }
}

fn stake_of(peer: Option<Peer>) -> Option<U256> {
    peer.map(|peer| peer.stake_table_entry.stake_amount)
}

/// `validator` with an x25519 key pair and a network address, so its public
/// config has connect info.
fn with_connect_info(mut validator: Validator) -> Validator {
    validator.x25519_keypair =
        Some(Keypair::generated_from_seed_indexed(SEED, 1).expect("an x25519 key pair"));
    validator.p2p_addr = Some(NetAddr::Inet(Ipv4Addr::LOCALHOST.into(), 9000));
    assert!(validator.public_config().connect_info.is_some());
    validator
}

/// A validator of another seed than the quorum's, whose SLH-DSA key no member
/// registered.
fn outsider() -> Validator {
    dual_key_validator([8; 32], 0, U256::ONE, false)
}
