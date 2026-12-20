//! Votes for an upgrade to the signing version carry a BLS and a hybrid
//! (SLH-DSA and Ed448) signature, so the upgrade passes only when the stake it
//! needs has working SLH-DSA and Ed448 keys.
//!
//! Every validator here is a dual-key validator in a BLS epoch. The SLH-DSA key
//! registered for it, as its validator record holds it, is its own unless a
//! test registers another one or none.

use std::{collections::BTreeMap, num::NonZeroU64};

use alloy::primitives::U256;
use committable::{Commitment, Committable};
use hotshot_example_types::{
    dual_key::{DualKeyMembership, dual_key_validator, peer_config, switching_membership},
    membership::TestableMembership,
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    data::{EpochNumber, ViewNumber},
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    hybrid::HybridPubKey,
    message::UpgradeLock,
    signer::{DualSignError, Signer},
    simple_certificate::UpgradeCertificate2,
    simple_vote::{SimpleVote, UpgradeProposalData2, UpgradeVote2, VersionedVoteData},
    traits::signature_key::{SchemeId, SignatureKey},
    upgrade_config::UpgradeConfig,
    vote::{Certificate, Vote},
};
use versions::{Upgrade, version};

use crate::{
    cert_verifier::verify_upgrade_certificate,
    tests::common::signing::test_memberships,
    upgrade::{UpgradeProtocol, expected_upgrade_data},
    vote::{Tally, UpgradeTally},
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Coordinator = EpochMembershipCoordinator<TestTypesDualKey>;

const SEED: [u8; 32] = [0; 32];
/// Ten validators of equal stake: the upgrade threshold, 9/10 of the stake,
/// needs nine of them.
const NUM_VALIDATORS: u64 = 10;
const UPGRADE_VOTES: usize = 9;
const EPOCH_HEIGHT: u64 = 10;
/// A BLS epoch whose stake table and DRB result are in memory from the start.
const EPOCH: EpochNumber = EpochNumber::new(1);
/// Past every epoch the tests use, which are all BLS.
const FAR_SWITCH_EPOCH: EpochNumber = EpochNumber::new(100);
/// An epoch whose stake table is not in memory.
const UNLOADED_EPOCH: EpochNumber = EpochNumber::new(50);
const VIEW: ViewNumber = ViewNumber::new(7);
/// A validator in no stake table, whose SLH-DSA secret stands in for a key
/// other than the registered one.
const OUTSIDER: u64 = 20;
/// The validator a test treats differently from the others.
const ODD_ONE: usize = 8;
const DATA: &[u8] = b"a consensus message signed dually";

// C1. The registered SLH-DSA key.

#[test]
fn registered_key_of_a_bls_key_is_its_validators_slh_dsa_key() {
    let validators = validators();
    let membership = epoch_membership(&coordinator(registered_membership(&validators)));

    for (index, validator) in validators.iter().enumerate() {
        assert_eq!(
            membership.registered_slh_dsa_key(&bls_key(validator)),
            Some(slh_dsa_key(validator)),
            "validator {index}"
        );
    }
}

/// The key comes from the registration, not from the validator's own secret.
#[test]
fn registered_key_is_the_key_registered_also_when_it_is_another() {
    let validators = validators();
    let membership = registered_membership(&validators);
    membership.register_slh_dsa_key(bls_key(&validators[ODD_ONE]), slh_dsa_key(&outsider()));
    let membership = epoch_membership(&coordinator(membership));

    assert_eq!(
        membership.registered_slh_dsa_key(&bls_key(&validators[ODD_ONE])),
        Some(slh_dsa_key(&outsider()))
    );
}

#[test]
fn registered_key_of_a_key_outside_the_table_is_none() {
    let validators = validators();
    let membership = epoch_membership(&coordinator(registered_membership(&validators)));

    for key in [bls_key(&outsider()), slh_dsa_key(&outsider())] {
        assert_eq!(membership.registered_slh_dsa_key(&key), None, "{key}");
    }
}

/// In an SLH-DSA epoch a member is named by its SLH-DSA key, which is the key
/// its record holds; its BLS key is in no table there.
#[test]
fn registered_key_of_a_member_of_an_slh_dsa_epoch_is_its_own_key() {
    let validators = validators();
    let switch_epoch = EPOCH + 1;
    let membership =
        switching_membership(&validators, &validators, EPOCH_HEIGHT, EPOCH, switch_epoch);
    let membership = coordinator(membership)
        .stake_table_for_epoch(switch_epoch)
        .expect("the epoch after the first holds a stake table from the start");
    assert_eq!(membership.signature_scheme(), SchemeId::SlhDsa);

    for (index, validator) in validators.iter().enumerate() {
        assert_eq!(
            membership.registered_slh_dsa_key(&slh_dsa_key(validator)),
            Some(slh_dsa_key(validator)),
            "validator {index}"
        );
        assert_eq!(
            membership.registered_slh_dsa_key(&bls_key(validator)),
            None,
            "validator {index}"
        );
    }
}

/// A BLS-only network registers no SLH-DSA key.
#[test]
fn registered_key_of_a_bls_only_membership_is_none() {
    let membership = test_memberships()
        .stake_table_for_epoch(EpochNumber::genesis())
        .expect("the genesis epoch holds a stake table");
    let keys: Vec<_> = membership
        .stake_table()
        .map(|peer| peer.stake_table_entry.stake_key)
        .collect();
    assert!(!keys.is_empty());

    for key in keys {
        assert_eq!(membership.registered_slh_dsa_key(&key), None, "{key}");
    }
}

// C2. Signer::check_dual_key.

#[test]
fn check_dual_key_accepts_the_registered_key() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));

    for (index, validator) in validators.iter().enumerate() {
        let result = signer(validator, &coordinator).check_dual_key(EPOCH);
        assert!(result.is_ok(), "validator {index}: {result:?}");
    }
}

#[test]
fn check_dual_key_is_a_key_mismatch_when_another_key_is_registered() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_another_key(&validators));

    let result = signer(&validators[ODD_ONE], &coordinator).check_dual_key(EPOCH);
    assert!(
        matches!(result, Err(DualSignError::KeyMismatch(epoch)) if epoch == EPOCH),
        "{result:?}"
    );
}

#[test]
fn check_dual_key_is_not_registered_for_a_member_without_a_registered_key() {
    let validators = validators();
    let coordinator = coordinator(membership_without_key(&validators));

    let result = signer(&validators[ODD_ONE], &coordinator).check_dual_key(EPOCH);
    assert!(
        matches!(result, Err(DualSignError::NotRegistered(epoch)) if epoch == EPOCH),
        "{result:?}"
    );
}

#[test]
fn check_dual_key_is_not_registered_for_a_validator_outside_the_table() {
    let coordinator = coordinator(registered_membership(&validators()));

    let result = signer(&outsider(), &coordinator).check_dual_key(EPOCH);
    assert!(
        matches!(result, Err(DualSignError::NotRegistered(epoch)) if epoch == EPOCH),
        "{result:?}"
    );
}

#[test]
fn check_dual_key_is_no_slh_dsa_secret_for_a_bls_only_private_key() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));

    let result = bls_only_signer(&validators[ODD_ONE], &coordinator).check_dual_key(EPOCH);
    assert!(
        matches!(result, Err(DualSignError::NoSlhDsaSecret)),
        "{result:?}"
    );
}

/// It reads memory only, so it needs no runtime to start a catchup.
#[test]
fn check_dual_key_is_no_stake_table_for_an_epoch_not_in_memory() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));

    let result = signer(&validators[ODD_ONE], &coordinator).check_dual_key(UNLOADED_EPOCH);
    assert!(
        matches!(result, Err(DualSignError::NoStakeTable(epoch)) if epoch == UNLOADED_EPOCH),
        "{result:?}"
    );
}

// C3. Signer::sign_dual.

#[test]
fn sign_dual_signs_for_the_bls_key_and_the_registered_key() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let validator = &validators[ODD_ONE];

    let signature = signer(validator, &coordinator)
        .sign_dual(EPOCH, DATA)
        .unwrap();
    assert!(
        matches!(signature, ConsensusSignature::Dual(..)),
        "{signature:?}"
    );
    assert!(bls_key(validator).validate_dual(&slh_dsa_key(validator), &signature, DATA));
}

/// The same errors as `check_dual_key`, in the same cases.
#[test]
fn sign_dual_fails_where_check_dual_key_fails() {
    let validators = validators();
    let odd_one = &validators[ODD_ONE];
    let registered = coordinator(registered_membership(&validators));
    let mismatched = coordinator(membership_registering_another_key(&validators));
    let unregistered = coordinator(membership_without_key(&validators));
    let outsider = outsider();

    let cases = [
        (
            "another key registered",
            signer(odd_one, &mismatched),
            EPOCH,
        ),
        (
            "member without a key",
            signer(odd_one, &unregistered),
            EPOCH,
        ),
        (
            "validator outside the table",
            signer(&outsider, &registered),
            EPOCH,
        ),
        (
            "no SLH-DSA secret",
            bls_only_signer(odd_one, &registered),
            EPOCH,
        ),
        (
            "epoch not in memory",
            signer(odd_one, &registered),
            UNLOADED_EPOCH,
        ),
    ];
    for (label, signer, epoch) in cases {
        let checked = signer.check_dual_key(epoch);
        let signed = signer.sign_dual(epoch, DATA);
        let same = match (&checked, &signed) {
            (Err(DualSignError::KeyMismatch(a)), Err(DualSignError::KeyMismatch(b)))
            | (Err(DualSignError::NotRegistered(a)), Err(DualSignError::NotRegistered(b)))
            | (Err(DualSignError::NoStakeTable(a)), Err(DualSignError::NoStakeTable(b))) => a == b,
            (Err(DualSignError::NoSlhDsaSecret), Err(DualSignError::NoSlhDsaSecret)) => true,
            _ => false,
        };
        assert!(same, "{label}: check {checked:?}, sign {signed:?}");
    }
}

// C4. UpgradeVote2::create_upgrade_vote across the signing version.

#[test]
fn dual_signed_vote_names_the_bls_key_and_carries_a_dual_signature() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let validator = &validators[ODD_ONE];
    let upgrade = crossing_upgrade();
    let data = upgrade_data(&upgrade);

    let vote = UpgradeVote2::create_upgrade_vote(
        data.clone(),
        VIEW,
        &signer(validator, &coordinator),
        &UpgradeLock::new(upgrade),
    )
    .unwrap();
    assert_eq!(vote.signing_key(), bls_key(validator));
    assert_eq!(vote.data, data);
    assert_eq!(vote.view_number, VIEW);
    let signature = vote.signature();
    assert!(
        matches!(signature, ConsensusSignature::Dual(..)),
        "{signature:?}"
    );
    let commitment = vote_commitment(&upgrade, data);
    assert!(bls_key(validator).validate_dual(
        &slh_dsa_key(validator),
        &signature,
        commitment.as_ref()
    ));
}

#[test]
fn dual_signed_vote_fails_when_another_key_is_registered() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_another_key(&validators));
    let upgrade = crossing_upgrade();

    let result = UpgradeVote2::create_upgrade_vote(
        upgrade_data(&upgrade),
        VIEW,
        &signer(&validators[ODD_ONE], &coordinator),
        &UpgradeLock::new(upgrade),
    );
    assert!(result.is_err(), "{result:?}");
}

// D. Counting upgrade votes.

#[test]
fn dual_signed_votes_at_the_upgrade_threshold_form_a_dual_certificate() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let mut tally = tally(&coordinator, &upgrade);

    let voters: Vec<_> = (0..UPGRADE_VOTES).collect();
    let (last, first) = voters.split_last().unwrap();
    for &index in first {
        let vote = dual_vote(&validators[index], &coordinator, &upgrade);
        assert!(tally.add(vote).is_none(), "certificate before vote {index}");
    }
    let cert = tally
        .add(dual_vote(&validators[*last], &coordinator, &upgrade))
        .expect("a certificate at the threshold");

    assert_dual_certificate(cert.cert(), &coordinator, &validators, &voters, &upgrade);
}

#[test]
fn bls_only_vote_for_a_crossing_upgrade_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let odd_vote = UpgradeVote2::create_signed_vote(
        upgrade_data(&upgrade),
        VIEW,
        &signer(&validators[ODD_ONE], &coordinator),
        &UpgradeLock::new(upgrade),
    )
    .unwrap();

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// The vote's BLS half is the voter's, its SLH-DSA half another key's.
#[test]
fn vote_with_an_slh_dsa_half_of_an_unregistered_key_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let forged = ConsensusPrivKey::new(
        validators[ODD_ONE].private_key.bls().clone(),
        outsider().private_key.slh_dsa().cloned(),
    )
    .with_ed448(validators[ODD_ONE].private_key.ed448().cloned());
    let odd_vote = vote_signed_with(&validators[ODD_ONE], &forged, &upgrade);

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// [`ODD_ONE`]'s record names validator 0's key pair, and its vote carries its
/// own BLS half with validator 0's hybrid half, after validator 0's vote was
/// counted.
#[test]
fn vote_replaying_another_voters_slh_dsa_half_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_a_shared_key(&validators));
    let upgrade = crossing_upgrade();
    let replayed = ConsensusPrivKey::new(
        validators[ODD_ONE].private_key.bls().clone(),
        validators[0].private_key.slh_dsa().cloned(),
    )
    .with_ed448(validators[0].private_key.ed448().cloned());
    let odd_vote = vote_signed_with(&validators[ODD_ONE], &replayed, &upgrade);

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// The voter signs with both of its own keys, but no SLH-DSA key is registered
/// for it.
#[test]
fn vote_of_a_validator_without_a_registered_key_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(membership_without_key(&validators));
    let upgrade = crossing_upgrade();
    let odd_one = &validators[ODD_ONE];
    let odd_vote = vote_signed_with(odd_one, &odd_one.private_key, &upgrade);

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// An upgrade that does not cross the signing version counts plain votes only.
#[test]
fn dual_signed_votes_for_an_upgrade_below_the_signing_version_are_not_counted() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = plain_upgrade();
    let mut tally = tally(&coordinator, &upgrade);

    for (index, validator) in validators.iter().enumerate() {
        let vote = dual_vote(validator, &coordinator, &upgrade);
        assert!(tally.add(vote).is_none(), "certificate at vote {index}");
    }
}

/// Today's behaviour, kept: plain votes for an upgrade below the signing
/// version form a plain BLS certificate.
#[test]
fn plain_votes_for_an_upgrade_below_the_signing_version_form_a_bls_certificate() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = plain_upgrade();
    let mut tally = tally(&coordinator, &upgrade);

    let mut cert = None;
    for validator in &validators[..UPGRADE_VOTES] {
        cert = tally.add(plain_vote(validator, &coordinator, &upgrade));
    }
    let cert = cert.expect("a certificate at the threshold");

    let signatures = cert.signatures.as_ref().expect("signatures");
    assert!(matches!(signatures, ConsensusQc::Bls(..)), "{signatures:?}");
    assert_eq!(signatures.signer_bits().count_ones(), UPGRADE_VOTES);
}

// E. Checking an upgrade certificate.

#[test]
fn verify_upgrade_certificate_accepts_the_dual_certificate_a_tally_forms() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let mut tally = tally(&coordinator, &upgrade);
    let mut cert = None;
    for validator in &validators[..UPGRADE_VOTES] {
        cert = tally.add(dual_vote(validator, &coordinator, &upgrade));
    }
    let cert = cert.expect("a certificate at the threshold").into_cert();

    verify_upgrade_certificate(
        &cert,
        &epoch_membership(&coordinator),
        &UpgradeLock::new(upgrade),
    )
    .unwrap();
}

/// The BLS signatures alone hold the stake, but an upgrade to the signing
/// version needs the SLH-DSA signatures too.
#[test]
fn verify_upgrade_certificate_rejects_a_plain_certificate_of_a_crossing_upgrade() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let signatures = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign(&validator.private_key, data, SchemeId::Bls).unwrap()
    });
    let cert = assembled_certificate(&coordinator, &upgrade, &signatures);
    assert!(matches!(cert.signatures, Some(ConsensusQc::Bls(..))));

    let result = verify_upgrade_certificate(
        &cert,
        &epoch_membership(&coordinator),
        &UpgradeLock::new(upgrade),
    );
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn verify_upgrade_certificate_rejects_a_dual_certificate_with_another_keys_slh_dsa_signature() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let membership = epoch_membership(&coordinator);
    let upgrade = crossing_upgrade();
    let lock = UpgradeLock::new(upgrade);
    let honest = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign_dual(&validator.private_key, data).unwrap()
    });
    let honest_cert = assembled_certificate(&coordinator, &upgrade, &honest);
    verify_upgrade_certificate(&honest_cert, &membership, &lock).unwrap();

    let forged = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        let private_key = if validator.public_key == validators[ODD_ONE].public_key {
            ConsensusPrivKey::new(
                validator.private_key.bls().clone(),
                outsider().private_key.slh_dsa().cloned(),
            )
            .with_ed448(validator.private_key.ed448().cloned())
        } else {
            validator.private_key.clone()
        };
        ConsensusPubKey::sign_dual(&private_key, data).unwrap()
    });
    let cert = assembled_certificate(&coordinator, &upgrade, &forged);
    assert!(matches!(cert.signatures, Some(ConsensusQc::Dual(..))));

    let result = verify_upgrade_certificate(&cert, &membership, &lock);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn verify_upgrade_certificate_rejects_a_dual_certificate_of_an_upgrade_below_the_signing_version() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = plain_upgrade();
    let signatures = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign_dual(&validator.private_key, data).unwrap()
    });
    let cert = assembled_certificate(&coordinator, &upgrade, &signatures);
    assert!(matches!(cert.signatures, Some(ConsensusQc::Dual(..))));

    let result = verify_upgrade_certificate(
        &cert,
        &epoch_membership(&coordinator),
        &UpgradeLock::new(upgrade),
    );
    assert!(result.is_err(), "{result:?}");
}

/// Today's behaviour, kept, through the new check.
#[test]
fn verify_upgrade_certificate_accepts_a_plain_certificate_of_an_upgrade_below_the_signing_version()
{
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = plain_upgrade();
    let signatures = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign(&validator.private_key, data, SchemeId::Bls).unwrap()
    });
    let cert = assembled_certificate(&coordinator, &upgrade, &signatures);

    verify_upgrade_certificate(
        &cert,
        &epoch_membership(&coordinator),
        &UpgradeLock::new(upgrade),
    )
    .unwrap();
}

// F. Proposing and voting.

/// Today's behaviour, kept: the proposal is signed with BLS.
#[test]
fn leader_with_its_registered_key_proposes_a_crossing_upgrade_signed_with_bls() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let leader = &validators[0];

    let proposal = protocol(leader, &coordinator, crossing_upgrade())
        .maybe_propose(VIEW, EPOCH)
        .expect("a proposal");
    assert!(
        matches!(proposal.signature, ConsensusSignature::Bls(_)),
        "{:?}",
        proposal.signature
    );
    let commitment = proposal.data.upgrade_proposal.commit();
    assert!(bls_key(leader).validate(&proposal.signature, commitment.as_ref()));
}

#[test]
fn leader_with_another_registered_key_does_not_propose_a_crossing_upgrade() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_another_key(&validators));

    let proposal =
        protocol(&validators[ODD_ONE], &coordinator, crossing_upgrade()).maybe_propose(VIEW, EPOCH);
    assert!(proposal.is_none(), "{proposal:?}");
}

#[test]
fn vote_for_a_crossing_upgrade_is_dual_signed() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let voter = &validators[ODD_ONE];

    let vote = vote_on_leaders_proposal(
        &validators,
        protocol(voter, &coordinator, upgrade),
        &coordinator,
        upgrade,
    )
    .expect("a vote");
    assert_eq!(vote.signing_key(), bls_key(voter));
    let signature = vote.signature();
    assert!(
        matches!(signature, ConsensusSignature::Dual(..)),
        "{signature:?}"
    );
    let commitment = vote_commitment(&upgrade, vote.data.clone());
    assert!(bls_key(voter).validate_dual(&slh_dsa_key(voter), &signature, commitment.as_ref()));
}

#[test]
fn voter_with_another_registered_key_does_not_vote_for_a_crossing_upgrade() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_another_key(&validators));
    let upgrade = crossing_upgrade();
    let voter = protocol(&validators[ODD_ONE], &coordinator, upgrade);

    let vote = vote_on_leaders_proposal(&validators, voter, &coordinator, upgrade);
    assert!(vote.is_none(), "{vote:?}");
}

#[test]
fn voter_without_an_slh_dsa_secret_does_not_vote_for_a_crossing_upgrade() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let voter = UpgradeProtocol::new(
        open_windows(),
        UpgradeLock::new(upgrade),
        bls_only_signer(&validators[ODD_ONE], &coordinator),
    );

    let vote = vote_on_leaders_proposal(&validators, voter, &coordinator, upgrade);
    assert!(vote.is_none(), "{vote:?}");
}

/// Today's behaviour, kept: a plain BLS vote, also from a node with an SLH-DSA
/// secret.
#[test]
fn vote_for_an_upgrade_below_the_signing_version_is_signed_with_bls() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = plain_upgrade();
    let voter = &validators[ODD_ONE];
    assert!(voter.private_key.slh_dsa().is_some());

    let vote = vote_on_leaders_proposal(
        &validators,
        protocol(voter, &coordinator, upgrade),
        &coordinator,
        upgrade,
    )
    .expect("a vote");
    let signature = vote.signature();
    assert!(
        matches!(signature, ConsensusSignature::Bls(_)),
        "{signature:?}"
    );
    let commitment = vote_commitment(&upgrade, vote.data.clone());
    assert!(bls_key(voter).validate(&signature, commitment.as_ref()));
}

// G. The Ed448 half of a dual vote.

/// The vote's BLS and SLH-DSA halves are the voter's, its Ed448 half the
/// outsider's signature of the same data.
#[test]
fn vote_with_an_ed448_half_of_another_key_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let odd_one = &validators[ODD_ONE];
    let forged = with_outsiders_ed448_secret(odd_one);
    let odd_vote = vote_signed_with(odd_one, &forged, &upgrade);

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// The voter signs with its own three secrets, but the pair registered for it
/// holds its SLH-DSA key and the outsider's Ed448 key.
#[test]
fn vote_of_a_voter_registered_with_another_ed448_key_is_not_counted() {
    let validators = validators();
    let coordinator = coordinator(membership_registering_another_ed448_key(&validators));
    let upgrade = crossing_upgrade();
    let odd_one = &validators[ODD_ONE];
    let odd_vote = vote_signed_with(odd_one, &odd_one.private_key, &upgrade);

    assert_not_counted(&validators, &coordinator, &upgrade, odd_vote);
}

/// Both halves of the hybrid half, the SLH-DSA and the Ed448 signature, verify
/// under the pair registered for the voter.
#[test]
fn dual_vote_carries_a_hybrid_half_that_verifies_under_the_registered_pair() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let upgrade = crossing_upgrade();
    let voter = &validators[ODD_ONE];
    let registered = epoch_membership(&coordinator).registered_slh_dsa_key(&bls_key(voter));
    let Some(ConsensusPubKey::SlhDsa(pair)) = registered else {
        panic!("no SLH-DSA and Ed448 pair registered: {registered:?}");
    };

    let vote = dual_vote(voter, &coordinator, &upgrade);
    let signature = vote.signature();
    let ConsensusSignature::Dual(_, hybrid) = &signature else {
        panic!("not the dual form: {signature:?}");
    };
    let commitment = vote_commitment(&upgrade, vote.data.clone());
    pair.verify(commitment.as_ref(), hybrid).unwrap();
}

/// One signer's BLS and SLH-DSA halves are its own, its Ed448 half the
/// outsider's. Assembling does not check the signatures.
#[test]
fn verify_upgrade_certificate_rejects_a_dual_certificate_with_another_keys_ed448_signature() {
    let validators = validators();
    let coordinator = coordinator(registered_membership(&validators));
    let membership = epoch_membership(&coordinator);
    let upgrade = crossing_upgrade();
    let lock = UpgradeLock::new(upgrade);
    let honest = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign_dual(&validator.private_key, data).unwrap()
    });
    let honest_cert = assembled_certificate(&coordinator, &upgrade, &honest);
    verify_upgrade_certificate(&honest_cert, &membership, &lock).unwrap();

    let forged = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        let private_key = if validator.public_key == validators[ODD_ONE].public_key {
            with_outsiders_ed448_secret(validator)
        } else {
            validator.private_key.clone()
        };
        ConsensusPubKey::sign_dual(&private_key, data).unwrap()
    });
    let cert = assembled_certificate(&coordinator, &upgrade, &forged);
    assert!(matches!(cert.signatures, Some(ConsensusQc::Dual(..))));

    let result = verify_upgrade_certificate(&cert, &membership, &lock);
    assert!(result.is_err(), "{result:?}");
}

/// Every signer signs with its own secrets, but the pair registered for
/// [`ODD_ONE`] holds its SLH-DSA key and the outsider's Ed448 key.
#[test]
fn verify_upgrade_certificate_rejects_a_signer_registered_with_another_ed448_key() {
    let validators = validators();
    let registered = coordinator(registered_membership(&validators));
    let mismatched = coordinator(membership_registering_another_ed448_key(&validators));
    let upgrade = crossing_upgrade();
    let lock = UpgradeLock::new(upgrade);
    let signatures = signatures_of(&validators[..UPGRADE_VOTES], &upgrade, |validator, data| {
        ConsensusPubKey::sign_dual(&validator.private_key, data).unwrap()
    });
    let cert = assembled_certificate(&registered, &upgrade, &signatures);
    verify_upgrade_certificate(&cert, &epoch_membership(&registered), &lock).unwrap();

    let result = verify_upgrade_certificate(&cert, &epoch_membership(&mismatched), &lock);
    assert!(result.is_err(), "{result:?}");
}

/// Adds the votes of the first `UPGRADE_VOTES - 1` validators other than
/// [`ODD_ONE`], then `odd_vote`, which must not complete a certificate, then
/// the vote of the validator after them, which must, without [`ODD_ONE`].
fn assert_not_counted(
    validators: &[Validator],
    coordinator: &Coordinator,
    upgrade: &Upgrade,
    odd_vote: UpgradeVote2<TestTypesDualKey>,
) {
    let mut tally = tally(coordinator, upgrade);
    let others: Vec<_> = (0..validators.len())
        .filter(|&index| index != ODD_ONE)
        .collect();
    let (first, rest) = others.split_at(UPGRADE_VOTES - 1);

    for &index in first {
        let vote = dual_vote(&validators[index], coordinator, upgrade);
        assert!(tally.add(vote).is_none(), "certificate at vote {index}");
    }
    assert!(
        tally.add(odd_vote).is_none(),
        "the vote of validator {ODD_ONE} completed a certificate"
    );
    let cert = tally
        .add(dual_vote(&validators[rest[0]], coordinator, upgrade))
        .expect("a certificate from the next valid vote");

    let signers: Vec<_> = first.iter().chain(&rest[..1]).copied().collect();
    assert_dual_certificate(cert.cert(), coordinator, validators, &signers, upgrade);
}

/// `cert` is a dual certificate of `signers`, which checks against the epoch's
/// stake table at the upgrade threshold and the keys registered for them.
fn assert_dual_certificate(
    cert: &UpgradeCertificate2<TestTypesDualKey>,
    coordinator: &Coordinator,
    validators: &[Validator],
    signers: &[usize],
    upgrade: &Upgrade,
) {
    let membership = epoch_membership(coordinator);
    let entries: Vec<_> = membership
        .stake_table()
        .map(|peer| peer.stake_table_entry.clone())
        .collect();
    let qc = cert.signatures.as_ref().expect("signatures");
    assert!(matches!(qc, ConsensusQc::Dual(..)), "{qc:?}");

    let expected_bits: Vec<_> = entries
        .iter()
        .map(|entry| {
            signers
                .iter()
                .any(|&index| bls_key(&validators[index]) == entry.stake_key)
        })
        .collect();
    let bits: Vec<_> = qc.signer_bits().iter().map(|bit| *bit).collect();
    assert_eq!(bits, expected_bits, "signer bits");

    let registered: Vec<_> = entries
        .iter()
        .map(|entry| {
            validators
                .iter()
                .find(|validator| bls_key(validator) == entry.stake_key)
                .map(slh_dsa_key)
        })
        .collect();
    let params = ConsensusPubKey::public_parameter(&entries, membership.upgrade_threshold());
    let commitment = vote_commitment(upgrade, cert.data.clone());
    ConsensusPubKey::check_dual(&params, &registered, commitment.as_ref(), qc)
        .expect("the certificate checks against the registered keys");
}

/// The upgrade certificate that the epoch's stake table assembles at the
/// upgrade threshold from `signatures`, each by the validator whose BLS key
/// names it.
fn assembled_certificate(
    coordinator: &Coordinator,
    upgrade: &Upgrade,
    signatures: &[(ConsensusPubKey, ConsensusSignature)],
) -> UpgradeCertificate2<TestTypesDualKey> {
    let membership = epoch_membership(coordinator);
    let entries: Vec<_> = membership
        .stake_table()
        .map(|peer| peer.stake_table_entry.clone())
        .collect();
    let by_index: BTreeMap<_, _> = signatures
        .iter()
        .map(|(key, signature)| {
            let index = entries
                .iter()
                .position(|entry| entry.stake_key == *key)
                .expect("the signer is in the stake table");
            (index, signature.clone())
        })
        .collect();
    let params = ConsensusPubKey::public_parameter(&entries, membership.upgrade_threshold());
    let qc = ConsensusPubKey::assemble(&params, &by_index).expect("a certificate");
    let data = upgrade_data(upgrade);
    let versioned = VersionedVoteData::new(data.clone(), VIEW, &UpgradeLock::new(*upgrade))
        .unwrap()
        .commit();
    UpgradeCertificate2::<TestTypesDualKey>::create_signed_certificate(versioned, data, qc, VIEW)
}

/// The BLS key of each of `validators` with its signature, by `sign`, of the
/// vote commitment of the upgrade data of `upgrade`.
fn signatures_of(
    validators: &[Validator],
    upgrade: &Upgrade,
    sign: impl Fn(&Validator, &[u8]) -> ConsensusSignature,
) -> Vec<(ConsensusPubKey, ConsensusSignature)> {
    let commitment = vote_commitment(upgrade, upgrade_data(upgrade));
    validators
        .iter()
        .map(|validator| (bls_key(validator), sign(validator, commitment.as_ref())))
        .collect()
}

/// The vote of `voter`, naming its BLS key, whose dual signature
/// `private_key` makes.
fn vote_signed_with(
    voter: &Validator,
    private_key: &ConsensusPrivKey,
    upgrade: &Upgrade,
) -> UpgradeVote2<TestTypesDualKey> {
    let data = upgrade_data(upgrade);
    let commitment = vote_commitment(upgrade, data.clone());
    let signature = ConsensusPubKey::sign_dual(private_key, commitment.as_ref()).unwrap();
    SimpleVote {
        signature: (bls_key(voter), signature),
        data,
        view_number: VIEW,
    }
}

/// The vote of `voter` on the proposal of validator 0, the leader, for
/// [`VIEW`] in [`EPOCH`].
fn vote_on_leaders_proposal(
    validators: &[Validator],
    mut voter: UpgradeProtocol<TestTypesDualKey>,
    coordinator: &Coordinator,
    upgrade: Upgrade,
) -> Option<UpgradeVote2<TestTypesDualKey>> {
    let leader = &validators[0];
    let proposal = protocol(leader, coordinator, upgrade)
        .maybe_propose(VIEW, EPOCH)
        .expect("the leader proposes");
    let leader_key = bls_key(leader);
    voter.maybe_vote(&proposal, &leader_key, Some(&leader_key), VIEW, EPOCH)
}

/// The vote of `validator` for `upgrade`, signed by its [`Signer`] with both
/// keys, also for an upgrade that does not cross the signing version.
fn dual_vote(
    validator: &Validator,
    coordinator: &Coordinator,
    upgrade: &Upgrade,
) -> UpgradeVote2<TestTypesDualKey> {
    let data = upgrade_data(upgrade);
    let commitment = vote_commitment(upgrade, data.clone());
    let signature = signer(validator, coordinator)
        .sign_dual(EPOCH, commitment.as_ref())
        .unwrap();
    SimpleVote {
        signature: (bls_key(validator), signature),
        data,
        view_number: VIEW,
    }
}

fn plain_vote(
    validator: &Validator,
    coordinator: &Coordinator,
    upgrade: &Upgrade,
) -> UpgradeVote2<TestTypesDualKey> {
    UpgradeVote2::create_signed_vote(
        upgrade_data(upgrade),
        VIEW,
        &signer(validator, coordinator),
        &UpgradeLock::new(*upgrade),
    )
    .unwrap()
}

fn tally(coordinator: &Coordinator, upgrade: &Upgrade) -> UpgradeTally<TestTypesDualKey> {
    <UpgradeTally<TestTypesDualKey> as Tally<TestTypesDualKey>>::new(
        epoch_membership(coordinator),
        UpgradeLock::new(*upgrade),
    )
}

fn protocol(
    validator: &Validator,
    coordinator: &Coordinator,
    upgrade: Upgrade,
) -> UpgradeProtocol<TestTypesDualKey> {
    UpgradeProtocol::new(
        open_windows(),
        UpgradeLock::new(upgrade),
        signer(validator, coordinator),
    )
}

/// Proposing open for views 5 to 14; voting and times unrestricted.
fn open_windows() -> UpgradeConfig {
    UpgradeConfig {
        start_proposing_view: 5,
        stop_proposing_view: 15,
        start_voting_view: 0,
        stop_voting_view: u64::MAX,
        start_proposing_time: 0,
        stop_proposing_time: u64::MAX,
        start_voting_time: 0,
        stop_voting_time: u64::MAX,
    }
}

/// From below the signing version to it.
fn crossing_upgrade() -> Upgrade {
    Upgrade::new(version(0, 7), version(0, 8))
}

/// Below the signing version on both sides.
fn plain_upgrade() -> Upgrade {
    Upgrade::new(version(0, 6), version(0, 7))
}

/// The data every node expects for `upgrade` proposed at [`VIEW`] in [`EPOCH`].
fn upgrade_data(upgrade: &Upgrade) -> UpgradeProposalData2 {
    expected_upgrade_data(upgrade, VIEW, EPOCH).unwrap()
}

/// What a vote for `data` at [`VIEW`] signs, under a lock for `upgrade`.
fn vote_commitment(
    upgrade: &Upgrade,
    data: UpgradeProposalData2,
) -> Commitment<VersionedVoteData<TestTypesDualKey, UpgradeProposalData2>> {
    VersionedVoteData::new(data, VIEW, &UpgradeLock::new(*upgrade))
        .unwrap()
        .commit()
}

fn epoch_membership(coordinator: &Coordinator) -> EpochMembership<TestTypesDualKey> {
    coordinator
        .membership_for_epoch(EPOCH)
        .expect("the first epoch holds a stake table and DRB result from the start")
}

fn coordinator(membership: DualKeyMembership) -> Coordinator {
    EpochMembershipCoordinator::new(
        membership,
        NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    )
}

/// The membership of `validators`, BLS in every epoch the tests use, with each
/// validator's own SLH-DSA key registered.
fn registered_membership(validators: &[Validator]) -> DualKeyMembership {
    switching_membership(
        validators,
        validators,
        EPOCH_HEIGHT,
        EPOCH,
        FAR_SWITCH_EPOCH,
    )
}

/// As [`registered_membership`], with the outsider's SLH-DSA key registered for
/// [`ODD_ONE`].
fn membership_registering_another_key(validators: &[Validator]) -> DualKeyMembership {
    let membership = registered_membership(validators);
    membership.register_slh_dsa_key(bls_key(&validators[ODD_ONE]), slh_dsa_key(&outsider()));
    membership
}

/// As [`registered_membership`], with validator 0's SLH-DSA key registered for
/// [`ODD_ONE`] too.
fn membership_registering_a_shared_key(validators: &[Validator]) -> DualKeyMembership {
    let membership = registered_membership(validators);
    membership.register_slh_dsa_key(bls_key(&validators[ODD_ONE]), slh_dsa_key(&validators[0]));
    membership
}

/// The membership of `validators` named by their BLS keys, with each
/// validator's own SLH-DSA key registered except [`ODD_ONE`]'s.
fn membership_without_key(validators: &[Validator]) -> DualKeyMembership {
    let peers: Vec<_> = validators
        .iter()
        .map(|validator| peer_config(validator, SchemeId::Bls))
        .collect();
    let membership = DualKeyMembership::new(
        peers.clone(),
        peers,
        bls_key(&validators[0]),
        EPOCH_HEIGHT,
        EPOCH,
    );
    for (index, validator) in validators.iter().enumerate() {
        if index != ODD_ONE {
            membership.register_slh_dsa_key(bls_key(validator), slh_dsa_key(validator));
        }
    }
    membership
}

fn signer(validator: &Validator, coordinator: &Coordinator) -> Signer<TestTypesDualKey> {
    Signer::new(validator.private_key.clone(), coordinator.clone())
}

/// A signer with `validator`'s BLS secret alone.
fn bls_only_signer(validator: &Validator, coordinator: &Coordinator) -> Signer<TestTypesDualKey> {
    Signer::new(
        ConsensusPrivKey::from(validator.private_key.bls().clone()),
        coordinator.clone(),
    )
}

fn bls_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::Bls).unwrap()
}

fn slh_dsa_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa)
        .expect("a dual-key validator holds an SLH-DSA secret")
}

/// [`NUM_VALIDATORS`] dual-key validators of equal stake.
fn validators() -> Vec<Validator> {
    (0..NUM_VALIDATORS)
        .map(|index| dual_key_validator(SEED, index, U256::from(1), true))
        .collect()
}

fn outsider() -> Validator {
    dual_key_validator(SEED, OUTSIDER, U256::from(1), true)
}

/// `validator`'s BLS and SLH-DSA secrets with the outsider's Ed448 secret.
fn with_outsiders_ed448_secret(validator: &Validator) -> ConsensusPrivKey {
    ConsensusPrivKey::new(
        validator.private_key.bls().clone(),
        validator.private_key.slh_dsa().cloned(),
    )
    .with_ed448(outsider().private_key.ed448().cloned())
}

/// As [`registered_membership`], with the pair of [`ODD_ONE`]'s own SLH-DSA
/// key and the outsider's Ed448 key registered for [`ODD_ONE`].
fn membership_registering_another_ed448_key(validators: &[Validator]) -> DualKeyMembership {
    let membership = registered_membership(validators);
    let odd_one = &validators[ODD_ONE];
    let pair = HybridPubKey::new(
        odd_one
            .private_key
            .slh_dsa()
            .expect("a dual-key validator holds an SLH-DSA secret")
            .public_key(),
        outsider()
            .private_key
            .ed448()
            .expect("a dual-key validator holds an Ed448 secret")
            .public_key(),
    );
    membership.register_slh_dsa_key(bls_key(odd_one), ConsensusPubKey::SlhDsa(pair));
    membership
}
