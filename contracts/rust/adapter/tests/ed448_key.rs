//! `Ed448KeyBytes`: the 57 raw bytes of a validator's Ed448 public key, kept without parsing.

use hotshot_contract_adapter::stake_table::Ed448KeyBytes;
use hotshot_types::ed448::Ed448PubKey;

#[test]
fn from_array_keeps_the_57_bytes() {
    let bytes = key_bytes(1);
    let key = Ed448KeyBytes::from(bytes);
    assert_eq!(key.as_slice(), bytes.as_slice());
}

#[test]
fn into_array_gives_back_the_57_bytes() {
    let bytes = key_bytes(2);
    let key = Ed448KeyBytes::from(bytes);
    assert_eq!(<[u8; 57]>::from(key), bytes);
}

#[test]
fn json_is_0x_prefixed_lowercase_hex() {
    let bytes = key_bytes(3);
    let key = Ed448KeyBytes::from(bytes);

    let json = serde_json::to_string(&key).unwrap();
    assert_eq!(json, format!("\"0x{}\"", lowercase_hex(&bytes)));

    let decoded: Ed448KeyBytes = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, key);
}

#[test]
fn json_decodes_only_57_bytes() {
    let bytes = key_bytes(4);
    let json = format!("\"0x{}\"", lowercase_hex(&bytes));
    let decoded: Ed448KeyBytes = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, Ed448KeyBytes::from(bytes));

    for len in [56, 58] {
        let json = format!("\"0x{}\"", lowercase_hex(&vec![0xcd; len]));
        assert!(
            serde_json::from_str::<Ed448KeyBytes>(&json).is_err(),
            "a hex key of {len} bytes must not deserialize"
        );
    }
}

#[test]
fn bincode_round_trip_keeps_the_key() {
    let key = Ed448KeyBytes::from(key_bytes(5));

    let bytes = bincode::serialize(&key).unwrap();
    let decoded: Ed448KeyBytes = bincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, key);
}

#[test]
fn bytes_that_are_not_an_ed448_point_are_kept() {
    // All 0xff: the y coordinate is not below the field prime, and the last byte has bits set
    // that an Ed448 point encoding keeps at zero. The key is stored as L1 gives it, unparsed.
    let bytes = [0xff; 57];
    let key = Ed448KeyBytes::from(bytes);
    assert_eq!(key.as_slice(), bytes.as_slice());

    let json = format!("\"0x{}\"", lowercase_hex(&bytes));
    let decoded: Ed448KeyBytes = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, key);

    let decoded: Ed448KeyBytes = bincode::deserialize(&bincode::serialize(&key).unwrap()).unwrap();
    assert_eq!(decoded, key);
}

/// The public key consensus names a validator by holds the record's 57 bytes as they are.
#[test]
fn converts_into_the_ed448_public_key_of_the_same_57_bytes() {
    let bytes = key_bytes(3);
    let key = Ed448PubKey::from(Ed448KeyBytes::from(bytes));
    assert_eq!(key.as_bytes(), bytes.as_slice());
}

/// Bytes that are no Ed448 point still convert: a record holds what L1 gives it, and a signature
/// under such a key simply never verifies.
#[test]
fn bytes_that_are_not_an_ed448_point_convert_unchanged() {
    let bytes = [0xff; 57];
    let key = Ed448PubKey::from(Ed448KeyBytes::from(bytes));
    assert_eq!(key.as_bytes(), bytes.as_slice());
}

/// 57 distinct bytes, with values above 0x9f so that their hex form has the digits `a` to `f`.
fn key_bytes(seed: u8) -> [u8; 57] {
    std::array::from_fn(|i| seed.wrapping_add((i as u8).wrapping_mul(37)))
}

fn lowercase_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
