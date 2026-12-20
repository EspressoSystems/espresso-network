//! The forms of the post-quantum consensus form that no name of its variants may change: the
//! bincode index of its `SchemeId`, the tags and bytes of its key, signature and certificate, the
//! order of its keys after BLS keys, and the `Display` and `Debug` text of a consensus key.
//!
//! The tests never name the post-quantum variants, so they read the same under any name. They get
//! the post-quantum scheme from its bincode index, keys, signatures and certificates of it from
//! the functions that take a `SchemeId`, and fixed values from tagged values built by hand. The
//! pinned strings and digests are those of `tagged_forms.rs` and `data/v7/consensus_key.json`.

use std::{collections::BTreeMap, str::FromStr};

use alloy_primitives::{U256, hex};
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    ed448::{Ed448PrivKey, Ed448Signature},
    hybrid::HybridSignature,
    signature_key::BLSPubKey,
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

const KEY_TAG: &str = "SLH_DSA_SHA2_128F_ED448_VER_KEY";
const SIGNATURE_TAG: &str = "SLH_DSA_SHA2_128F_ED448_SIG";
const CERTIFICATE_TAG: &str = "SLH_DSA_SHA2_128F_ED448_QC";

/// The hybrid key pinned in `tagged_forms.rs`: an SLH-DSA-SHA2-128f key, then the Ed448 key of
/// RFC 8032 section 7.4.
const HYBRID_KEY: &str = "SLH_DSA_SHA2_128F_ED448_VER_KEY~ISIjJCUmJygpKissLS4vMKM1ahKDrJLcrmo2lgrOJgBf10SbWbRh_Sznh-xhatRqHaE0JIWnDh-KDqddgOlneO3xJHabRscGG9Z4PfHlD2zR-hq-r-glYYCy";
/// The raw bytes of `HYBRID_KEY`.
const HYBRID_KEY_BYTES: &str = concat!(
    "2122232425262728292a2b2c2d2e2f30a3356a1283ac92dcae6a36960ace2600",
    "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778",
    "edf124769b46c7061bd6783df1e50f6cd1fa1abeafe8256180",
);
/// `HYBRID_KEY` in bincode: the length of the canonical bytes; the tag and the value, each after
/// its length; the checksum.
const HYBRID_KEY_BINCODE: &str = concat!(
    "8900000000000000",
    "1f00000000000000",
    "534c485f4453415f534841325f313238465f45443434385f5645525f4b4559",
    "5900000000000000",
    "2122232425262728292a2b2c2d2e2f30a3356a1283ac92dcae6a36960ace2600",
    "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778",
    "edf124769b46c7061bd6783df1e50f6cd1fa1abeafe8256180",
    "b2",
);

/// The BLS key of `data/v7/consensus_key.json`.
const BLS_KEY: &str = "BLS_VER_KEY~bQszS-QKYvUij2g20VqS8asttGSb95NrTu2PUj0uMh1CBUxNy1FqyPDjZqB29M7ZbjWqj79QkEOWkpga84AmDYUeTuWmy-0P1AdKHD3ehc-dKvei78BDj5USwXPJiDUlCxvYs_9rWYhagaq-5_LXENr78xel17spftNd5MA1Mw5U";

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"hybrid rename forms message!!!!!";
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;

// The bincode index of `SchemeId`.

#[test]
fn bls_scheme_id_bincode_is_index_zero() {
    assert_eq!(bincode::serialize(&SchemeId::Bls).unwrap(), [0, 0, 0, 0]);
    assert_eq!(
        bincode_opts().serialize(&SchemeId::Bls).unwrap(),
        [0, 0, 0, 0]
    );
    assert_eq!(
        bincode::deserialize::<SchemeId>(&[0, 0, 0, 0]).unwrap(),
        SchemeId::Bls
    );
    assert_eq!(
        bincode_opts()
            .deserialize::<SchemeId>(&[0, 0, 0, 0])
            .unwrap(),
        SchemeId::Bls
    );
}

#[test]
fn post_quantum_scheme_id_bincode_is_index_one() {
    let scheme = post_quantum_scheme();

    assert_ne!(scheme, SchemeId::Bls);
    assert_eq!(bincode::serialize(&scheme).unwrap(), [1, 0, 0, 0]);
    assert_eq!(bincode_opts().serialize(&scheme).unwrap(), [1, 0, 0, 0]);
    assert_eq!(
        bincode_opts()
            .deserialize::<SchemeId>(&[1, 0, 0, 0])
            .unwrap(),
        scheme
    );
}

#[test]
fn scheme_id_bincode_index_two_does_not_decode() {
    let result = bincode::deserialize::<SchemeId>(&[2, 0, 0, 0]);
    assert!(result.is_err(), "bincode: {result:?}");
    let result = bincode_opts().deserialize::<SchemeId>(&[2, 0, 0, 0]);
    assert!(result.is_err(), "bincode_opts: {result:?}");
}

/// Index 1 is the scheme of the hybrid key: the key a private key gives for it, and the key the
/// hybrid key tag decodes to.
#[test]
fn post_quantum_scheme_is_the_scheme_of_the_hybrid_key() {
    let scheme = post_quantum_scheme();
    let own = validator(0);

    let key = ConsensusPubKey::from_private_for(&own, scheme).unwrap();
    assert_eq!(key.scheme(), scheme);
    assert_eq!(TaggedBase64::from(&key).tag(), KEY_TAG);
    assert_eq!(
        ConsensusPubKey::from_str(HYBRID_KEY).unwrap().scheme(),
        scheme
    );

    let key = ConsensusPubKey::from_private_for(&own, SchemeId::Bls).unwrap();
    assert_eq!(key.scheme(), SchemeId::Bls);
    assert_eq!(TaggedBase64::from(&key).tag(), "BLS_VER_KEY");
    assert_eq!(
        ConsensusPubKey::from_str(BLS_KEY).unwrap().scheme(),
        SchemeId::Bls
    );
}

// Tags and bytes of the post-quantum key, signature and certificate.

#[test]
fn post_quantum_key_forms_are_pinned() {
    let key = ConsensusPubKey::from_str(HYBRID_KEY).unwrap();

    let tagged = TaggedBase64::from(&key);
    assert_eq!(tagged.tag(), KEY_TAG);
    assert_eq!(hex::encode(tagged.value()), HYBRID_KEY_BYTES);
    assert_eq!(tagged.to_string(), HYBRID_KEY);
    assert_eq!(hex::encode(key.to_bytes()), HYBRID_KEY_BYTES);
    let json = format!("\"{HYBRID_KEY}\"");
    assert_eq!(serde_json::to_string(&key).unwrap(), json);
    assert_eq!(
        hex::encode(bincode::serialize(&key).unwrap()),
        HYBRID_KEY_BINCODE
    );
    assert_eq!(
        hex::encode(bincode_opts().serialize(&key).unwrap()),
        HYBRID_KEY_BINCODE
    );

    assert_eq!(ConsensusPubKey::try_from(&tagged).unwrap(), key);
    assert_eq!(
        ConsensusPubKey::from_bytes(&hex::decode(HYBRID_KEY_BYTES).unwrap()).unwrap(),
        key
    );
    assert_eq!(serde_json::from_str::<ConsensusPubKey>(&json).unwrap(), key);
    let bytes = hex::decode(HYBRID_KEY_BINCODE).unwrap();
    assert_eq!(
        bincode::deserialize::<ConsensusPubKey>(&bytes).unwrap(),
        key
    );
}

/// The value is the SLH-DSA signature's bytes, then the Ed448 signature's. The digests are those
/// `tagged_forms.rs` pins for the bare hybrid signature of the same bytes.
#[test]
fn post_quantum_signature_forms_are_pinned() {
    const JSON_SHA256: &str = "32ead29a3fc0bfd1b1699645098eec4315f4cc5a144b6c78a338a73c9ef498a5";
    const BINCODE_SHA256: &str = "39d330a1e8bef1c2e269e8e0bce84974b1893f0aa58493bab2b10d551f393976";
    let expected = TaggedBase64::new(SIGNATURE_TAG, &pattern(HybridSignature::LEN)).unwrap();
    let signature = ConsensusSignature::try_from(&expected).unwrap();

    assert_eq!(TaggedBase64::from(&signature), expected);
    assert_encodes_as(&signature, &expected);
    let json = serde_json::to_string(&signature).unwrap();
    assert_eq!(json.len(), 22968);
    assert_eq!(sha256(json.as_bytes()), JSON_SHA256);
    let bincode = bincode::serialize(&signature).unwrap();
    assert_eq!(bincode.len(), 17254);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_decodes_from(&expected, &signature);
}

/// A signature for the post-quantum scheme is a hybrid signature under the hybrid signature tag,
/// and the hybrid key of its signer validates it.
#[test]
fn signature_for_the_post_quantum_scheme_has_the_hybrid_signature_tag() {
    let scheme = post_quantum_scheme();
    let own = validator(0);

    let signature = ConsensusPubKey::sign(&own, MESSAGE, scheme).unwrap();
    let tagged = TaggedBase64::from(&signature);
    assert_eq!(tagged.tag(), SIGNATURE_TAG);
    assert_eq!(tagged.value().len(), HybridSignature::LEN);
    assert_eq!(ConsensusSignature::try_from(&tagged).unwrap(), signature);
    let key = ConsensusPubKey::from_private_for(&own, scheme).unwrap();
    assert!(key.validate(&signature, MESSAGE));
}

/// The value is the hybrid signatures joined end to end; the signer bits follow it. The digest is
/// the one `tagged_forms.rs` pins for the bare hybrid certificate of the same signatures.
#[test]
fn post_quantum_certificate_forms_are_pinned() {
    const BINCODE_SHA256: &str = "082212ff14ad4570616ec197476c3b8c1b25c7ff251de18071b90609bf087c22";
    let expected = (
        TaggedBase64::new(CERTIFICATE_TAG, &filler_hybrid_signatures()).unwrap(),
        bitvec![0, 1, 1, 0],
    );
    let bytes = bincode::serialize(&expected).unwrap();
    let qc = bincode::deserialize::<ConsensusQc>(&bytes).unwrap();

    assert_eq!(qc.signer_bits(), bits![0, 1, 1, 0]);
    assert_encodes_as(&qc, &expected);
    let bincode = bincode::serialize(&qc).unwrap();
    assert_eq!(bincode.len(), 34508);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_decodes_from(&expected, &qc);
}

/// A certificate over a table of hybrid keys is the pair of the hybrid certificate tag over the
/// signers' signatures in table order, and the signer bits.
#[test]
fn certificate_over_a_table_of_the_post_quantum_scheme_has_the_hybrid_certificate_tag() {
    let scheme = post_quantum_scheme();
    let validators = validators();
    let entries = table(&validators, scheme);
    let params = ConsensusPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let signatures: BTreeMap<usize, ConsensusSignature> = SIGNERS
        .iter()
        .map(|&index| {
            let signature = ConsensusPubKey::sign(&validators[index], MESSAGE, scheme).unwrap();
            (index, signature)
        })
        .collect();

    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();
    let joined: Vec<u8> = signatures
        .values()
        .flat_map(|signature| TaggedBase64::from(signature).value())
        .collect();
    let expected = (
        TaggedBase64::new(CERTIFICATE_TAG, &joined).unwrap(),
        bitvec![0, 1, 1, 0],
    );
    assert_encodes_as(&qc, &expected);
    assert_decodes_from(&expected, &qc);
    ConsensusPubKey::check(&params, MESSAGE, &qc).unwrap();
}

// Order of the key forms.

/// Every BLS key sorts before every hybrid key, whatever the bytes of the two.
#[test]
fn bls_keys_sort_before_post_quantum_keys() {
    let validators = validators();
    let bls = keys(&validators, SchemeId::Bls);
    let hybrid = keys(&validators, post_quantum_scheme());

    for a in &bls {
        for b in &hybrid {
            assert!(a < b, "{a} sorts after {b}");
            assert_eq!(b.cmp(a), std::cmp::Ordering::Greater, "{b} and {a}");
        }
    }
    let mut sorted: Vec<_> = hybrid.iter().chain(&bls).copied().collect();
    sorted.sort();
    let schemes: Vec<_> = sorted.iter().map(SignatureKey::scheme).collect();
    let (first, last) = schemes.split_at(bls.len());
    assert!(first.iter().all(|&scheme| scheme == SchemeId::Bls));
    assert!(last.iter().all(|&scheme| scheme == post_quantum_scheme()));
}

#[test]
fn pinned_bls_key_sorts_before_pinned_hybrid_key() {
    let bls = ConsensusPubKey::from_str(BLS_KEY).unwrap();
    let hybrid = ConsensusPubKey::from_str(HYBRID_KEY).unwrap();

    assert!(bls < hybrid);
    assert!(hybrid > bls);
}

// `Display` and `Debug` of a consensus key.

#[test]
fn post_quantum_key_display_and_debug_are_its_tagged_base64_string() {
    let key = ConsensusPubKey::from_str(HYBRID_KEY).unwrap();

    assert_eq!(key.to_string(), HYBRID_KEY);
    assert_eq!(format!("{key:?}"), HYBRID_KEY);
}

#[test]
fn bls_key_display_and_debug_are_its_tagged_base64_string() {
    let key = ConsensusPubKey::from_str(BLS_KEY).unwrap();

    assert_eq!(key.to_string(), BLS_KEY);
    assert_eq!(format!("{key:?}"), BLS_KEY);
}

#[test]
fn post_quantum_key_from_a_private_key_displays_as_its_hybrid_key() {
    let own = validator(0);
    let key = ConsensusPubKey::from_private_for(&own, post_quantum_scheme()).unwrap();
    let expected = TaggedBase64::from(&own.hybrid().unwrap().public_key()).to_string();

    assert!(expected.starts_with(&format!("{KEY_TAG}~")), "{expected}");
    assert_eq!(key.to_string(), expected);
    assert_eq!(format!("{key:?}"), expected);
}

/// The scheme at bincode index 1, so that no test names its variant.
fn post_quantum_scheme() -> SchemeId {
    bincode::deserialize::<SchemeId>(&1u32.to_le_bytes()).unwrap()
}

/// Checks that `value` encodes to the bytes `expected` encodes to, in every wire encoding.
fn assert_encodes_as<T: Serialize, E: Serialize>(value: &T, expected: &E) {
    assert_eq!(
        bincode::serialize(value).unwrap(),
        bincode::serialize(expected).unwrap(),
        "bincode"
    );
    assert_eq!(
        bincode_opts().serialize(value).unwrap(),
        bincode_opts().serialize(expected).unwrap(),
        "bincode_opts"
    );
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        serde_json::to_string(expected).unwrap(),
        "JSON"
    );
}

/// Checks that what `encoded` encodes to decodes as `expected`, in every wire encoding.
fn assert_decodes_from<E, T>(encoded: &E, expected: &T)
where
    E: Serialize,
    T: DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = bincode::serialize(encoded).unwrap();
    assert_eq!(
        &bincode::deserialize::<T>(&bytes).unwrap(),
        expected,
        "bincode"
    );
    let bytes = bincode_opts().serialize(encoded).unwrap();
    assert_eq!(
        &bincode_opts().deserialize::<T>(&bytes).unwrap(),
        expected,
        "bincode_opts"
    );
    let json = serde_json::to_string(encoded).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), expected, "JSON");
}

/// The signatures of the certificate `tagged_forms.rs` pins, joined end to end: for signers 1
/// and 2, an SLH-DSA half of the filler byte `fill` and an Ed448 half of the byte `fill + 2`.
fn filler_hybrid_signatures() -> Vec<u8> {
    [1u8, 2]
        .into_iter()
        .flat_map(|fill| {
            [
                vec![fill; ConsensusParameterSet::SIGNATURE_LEN],
                vec![fill + 2; Ed448Signature::LEN],
            ]
            .concat()
        })
        .collect()
}

/// `len` bytes that count up from zero, modulo 251, so that no two nearby bytes are equal.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A stake table of `validators`' keys for `scheme`, one for each of `STAKES`.
fn table(
    validators: &[ConsensusPrivKey],
    scheme: SchemeId,
) -> Vec<StakeTableEntry<ConsensusPubKey>> {
    keys(validators, scheme)
        .into_iter()
        .zip(STAKES)
        .map(|(stake_key, stake)| StakeTableEntry {
            stake_key,
            stake_amount: U256::from(stake),
        })
        .collect()
}

fn keys(validators: &[ConsensusPrivKey], scheme: SchemeId) -> Vec<ConsensusPubKey> {
    validators
        .iter()
        .map(|validator| ConsensusPubKey::from_private_for(validator, scheme).unwrap())
        .collect()
}

/// The validators of the stake tables, one for each of `STAKES`.
fn validators() -> Vec<ConsensusPrivKey> {
    (0..STAKES.len()).map(validator).collect()
}

/// A private key with a BLS, an SLH-DSA and an Ed448 secret, each seeded by `index`.
fn validator(index: usize) -> ConsensusPrivKey {
    let bls = BLSPubKey::generated_from_seed_indexed([0; 32], index as u64)
        .1
        .bls()
        .clone();
    let slh_dsa = SlhDsaPrivKey::from_seed(&[index as u8 + 1; 48]).unwrap();
    let ed448 = Ed448PrivKey::try_from(&[index as u8 + 1; Ed448PrivKey::LEN][..]).unwrap();
    ConsensusPrivKey::new(bls, Some(slh_dsa)).with_ed448(Some(ed448))
}
