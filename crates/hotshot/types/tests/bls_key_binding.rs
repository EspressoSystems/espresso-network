//! `BLSPubKey`'s private key, signature and certificate types become the dual-scheme consensus
//! types, and no byte of a BLS key, signature or certificate may change.
//!
//! The tests of today's behaviour name only `SignatureKey`'s associated types, so they hold
//! before and after the types are rebound. The others test the encoding of `ConsensusPrivKey`,
//! which is its BLS secret's, so a node's key file and key string stay as they are.

use std::collections::BTreeMap;

use alloy_primitives::{U256, hex};
use hotshot_types::{
    consensus_signature::{ConsensusDecodeError, ConsensusPrivKey},
    signature_key::{BLSPrivKey, BLSPubKey},
    slh_dsa::SlhDsaPrivKey,
    traits::signature_key::{PrivateSignatureKey, SchemeId, SignatureKey},
};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use tagged_base64::TaggedBase64;

type PrivateKey = <BLSPubKey as SignatureKey>::PrivateKey;
type Signature = <BLSPubKey as SignatureKey>::PureAssembledSignatureType;
type Qc = <BLSPubKey as SignatureKey>::QcType;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"bls key binding test message 32b";
const OTHER_MESSAGE: &[u8; 32] = &[8; 32];
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;

/// Private keys of `generated_from_seed_indexed`, as today's binary encodes them: the seed, the
/// index, the bytes in hex, and the tagged base64 string.
const PINNED_PRIVATE_KEYS: [([u8; 32], u64, &str, &str); 2] = [
    (
        [0; 32],
        0,
        "94d0e1e0f9fea53032cf2a6b38015d5c7c21aca844c2ac2d32d903dc2645e31d",
        "BLS_SIGNING_KEY~lNDh4Pn-pTAyzyprOAFdXHwhrKhEwqwtMtkD3CZF4x3o",
    ),
    (
        [42; 32],
        9,
        "69ebd69d11ca017c838a5c08533c700c2d7cd677be86eef2a673788d4a20ba29",
        "BLS_SIGNING_KEY~aevWnRHKAXyDilwIUzxwDC181ne-hu7ypnN4jUoguimf",
    ),
];

/// Not the encoding of any BLS secret, which is 32 bytes, little-endian, below the group order.
/// Today's `BLSPrivKey::from_bytes` reduces any bytes modulo the group order and never fails, and
/// a key that loads today must still load.
const ODD_SECRET_BYTES: [&[u8]; 4] = [&[], &[7; 31], &[7; 33], &[0xff; 32]];

#[test]
fn seeded_private_key_encodes_as_today() {
    for (seed, index, bytes, tagged) in PINNED_PRIVATE_KEYS {
        let (_, private_key) = BLSPubKey::generated_from_seed_indexed(seed, index);

        assert_eq!(
            hex::encode(PrivateSignatureKey::to_bytes(&private_key)),
            bytes,
            "index {index}"
        );
        assert_eq!(
            PrivateSignatureKey::to_tagged_base64(&private_key)
                .unwrap()
                .to_string(),
            tagged,
            "index {index}"
        );
    }
}

#[test]
fn pinned_private_key_decodes_to_the_seeded_key() {
    for (seed, index, bytes, tagged) in PINNED_PRIVATE_KEYS {
        let (public_key, private_key) = BLSPubKey::generated_from_seed_indexed(seed, index);

        let from_bytes =
            <PrivateKey as PrivateSignatureKey>::from_bytes(&hex::decode(bytes).unwrap()).unwrap();
        let from_tagged = PrivateKey::try_from(&TaggedBase64::parse(tagged).unwrap()).unwrap();
        assert_eq!(from_bytes, private_key, "index {index}: bytes");
        assert_eq!(from_tagged, private_key, "index {index}: tagged base64");
        assert_eq!(
            BLSPubKey::from_private(&from_tagged),
            public_key,
            "index {index}"
        );
    }
}

/// The certificate commitment reaches every leaf commitment, so it must not change for a BLS
/// certificate. The parts are `Yes`, `bitvec proof`, the signer bits `[0, 1, 1, 0]` in bincode,
/// `aggregated signature`, and the aggregate in bincode: the length of its tagged base64 bytes,
/// the tag `BLS_SIG`, the 64 bytes of the aggregate, and the checksum.
#[test]
fn bls_certificate_commitment_bytes_are_pinned() {
    let qc = bls_certificate();

    assert_eq!(
        hex::encode(BLSPubKey::commitment_bytes(&qc)),
        concat!(
            "596573",
            "6269747665632070726f6f66",
            "1300000000000000",
            "6269747665633a3a6f726465723a3a4c736230",
            "4000",
            "0400000000000000",
            "0100000000000000",
            "0600000000000000",
            "61676772656761746564207369676e6174757265",
            "5800000000000000",
            "0700000000000000",
            "424c535f534947",
            "4000000000000000",
            "ac49cd05f8dcd39df510e96c5b5ae70a967a0732235b1ac93bc057ebbba53c30",
            "9cd1d7be25e5e50aeba14bb673228f43c2cb38bfa447d88e2a7d972e2489f707",
            "30",
        )
    );
}

#[test]
fn check_rejects_a_bls_certificate_over_other_data() {
    let members = bls_members();
    let entries = stake_table(&members);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let qc = bls_certificate();
    BLSPubKey::check(&params, MESSAGE, &qc).unwrap();

    let result = BLSPubKey::check(&params, OTHER_MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn private_key_bytes_are_its_bls_secrets() {
    for bls in bls_secrets() {
        let key = ConsensusPrivKey::from(bls.clone());

        assert_eq!(
            PrivateSignatureKey::to_bytes(&key),
            PrivateSignatureKey::to_bytes(&bls)
        );
    }
}

/// A node's key string keeps its form.
#[test]
fn private_key_tagged_base64_is_its_bls_secrets() {
    for bls in bls_secrets() {
        let key = ConsensusPrivKey::from(bls.clone());

        let tagged = PrivateSignatureKey::to_tagged_base64(&key).unwrap();
        assert_eq!(tagged.tag(), "BLS_SIGNING_KEY");
        assert_eq!(tagged, PrivateSignatureKey::to_tagged_base64(&bls).unwrap());
    }
}

#[test]
fn private_key_from_bls_secret_bytes_has_no_slh_dsa_secret() {
    for bls in bls_secrets() {
        let bytes = PrivateSignatureKey::to_bytes(&bls);

        let key = <ConsensusPrivKey as PrivateSignatureKey>::from_bytes(&bytes).unwrap();
        assert_eq!(key.bls(), &bls);
        assert_eq!(key.slh_dsa(), None);
    }
}

#[test]
fn private_key_from_odd_bytes_is_what_the_bls_secret_decodes_to() {
    for bytes in ODD_SECRET_BYTES {
        let key = <ConsensusPrivKey as PrivateSignatureKey>::from_bytes(bytes).unwrap();

        assert_eq!(
            key,
            ConsensusPrivKey::from(BLSPrivKey::from_bytes(bytes)),
            "{bytes:?}"
        );
    }
}

#[test]
fn private_key_from_a_bls_signing_key_value_has_no_slh_dsa_secret() {
    for bls in bls_secrets() {
        let tagged = PrivateSignatureKey::to_tagged_base64(&bls).unwrap();

        let key = ConsensusPrivKey::try_from(&tagged).unwrap();
        assert_eq!(key.bls(), &bls);
        assert_eq!(key.slh_dsa(), None);
    }
}

/// Values that are not a BLS secret: an SLH-DSA secret, and the bytes of a BLS secret under the
/// tags of a BLS signature and a BLS public key.
#[test]
fn private_key_under_another_tag_is_an_unknown_tag() {
    let bls_bytes = PrivateSignatureKey::to_bytes(&bls_secrets().swap_remove(0));
    let others = [
        SlhDsaPrivKey::generate().unwrap().to_tagged_base64(),
        TaggedBase64::new("BLS_SIG", &bls_bytes).unwrap(),
        TaggedBase64::new("BLS_VER_KEY", &bls_bytes).unwrap(),
    ];

    for tagged in others {
        let result = ConsensusPrivKey::try_from(&tagged);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::UnknownTag(tag)) if *tag == tagged.tag()),
            "{}: {result:?}",
            tagged.tag()
        );
    }
}

#[test]
fn private_key_under_the_bls_tag_with_odd_bytes_is_what_the_bls_secret_decodes_to() {
    for bytes in ODD_SECRET_BYTES {
        let tagged = TaggedBase64::new("BLS_SIGNING_KEY", bytes).unwrap();

        let key = ConsensusPrivKey::try_from(&tagged).unwrap();
        assert_eq!(
            key,
            ConsensusPrivKey::from(BLSPrivKey::from_bytes(bytes)),
            "{bytes:?}"
        );
    }
}

/// The SLH-DSA secret is not written. A node loads it apart from its BLS secret.
#[test]
fn private_key_with_an_slh_dsa_secret_encodes_like_its_bls_secret() {
    for bls in bls_secrets() {
        let key = ConsensusPrivKey::new(bls.clone(), Some(SlhDsaPrivKey::generate().unwrap()));

        assert_eq!(
            PrivateSignatureKey::to_bytes(&key),
            PrivateSignatureKey::to_bytes(&bls)
        );
        assert_eq!(
            PrivateSignatureKey::to_tagged_base64(&key).unwrap(),
            PrivateSignatureKey::to_tagged_base64(&bls).unwrap()
        );
    }
}

#[test]
fn private_key_with_an_slh_dsa_secret_decodes_without_it() {
    for bls in bls_secrets() {
        let key = ConsensusPrivKey::new(bls.clone(), Some(SlhDsaPrivKey::generate().unwrap()));
        let bls_only = ConsensusPrivKey::from(bls);

        let bytes = PrivateSignatureKey::to_bytes(&key);
        assert_eq!(
            <ConsensusPrivKey as PrivateSignatureKey>::from_bytes(&bytes).unwrap(),
            bls_only
        );
        let tagged = PrivateSignatureKey::to_tagged_base64(&key).unwrap();
        assert_eq!(ConsensusPrivKey::try_from(&tagged).unwrap(), bls_only);
    }
}

/// BLS secrets made without `SignatureKey`, whose private key type is what changes.
fn bls_secrets() -> Vec<BLSPrivKey> {
    (0..3)
        .map(|seed| BLSPrivKey::generate(&mut ChaCha20Rng::seed_from_u64(seed)))
        .collect()
}

/// A BLS certificate of `MESSAGE` by the `SIGNERS` of a stake table with `STAKES`. BLS signing
/// and aggregation are deterministic, so it is the same certificate in every run.
fn bls_certificate() -> Qc {
    let members = bls_members();
    let entries = stake_table(&members);
    let signatures: BTreeMap<usize, Signature> = SIGNERS
        .iter()
        .map(|&index| {
            let signature = BLSPubKey::sign(&members[index].1, MESSAGE, SchemeId::Bls).unwrap();
            (index, signature)
        })
        .collect();
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    BLSPubKey::assemble(&params, &signatures).unwrap()
}

fn stake_table(
    members: &[(BLSPubKey, PrivateKey)],
) -> Vec<<BLSPubKey as SignatureKey>::StakeTableEntry> {
    members
        .iter()
        .zip(STAKES)
        .map(|((key, _), stake)| key.stake_table_entry(U256::from(stake)))
        .collect()
}

fn bls_members() -> Vec<(BLSPubKey, PrivateKey)> {
    (0..STAKES.len() as u64)
        .map(|index| BLSPubKey::generated_from_seed_indexed([0; 32], index))
        .collect()
}
