//! The SLH-DSA secret of a key set: derived from a mnemonic, given as an explicit key, or read from
//! a key file, and optional while the highest supported protocol version is below the signing
//! version.

use std::{io::Write, path::PathBuf};

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use espresso_keyset::{KeySet, KeySetOptions, slh_dsa_secret_required};
use hotshot_types::{slh_dsa::SlhDsaPrivKey, traits::signature_key::PrivateSignatureKey};
use tagged_base64::TaggedBase64;
use versions::{SLH_DSA_VERSION, version};

const PHRASE: &str = "test test test test test test test test test test test junk";
const OTHER_PHRASE: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

// a. A mnemonic derives the SLH-DSA secret.

#[test]
fn mnemonic_gives_an_slh_dsa_secret() {
    let keys = KeySet::from_mnemonic(mnemonic(PHRASE), None).unwrap();
    assert!(
        keys.slh_dsa.is_some(),
        "a key set from a mnemonic holds no SLH-DSA secret"
    );
}

#[test]
fn same_mnemonic_and_index_give_the_same_slh_dsa_secret() {
    let first = derived_slh_dsa(PHRASE, Some(3));
    let second = derived_slh_dsa(PHRASE, Some(3));
    assert_eq!(first, second);
}

#[test]
fn another_index_gives_another_slh_dsa_secret() {
    let index_0 = derived_slh_dsa(PHRASE, Some(0));
    let index_1 = derived_slh_dsa(PHRASE, Some(1));
    assert_ne!(index_0, index_1);
    assert_ne!(index_0.public_key(), index_1.public_key());
}

#[test]
fn no_index_gives_the_slh_dsa_secret_of_index_0() {
    assert_eq!(
        derived_slh_dsa(PHRASE, None),
        derived_slh_dsa(PHRASE, Some(0))
    );
}

#[test]
fn another_mnemonic_gives_another_slh_dsa_secret() {
    let first = derived_slh_dsa(PHRASE, None);
    let other = derived_slh_dsa(OTHER_PHRASE, None);
    assert_ne!(first, other);
    assert_ne!(first.public_key(), other.public_key());
}

// b. An explicit SLH-DSA key.

#[test]
fn explicit_slh_dsa_key_is_loaded() {
    let base = base_keys();
    let secret = SlhDsaPrivKey::generate().unwrap();

    let keys = KeySet::try_from(KeySetOptions {
        private_slh_dsa_key: Some(secret.to_tagged_base64()),
        ..explicit_options(&base)
    })
    .unwrap();

    assert_eq!(keys.slh_dsa, Some(secret));
}

#[test]
fn explicit_slh_dsa_key_wins_over_the_mnemonic() {
    let secret = SlhDsaPrivKey::generate().unwrap();
    let derived = derived_slh_dsa(PHRASE, None);
    assert_ne!(secret, derived, "the generated key equals the derived key");

    let keys = KeySet::try_from(KeySetOptions {
        mnemonic: Some(mnemonic(PHRASE)),
        private_slh_dsa_key: Some(secret.to_tagged_base64()),
        ..no_options()
    })
    .unwrap();

    assert_eq!(keys.slh_dsa, Some(secret));
}

// c. A malformed explicit SLH-DSA key.

#[test]
fn explicit_slh_dsa_key_with_the_tag_of_a_bls_key_fails() {
    let base = base_keys();
    let bls = staking_tb64(&base);

    let result = KeySet::try_from(KeySetOptions {
        private_slh_dsa_key: Some(bls),
        ..explicit_options(&base)
    });

    assert!(
        result.is_err(),
        "a BLS private key was accepted as the SLH-DSA key: {result:?}"
    );
}

#[test]
fn explicit_slh_dsa_key_of_the_wrong_length_fails() {
    let base = base_keys();
    let secret = SlhDsaPrivKey::generate().unwrap();
    let bytes = secret.to_bytes();
    let short = TaggedBase64::new(SlhDsaPrivKey::TAG, &bytes[..bytes.len() - 1]).unwrap();

    let result = KeySet::try_from(KeySetOptions {
        private_slh_dsa_key: Some(short),
        ..explicit_options(&base)
    });

    assert!(
        result.is_err(),
        "an SLH-DSA key one byte short was accepted: {result:?}"
    );
}

// d. The SLH-DSA entry of a key file.

#[test]
fn key_file_slh_dsa_entry_is_loaded() {
    let base = base_keys();
    let secret = SlhDsaPrivKey::generate().unwrap();
    let file = key_file(
        &base,
        Some(format!(
            "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY={}",
            secret.to_tagged_base64()
        )),
    );

    let keys = KeySet::try_from(key_file_options(file.path().to_path_buf())).unwrap();

    assert_eq!(keys.slh_dsa, Some(secret));
}

#[test]
fn key_file_with_a_malformed_slh_dsa_entry_fails() {
    let base = base_keys();
    let file = key_file(
        &base,
        Some("ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY=not-a-valid-key".to_string()),
    );

    let err = KeySet::try_from(key_file_options(file.path().to_path_buf()))
        .expect_err("a malformed SLH-DSA entry was accepted");

    assert!(
        err.to_string().contains("malformed"),
        "the error does not say the entry is malformed: {err:#}"
    );
}

#[test]
fn key_file_with_a_bls_key_in_the_slh_dsa_entry_fails() {
    let base = base_keys();
    let file = key_file(
        &base,
        Some(format!(
            "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY={}",
            staking_tb64(&base)
        )),
    );

    let err = KeySet::try_from(key_file_options(file.path().to_path_buf()))
        .expect_err("a BLS key in the SLH-DSA entry was accepted");

    assert!(
        err.to_string().contains("malformed"),
        "the error does not say the entry is malformed: {err:#}"
    );
}

#[test]
fn key_file_without_slh_dsa_entry_has_no_slh_dsa_secret() {
    let base = base_keys();
    let file = key_file(&base, None);

    let keys = KeySet::try_from(key_file_options(file.path().to_path_buf())).unwrap();

    assert!(keys.slh_dsa.is_none());
}

// e. No SLH-DSA key anywhere.

#[test]
fn explicit_keys_without_slh_dsa_key_have_no_slh_dsa_secret() {
    let base = base_keys();

    let keys = KeySet::try_from(explicit_options(&base)).unwrap();

    assert!(keys.slh_dsa.is_none());
}

// f. When the SLH-DSA secret is required.

#[test]
fn slh_dsa_secret_is_required_at_the_signing_version() {
    assert!(slh_dsa_secret_required(SLH_DSA_VERSION));
}

#[test]
fn slh_dsa_secret_is_required_after_the_signing_version() {
    assert!(slh_dsa_secret_required(version(0, 9)));
}

#[test]
fn slh_dsa_secret_is_not_required_before_the_signing_version() {
    assert!(!slh_dsa_secret_required(version(0, 7)));
}

// g. Debug output.

#[test]
fn debug_output_does_not_show_the_slh_dsa_secret() {
    let base = base_keys();
    let secret = SlhDsaPrivKey::generate().unwrap();
    let secret_tb64 = secret.to_tagged_base64().to_string();
    let options = KeySetOptions {
        private_slh_dsa_key: Some(secret.to_tagged_base64()),
        ..explicit_options(&base)
    };
    assert!(
        !format!("{options:?}").contains(&secret_tb64),
        "the options show the SLH-DSA secret"
    );

    let keys = KeySet::try_from(options).unwrap();
    assert_eq!(keys.slh_dsa, Some(secret), "the SLH-DSA key was not loaded");

    assert!(
        !format!("{keys:?}").contains(&secret_tb64),
        "the key set shows the SLH-DSA secret"
    );
}

/// Operators register the public key that this derivation gives, so it must never change.
#[test]
fn mnemonic_derivation_gives_pinned_slh_dsa_keys() {
    for (index, expected) in [
        (
            0,
            "SLH_DSA_SHA2_128F_VER_KEY~shnv1lXeP4vFtZUf61sIlqqVwMZxoijiZzZssiQDfVBk",
        ),
        (
            20,
            "SLH_DSA_SHA2_128F_VER_KEY~QtXt4uZrplgN9MIFH6xZBjBJQGQpRlSfwDIeWWNcmhIO",
        ),
    ] {
        let public_key = derived_slh_dsa(PHRASE, Some(index)).public_key();
        assert_eq!(public_key.to_string(), expected, "index {index}");
    }
}

// h. The SLH-DSA check at node start-up.

#[test]
fn key_set_with_an_slh_dsa_secret_passes_the_start_up_check_at_every_version() {
    let keys = KeySet::from_mnemonic(mnemonic(PHRASE), None).unwrap();

    for max_supported in [version(0, 7), SLH_DSA_VERSION, version(0, 9)] {
        keys.check_slh_dsa_secret(max_supported)
            .unwrap_or_else(|err| panic!("check failed at {max_supported}: {err:#}"));
    }
}

#[test]
fn key_set_without_an_slh_dsa_secret_passes_the_start_up_check_before_the_signing_version() {
    let keys = KeySet::try_from(explicit_options(&base_keys())).unwrap();

    keys.check_slh_dsa_secret(version(0, 7))
        .unwrap_or_else(|err| panic!("check failed before the signing version: {err:#}"));
}

#[test]
fn key_set_without_an_slh_dsa_secret_fails_the_start_up_check_at_the_signing_version() {
    assert_start_up_check_fails_without_slh_dsa_secret(SLH_DSA_VERSION);
}

#[test]
fn key_set_without_an_slh_dsa_secret_fails_the_start_up_check_after_the_signing_version() {
    assert_start_up_check_fails_without_slh_dsa_secret(version(0, 9));
}

/// A key set of explicit staking and state keys only fails the start-up check at `max_supported`,
/// with an error that names SLH-DSA.
fn assert_start_up_check_fails_without_slh_dsa_secret(max_supported: versions::Version) {
    let keys = KeySet::try_from(explicit_options(&base_keys())).unwrap();
    assert!(
        keys.slh_dsa.is_none(),
        "the key set holds an SLH-DSA secret"
    );

    let err = keys
        .check_slh_dsa_secret(max_supported)
        .expect_err("a key set without an SLH-DSA secret passed the check");

    assert!(
        err.to_string().contains("SLH-DSA"),
        "the error does not name SLH-DSA: {err:#}"
    );
}

fn mnemonic(phrase: &str) -> Mnemonic<English> {
    Mnemonic::<English>::new_from_phrase(phrase).unwrap()
}

/// The SLH-DSA secret that `phrase` gives at `index`.
fn derived_slh_dsa(phrase: &str, index: Option<u64>) -> SlhDsaPrivKey {
    KeySet::from_mnemonic(mnemonic(phrase), index)
        .unwrap()
        .slh_dsa
        .expect("a key set from a mnemonic holds no SLH-DSA secret")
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
