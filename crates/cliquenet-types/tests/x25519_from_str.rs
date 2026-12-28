//! `FromStr` for the bs58 form of `PublicKey` and `SecretKey` accepts exactly the strings that
//! `TryFrom<&str>` accepts, gives the same key, and fails with the same error type.

use cliquenet_types::x25519::{InvalidPublicKey, InvalidSecretKey, Keypair, PublicKey, SecretKey};

const SEEDS: [[u8; 32]; 3] = [[1; 32], [0x42; 32], [0xfe; 32]];

/// Seeded keypairs, so a failure is repeatable, and one random keypair.
fn keypairs() -> Vec<Keypair> {
    let mut pairs: Vec<Keypair> = SEEDS
        .iter()
        .map(|seed| Keypair::from_seed(*seed).expect("valid seed"))
        .collect();
    pairs.push(Keypair::generate().expect("valid keypair"));
    pairs
}

fn bs58_of(bytes: &[u8]) -> String {
    bs58::encode(bytes).into_string()
}

/// Strings that are not the bs58 form of a 32-byte key, built from a valid key string `valid`
/// of the 32 bytes `key`.
fn rejected_strings(valid: &str, key: [u8; 32]) -> Vec<String> {
    let mut strings: Vec<String> = ["0", "O", "I", "l", ""]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for bad in ['0', 'O', 'I', 'l'] {
        let mut s: Vec<char> = valid.chars().collect();
        s[1] = bad;
        strings.push(s.into_iter().collect());
    }
    strings.push(bs58_of(&[0x5a; 31]));
    strings.push(bs58_of(&[0x5a; 33]));
    strings.push(bs58_of(&key[..31]));
    let mut longer = key.to_vec();
    longer.push(7);
    strings.push(bs58_of(&longer));
    strings.push(format!(" {valid}"));
    strings.push(format!("{valid}\n"));
    strings
}

/// The field prime 2^255 - 19, little endian: 32 bytes, but not a canonical field element, so
/// not a public key.
fn field_prime() -> [u8; 32] {
    let mut p = [0xff; 32];
    p[0] = 0xed;
    p[31] = 0x7f;
    p
}

#[test]
fn public_key_display_parses_back_to_the_same_key() {
    for pair in keypairs() {
        let key = pair.public_key();
        let parsed: PublicKey = key.to_string().parse().expect("displayed key parses");
        assert_eq!(parsed, key);
    }
}

#[test]
fn public_key_parse_gives_the_key_that_try_from_gives() {
    for pair in keypairs() {
        let s = bs58_of(&pair.public_key().as_bytes());
        let via_try_from = PublicKey::try_from(s.as_str()).expect("try_from accepts the key");
        let via_parse = s.parse::<PublicKey>().expect("parse accepts the key");
        assert_eq!(via_parse, via_try_from);
        assert_eq!(via_parse, pair.public_key());
    }
}

#[test]
fn secret_key_parse_gives_the_key_that_try_from_gives() {
    for pair in keypairs() {
        let secret = pair.secret_key();
        let s = bs58_of(&secret.as_bytes());
        let via_try_from = SecretKey::try_from(s.as_str()).expect("try_from accepts the key");
        let via_parse = s.parse::<SecretKey>().expect("parse accepts the key");
        assert_eq!(via_parse.as_bytes(), via_try_from.as_bytes());
        assert_eq!(via_parse.as_bytes(), secret.as_bytes());
        assert_eq!(via_parse.public_key(), pair.public_key());
    }
}

#[test]
fn public_key_parse_rejects_what_try_from_rejects() {
    let key = keypairs()[0].public_key();
    let mut strings = rejected_strings(&key.to_string(), key.as_bytes());
    strings.push(bs58_of(&field_prime()));
    for s in strings {
        let via_try_from: Result<PublicKey, InvalidPublicKey> = PublicKey::try_from(s.as_str());
        let via_parse: Result<PublicKey, InvalidPublicKey> = s.parse();
        let (Err(try_from_err), Err(parse_err)) = (via_try_from, via_parse) else {
            panic!("{s:?} must be rejected by both try_from and parse");
        };
        assert_eq!(
            parse_err.to_string(),
            try_from_err.to_string(),
            "input {s:?}"
        );
    }
}

#[test]
fn secret_key_parse_rejects_what_try_from_rejects() {
    let secret = keypairs()[0].secret_key();
    let valid = bs58_of(&secret.as_bytes());
    for s in rejected_strings(&valid, secret.as_bytes()) {
        let via_try_from: Result<SecretKey, InvalidSecretKey> = SecretKey::try_from(s.as_str());
        let via_parse: Result<SecretKey, InvalidSecretKey> = s.parse();
        let (Err(try_from_err), Err(parse_err)) = (via_try_from, via_parse) else {
            panic!("{s:?} must be rejected by both try_from and parse");
        };
        assert_eq!(
            parse_err.to_string(),
            try_from_err.to_string(),
            "input {s:?}"
        );
    }
}
