//! The consensus signature, certificate and private key types hold BLS, or SLH-DSA and Ed448
//! together.
//!
//! A BLS value must encode to exactly the bytes the bare BLS type encodes to, so binaries with and
//! without these types read each other's BLS messages. An SLH-DSA value, the hybrid of SLH-DSA and
//! Ed448, encodes under the hybrid tags, which a binary from before it rejects.

use std::{collections::BTreeMap, fmt::Debug, path::Path};

use alloy_primitives::U256;
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_signature::{
        ConsensusDecodeError, ConsensusPrivKey, ConsensusQc, ConsensusSignature,
    },
    hybrid::{HybridPrivKey, HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    signature_key::{BLSPrivKey, BLSPubKey, BLSSignature},
    slh_dsa::SlhDsaPrivKey,
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tagged_base64::TaggedBase64;
use vbs::{BinarySerializer, Serializer, version::StaticVersion};

type Sig = ConsensusSignature;
type Qc = ConsensusQc;

/// The serializer that wrote the pinned vectors of protocol 0.7.
type V7 = Serializer<StaticVersion<0, 7>>;

/// 32 bytes, the length of the vote commitment a BLS certificate signs.
const MESSAGE: &[u8; 32] = b"consensus signature test message";
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;

#[test]
fn bls_signature_encodes_like_the_bare_signature() {
    let signature = bls_signature();

    assert_encodes_like(&Sig::Bls(signature.clone()), &signature);
}

#[test]
fn bare_bls_signature_decodes_as_the_bls_form() {
    let signature = bls_signature();

    assert_decodes_as(&signature, &Sig::Bls(signature.clone()));
}

#[test]
fn bls_signature_tagged_base64_is_the_bare_signatures() {
    let signature = bls_signature();

    let tagged = TaggedBase64::from(&Sig::Bls(signature.clone()));
    assert_eq!(tagged.tag(), "BLS_SIG");
    assert_eq!(tagged, TaggedBase64::from(&signature));
    assert_eq!(TaggedBase64::from(Sig::Bls(signature.clone())), tagged);
    assert_eq!(Sig::try_from(&tagged).unwrap(), Sig::Bls(signature));
}

#[test]
fn bls_certificate_encodes_like_the_bare_pair() {
    let (signature, signers) = bls_certificate();

    assert_encodes_like(
        &Qc::Bls(signature.clone(), signers.clone()),
        &(signature, signers),
    );
}

#[test]
fn bare_bls_pair_decodes_as_the_bls_form() {
    let (signature, signers) = bls_certificate();

    assert_decodes_as(
        &(signature.clone(), signers.clone()),
        &Qc::Bls(signature, signers),
    );
}

/// The signature that today's release pinned decodes as the BLS form, and the BLS form writes the
/// pinned bytes back.
#[test]
fn pinned_v7_signature_decodes_as_bls_and_encodes_unchanged() {
    let (json, bin) = v7_vector("consensus_signature");
    let bare: BLSSignature = serde_json::from_slice(&json).unwrap();

    let decoded: Sig = serde_json::from_slice(&json).unwrap();
    assert_eq!(decoded, Sig::Bls(bare.clone()));
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::from_slice::<Value>(&json).unwrap()
    );

    let decoded: Sig = V7::deserialize(&bin).unwrap();
    assert_eq!(decoded, Sig::Bls(bare));
    assert_eq!(V7::serialize(&decoded).unwrap(), bin);
}

/// A certificate's signatures are optional where a certificate carries them, so the pinned value
/// is an `Option`.
#[test]
fn pinned_v7_certificate_decodes_as_bls_and_encodes_unchanged() {
    let (json, bin) = v7_vector("certificate_signatures");
    let (signature, signers): (BLSSignature, BitVec) =
        serde_json::from_slice::<Option<_>>(&json).unwrap().unwrap();
    let expected = Some(Qc::Bls(signature, signers));

    let decoded: Option<Qc> = serde_json::from_slice(&json).unwrap();
    assert_eq!(decoded, expected);
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::from_slice::<Value>(&json).unwrap()
    );

    let decoded: Option<Qc> = V7::deserialize(&bin).unwrap();
    assert_eq!(decoded, expected);
    assert_eq!(V7::serialize(&decoded).unwrap(), bin);
}

/// The certificate commitment reaches every leaf commitment, so a BLS certificate must give the
/// bytes it gives today.
#[test]
fn bls_certificate_signer_bits_and_commitment_bytes_are_the_bare_pairs() {
    let (signature, signers) = bls_certificate();
    let qc = Qc::Bls(signature.clone(), signers.clone());

    assert_eq!(qc.signer_bits(), signers.as_bitslice());
    let mut bare_pair_bytes = b"Yes".to_vec();
    bare_pair_bytes.extend(b"bitvec proof");
    bare_pair_bytes.extend(bincode_opts().serialize(signers.as_bitslice()).unwrap());
    bare_pair_bytes.extend(b"aggregated signature");
    bare_pair_bytes.extend(bincode_opts().serialize(&signature).unwrap());
    assert_eq!(qc.commitment_bytes(), bare_pair_bytes);
}

#[test]
fn bls_signature_converts_into_the_bls_form() {
    let signature = bls_signature();

    assert_eq!(Sig::from(signature.clone()), Sig::Bls(signature));
}

#[test]
fn bls_pair_converts_into_the_bls_form() {
    let (signature, signers) = bls_certificate();

    assert_eq!(
        Qc::from((signature.clone(), signers.clone())),
        Qc::Bls(signature, signers)
    );
}

#[test]
fn slh_dsa_signature_encodes_like_the_bare_signature() {
    let signature = slh_dsa_signature();

    assert_encodes_like(&ConsensusSignature::SlhDsa(signature.clone()), &signature);
}

#[test]
fn slh_dsa_signature_round_trips() {
    let signature = ConsensusSignature::SlhDsa(slh_dsa_signature());

    assert_round_trips(&signature);
}

#[test]
fn slh_dsa_signature_tagged_base64_is_the_bare_signatures() {
    let signature = slh_dsa_signature();
    let value = ConsensusSignature::SlhDsa(signature.clone());

    let tagged = TaggedBase64::from(&value);
    assert_eq!(tagged.tag(), "SLH_DSA_SHA2_128F_ED448_SIG");
    assert_eq!(tagged, TaggedBase64::from(&signature));
    assert_eq!(TaggedBase64::from(value.clone()), tagged);
    assert_eq!(ConsensusSignature::try_from(&tagged).unwrap(), value);
}

#[test]
fn slh_dsa_certificate_encodes_like_the_bare_certificate() {
    let certificate = slh_dsa_certificate();

    assert_encodes_like(&ConsensusQc::SlhDsa(certificate.clone()), &certificate);
}

#[test]
fn slh_dsa_certificate_round_trips() {
    let certificate = ConsensusQc::SlhDsa(slh_dsa_certificate());

    assert_round_trips(&certificate);
}

#[test]
fn slh_dsa_certificate_signer_bits_and_commitment_bytes_are_the_certificates() {
    let certificate = slh_dsa_certificate();
    let qc = ConsensusQc::SlhDsa(certificate.clone());

    assert_eq!(qc.signer_bits(), certificate.signers());
    assert_eq!(qc.commitment_bytes(), certificate.commitment_bytes());
}

/// A binary from before SLH-DSA reads a signature as a bare BLS signature. It must fail, and not
/// misread it.
#[test]
fn slh_dsa_signature_does_not_decode_as_a_bare_bls_signature() {
    let signature = ConsensusSignature::SlhDsa(slh_dsa_signature());

    assert_does_not_decode_as::<BLSSignature, _>(&signature);
}

#[test]
fn slh_dsa_certificate_does_not_decode_as_a_bare_bls_pair() {
    let certificate = ConsensusQc::SlhDsa(slh_dsa_certificate());

    assert_does_not_decode_as::<(BLSSignature, BitVec), _>(&certificate);
}

#[test]
fn signature_with_an_unknown_tag_is_rejected() {
    let tagged = TaggedBase64::new("NOT_A_SIG", &[7; 64]).unwrap();

    let result = ConsensusSignature::try_from(&tagged);
    assert!(
        matches!(&result, Err(ConsensusDecodeError::UnknownTag(tag)) if tag == "NOT_A_SIG"),
        "{result:?}"
    );
    assert_does_not_decode_as::<ConsensusSignature, _>(&tagged);
}

/// The bytes of one valid signature, under the tag of a hybrid or a bare SLH-DSA certificate.
#[test]
fn signature_with_a_certificate_tag_is_rejected() {
    let signature = slh_dsa_signature();

    for certificate_tag in ["SLH_DSA_SHA2_128F_ED448_QC", "SLH_DSA_SHA2_128F_QC"] {
        let tagged = TaggedBase64::new(certificate_tag, &signature.to_bytes()).unwrap();

        let result = ConsensusSignature::try_from(&tagged);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::UnknownTag(tag)) if tag == certificate_tag),
            "{certificate_tag}: {result:?}"
        );
        assert_does_not_decode_as::<ConsensusSignature, _>(&tagged);
    }
}

/// A known tag over bytes that are not a value of its scheme.
#[test]
fn signature_with_a_known_tag_and_bad_bytes_is_rejected() {
    for tag in ["BLS_SIG", "SLH_DSA_SHA2_128F_ED448_SIG"] {
        let tagged = TaggedBase64::new(tag, &[7; 3]).unwrap();

        let result = ConsensusSignature::try_from(&tagged);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::Malformed { tag: actual, .. })
                if actual == tag),
            "{tag}: {result:?}"
        );
        assert_does_not_decode_as::<ConsensusSignature, _>(&tagged);
    }
}

#[test]
fn certificate_with_an_unknown_tag_is_rejected() {
    let pair = (
        TaggedBase64::new("NOT_A_QC", &[7; 64]).unwrap(),
        BitVec::from_bitslice(bits![0, 1, 1, 0]),
    );

    assert_certificate_rejected(&pair, "unknown tag NOT_A_QC");
}

/// The bytes of a valid certificate of one signer, under the tag of a signature.
#[test]
fn certificate_with_a_signature_tag_is_rejected() {
    let pair = (
        TaggedBase64::from(&slh_dsa_signature()),
        BitVec::from_bitslice(bits![0, 1, 0, 0]),
    );

    assert_certificate_rejected(&pair, "unknown tag SLH_DSA_SHA2_128F_ED448_SIG");
}

/// A known tag over bytes that are not a certificate of its scheme.
#[test]
fn certificate_with_a_known_tag_and_bad_bytes_is_rejected() {
    for tag in ["BLS_SIG", "SLH_DSA_SHA2_128F_ED448_QC"] {
        let pair = (
            TaggedBase64::new(tag, &[7; 3]).unwrap(),
            BitVec::from_bitslice(bits![0, 1, 1, 0]),
        );

        assert_certificate_rejected(&pair, &format!("malformed {tag} value"));
    }
}

#[test]
fn private_key_from_bls_has_no_slh_dsa_secret() {
    let (_, bls) = bls_members().swap_remove(0);

    let key = ConsensusPrivKey::from(bls.clone());
    assert_eq!(key.bls(), &bls);
    assert_eq!(key.slh_dsa(), None);
}

#[test]
fn private_key_holds_both_secrets() {
    let (_, bls) = bls_members().swap_remove(0);
    let slh_dsa = SlhDsaPrivKey::generate().unwrap();

    let key = ConsensusPrivKey::new(bls.clone(), Some(slh_dsa.clone()));
    assert_eq!(key.bls(), &bls);
    assert_eq!(key.slh_dsa(), Some(&slh_dsa));
}

/// Checks that `value` encodes to the bytes `bare` encodes to, in every wire encoding.
fn assert_encodes_like<T: Serialize, B: Serialize>(value: &T, bare: &B) {
    assert_eq!(
        bincode::serialize(value).unwrap(),
        bincode::serialize(bare).unwrap(),
        "bincode"
    );
    assert_eq!(
        bincode_opts().serialize(value).unwrap(),
        bincode_opts().serialize(bare).unwrap(),
        "bincode_opts"
    );
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        serde_json::to_string(bare).unwrap(),
        "JSON"
    );
}

/// Checks that what `encoded` encodes to decodes as `expected`, in every wire encoding.
fn assert_decodes_as<E, T>(encoded: &E, expected: &T)
where
    E: Serialize,
    T: DeserializeOwned + PartialEq + Debug,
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

fn assert_round_trips<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    assert_decodes_as(value, value);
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

/// Asserts that `pair` decodes as no `ConsensusQc`, and that the error names `reason`.
fn assert_certificate_rejected(pair: &(TaggedBase64, BitVec), reason: &str) {
    assert_does_not_decode_as::<ConsensusQc, _>(pair);
    let json = serde_json::to_string(pair).unwrap();
    let error = serde_json::from_str::<ConsensusQc>(&json).unwrap_err();
    assert!(error.to_string().contains(reason), "JSON: {error}");
    let bytes = bincode::serialize(pair).unwrap();
    let error = bincode::deserialize::<ConsensusQc>(&bytes).unwrap_err();
    assert!(error.to_string().contains(reason), "bincode: {error}");
}

/// A pinned vector of protocol 0.7: its JSON, and the bytes `vbs` wrote, a version prefix and
/// then bincode.
fn v7_vector(name: &str) -> (Vec<u8>, Vec<u8>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/v7");
    let read = |extension: &str| {
        let path = dir.join(format!("{name}.{extension}"));
        std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    };
    (read("json"), read("bin"))
}

fn bls_signature() -> BLSSignature {
    let (_, key) = bls_members().swap_remove(0);
    let Sig::Bls(signature) = BLSPubKey::sign(&key.into(), MESSAGE, SchemeId::Bls).unwrap() else {
        panic!("a BLS key signs in the BLS form");
    };
    signature
}

/// A BLS certificate of `MESSAGE` by the `SIGNERS` of a stake table with `STAKES`.
fn bls_certificate() -> (BLSSignature, BitVec) {
    let members = bls_members();
    let entries: Vec<_> = members
        .iter()
        .zip(STAKES)
        .map(|((key, _), stake)| key.stake_table_entry(U256::from(stake)))
        .collect();
    let signatures: BTreeMap<_, _> = SIGNERS
        .iter()
        .map(|&index| {
            (
                index,
                BLSPubKey::sign(&members[index].1.clone().into(), MESSAGE, SchemeId::Bls).unwrap(),
            )
        })
        .collect();
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let Qc::Bls(signature, signers) = BLSPubKey::assemble(&params, &signatures).unwrap() else {
        panic!("a BLS key assembles the BLS form");
    };
    (signature, signers)
}

fn slh_dsa_signature() -> HybridSignature {
    let key = HybridPrivKey::generate().unwrap();
    key.sign(MESSAGE).unwrap()
}

/// A hybrid certificate of `MESSAGE` by the `SIGNERS` of a stake table with `STAKES`.
fn slh_dsa_certificate() -> HybridQc {
    let members = slh_dsa_members();
    let entries: Vec<_> = members
        .iter()
        .zip(STAKES)
        .map(|((key, _), stake)| StakeTableEntry {
            stake_key: *key,
            stake_amount: U256::from(stake),
        })
        .collect();
    let signatures: BTreeMap<_, _> = SIGNERS
        .iter()
        .map(|&index| (index, members[index].1.sign(MESSAGE).unwrap()))
        .collect();
    let params = HybridQcParams {
        entries: &entries,
        threshold: U256::from(THRESHOLD),
    };
    HybridQc::assemble(&params, &signatures).unwrap()
}

fn bls_members() -> Vec<(BLSPubKey, BLSPrivKey)> {
    (0..STAKES.len() as u64)
        .map(|index| {
            let (key, private_key) =
                <BLSPubKey as SignatureKey>::generated_from_seed_indexed([0; 32], index);
            (key, private_key.bls().clone())
        })
        .collect()
}

fn slh_dsa_members() -> Vec<(HybridPubKey, HybridPrivKey)> {
    STAKES
        .iter()
        .map(|_| {
            let key = HybridPrivKey::generate().unwrap();
            (key.public_key(), key)
        })
        .collect()
}
