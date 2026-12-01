//! `hotshot_types::signer::Signer`, against its public API.
//!
//! The signer signs with the node's consensus key. Until a second signature
//! scheme exists, the epoch it signs for does not change the signature: it is
//! exactly the one `SignatureKey::sign` makes with the same key and data.

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::EpochNumber,
    epoch_membership::EpochMembership,
    signature_key::{BLSPrivKey, BLSPubKey},
    signer::Signer,
    traits::signature_key::{PrivateSignatureKey, SignatureKey},
};

use super::common::utils::mock_membership;

/// Data of the size of a commitment, as consensus signs.
const DATA: &[u8] = &[7; 32];
const OTHER_DATA: &[u8] = &[8; 32];

/// The key pair of the test node with index `i`, a member of the stake table
/// of [`mock_membership`].
fn key_pair(i: u64) -> (BLSPubKey, BLSPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// The membership of `epoch` in the ten-node committee of [`mock_membership`].
/// Building it needs a Tokio runtime.
fn membership(epoch: EpochNumber) -> EpochMembership<TestTypes> {
    mock_membership()
        .membership_for_epoch(epoch)
        .expect("the epoch resolves")
}

fn key_signature(
    private_key: &BLSPrivKey,
    data: &[u8],
) -> <BLSPubKey as SignatureKey>::PureAssembledSignatureType {
    BLSPubKey::sign(private_key, data).expect("the key signs")
}

/// For a message of either genesis epoch, `sign` makes the key's own
/// signature of the data, which verifies under the node's public key only,
/// and over that data only.
#[tokio::test]
async fn sign_makes_the_keys_signature_of_the_data() {
    let (public_key, private_key) = key_pair(3);
    let (other_key, _) = key_pair(4);
    let signer = Signer::<TestTypes>::new(private_key.clone());

    for epoch in [EpochNumber::genesis(), EpochNumber::genesis() + 1] {
        let signature = signer
            .sign(&membership(epoch), DATA)
            .expect("the signer signs");

        assert_eq!(
            signature,
            key_signature(&private_key, DATA),
            "epoch {epoch}: the bytes of the key's own signature"
        );
        assert!(public_key.validate(&signature, DATA), "epoch {epoch}");
        assert!(
            !other_key.validate(&signature, DATA),
            "epoch {epoch}: not valid under another key"
        );
        assert!(
            !public_key.validate(&signature, OTHER_DATA),
            "epoch {epoch}: not valid over other data"
        );
    }
}

/// `sign_without_membership` makes the key's own signature of the data, which
/// verifies under the node's public key only, and over that data only.
#[test]
fn sign_without_membership_makes_the_keys_signature_of_the_data() {
    let (public_key, private_key) = key_pair(3);
    let (other_key, _) = key_pair(4);
    let signer = Signer::<TestTypes>::new(private_key.clone());

    let signature = signer
        .sign_without_membership(DATA)
        .expect("the signer signs");

    assert_eq!(signature, key_signature(&private_key, DATA));
    assert!(public_key.validate(&signature, DATA));
    assert!(
        !other_key.validate(&signature, DATA),
        "not valid under another key"
    );
    assert!(
        !public_key.validate(&signature, OTHER_DATA),
        "not valid over other data"
    );
}

/// Both ways of signing give the same bytes for the same data, also for
/// empty data, which the storage records of DA proposals sign.
#[tokio::test]
async fn both_ways_of_signing_agree_also_on_empty_data() {
    let (public_key, private_key) = key_pair(0);
    let signer = Signer::<TestTypes>::new(private_key.clone());
    let membership = membership(EpochNumber::genesis());

    for data in [DATA, &[][..]] {
        let with = signer.sign(&membership, data).expect("the signer signs");
        let without = signer
            .sign_without_membership(data)
            .expect("the signer signs");
        assert_eq!(with, without, "data {data:?}");
        assert_eq!(with, key_signature(&private_key, data), "data {data:?}");
        assert!(public_key.validate(&with, data), "data {data:?}");
    }
}

/// The debug output shows the private key in none of the forms it can be
/// written in.
#[test]
fn debug_does_not_reveal_the_private_key() {
    let (_, private_key) = key_pair(5);
    let signer = Signer::<TestTypes>::new(private_key.clone());

    let rendered = format!("{signer:?}");

    let bytes = <BLSPrivKey as PrivateSignatureKey>::to_bytes(&private_key);
    let tagged = <BLSPrivKey as PrivateSignatureKey>::to_tagged_base64(&private_key)
        .expect("the key encodes")
        .to_string();
    let tagged_value = tagged
        .split_once('~')
        .map_or(tagged.as_str(), |(_, value)| value)
        .to_string();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let forms = [
        ("its debug output", format!("{private_key:?}")),
        ("its tagged base64 string", tagged.clone()),
        ("the base64 part of its tagged string", tagged_value),
        ("its bytes in lower-case hex", hex.clone()),
        ("its bytes in upper-case hex", hex.to_uppercase()),
        ("its bytes as a debug list", format!("{bytes:?}")),
    ];
    for (form, text) in forms {
        assert!(!text.is_empty(), "setup: the key has {form}");
        assert!(
            !rendered.contains(&text),
            "the signer's debug output {rendered:?} contains the private key as {form}"
        );
    }
}
