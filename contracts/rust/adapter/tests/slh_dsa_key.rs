//! `SlhDsaKeyBytes`: the SLH-DSA public key of a validator, as the stake table contract stores it.

use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
use hotshot_types::slh_dsa::SlhDsaPubKey;

#[test]
fn from_array_keeps_the_32_bytes() {
    let bytes = key_bytes(1);
    let key = SlhDsaKeyBytes::from(bytes);
    assert_eq!(key.as_slice(), bytes.as_slice());
}

#[test]
fn json_is_0x_prefixed_lowercase_hex() {
    let bytes = key_bytes(3);
    let key = SlhDsaKeyBytes::from(bytes);

    let json = serde_json::to_string(&key).unwrap();
    assert_eq!(json, format!("\"0x{}\"", lowercase_hex(&bytes)));

    let decoded: SlhDsaKeyBytes = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, key);
}

#[test]
fn json_with_wrong_length_is_rejected() {
    for len in [31, 33] {
        let json = format!("\"0x{}\"", lowercase_hex(&vec![0xcd; len]));
        assert!(
            serde_json::from_str::<SlhDsaKeyBytes>(&json).is_err(),
            "a hex key of {len} bytes must not deserialize"
        );
    }
}

#[test]
fn bincode_round_trip_keeps_the_key() {
    let key = SlhDsaKeyBytes::from(key_bytes(4));

    let bytes = bincode::serialize(&key).unwrap();
    let decoded: SlhDsaKeyBytes = bincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, key);
}

#[test]
fn consensus_key_has_the_same_bytes() {
    let bytes = key_bytes(5);

    let key = SlhDsaPubKey::from(SlhDsaKeyBytes::from(bytes));

    assert_eq!(key.as_bytes(), bytes.as_slice());
}

/// 32 distinct bytes, with values above 0x9f so that their hex form has the digits `a` to `f`.
fn key_bytes(seed: u8) -> [u8; 32] {
    std::array::from_fn(|i| seed.wrapping_add((i as u8).wrapping_mul(37)))
}

fn lowercase_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
