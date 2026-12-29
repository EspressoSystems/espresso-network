//! The Ed448 secret of a key set: derived from a mnemonic, given as an explicit key, or read from
//! a key file, and optional while the highest supported protocol version is below the signing
//! version.

use std::{io::Write, path::PathBuf};

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use clap::{CommandFactory, Parser, error::ErrorKind};
use espresso_keyset::{KeySet, KeySetOptions};
use hotshot_types::{
    ed448::Ed448PrivKey, slh_dsa::SlhDsaPrivKey, traits::signature_key::PrivateSignatureKey,
};
use tagged_base64::TaggedBase64;
use versions::{SLH_DSA_VERSION, version};

const PHRASE: &str = "test test test test test test test test test test test junk";
const OTHER_PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

// a. A mnemonic derives the Ed448 secret.

#[test]
fn mnemonic_gives_an_ed448_secret() {
    let keys = KeySet::from_mnemonic(mnemonic(PHRASE), None).unwrap();
    assert!(
        keys.ed448.is_some(),
        "a key set from a mnemonic holds no Ed448 secret"
    );
}

#[test]
fn same_mnemonic_and_index_give_the_same_ed448_secret() {
    let first = derived_ed448(PHRASE, Some(3));
    let second = derived_ed448(PHRASE, Some(3));
    assert_eq!(
        first, second,
        "one mnemonic and index derived two Ed448 secrets"
    );
}

#[test]
fn another_index_gives_another_ed448_secret() {
    let index_0 = derived_ed448(PHRASE, Some(0));
    let index_1 = derived_ed448(PHRASE, Some(1));
    assert_ne!(
        index_0, index_1,
        "indexes 0 and 1 derived the same Ed448 secret"
    );
    assert_ne!(
        index_0.public_key(),
        index_1.public_key(),
        "indexes 0 and 1 derived the same Ed448 public key"
    );
}

#[test]
fn no_index_gives_the_ed448_secret_of_index_0() {
    assert_eq!(
        derived_ed448(PHRASE, None),
        derived_ed448(PHRASE, Some(0)),
        "no index did not derive the Ed448 secret of index 0"
    );
}

#[test]
fn another_mnemonic_gives_another_ed448_secret() {
    let first = derived_ed448(PHRASE, None);
    let other = derived_ed448(OTHER_PHRASE, None);
    assert_ne!(first, other, "two mnemonics derived the same Ed448 secret");
    assert_ne!(
        first.public_key(),
        other.public_key(),
        "two mnemonics derived the same Ed448 public key"
    );
}

// b. An explicit Ed448 key.

#[test]
fn explicit_ed448_key_is_loaded() {
    let base = base_keys();
    let secret = Ed448PrivKey::generate().unwrap();

    let keys = KeySet::try_from(KeySetOptions {
        private_ed448_key: Some(secret.to_tagged_base64()),
        ..explicit_options(&base)
    })
    .unwrap();

    assert_eq!(
        keys.ed448,
        Some(secret),
        "the explicit Ed448 key was not loaded"
    );
}

#[test]
fn explicit_ed448_key_wins_over_the_mnemonic() {
    let secret = Ed448PrivKey::generate().unwrap();
    let derived = derived_ed448(PHRASE, None);
    assert_ne!(secret, derived, "the generated key equals the derived key");

    let keys = KeySet::try_from(KeySetOptions {
        mnemonic: Some(mnemonic(PHRASE)),
        private_ed448_key: Some(secret.to_tagged_base64()),
        ..no_options()
    })
    .unwrap();

    assert_eq!(
        keys.ed448,
        Some(secret),
        "the mnemonic's Ed448 secret replaced the explicit one"
    );
}

// c. A malformed explicit Ed448 key.

#[test]
fn explicit_ed448_key_with_the_tag_of_a_bls_key_fails() {
    let base = base_keys();
    let bls = staking_tb64(&base);

    let result = KeySet::try_from(KeySetOptions {
        private_ed448_key: Some(bls),
        ..explicit_options(&base)
    });

    assert!(
        result.is_err(),
        "a BLS private key was accepted as the Ed448 key: {result:?}"
    );
}

#[test]
fn explicit_ed448_key_of_the_wrong_length_fails() {
    let base = base_keys();
    let secret = Ed448PrivKey::generate().unwrap();
    let bytes = secret.to_bytes();
    let short = TaggedBase64::new(Ed448PrivKey::TAG, &bytes[..Ed448PrivKey::LEN - 1]).unwrap();

    let result = KeySet::try_from(KeySetOptions {
        private_ed448_key: Some(short),
        ..explicit_options(&base)
    });

    assert!(
        result.is_err(),
        "an Ed448 key one byte short was accepted: {result:?}"
    );
}

// d. The Ed448 entry of a key file.

#[test]
fn key_file_ed448_entry_is_loaded() {
    let base = base_keys();
    let secret = Ed448PrivKey::generate().unwrap();
    let file = key_file(
        &base,
        Some(format!(
            "ESPRESSO_NODE_PRIVATE_ED448_KEY={}",
            secret.to_tagged_base64()
        )),
    );

    let keys = KeySet::try_from(key_file_options(file.path().to_path_buf())).unwrap();

    assert_eq!(
        keys.ed448,
        Some(secret),
        "the key file's Ed448 entry was not loaded"
    );
}

/// No release used the deprecated `ESPRESSO_SEQUENCER_` prefix for the Ed448 key, so the key
/// file does not accept the key under that prefix.
#[test]
fn key_file_ed448_entry_with_the_old_prefix_is_ignored() {
    let base = base_keys();
    let secret = Ed448PrivKey::generate().unwrap();
    let file = key_file(
        &base,
        Some(format!(
            "ESPRESSO_SEQUENCER_PRIVATE_ED448_KEY={}",
            secret.to_tagged_base64()
        )),
    );

    let keys = KeySet::try_from(key_file_options(file.path().to_path_buf())).unwrap();

    assert!(
        keys.ed448.is_none(),
        "the key file's Ed448 entry under the old prefix was loaded"
    );
}

#[test]
fn key_file_with_a_malformed_ed448_entry_fails() {
    let base = base_keys();
    let file = key_file(
        &base,
        Some("ESPRESSO_NODE_PRIVATE_ED448_KEY=not-a-valid-key".to_string()),
    );

    let err = KeySet::try_from(key_file_options(file.path().to_path_buf()))
        .expect_err("a malformed Ed448 entry was accepted");

    assert!(
        err.to_string().contains("malformed"),
        "the error does not say the entry is malformed: {err:#}"
    );
}

#[test]
fn key_file_with_a_bls_key_in_the_ed448_entry_fails() {
    let base = base_keys();
    let file = key_file(
        &base,
        Some(format!(
            "ESPRESSO_NODE_PRIVATE_ED448_KEY={}",
            staking_tb64(&base)
        )),
    );

    let err = KeySet::try_from(key_file_options(file.path().to_path_buf()))
        .expect_err("a BLS key in the Ed448 entry was accepted");

    assert!(
        err.to_string().contains("malformed"),
        "the error does not say the entry is malformed: {err:#}"
    );
}

#[test]
fn key_file_without_ed448_entry_has_no_ed448_secret() {
    let base = base_keys();
    let file = key_file(&base, None);

    let keys = KeySet::try_from(key_file_options(file.path().to_path_buf())).unwrap();

    assert!(
        keys.ed448.is_none(),
        "a key file without an Ed448 entry gave an Ed448 secret"
    );
}

// e. No Ed448 key anywhere.

#[test]
fn explicit_keys_without_ed448_key_have_no_ed448_secret() {
    let base = base_keys();

    let keys = KeySet::try_from(explicit_options(&base)).unwrap();

    assert!(
        keys.ed448.is_none(),
        "explicit keys without an Ed448 key gave an Ed448 secret"
    );
}

// f. Debug output.

#[test]
fn debug_output_does_not_show_the_ed448_secret() {
    let base = base_keys();
    let secret = Ed448PrivKey::generate().unwrap();
    let secret_tb64 = secret.to_tagged_base64().to_string();
    let options = KeySetOptions {
        private_ed448_key: Some(secret.to_tagged_base64()),
        ..explicit_options(&base)
    };
    assert!(
        !format!("{options:?}").contains(&secret_tb64),
        "the options show the Ed448 secret"
    );

    let keys = KeySet::try_from(options).unwrap();
    assert_eq!(keys.ed448, Some(secret), "the Ed448 key was not loaded");

    assert!(
        !format!("{keys:?}").contains(&secret_tb64),
        "the key set shows the Ed448 secret"
    );
}

// g. The pinned derivation.

/// Operators register the public key that this derivation gives, so it must never change. The
/// expected keys come from a computation independent of this crate.
#[test]
fn mnemonic_derivation_gives_pinned_ed448_keys() {
    for (index, expected) in [
        (
            0,
            "5f36d042297dd3594f1cf49669a8b4321fb06ba4636b1864a08287f2030dee9d97dfc417f5ee9ba0ffc972f3af57d657cfca9858410f789c00",
        ),
        (
            20,
            "e78c944ba136c4b018e1b3aa71171750046249aa1ef6344b0890149a1584f909c2fd91a6ff8c4852d7a8d3d8ffec7ce0d80faf1e744f985a00",
        ),
    ] {
        let public_key = derived_ed448(PHRASE, Some(index)).public_key();
        assert_eq!(
            hex(public_key.as_bytes()),
            expected,
            "index {index}: the derived Ed448 public key changed"
        );
    }
}

// h. The Ed448 check at node start-up.

#[test]
fn key_set_with_an_ed448_secret_passes_the_start_up_check_at_every_version() {
    let keys = KeySet::try_from(KeySetOptions {
        private_ed448_key: Some(Ed448PrivKey::generate().unwrap().to_tagged_base64()),
        ..explicit_options(&base_keys())
    })
    .unwrap();
    assert!(keys.ed448.is_some(), "the Ed448 key was not loaded");
    assert!(
        keys.slh_dsa.is_none(),
        "the key set holds an SLH-DSA secret"
    );

    for max_supported in [version(0, 7), SLH_DSA_VERSION, version(0, 9)] {
        keys.check_ed448_secret(max_supported)
            .unwrap_or_else(|err| panic!("check failed at {max_supported}: {err:#}"));
    }
}

#[test]
fn key_set_without_an_ed448_secret_passes_the_start_up_check_before_the_signing_version() {
    let keys = KeySet::try_from(explicit_options(&base_keys())).unwrap();

    keys.check_ed448_secret(version(0, 7))
        .unwrap_or_else(|err| panic!("check failed before the signing version: {err:#}"));
}

#[test]
fn key_set_without_an_ed448_secret_fails_the_start_up_check_at_the_signing_version() {
    let keys = KeySet::try_from(explicit_options(&base_keys())).unwrap();
    assert_start_up_check_fails_without_ed448_secret(&keys, SLH_DSA_VERSION);
}

#[test]
fn key_set_without_an_ed448_secret_fails_the_start_up_check_after_the_signing_version() {
    let keys = KeySet::try_from(explicit_options(&base_keys())).unwrap();
    assert_start_up_check_fails_without_ed448_secret(&keys, version(0, 9));
}

#[test]
fn key_set_with_an_slh_dsa_secret_and_no_ed448_secret_fails_the_start_up_check() {
    let keys = KeySet::try_from(KeySetOptions {
        private_slh_dsa_key: Some(SlhDsaPrivKey::generate().unwrap().to_tagged_base64()),
        ..explicit_options(&base_keys())
    })
    .unwrap();
    assert!(keys.slh_dsa.is_some(), "the SLH-DSA key was not loaded");

    assert_start_up_check_fails_without_ed448_secret(&keys, SLH_DSA_VERSION);
}

/// `keys`, which hold no Ed448 secret, fail the start-up check at `max_supported`, with an error
/// that names Ed448.
fn assert_start_up_check_fails_without_ed448_secret(
    keys: &KeySet,
    max_supported: versions::Version,
) {
    assert!(keys.ed448.is_none(), "the key set holds an Ed448 secret");

    let err = keys
        .check_ed448_secret(max_supported)
        .expect_err("a key set without an Ed448 secret passed the check");

    assert!(
        err.to_string().contains("Ed448"),
        "the error does not name Ed448: {err:#}"
    );
}

// i. The command-line option.

/// Operators set the Ed448 key by this flag or by this environment variable.
#[test]
fn ed448_key_option_has_its_flag_and_environment_variable() {
    let command = KeySetOptions::command();
    let option = command
        .get_arguments()
        .find(|arg| arg.get_id() == "private_ed448_key")
        .expect("there is no option for the Ed448 key");

    assert_eq!(option.get_long(), Some("private-ed448-key"), "wrong flag");
    assert_eq!(
        option.get_env().and_then(|env| env.to_str()),
        Some("ESPRESSO_NODE_PRIVATE_ED448_KEY"),
        "wrong environment variable"
    );
}

#[test]
fn ed448_key_flag_conflicts_with_the_key_file() {
    let secret = Ed448PrivKey::generate()
        .unwrap()
        .to_tagged_base64()
        .to_string();

    let err = KeySetOptions::try_parse_from([
        "espresso-node",
        "--key-file",
        "keys.env",
        "--private-ed448-key",
        secret.as_str(),
    ])
    .expect_err("an Ed448 key flag and a key file were accepted together");

    assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{err}");
}

fn mnemonic(phrase: &str) -> Mnemonic<English> {
    Mnemonic::<English>::new_from_phrase(phrase).unwrap()
}

/// The Ed448 secret that `phrase` gives at `index`.
fn derived_ed448(phrase: &str, index: Option<u64>) -> Ed448PrivKey {
    KeySet::from_mnemonic(mnemonic(phrase), index)
        .unwrap()
        .ed448
        .expect("a key set from a mnemonic holds no Ed448 secret")
}

/// `bytes` as lowercase hex.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
}

/// A key set whose staking and state keys the tests pass explicitly or in a key file.
fn base_keys() -> KeySet {
    KeySet::from_mnemonic(mnemonic(PHRASE), Some(11)).unwrap()
}

fn staking_tb64(keys: &KeySet) -> TaggedBase64 {
    PrivateSignatureKey::to_tagged_base64(&keys.staking).unwrap()
}

fn state_tb64(keys: &KeySet) -> TaggedBase64 {
    PrivateSignatureKey::to_tagged_base64(&keys.state).unwrap()
}

fn no_options() -> KeySetOptions {
    KeySetOptions {
        mnemonic: None,
        index: None,
        key_file: None,
        private_staking_key: None,
        private_state_key: None,
        private_x25519_key: None,
        private_slh_dsa_key: None,
        private_ed448_key: None,
    }
}

/// The explicit staking and state keys of `keys`, and nothing else.
fn explicit_options(keys: &KeySet) -> KeySetOptions {
    KeySetOptions {
        private_staking_key: Some(staking_tb64(keys)),
        private_state_key: Some(state_tb64(keys)),
        ..no_options()
    }
}

fn key_file_options(path: PathBuf) -> KeySetOptions {
    KeySetOptions {
        key_file: Some(path),
        ..no_options()
    }
}

/// A key file with the staking and state keys of `keys`, and `extra` if given.
fn key_file(keys: &KeySet, extra: Option<String>) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        file,
        "ESPRESSO_NODE_PRIVATE_STAKING_KEY={}",
        staking_tb64(keys)
    )
    .unwrap();
    writeln!(file, "ESPRESSO_NODE_PRIVATE_STATE_KEY={}", state_tb64(keys)).unwrap();
    if let Some(line) = extra {
        writeln!(file, "{line}").unwrap();
    }
    file
}
