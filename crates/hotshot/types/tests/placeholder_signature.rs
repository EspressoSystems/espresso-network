//! The placeholder signature: what a request named by an SLH-DSA key, and a record stored in an
//! SLH-DSA epoch, carry instead of a signature.
//!
//! It encodes under its own tag with an empty value, in every wire encoding. No key validates it,
//! and no certificate is assembled from it.

use std::{collections::BTreeMap, fmt::Debug};

use alloy_primitives::U256;
use bincode::Options;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{
        ConsensusDecodeError, ConsensusPrivKey, ConsensusSignature, PLACEHOLDER_SIGNATURE_TAG,
    },
    ed448::Ed448PrivKey,
    hybrid::HybridPubKey,
    qc::QcParams,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPrivKey,
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use tagged_base64::TaggedBase64;

type Sig = ConsensusSignature;

/// The tag the placeholder encodes under, spelled out: it is part of the wire format.
const TAG: &str = "PLACEHOLDER_SIG";
/// 32 bytes, the length of the commitments consensus signs.
const MESSAGE: &[u8; 32] = b"placeholder signature message!!!";
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD` without member 3.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;
/// The member whose signature is the placeholder in the assemble tests.
const PLACEHOLDER_SIGNER: usize = 3;

// Encoding.

#[test]
fn placeholder_tagged_base64_has_the_placeholder_tag_and_an_empty_value() {
    let tagged = TaggedBase64::from(&Sig::Placeholder);

    assert_eq!(tagged.tag(), TAG);
    assert_eq!(PLACEHOLDER_SIGNATURE_TAG, TAG);
    assert!(tagged.value().is_empty(), "{:?}", tagged.value());
    assert_eq!(TaggedBase64::from(Sig::Placeholder), tagged);
}

#[test]
fn placeholder_decodes_from_its_tagged_base64() {
    let tagged = TaggedBase64::new(TAG, &[]).unwrap();

    assert_eq!(Sig::try_from(&tagged).unwrap(), Sig::Placeholder);
}

/// In bincode, `bincode_opts` and JSON the placeholder is the bytes of its tagged value.
#[test]
fn placeholder_encodes_as_its_tagged_base64() {
    let expected = TaggedBase64::new(TAG, &[]).unwrap();

    assert_encodes_like(&Sig::Placeholder, &expected);
}

#[test]
fn placeholder_round_trips() {
    assert_round_trips(&Sig::Placeholder);
    let tagged = TaggedBase64::from(&Sig::Placeholder);
    assert_eq!(Sig::try_from(&tagged).unwrap(), Sig::Placeholder);
}

/// A value under the placeholder's tag is malformed: the tag is known, its value must be empty.
#[test]
fn placeholder_tag_with_a_value_is_rejected_as_malformed() {
    for value in [&[0u8][..], &[1, 2, 3], &[0; 64]] {
        let tagged = TaggedBase64::new(TAG, value).unwrap();

        let result = Sig::try_from(&tagged);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::Malformed { tag, .. }) if tag == TAG),
            "value of {} bytes: {result:?}",
            value.len()
        );
        assert_does_not_decode_as::<Sig, _>(&tagged);
    }
}

// The trait methods.

#[test]
fn placeholder_signature_is_the_placeholder() {
    assert_eq!(BLSPubKey::placeholder_signature(), Sig::Placeholder);
    assert_eq!(ConsensusPubKey::placeholder_signature(), Sig::Placeholder);
}

#[test]
fn is_placeholder_holds_for_the_placeholder() {
    assert!(BLSPubKey::is_placeholder(&Sig::Placeholder));
    assert!(ConsensusPubKey::is_placeholder(&Sig::Placeholder));
}

#[test]
fn is_placeholder_does_not_hold_for_a_real_signature() {
    let own = validator(0);

    for (name, signature) in real_signatures(&own) {
        assert!(!BLSPubKey::is_placeholder(&signature), "BLSPubKey, {name}");
        assert!(
            !ConsensusPubKey::is_placeholder(&signature),
            "ConsensusPubKey, {name}"
        );
    }
}

// Validation.

#[test]
fn bls_key_does_not_validate_the_placeholder() {
    let own = validator(0);

    for data in data_samples() {
        assert!(
            !bls_key(&own).validate(&Sig::Placeholder, data),
            "data of {} bytes",
            data.len()
        );
    }
}

/// Neither form of a key validates the placeholder, alone or as the dual signature of a BLS key
/// and its registered pair of an SLH-DSA and an Ed448 key.
#[test]
fn consensus_key_of_either_form_does_not_validate_the_placeholder() {
    let own = validator(0);

    for data in data_samples() {
        for key in [bls_form(&own), slh_dsa_form(&own)] {
            assert!(
                !key.validate(&Sig::Placeholder, data),
                "{key}, data of {} bytes",
                data.len()
            );
        }
        assert!(
            !bls_form(&own).validate_dual(&slh_dsa_form(&own), &Sig::Placeholder, data),
            "dual, data of {} bytes",
            data.len()
        );
    }
}

// Certificates.

#[test]
fn bls_key_assemble_refuses_a_placeholder_among_the_signatures() {
    let validators = validators();
    let entries = table(&validators, bls_key);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let mut signatures = bls_signatures(&validators);
    BLSPubKey::assemble(&params, &signatures).expect("setup: the real signatures assemble");

    signatures.insert(PLACEHOLDER_SIGNER, Sig::Placeholder);
    let result = BLSPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_table_assemble_refuses_a_placeholder_among_the_signatures() {
    let validators = validators();
    let entries = table(&validators, bls_form);
    let params = params(&entries);
    let mut signatures = bls_signatures(&validators);
    ConsensusPubKey::assemble(&params, &signatures).expect("setup: the real signatures assemble");

    signatures.insert(PLACEHOLDER_SIGNER, Sig::Placeholder);
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_assemble_refuses_a_placeholder_among_the_signatures() {
    let validators = validators();
    let entries = table(&validators, slh_dsa_form);
    let params = params(&entries);
    let mut signatures = slh_dsa_signatures(&validators);
    ConsensusPubKey::assemble(&params, &signatures).expect("setup: the real signatures assemble");

    signatures.insert(PLACEHOLDER_SIGNER, Sig::Placeholder);
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

// Helpers.

/// Checks that `value` encodes to the bytes `expected` encodes to, in every wire encoding.
fn assert_encodes_like<T: Serialize, E: Serialize>(value: &T, expected: &E) {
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

/// Checks that `value` decodes as itself, in every wire encoding.
fn assert_round_trips<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let bytes = bincode::serialize(value).unwrap();
    assert_eq!(
        &bincode::deserialize::<T>(&bytes).unwrap(),
        value,
        "bincode"
    );
    let bytes = bincode_opts().serialize(value).unwrap();
    assert_eq!(
        &bincode_opts().deserialize::<T>(&bytes).unwrap(),
        value,
        "bincode_opts"
    );
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "JSON");
}

/// Checks that what `encoded` encodes to does not decode as `T`, in any wire encoding.
fn assert_does_not_decode_as<T, E>(encoded: &E)
where
    T: DeserializeOwned + Debug,
    E: Serialize,
{
    let bytes = bincode::serialize(encoded).unwrap();
    let result = bincode::deserialize::<T>(&bytes);
    assert!(result.is_err(), "bincode: {result:?}");
    let bytes = bincode_opts().serialize(encoded).unwrap();
    let result = bincode_opts().deserialize::<T>(&bytes);
    assert!(result.is_err(), "bincode_opts: {result:?}");
    let json = serde_json::to_string(encoded).unwrap();
    let result = serde_json::from_str::<T>(&json);
    assert!(result.is_err(), "JSON: {result:?}");
}

/// Data a signature could be over: empty, a commitment, and longer data.
fn data_samples() -> [&'static [u8]; 3] {
    [&[], MESSAGE, &[9; 100]]
}

/// A BLS, an SLH-DSA and a dual signature of `MESSAGE` by `validator`, each named.
fn real_signatures(validator: &ConsensusPrivKey) -> [(&'static str, Sig); 3] {
    [
        ("BLS", bls_signature(validator)),
        ("SLH-DSA", slh_dsa_signature(validator)),
        (
            "dual",
            ConsensusPubKey::sign_dual(validator, MESSAGE).unwrap(),
        ),
    ]
}

/// The BLS signatures of `MESSAGE` by the `SIGNERS`, each under its index.
fn bls_signatures(validators: &[ConsensusPrivKey]) -> BTreeMap<usize, Sig> {
    SIGNERS
        .iter()
        .map(|&index| (index, bls_signature(&validators[index])))
        .collect()
}

/// The SLH-DSA signatures of `MESSAGE` by the `SIGNERS`, each under its index.
fn slh_dsa_signatures(validators: &[ConsensusPrivKey]) -> BTreeMap<usize, Sig> {
    SIGNERS
        .iter()
        .map(|&index| (index, slh_dsa_signature(&validators[index])))
        .collect()
}

fn bls_signature(validator: &ConsensusPrivKey) -> Sig {
    let signature = ConsensusPubKey::sign(validator, MESSAGE, SchemeId::Bls).unwrap();
    assert!(bls_form(validator).validate(&signature, MESSAGE));
    signature
}

fn slh_dsa_signature(validator: &ConsensusPrivKey) -> Sig {
    let signature = ConsensusPubKey::sign(validator, MESSAGE, SchemeId::SlhDsa).unwrap();
    assert!(slh_dsa_form(validator).validate(&signature, MESSAGE));
    signature
}

fn params(entries: &[StakeTableEntry<ConsensusPubKey>]) -> QcParams<'_, ConsensusPubKey, ()> {
    QcParams {
        stake_entries: entries,
        threshold: U256::from(THRESHOLD),
        agg_sig_pp: (),
    }
}

fn table<K>(
    validators: &[ConsensusPrivKey],
    key: impl Fn(&ConsensusPrivKey) -> K,
) -> Vec<StakeTableEntry<K>> {
    validators
        .iter()
        .zip(STAKES)
        .map(|(validator, stake)| StakeTableEntry {
            stake_key: key(validator),
            stake_amount: U256::from(stake),
        })
        .collect()
}

fn bls_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::Bls(bls_key(validator))
}

/// The SLH-DSA form: the pair of the public keys of `validator`'s SLH-DSA and Ed448 secrets.
fn slh_dsa_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::SlhDsa(HybridPubKey::new(
        validator.slh_dsa().unwrap().public_key(),
        validator.ed448().unwrap().public_key(),
    ))
}

fn bls_key(validator: &ConsensusPrivKey) -> BLSPubKey {
    BLSPubKey::from(validator.bls())
}

/// The validators of the stake tables, one for each of `STAKES`.
fn validators() -> Vec<ConsensusPrivKey> {
    (0..STAKES.len()).map(validator).collect()
}

/// A private key with the BLS secret of `generated_from_seed_indexed`, a seeded SLH-DSA secret and
/// a seeded Ed448 secret.
fn validator(index: usize) -> ConsensusPrivKey {
    let (_, bls_only) = BLSPubKey::generated_from_seed_indexed([0; 32], index as u64);
    let slh_dsa = SlhDsaPrivKey::from_seed(&[index as u8 + 1; 48]).unwrap();
    let ed448 = Ed448PrivKey::try_from(&[index as u8 + 1; Ed448PrivKey::LEN][..]).unwrap();
    ConsensusPrivKey::new(bls_only.bls().clone(), Some(slh_dsa)).with_ed448(Some(ed448))
}
