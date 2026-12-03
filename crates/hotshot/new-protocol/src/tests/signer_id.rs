//! `hotshot_types::signer::Signer::id`, against its public API.
//!
//! The id is the node's public key for a message of an epoch. Until a second
//! signature scheme exists, it is the public key of the signer's private key in
//! every epoch, and it checks what the signer signs for that epoch.

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    consensus_signature::ConsensusPrivKey, data::EpochNumber, signature_key::BLSPubKey,
    signer::Signer, traits::signature_key::SignatureKey,
};

use super::common::signing::test_signer;

/// Data of the size of a commitment, as consensus signs.
const DATA: &[u8] = &[7; 32];
const OTHER_DATA: &[u8] = &[8; 32];

/// The key pair of the test node with index `i`, a member of the stake table
/// of the test memberships.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// Every kind of epoch a message can name: none, both genesis epochs, an
/// epoch whose stake table is not loaded, and the largest epoch.
fn epochs() -> [Option<EpochNumber>; 5] {
    [
        None,
        Some(EpochNumber::genesis()),
        Some(EpochNumber::genesis() + 1),
        Some(EpochNumber::new(50)),
        Some(EpochNumber::new(u64::MAX)),
    ]
}

/// The id is the public key of the signer's private key: the public half of
/// the test key pair.
#[test]
fn id_is_the_public_key_of_the_private_key() {
    for i in [0, 3, 9] {
        let (public_key, private_key) = key_pair(i);
        let signer = test_signer(&private_key);

        let id = signer.id(None);

        assert_eq!(*id, public_key, "key {i}: the public half of the pair");
        assert_eq!(
            *id,
            BLSPubKey::from_private(&private_key),
            "key {i}: the key of the private key"
        );
    }
}

/// The id is the same key for no epoch and for every epoch, also for an epoch
/// whose stake table is not loaded and for the largest epoch.
#[tokio::test]
async fn id_is_the_same_for_every_epoch() {
    let (public_key, private_key) = key_pair(3);
    let signer = test_signer(&private_key);

    for epoch in epochs() {
        assert_eq!(*signer.id(epoch), public_key, "epoch {epoch:?}");
    }
}

/// What `sign` signs for an epoch whose stake table is in memory, or for no
/// epoch, verifies under the id for the same epoch, and only over the data
/// that was signed.
#[tokio::test]
async fn id_validates_what_sign_signs_for_the_same_epoch() {
    let (_, private_key) = key_pair(3);
    let signer = test_signer(&private_key);

    for epoch in [
        None,
        Some(EpochNumber::genesis()),
        Some(EpochNumber::genesis() + 1),
    ] {
        let signature = signer.sign(epoch, DATA).expect("the signer signs");

        let id = signer.id(epoch);

        assert!(id.validate(&signature, DATA), "epoch {epoch:?}");
        assert!(
            !id.validate(&signature, OTHER_DATA),
            "epoch {epoch:?}: not valid over other data"
        );
    }
}

/// Signers of different private keys have different ids, in every epoch.
#[tokio::test]
async fn signers_of_different_keys_have_different_ids() {
    let signers: Vec<Signer<TestTypes>> = [0, 3, 4, 9]
        .into_iter()
        .map(|i| test_signer(&key_pair(i).1))
        .collect();

    for epoch in epochs() {
        for (i, a) in signers.iter().enumerate() {
            for b in &signers[i + 1..] {
                assert_ne!(a.id(epoch), b.id(epoch), "epoch {epoch:?}");
            }
        }
    }
}

/// A clone of a signer has the same id as the signer, in every epoch.
#[tokio::test]
async fn a_clone_has_the_same_id() {
    let (public_key, private_key) = key_pair(5);
    let signer = test_signer(&private_key);

    let clone = signer.clone();

    for epoch in epochs() {
        assert_eq!(clone.id(epoch), signer.id(epoch), "epoch {epoch:?}");
        assert_eq!(*clone.id(epoch), public_key, "epoch {epoch:?}");
    }
}
