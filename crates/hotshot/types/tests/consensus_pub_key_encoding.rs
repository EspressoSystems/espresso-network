//! `ConsensusPubKey` is a BLS key or an SLH-DSA key. Its BLS form encodes to exactly the bytes a
//! bare `BLSPubKey` encodes to, so a node type can bind it as its signature key without changing a
//! stored or sent byte. Its SLH-DSA form encodes under the SLH-DSA key tag.

use std::{collections::HashSet, fmt::Debug, str::FromStr};

use bincode::Options;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusDecodeError, ConsensusPrivKey},
    light_client::ToFieldsLightClientCompat,
    signature_key::BLSPubKey,
    slh_dsa::{PublicKey, Sha2_128s, Shake128f, SlhDsaPrivKey, SlhDsaPubKey, SlhDsaSignature},
    traits::signature_key::SignatureKey,
    utils::{bincode_opts, mnemonic},
};
use serde::{Serialize, de::DeserializeOwned};
use tagged_base64::TaggedBase64;

/// The length of an SLH-DSA public key of the consensus parameter set.
const SLH_DSA_KEY_LEN: usize = 32;

/// Strings that are not a `TaggedBase64` value: no delimiter, no value, a tag with spaces, a value
/// that is not base64.
const NOT_TAGGED: [&str; 5] = [
    "",
    "BLS_VER_KEY",
    "BLS_VER_KEY~",
    "not a tag~AAAA",
    "BLS_VER_KEY~not base64!",
];

#[test]
fn bls_form_bincode_is_the_bare_keys() {
    for bare in bls_keys() {
        let key = ConsensusPubKey::Bls(bare);

        assert_eq!(
            bincode::serialize(&key).unwrap(),
            bincode::serialize(&bare).unwrap(),
            "{bare}: bincode"
        );
        assert_eq!(
            bincode_opts().serialize(&key).unwrap(),
            bincode_opts().serialize(&bare).unwrap(),
            "{bare}: bincode_opts"
        );
    }
}

#[test]
fn bls_form_json_is_the_bare_keys() {
    for bare in bls_keys() {
        let key = ConsensusPubKey::Bls(bare);

        assert_eq!(
            serde_json::to_string(&key).unwrap(),
            serde_json::to_string(&bare).unwrap(),
            "{bare}"
        );
    }
}

#[test]
fn bls_form_tagged_base64_is_the_bare_keys() {
    for bare in bls_keys() {
        let key = ConsensusPubKey::Bls(bare);

        let tagged = TaggedBase64::from(&key);
        assert_eq!(tagged.tag(), "BLS_VER_KEY", "{bare}");
        assert_eq!(tagged, TaggedBase64::from(&bare), "{bare}");
        assert_eq!(TaggedBase64::from(key), tagged, "{bare}: by value");
    }
}

#[test]
fn bls_form_display_is_the_bare_keys() {
    for bare in bls_keys() {
        let key = ConsensusPubKey::Bls(bare);

        assert_eq!(key.to_string(), bare.to_string());
    }
}

#[test]
fn bls_form_to_bytes_is_the_bare_keys() {
    for bare in bls_keys() {
        let key = ConsensusPubKey::Bls(bare);

        assert_eq!(
            SignatureKey::to_bytes(&key),
            SignatureKey::to_bytes(&bare),
            "{bare}"
        );
    }
}

#[test]
fn bare_bls_key_bincode_decodes_as_the_bls_form() {
    for bare in bls_keys() {
        let bytes = bincode::serialize(&bare).unwrap();
        assert_eq!(
            bincode::deserialize::<ConsensusPubKey>(&bytes).unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}: bincode"
        );

        let bytes = bincode_opts().serialize(&bare).unwrap();
        assert_eq!(
            bincode_opts()
                .deserialize::<ConsensusPubKey>(&bytes)
                .unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}: bincode_opts"
        );
    }
}

#[test]
fn bare_bls_key_json_decodes_as_the_bls_form() {
    for bare in bls_keys() {
        let json = serde_json::to_string(&bare).unwrap();

        assert_eq!(
            serde_json::from_str::<ConsensusPubKey>(&json).unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}"
        );
    }
}

#[test]
fn bare_bls_key_tagged_base64_decodes_as_the_bls_form() {
    for bare in bls_keys() {
        let tagged = TaggedBase64::from(&bare);

        assert_eq!(
            ConsensusPubKey::try_from(&tagged).unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}"
        );
    }
}

#[test]
fn bare_bls_key_string_parses_as_the_bls_form() {
    for bare in bls_keys() {
        assert_eq!(
            ConsensusPubKey::from_str(&bare.to_string()).unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}"
        );
    }
}

#[test]
fn bare_bls_key_bytes_decode_as_the_bls_form() {
    for bare in bls_keys() {
        let bytes = SignatureKey::to_bytes(&bare);

        assert_eq!(
            <ConsensusPubKey as SignatureKey>::from_bytes(&bytes).unwrap(),
            ConsensusPubKey::Bls(bare),
            "{bare}"
        );
    }
}

#[test]
fn slh_dsa_form_tagged_base64_is_its_tag_and_raw_bytes() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let tagged = TaggedBase64::from(&key);
        assert_eq!(tagged.tag(), SlhDsaPubKey::TAG, "{bare}");
        assert_eq!(tagged.value(), bare.as_bytes(), "{bare}");
        assert_eq!(TaggedBase64::from(key), tagged, "{bare}: by value");
    }
}

#[test]
fn slh_dsa_form_display_is_its_tagged_base64() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let expected = TaggedBase64::new(SlhDsaPubKey::TAG, bare.as_bytes()).unwrap();
        assert_eq!(key.to_string(), expected.to_string());
    }
}

#[test]
fn slh_dsa_form_encodes_as_the_bare_slh_dsa_key() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        assert_eq!(
            bincode_opts().serialize(&key).unwrap(),
            bincode_opts().serialize(&bare).unwrap(),
            "{bare}: bincode_opts"
        );
        assert_eq!(
            serde_json::to_string(&key).unwrap(),
            serde_json::to_string(&bare).unwrap(),
            "{bare}: JSON"
        );
    }
}

/// A binary that knows only BLS keys rejects an SLH-DSA key, and does not read it as a BLS key.
#[test]
fn slh_dsa_form_does_not_decode_as_a_bare_bls_key() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let bincode = bincode_opts().serialize(&key).unwrap();
        assert!(
            bincode_opts().deserialize::<BLSPubKey>(&bincode).is_err(),
            "{bare}: bincode_opts"
        );
        let json = serde_json::to_string(&key).unwrap();
        assert!(
            serde_json::from_str::<BLSPubKey>(&json).is_err(),
            "{bare}: JSON"
        );
        assert!(
            BLSPubKey::from_str(&key.to_string()).is_err(),
            "{bare}: string"
        );
    }
}

/// Logs print keys with `{:?}`, so each form prints as its bare key does.
#[test]
fn debug_of_each_form_is_the_bare_keys() {
    for bare in bls_keys() {
        assert_eq!(
            format!("{:?}", ConsensusPubKey::Bls(bare)),
            format!("{bare:?}")
        );
    }
    for bare in slh_dsa_keys() {
        assert_eq!(
            format!("{:?}", ConsensusPubKey::SlhDsa(bare)),
            format!("{bare:?}")
        );
    }
}

#[test]
fn slh_dsa_form_to_bytes_is_its_raw_bytes() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let bytes = SignatureKey::to_bytes(&key);
        assert_eq!(bytes, bare.as_bytes(), "{bare}");
        assert_eq!(bytes.len(), SLH_DSA_KEY_LEN, "{bare}");
    }
}

#[test]
fn slh_dsa_form_round_trips_through_bincode_and_json() {
    for bare in slh_dsa_keys() {
        assert_round_trips(&ConsensusPubKey::SlhDsa(bare));
    }
}

#[test]
fn slh_dsa_form_round_trips_through_tagged_base64_and_its_string() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let tagged = TaggedBase64::from(&key);
        assert_eq!(ConsensusPubKey::try_from(&tagged).unwrap(), key, "{bare}");
        assert_eq!(
            ConsensusPubKey::from_str(&key.to_string()).unwrap(),
            key,
            "{bare}"
        );
    }
}

#[test]
fn slh_dsa_form_round_trips_through_bytes() {
    for bare in slh_dsa_keys() {
        let key = ConsensusPubKey::SlhDsa(bare);

        let bytes = SignatureKey::to_bytes(&key);
        assert_eq!(
            <ConsensusPubKey as SignatureKey>::from_bytes(&bytes).unwrap(),
            key,
            "{bare}"
        );
    }
}

/// The bytes of a valid key under the tag of another kind of value, or of another SLH-DSA
/// parameter set, whose keys have the same length.
#[test]
fn value_under_another_tag_is_an_unknown_tag() {
    let bls = TaggedBase64::from(&bls_keys()[0]).value();
    let slh_dsa = slh_dsa_keys()[0].as_bytes().to_vec();
    let others = [
        ("BLS_SIG", &bls),
        ("BLS_SIGNING_KEY", &bls),
        (SlhDsaSignature::TAG, &slh_dsa),
        (SlhDsaPrivKey::TAG, &slh_dsa),
        (PublicKey::<Sha2_128s>::TAG, &slh_dsa),
        (PublicKey::<Shake128f>::TAG, &slh_dsa),
    ];

    for (tag, bytes) in others {
        let tagged = TaggedBase64::new(tag, bytes).unwrap();

        let result = ConsensusPubKey::try_from(&tagged);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::UnknownTag(actual)) if actual == tag),
            "{tag}: {result:?}"
        );
        let result = ConsensusPubKey::from_str(&tagged.to_string());
        assert!(
            matches!(&result, Err(ConsensusDecodeError::UnknownTag(actual)) if actual == tag),
            "{tag}: from_str: {result:?}"
        );
        assert_does_not_decode(&tagged);
    }
}

/// Values under the BLS key tag that no BLS key decodes from: too short, the length of an SLH-DSA
/// key, and the compressed bytes `to_bytes` gives, where the tagged form holds more.
#[test]
fn bls_key_tag_with_bytes_that_are_not_a_bls_key_is_malformed() {
    let compressed = SignatureKey::to_bytes(&bls_keys()[0]);
    let values: [&[u8]; 4] = [&[], &[7; 3], &[7; SLH_DSA_KEY_LEN], &compressed];

    let values = values.map(|bytes| TaggedBase64::new("BLS_VER_KEY", bytes).unwrap());
    for tagged in &values {
        let result = BLSPubKey::try_from(tagged);
        assert!(result.is_err(), "{tagged}: a bare BLS key: {result:?}");
    }

    for tagged in &values {
        assert_malformed(tagged);
    }
}

/// Any 32 bytes are an SLH-DSA key, so only a wrong length is malformed. 64 bytes is the length
/// of a compressed BLS key.
#[test]
fn slh_dsa_key_tag_with_a_wrong_length_is_malformed() {
    let values: [&[u8]; 4] = [&[], &[7; 31], &[7; 33], &[7; 64]];

    for bytes in values {
        let tagged = TaggedBase64::new(SlhDsaPubKey::TAG, bytes).unwrap();

        assert_malformed(&tagged);
    }
}

#[test]
fn string_that_is_not_tagged_base64_is_not_tagged() {
    let mut wrong_checksum = bls_keys()[0].to_string();
    wrong_checksum.replace_range(..11, "BLS_VER_KEZ");
    let strings: Vec<_> = NOT_TAGGED
        .into_iter()
        .chain([wrong_checksum.as_str()])
        .collect();
    for string in &strings {
        let result = TaggedBase64::parse(string);
        assert!(result.is_err(), "{string:?}: {result:?}");
    }

    for string in strings {
        let result = ConsensusPubKey::from_str(string);
        assert!(
            matches!(&result, Err(ConsensusDecodeError::NotTagged(_))),
            "{string:?}: {result:?}"
        );
        let json = serde_json::to_string(string).unwrap();
        let result = serde_json::from_str::<ConsensusPubKey>(&json);
        assert!(result.is_err(), "{string:?}: JSON: {result:?}");
    }
}

#[test]
fn from_bytes_of_an_slh_dsa_key_length_is_the_slh_dsa_form() {
    let keys = slh_dsa_keys();
    let values = [
        keys[0].as_bytes().to_vec(),
        keys[1].as_bytes().to_vec(),
        vec![0; SLH_DSA_KEY_LEN],
        vec![0xff; SLH_DSA_KEY_LEN],
    ];

    for bytes in values {
        let expected = SlhDsaPubKey::try_from(bytes.as_slice()).unwrap();

        assert_eq!(
            <ConsensusPubKey as SignatureKey>::from_bytes(&bytes).unwrap(),
            ConsensusPubKey::SlhDsa(expected),
            "{bytes:?}"
        );
    }
}

/// Every length but an SLH-DSA key's decodes as the bare BLS key does today, also where that
/// fails or ignores trailing bytes.
#[test]
fn from_bytes_of_other_lengths_is_what_the_bare_bls_key_decodes_to() {
    let compressed = SignatureKey::to_bytes(&bls_keys()[0]);
    let mut trailing = compressed.clone();
    trailing.push(7);
    let values: [&[u8]; 9] = [
        &[],
        &[7; 31],
        &[7; 33],
        &compressed[..63],
        &compressed,
        &trailing,
        &[0; 64],
        &[0xff; 64],
        &[7; 128],
    ];

    for bytes in values {
        let expected = <BLSPubKey as SignatureKey>::from_bytes(bytes)
            .ok()
            .map(ConsensusPubKey::Bls);

        assert_eq!(
            <ConsensusPubKey as SignatureKey>::from_bytes(bytes).ok(),
            expected,
            "{} bytes",
            bytes.len()
        );
    }
}

#[test]
fn from_bytes_of_empty_or_31_bytes_fails() {
    let values: [&[u8]; 2] = [&[], &[7; 31]];

    for bytes in values {
        assert!(<BLSPubKey as SignatureKey>::from_bytes(bytes).is_err());
    }

    for bytes in values {
        let result = <ConsensusPubKey as SignatureKey>::from_bytes(bytes);
        assert!(result.is_err(), "{} bytes: {result:?}", bytes.len());
    }
}

#[test]
fn bls_form_fields_are_the_bare_keys() {
    assert_eq!(<ConsensusPubKey as ToFieldsLightClientCompat>::SIZE, 3);
    for bare in bls_keys() {
        let fields = ConsensusPubKey::Bls(bare).to_fields();

        assert_eq!(fields, bare.to_fields(), "{bare}");
        assert_eq!(fields.len(), 3, "{bare}");
    }
}

#[test]
fn slh_dsa_form_fields_are_the_bare_keys() {
    assert_eq!(<ConsensusPubKey as ToFieldsLightClientCompat>::SIZE, 3);
    for bare in slh_dsa_keys() {
        let fields = ConsensusPubKey::SlhDsa(bare).to_fields();

        assert_eq!(fields, bare.to_fields(), "{bare}");
        assert_eq!(fields.len(), 3, "{bare}");
    }
}

#[test]
fn bls_and_slh_dsa_forms_of_one_validator_are_not_equal() {
    for private_key in validators() {
        let bls = ConsensusPubKey::from(BLSPubKey::from(private_key.bls()));
        let slh_dsa = ConsensusPubKey::from(private_key.slh_dsa().unwrap().public_key());

        assert_ne!(bls, slh_dsa);
    }
}

/// Leader order and stake table order sort BLS keys, so the BLS forms must sort as the bare keys
/// do.
#[test]
fn bls_forms_order_as_the_bare_keys() {
    let bare = bls_keys();

    for a in &bare {
        for b in &bare {
            assert_eq!(
                ConsensusPubKey::from(*a).cmp(&ConsensusPubKey::from(*b)),
                a.cmp(b),
                "{a} and {b}"
            );
        }
    }
    let mut sorted_bare = bare.clone();
    sorted_bare.sort();
    let mut sorted: Vec<_> = bare.into_iter().map(ConsensusPubKey::from).collect();
    sorted.sort();
    let expected: Vec<_> = sorted_bare.into_iter().map(ConsensusPubKey::Bls).collect();
    assert_eq!(sorted, expected);
}

#[test]
fn hash_set_holds_both_forms_of_one_validator_as_two_keys() {
    let private_key = validators().swap_remove(0);
    let bls = ConsensusPubKey::from(BLSPubKey::from(private_key.bls()));
    let slh_dsa = ConsensusPubKey::from(private_key.slh_dsa().unwrap().public_key());

    let keys = HashSet::from([bls, slh_dsa]);
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&bls));
    assert!(keys.contains(&slh_dsa));
}

/// A key's hash feeds `mnemonic`, the name a log gives the sender of a message, and the
/// `mnemonic` binary hashes a bare BLS key. The BLS form hashes as its bare key, so both give one
/// name.
#[test]
fn bls_form_hashes_as_the_bare_key() {
    for bare in bls_keys() {
        assert_eq!(
            mnemonic(ConsensusPubKey::Bls(bare)),
            mnemonic(bare),
            "{bare}"
        );
    }
}

#[test]
fn from_a_bls_key_is_the_bls_form() {
    for bare in bls_keys() {
        assert_eq!(ConsensusPubKey::from(bare), ConsensusPubKey::Bls(bare));
    }
}

#[test]
fn from_an_slh_dsa_key_is_the_slh_dsa_form() {
    for bare in slh_dsa_keys() {
        assert_eq!(ConsensusPubKey::from(bare), ConsensusPubKey::SlhDsa(bare));
    }
}

/// Checks that `tagged` is malformed under its own tag, as a value and as a string, and that it
/// does not deserialize.
fn assert_malformed(tagged: &TaggedBase64) {
    let tag = tagged.tag();
    let len = tagged.value().len();

    let result = ConsensusPubKey::try_from(tagged);
    assert!(
        matches!(&result, Err(ConsensusDecodeError::Malformed { tag: actual, .. }) if *actual == tag),
        "{tag}, {len} bytes: {result:?}"
    );
    let result = ConsensusPubKey::from_str(&tagged.to_string());
    assert!(
        matches!(&result, Err(ConsensusDecodeError::Malformed { tag: actual, .. }) if *actual == tag),
        "{tag}, {len} bytes: from_str: {result:?}"
    );
    assert_does_not_decode(tagged);
}

/// Checks that what `encoded` encodes to does not decode as a key, in any wire encoding.
fn assert_does_not_decode<E: Serialize + Debug>(encoded: &E) {
    let bytes = bincode::serialize(encoded).unwrap();
    let result = bincode::deserialize::<ConsensusPubKey>(&bytes);
    assert!(result.is_err(), "{encoded:?}: bincode: {result:?}");
    let bytes = bincode_opts().serialize(encoded).unwrap();
    let result = bincode_opts().deserialize::<ConsensusPubKey>(&bytes);
    assert!(result.is_err(), "{encoded:?}: bincode_opts: {result:?}");
    let json = serde_json::to_string(encoded).unwrap();
    let result = serde_json::from_str::<ConsensusPubKey>(&json);
    assert!(result.is_err(), "{encoded:?}: JSON: {result:?}");
}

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

/// BLS keys of two seeds, made without `ConsensusPubKey`.
fn bls_keys() -> Vec<BLSPubKey> {
    [[0; 32], [42; 32]]
        .into_iter()
        .flat_map(|seed| {
            (0..3).map(move |index| BLSPubKey::generated_from_seed_indexed(seed, index).0)
        })
        .collect()
}

fn slh_dsa_keys() -> Vec<SlhDsaPubKey> {
    (1..=3)
        .map(|index| slh_dsa_secret(index).public_key())
        .collect()
}

/// Private keys that hold a seeded BLS secret and a seeded SLH-DSA secret.
fn validators() -> Vec<ConsensusPrivKey> {
    (1..=3)
        .map(|index| {
            let (_, bls_only) = BLSPubKey::generated_from_seed_indexed([0; 32], u64::from(index));
            ConsensusPrivKey::new(bls_only.bls().clone(), Some(slh_dsa_secret(index)))
        })
        .collect()
}

fn slh_dsa_secret(index: u8) -> SlhDsaPrivKey {
    SlhDsaPrivKey::from_seed(&[index; 48]).unwrap()
}
