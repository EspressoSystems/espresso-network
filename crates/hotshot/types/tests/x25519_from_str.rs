//! `FromStr` for `x25519::SecretKey` parses the TaggedBase64 form `X25519_SK~...`, as `FromStr`
//! for `x25519::PublicKey` parses `X25519_PK~...`. The bs58 form stays with `TryFrom<&str>`.

use hotshot_types::x25519::{Keypair, SecretKey};
use tagged_base64::{TaggedBase64, Tb64Error};

const SECRET_KEY_TAG: &str = "X25519_SK";

/// Seeded keypairs, so a failure is repeatable, and one random keypair.
fn keypairs() -> Vec<Keypair> {
    let mut pairs: Vec<Keypair> = (0..3)
        .map(|index| Keypair::generated_from_seed_indexed([7; 32], index).expect("valid seed"))
        .collect();
    pairs.push(Keypair::generate().expect("valid keypair"));
    pairs
}

fn tagged_secret_key(secret: &SecretKey) -> String {
    TaggedBase64::try_from(secret.clone())
        .expect("secret key encodes")
        .to_string()
}

#[test]
fn secret_key_tagged_base64_string_parses_back_to_the_same_key() {
    for pair in keypairs() {
        let secret = pair.secret_key();
        let s = tagged_secret_key(&secret);
        assert!(s.starts_with("X25519_SK~"), "unexpected form {s}");
        let parsed: SecretKey = s.parse().expect("tagged secret key parses");
        assert_eq!(parsed.as_bytes(), secret.as_bytes());
        assert_eq!(parsed.public_key(), pair.public_key());
    }
}

#[test]
fn public_key_string_does_not_parse_as_secret_key() {
    for pair in keypairs() {
        let s = pair.public_key().to_string();
        assert!(s.starts_with("X25519_PK~"), "unexpected form {s}");
        let parsed = s.parse::<SecretKey>();
        assert!(
            matches!(parsed, Err(Tb64Error::InvalidTag)),
            "{s} must fail with InvalidTag"
        );
    }
}

#[test]
fn tagged_base64_with_another_tag_does_not_parse_as_secret_key() {
    let secret = keypairs()[0].secret_key();
    for tag in ["OTHER", "BLS_SIGNING_KEY", "X25519_SKX"] {
        let s = TaggedBase64::new(tag, &secret.as_bytes())
            .expect("valid tag")
            .to_string();
        let parsed = s.parse::<SecretKey>();
        assert!(
            matches!(parsed, Err(Tb64Error::InvalidTag)),
            "{s} must fail with InvalidTag"
        );
    }
}

#[test]
fn bs58_secret_key_is_accepted_by_try_from_but_not_by_parse() {
    for pair in keypairs() {
        let secret = pair.secret_key();
        let s = bs58::encode(secret.as_bytes()).into_string();
        let via_try_from = SecretKey::try_from(s.as_str()).expect("try_from accepts bs58");
        assert_eq!(via_try_from.as_bytes(), secret.as_bytes());
        assert!(
            s.parse::<SecretKey>().is_err(),
            "bs58 {s} is not TaggedBase64 and must not parse"
        );
    }
}

#[test]
fn secret_key_tag_with_wrong_length_bytes_is_invalid_data() {
    let secret = keypairs()[0].secret_key();
    let mut longer = secret.as_bytes().to_vec();
    longer.push(7);
    let values: [&[u8]; 4] = [&[], &secret.as_bytes()[..31], &longer, &[0x5a; 64]];
    for value in values {
        let s = TaggedBase64::new(SECRET_KEY_TAG, value)
            .expect("valid tag")
            .to_string();
        let parsed = s.parse::<SecretKey>();
        assert!(
            matches!(parsed, Err(Tb64Error::InvalidData)),
            "{s} ({} bytes) must fail with InvalidData",
            value.len()
        );
    }
}

#[test]
fn string_that_is_not_tagged_base64_does_not_parse_as_secret_key() {
    let valid = tagged_secret_key(&keypairs()[0].secret_key());
    let without_tag = valid
        .strip_prefix("X25519_SK~")
        .expect("tagged form")
        .to_string();
    let mut corrupt_checksum: Vec<char> = valid.chars().collect();
    let last = corrupt_checksum.len() - 1;
    corrupt_checksum[last] = if corrupt_checksum[last] == 'A' {
        'B'
    } else {
        'A'
    };
    let corrupt_checksum: String = corrupt_checksum.into_iter().collect();
    for s in [
        "not a key",
        "",
        "X25519_SK",
        "X25519_SK~",
        "X25519_SK~!!!!",
        without_tag.as_str(),
        corrupt_checksum.as_str(),
    ] {
        assert!(s.parse::<SecretKey>().is_err(), "{s:?} must not parse");
    }
}
