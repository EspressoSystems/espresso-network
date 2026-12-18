//! The Ed448 secret of a `ConsensusPrivKey`, held beside its BLS secret and its SLH-DSA secret.
//!
//! A node loads the Ed448 secret on its own, as it loads the SLH-DSA secret: the key still
//! encodes as its BLS secret alone, so key files and key strings keep their form, and decoding
//! gives a key without an Ed448 secret.

use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    ed448::Ed448PrivKey,
    signature_key::{BLSPrivKey, BLSPubKey},
    slh_dsa::SlhDsaPrivKey,
    traits::signature_key::{PrivateSignatureKey, SignatureKey},
};

// a. A key without an Ed448 secret.

#[test]
fn new_key_has_no_ed448_secret() {
    for slh_dsa in [None, Some(slh_dsa_secret())] {
        let key = ConsensusPrivKey::new(bls_secret(0), slh_dsa.clone());

        assert_eq!(
            key.ed448(),
            None,
            "a new key holds an Ed448 secret (SLH-DSA secret given: {})",
            slh_dsa.is_some()
        );
    }
}

#[test]
fn key_from_a_bls_secret_has_no_ed448_secret() {
    let key = ConsensusPrivKey::from(bls_secret(0));

    assert_eq!(
        key.ed448(),
        None,
        "a key from a BLS secret holds an Ed448 secret"
    );
}

// b. Setting the Ed448 secret.

#[test]
fn with_ed448_holds_the_ed448_secret() {
    let secret = ed448_secret(1);

    let key = ConsensusPrivKey::from(bls_secret(0)).with_ed448(Some(secret.clone()));

    assert_eq!(
        key.ed448(),
        Some(&secret),
        "the key does not hold the Ed448 secret it was given"
    );
}

#[test]
fn with_ed448_keeps_the_bls_and_slh_dsa_secrets() {
    let bls = bls_secret(0);
    for slh_dsa in [None, Some(slh_dsa_secret())] {
        let key =
            ConsensusPrivKey::new(bls.clone(), slh_dsa.clone()).with_ed448(Some(ed448_secret(1)));

        assert_eq!(key.bls(), &bls, "the BLS secret changed");
        assert_eq!(
            key.slh_dsa(),
            slh_dsa.as_ref(),
            "the SLH-DSA secret changed"
        );
    }
}

#[test]
fn with_ed448_replaces_the_ed448_secret() {
    let replacement = ed448_secret(2);

    let key = ConsensusPrivKey::from(bls_secret(0))
        .with_ed448(Some(ed448_secret(1)))
        .with_ed448(Some(replacement.clone()));

    assert_eq!(
        key.ed448(),
        Some(&replacement),
        "the second Ed448 secret did not replace the first"
    );
}

#[test]
fn with_ed448_none_removes_the_ed448_secret() {
    let key = ConsensusPrivKey::from(bls_secret(0))
        .with_ed448(Some(ed448_secret(1)))
        .with_ed448(None);

    assert_eq!(key.ed448(), None, "the Ed448 secret was not removed");
}

// c. The encoding.

/// The Ed448 secret is not written. A node loads it apart from its BLS secret.
#[test]
fn key_with_an_ed448_secret_encodes_like_its_bls_secret() {
    for index in 0..3 {
        let bls = bls_secret(index);
        let key = ConsensusPrivKey::new(bls.clone(), Some(slh_dsa_secret()))
            .with_ed448(Some(ed448_secret(1)));

        assert_eq!(
            PrivateSignatureKey::to_bytes(&key),
            PrivateSignatureKey::to_bytes(&bls),
            "index {index}: the bytes are not those of the BLS secret"
        );
        assert_eq!(
            PrivateSignatureKey::to_tagged_base64(&key).unwrap(),
            PrivateSignatureKey::to_tagged_base64(&bls).unwrap(),
            "index {index}: the tagged base64 is not that of the BLS secret"
        );
    }
}

#[test]
fn key_with_an_ed448_secret_decodes_without_it() {
    for index in 0..3 {
        let bls = bls_secret(index);
        let key = ConsensusPrivKey::from(bls.clone()).with_ed448(Some(ed448_secret(1)));

        let bytes = PrivateSignatureKey::to_bytes(&key);
        let from_bytes = <ConsensusPrivKey as PrivateSignatureKey>::from_bytes(&bytes).unwrap();
        assert_eq!(
            from_bytes.ed448(),
            None,
            "index {index}: the key decoded from bytes holds an Ed448 secret"
        );
        assert_eq!(
            from_bytes,
            ConsensusPrivKey::from(bls.clone()),
            "index {index}: the key decoded from bytes is not its BLS secret alone"
        );

        let tagged = PrivateSignatureKey::to_tagged_base64(&key).unwrap();
        let from_tagged = ConsensusPrivKey::try_from(&tagged).unwrap();
        assert_eq!(
            from_tagged.ed448(),
            None,
            "index {index}: the key decoded from tagged base64 holds an Ed448 secret"
        );
    }
}

// d. Debug output.

#[test]
fn debug_output_does_not_show_the_ed448_secret() {
    let secret = ed448_secret(1);
    let secret_tb64 = secret.to_tagged_base64().to_string();
    let secret_bytes = format!("{:?}", &secret.to_bytes()[..]);

    let key = ConsensusPrivKey::from(bls_secret(0)).with_ed448(Some(secret));
    let debug = format!("{key:?}");

    assert!(
        !debug.contains(&secret_tb64),
        "the key shows the Ed448 secret's tagged base64: {debug}"
    );
    assert!(
        !debug.contains(&secret_bytes),
        "the key shows the Ed448 secret's bytes: {debug}"
    );
}

// e. Equality.

#[test]
fn keys_that_differ_only_in_their_ed448_secret_are_not_equal() {
    assert_ne!(
        key_with_ed448(Some(ed448_secret(1))),
        key_with_ed448(Some(ed448_secret(2))),
        "keys with two Ed448 secrets are equal"
    );
    assert_ne!(
        key_with_ed448(Some(ed448_secret(1))),
        key_with_ed448(None),
        "a key with an Ed448 secret equals the key without it"
    );
}

#[test]
fn keys_with_the_same_ed448_secret_are_equal() {
    assert_eq!(
        key_with_ed448(Some(ed448_secret(1))),
        key_with_ed448(Some(ed448_secret(1))),
        "keys with one Ed448 secret are not equal"
    );
}

/// The key of one BLS secret and one SLH-DSA secret, with `ed448` as its Ed448 secret.
fn key_with_ed448(ed448: Option<Ed448PrivKey>) -> ConsensusPrivKey {
    ConsensusPrivKey::new(bls_secret(0), Some(slh_dsa_secret())).with_ed448(ed448)
}

/// The BLS secret of `generated_from_seed_indexed` at `index`.
fn bls_secret(index: u64) -> BLSPrivKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], index)
        .1
        .bls()
        .clone()
}

/// The Ed448 secret of 57 bytes `byte`. Any 57 bytes are an Ed448 secret.
fn ed448_secret(byte: u8) -> Ed448PrivKey {
    Ed448PrivKey::try_from(&[byte; Ed448PrivKey::LEN][..]).unwrap()
}

fn slh_dsa_secret() -> SlhDsaPrivKey {
    SlhDsaPrivKey::from_seed(&[9; 48]).unwrap()
}
