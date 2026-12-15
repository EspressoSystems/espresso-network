//! `SignatureKey::sign` and `SignatureKey::from_private_for` take the
//! signature scheme to use.
//!
//! A `BLSPubKey` signs and has a public key only for `SchemeId::Bls`, as
//! before. For `SchemeId::SlhDsa` it has neither, even when its private key
//! holds an SLH-DSA secret.

use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    signature_key::BLSPubKey,
    traits::signature_key::{SchemeId, SignatureKey},
};

/// Data of the size of a commitment, as consensus signs.
const DATA: &[u8] = &[7; 32];
const OTHER_DATA: &[u8] = &[8; 32];

/// Every signature scheme.
const SCHEMES: [SchemeId; 2] = [SchemeId::Bls, SchemeId::SlhDsa];

/// The BLS scheme signs the data with the BLS key: the signature verifies
/// under the public key of the private key, also for empty data.
#[test]
fn bls_scheme_makes_a_signature_the_bls_key_verifies() {
    for (public_key, private_key) in key_pairs() {
        for data in [DATA, &[][..]] {
            let signature =
                BLSPubKey::sign(&private_key, data, SchemeId::Bls).expect("the BLS key signs");

            assert!(
                public_key.validate(&signature, data),
                "key {public_key}, data {data:?}: the public half of the pair"
            );
            assert!(
                BLSPubKey::from_private(&private_key).validate(&signature, data),
                "key {public_key}, data {data:?}: the key of the private key"
            );
        }
    }
}

/// A signature of the BLS scheme verifies under no other key, and over no
/// other data.
#[test]
fn bls_signature_verifies_only_under_its_key_and_over_its_data() {
    let pairs = key_pairs();
    for (i, (public_key, private_key)) in pairs.iter().enumerate() {
        let signature =
            BLSPubKey::sign(private_key, DATA, SchemeId::Bls).expect("the BLS key signs");

        assert!(
            !public_key.validate(&signature, OTHER_DATA),
            "key {public_key}: not valid over other data"
        );
        let others = pairs.iter().enumerate().filter(|(j, _)| *j != i);
        for (_, (other_key, _)) in others {
            assert!(
                !other_key.validate(&signature, DATA),
                "key {public_key}: not valid under key {other_key}"
            );
        }
    }
}

/// BLS signing is deterministic: the same key and data give the same bytes
/// twice, while other data or another key give other bytes.
#[test]
fn bls_scheme_gives_the_same_signature_for_the_same_key_and_data() {
    let pairs = key_pairs();
    let sign = |private_key: &ConsensusPrivKey, data: &[u8]| {
        BLSPubKey::sign(private_key, data, SchemeId::Bls).expect("the BLS key signs")
    };
    for (i, (public_key, private_key)) in pairs.iter().enumerate() {
        let first = sign(private_key, DATA);

        assert_eq!(first, sign(private_key, DATA), "key {public_key}");
        assert_ne!(
            first,
            sign(private_key, OTHER_DATA),
            "key {public_key}: other data"
        );
        let (other_key, other_private_key) = &pairs[(i + 1) % pairs.len()];
        assert_ne!(
            first,
            sign(other_private_key, DATA),
            "key {public_key}: key {other_key}"
        );
    }
}

/// A `BLSPubKey` never signs with the SLH-DSA scheme, so signing fails, also
/// for empty data.
#[test]
fn slh_dsa_scheme_fails_to_sign_with_a_bls_key() {
    for (public_key, private_key) in key_pairs() {
        for data in [DATA, &[][..]] {
            let result = BLSPubKey::sign(&private_key, data, SchemeId::SlhDsa);

            assert!(
                result.is_err(),
                "key {public_key}, data {data:?}: signed {result:?}"
            );
        }
    }
}

/// The BLS public key of a BLS private key is the public half of the key
/// pair, the key `from_private` gives.
#[test]
fn from_private_for_bls_is_the_public_key_of_the_pair() {
    for (public_key, private_key) in key_pairs() {
        let key = BLSPubKey::from_private_for(&private_key, SchemeId::Bls);

        assert_eq!(key, Some(public_key), "the public half of the pair");
        assert_eq!(
            key,
            Some(BLSPubKey::from_private(&private_key)),
            "key {public_key}: the key `from_private` gives"
        );
    }
}

/// A `BLSPubKey` is never an SLH-DSA key, so it has no SLH-DSA public key.
#[test]
fn from_private_for_slh_dsa_is_none_for_a_bls_key() {
    for (public_key, private_key) in key_pairs() {
        let key = BLSPubKey::from_private_for(&private_key, SchemeId::SlhDsa);

        assert_eq!(key, None, "key {public_key}");
    }
}

/// For every scheme, a private key signs exactly when it has a public key of
/// that scheme. That public key reports the scheme and verifies the signature.
#[test]
fn a_key_signs_with_a_scheme_exactly_when_it_has_a_public_key_of_it() {
    for (public_key, private_key) in key_pairs() {
        for scheme in SCHEMES {
            let key = BLSPubKey::from_private_for(&private_key, scheme);
            let signature = BLSPubKey::sign(&private_key, DATA, scheme);

            match (key, signature) {
                (Some(key), Ok(signature)) => {
                    assert_eq!(key.scheme(), scheme, "pair {public_key}, {scheme:?}");
                    assert!(
                        key.validate(&signature, DATA),
                        "pair {public_key}, {scheme:?}: the key verifies the signature"
                    );
                },
                (None, Err(_)) => {},
                (key, signature) => panic!(
                    "pair {public_key}, {scheme:?}: public key {key:?}, but signing gave \
                     {signature:?}"
                ),
            }
        }
    }
}

/// Key pairs from several seeds, and several indices of each seed.
fn key_pairs() -> Vec<(BLSPubKey, ConsensusPrivKey)> {
    [[0u8; 32], [1; 32], [42; 32]]
        .into_iter()
        .flat_map(|seed| {
            [0, 1, 9]
                .into_iter()
                .map(move |index| BLSPubKey::generated_from_seed_indexed(seed, index))
        })
        .collect()
}
