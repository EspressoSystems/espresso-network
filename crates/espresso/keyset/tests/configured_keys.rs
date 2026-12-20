//! `ConfiguredKeys`: the keys as configured, read from a key file, derived from a mnemonic or
//! given by `KeySetOptions`. Unlike `KeySet`, a missing x25519 key stays missing until
//! `into_key_set_or_random_x25519` draws one for a starting node.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use espresso_keyset::{ConfiguredKeys, KeySet, KeySetOptions};
use hotshot_types::{
    light_client::StateKeyPair, signature_key::BLSPubKey,
    traits::signature_key::PrivateSignatureKey, x25519,
};
use tagged_base64::TaggedBase64;

const PHRASE: &str = "test test test test test test test test test test test junk";
const INDEX: u64 = 5;

// a. A key file with every entry.

/// A key file in the form `keygen` writes, with all five private keys, gives exactly those keys.
#[test]
fn key_file_with_all_entries_gives_its_keys() {
    let expected = mnemonic_keys(INDEX);
    let file = key_file(&expected, &Entry::ALL, Naming::Node);

    let keys = ConfiguredKeys::from_key_file(file.path()).unwrap();

    assert_keys_eq(&keys, &all_keys(&expected));
}

// b. Optional entries that are missing stay missing.

/// Without the x25519 entry the key file gives no x25519 key, never a random one, and the other
/// keys as written.
#[test]
fn key_file_without_x25519_entry_has_no_x25519_key() {
    assert_missing_entry_stays_missing(Entry::X25519);
}

/// Without the SLH-DSA entry the key file gives no SLH-DSA key, and the other keys as written.
#[test]
fn key_file_without_slh_dsa_entry_has_no_slh_dsa_key() {
    assert_missing_entry_stays_missing(Entry::SlhDsa);
}

/// Without the Ed448 entry the key file gives no Ed448 key, and the other keys as written.
#[test]
fn key_file_without_ed448_entry_has_no_ed448_key() {
    assert_missing_entry_stays_missing(Entry::Ed448);
}

/// A key file with only the required staking and state entries gives those two keys and nothing
/// else.
#[test]
fn key_file_with_only_staking_and_state_entries_gives_only_those_keys() {
    let source = mnemonic_keys(INDEX);
    let file = key_file(&source, &[Entry::Staking, Entry::State], Naming::Node);

    let keys = ConfiguredKeys::from_key_file(file.path()).unwrap();

    assert_keys_eq(
        &keys,
        &ExpectedKeys {
            x25519: None,
            slh_dsa: None,
            ed448: None,
            ..all_keys(&source)
        },
    );
}

// c. Required entries, malformed entries and missing files.

/// A key file without the private staking key fails, and the error names the missing entry.
#[test]
fn key_file_without_staking_entry_fails_naming_it() {
    assert_missing_required_entry_fails(Entry::Staking);
}

/// A key file without the private state key fails, and the error names the missing entry.
#[test]
fn key_file_without_state_entry_fails_naming_it() {
    assert_missing_required_entry_fails(Entry::State);
}

/// A malformed x25519 entry fails rather than being treated as missing.
#[test]
fn key_file_with_malformed_x25519_entry_fails() {
    assert_malformed_entry_fails(Entry::X25519);
}

/// A malformed SLH-DSA entry fails rather than being treated as missing.
#[test]
fn key_file_with_malformed_slh_dsa_entry_fails() {
    assert_malformed_entry_fails(Entry::SlhDsa);
}

/// A malformed Ed448 entry fails rather than being treated as missing.
#[test]
fn key_file_with_malformed_ed448_entry_fails() {
    assert_malformed_entry_fails(Entry::Ed448);
}

/// A key file path that does not exist fails.
#[test]
fn key_file_that_does_not_exist_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-such-key-file.env");

    let result = ConfiguredKeys::from_key_file(&path);

    assert!(
        result.is_err(),
        "a key file that does not exist was read: {result:?}"
    );
}

// d. Legacy entry names.

/// The deprecated `ESPRESSO_SEQUENCER_PRIVATE_*` names are read like the current ones.
#[test]
fn key_file_with_legacy_names_gives_its_keys() {
    let expected = mnemonic_keys(INDEX);
    let file = key_file(&expected, &Entry::ALL, Naming::Legacy);

    let keys = ConfiguredKeys::from_key_file(file.path()).unwrap();

    assert_keys_eq(&keys, &all_keys(&expected));
}

// e. A mnemonic.

/// A mnemonic gives the five keys `KeySet::from_mnemonic` derives, with the x25519 key, at the
/// given index and at the default index.
#[test]
fn from_mnemonic_gives_the_keys_of_the_key_set() {
    for index in [None, Some(0), Some(INDEX)] {
        let expected = KeySet::from_mnemonic(mnemonic(PHRASE), index).unwrap();

        let keys = ConfiguredKeys::from_mnemonic(mnemonic(PHRASE), index).unwrap();

        assert!(keys.x25519.is_some(), "index {index:?}: no x25519 key");
        assert_keys_eq(&keys, &all_keys(&expected));
    }
}

// f. `KeySetOptions`.

/// Options that name only a key file give what `from_key_file` gives for that file.
#[test]
fn try_from_options_with_key_file_equals_from_key_file() {
    let file = key_file(&mnemonic_keys(INDEX), &Entry::ALL, Naming::Node);

    let from_options = ConfiguredKeys::try_from(key_file_options(file.path())).unwrap();
    let from_file = ConfiguredKeys::from_key_file(file.path()).unwrap();

    assert_keys_eq(&from_options, &expected_from(&from_file));
}

/// Options that name a key file without an x25519 entry give no x25519 key, as `from_key_file`
/// does.
#[test]
fn try_from_options_with_key_file_without_x25519_entry_has_no_x25519_key() {
    let file = key_file(
        &mnemonic_keys(INDEX),
        &[Entry::Staking, Entry::State, Entry::SlhDsa, Entry::Ed448],
        Naming::Node,
    );

    let from_options = ConfiguredKeys::try_from(key_file_options(file.path())).unwrap();
    let from_file = ConfiguredKeys::from_key_file(file.path()).unwrap();

    assert!(
        from_options.x25519.is_none(),
        "a random x25519 key was drawn"
    );
    assert_keys_eq(&from_options, &expected_from(&from_file));
}

/// Options with explicit staking and state keys and no x25519 key give no x25519 key.
#[test]
fn try_from_options_with_explicit_keys_without_x25519_key_has_no_x25519_key() {
    let source = mnemonic_keys(INDEX);

    let keys = ConfiguredKeys::try_from(KeySetOptions {
        private_staking_key: Some(staking_tb64(&source)),
        private_state_key: Some(state_tb64(&source)),
        ..no_options()
    })
    .unwrap();

    assert_keys_eq(
        &keys,
        &ExpectedKeys {
            x25519: None,
            slh_dsa: None,
            ed448: None,
            ..all_keys(&source)
        },
    );
}

// g. The key set a node starts with.

/// A configured x25519 key goes into the key set, with the other keys unchanged.
#[test]
fn into_key_set_keeps_the_configured_x25519_key() {
    let source = mnemonic_keys(INDEX);
    let configured = configured_keys(&source, Some(source.x25519.clone()));

    let key_set = configured.into_key_set_or_random_x25519().unwrap();

    assert_eq!(key_set.x25519, source.x25519, "the x25519 key changed");
    assert_key_set_keeps_the_other_keys(&key_set, &source);
}

/// Without an x25519 key the key set gets a random one: two calls draw two keys, and the other
/// keys are unchanged.
#[test]
fn into_key_set_without_x25519_key_draws_a_random_one() {
    let source = mnemonic_keys(INDEX);
    let configured = configured_keys(&source, None);

    let first = configured.clone().into_key_set_or_random_x25519().unwrap();
    let second = configured.into_key_set_or_random_x25519().unwrap();

    assert_ne!(
        first.x25519, second.x25519,
        "two key sets drew the same x25519 key"
    );
    assert_key_set_keeps_the_other_keys(&first, &source);
    assert_key_set_keeps_the_other_keys(&second, &source);
}

/// CONTROL (passes before the change): `KeySet` still accepts a key file without an x25519 entry,
/// so a node configured that way keeps starting.
#[test]
fn key_set_from_key_file_without_x25519_entry_still_succeeds() {
    let source = mnemonic_keys(INDEX);
    let file = key_file(&source, &[Entry::Staking, Entry::State], Naming::Node);

    let key_set = KeySet::try_from(key_file_options(file.path())).unwrap();

    assert_eq!(key_set.staking, source.staking, "wrong staking key");
}

// h. Debug output.

/// The debug output shows none of the five private keys.
/// A line that the `.env` parser rejects is not repeated in the error: it may hold a private key,
/// and the error is printed. With a missing closing quote the parser would quote the rest of the
/// file too.
#[test]
fn key_file_with_unparsable_line_keeps_its_text_out_of_the_error() {
    let keys = mnemonic_keys(INDEX);
    let staking = staking_tb64(&keys).to_string();
    let state = state_tb64(&keys).to_string();
    for (case, contents) in [
        (
            "missing closing quote",
            format!(
                "ESPRESSO_NODE_PRIVATE_STAKING_KEY=\"{staking}\\
                 nESPRESSO_NODE_PRIVATE_STATE_KEY={state}\n"
            ),
        ),
        (
            "space in a value",
            format!(
                "ESPRESSO_NODE_PRIVATE_STAKING_KEY={staking} \
                 oops\nESPRESSO_NODE_PRIVATE_STATE_KEY={state}\n"
            ),
        ),
    ] {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), contents).unwrap();

        let err = ConfiguredKeys::from_key_file(file.path()).unwrap_err();

        for shown in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!shown.contains(&staking), "{case}: staking key in {shown}");
            assert!(!shown.contains(&state), "{case}: state key in {shown}");
        }
    }
}

#[test]
fn debug_output_shows_no_private_key() {
    let source = mnemonic_keys(INDEX);
    let file = key_file(&source, &Entry::ALL, Naming::Node);
    let keys = ConfiguredKeys::from_key_file(file.path()).unwrap();

    let debug = format!("{keys:?}");

    for entry in Entry::ALL {
        let secret = entry.private_tb64(&source).to_string();
        assert!(
            !debug.contains(&secret),
            "the debug output shows the {entry:?} private key"
        );
    }
}

/// An entry of the node's key file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Staking,
    State,
    X25519,
    SlhDsa,
    Ed448,
}

impl Entry {
    const ALL: [Self; 5] = [
        Self::Staking,
        Self::State,
        Self::X25519,
        Self::SlhDsa,
        Self::Ed448,
    ];

    /// The name of the private key's line, as `naming` spells it.
    fn private_name(self, naming: Naming) -> String {
        let suffix = match self {
            Self::Staking => "STAKING_KEY",
            Self::State => "STATE_KEY",
            Self::X25519 => "X25519_KEY",
            Self::SlhDsa => "SLH_DSA_KEY",
            Self::Ed448 => "ED448_KEY",
        };
        format!("{}_PRIVATE_{suffix}", naming.prefix())
    }

    /// The name of the public key's line that `keygen` writes before the private key, if any.
    fn public_name(self, naming: Naming) -> Option<String> {
        let suffix = match self {
            Self::Staking => "STAKING_KEY",
            Self::State => "STATE_KEY",
            Self::X25519 => "X25519_KEY",
            Self::SlhDsa => "SLH_DSA_KEY",
            Self::Ed448 => return None,
        };
        Some(format!("{}_PUBLIC_{suffix}", naming.prefix()))
    }

    /// The private key of this entry in `keys`, in the form the key file holds.
    fn private_tb64(self, keys: &KeySet) -> TaggedBase64 {
        match self {
            Self::Staking => staking_tb64(keys),
            Self::State => state_tb64(keys),
            Self::X25519 => TaggedBase64::try_from(keys.x25519.clone()).unwrap(),
            Self::SlhDsa => keys.slh_dsa.as_ref().unwrap().to_tagged_base64(),
            Self::Ed448 => keys.ed448.as_ref().unwrap().to_tagged_base64(),
        }
    }

    /// The public key of this entry in `keys`, as `keygen` prints it.
    fn public_key(self, keys: &KeySet) -> String {
        match self {
            Self::Staking => BLSPubKey::from(&keys.staking).to_string(),
            Self::State => StateKeyPair::from_sign_key(keys.state.clone())
                .ver_key()
                .to_string(),
            Self::X25519 => TaggedBase64::try_from(x25519::PublicKey::from(keys.x25519.clone()))
                .unwrap()
                .to_string(),
            Self::SlhDsa => keys.slh_dsa.as_ref().unwrap().public_key().to_string(),
            Self::Ed448 => keys.ed448.as_ref().unwrap().public_key().to_string(),
        }
    }
}

/// How the key file spells its entries.
#[derive(Clone, Copy, Debug)]
enum Naming {
    /// `ESPRESSO_NODE_*`, as `keygen` writes them.
    Node,
    /// The deprecated `ESPRESSO_SEQUENCER_*`.
    Legacy,
}

impl Naming {
    fn prefix(self) -> &'static str {
        match self {
            Self::Node => "ESPRESSO_NODE",
            Self::Legacy => "ESPRESSO_SEQUENCER",
        }
    }
}

/// The keys a `ConfiguredKeys` must hold, as tagged base64 so that every key type compares the same
/// way.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedKeys {
    staking: String,
    state: String,
    x25519: Option<String>,
    slh_dsa: Option<String>,
    ed448: Option<String>,
}

/// All five keys of `keys`.
fn all_keys(keys: &KeySet) -> ExpectedKeys {
    ExpectedKeys {
        staking: Entry::Staking.private_tb64(keys).to_string(),
        state: Entry::State.private_tb64(keys).to_string(),
        x25519: Some(Entry::X25519.private_tb64(keys).to_string()),
        slh_dsa: Some(Entry::SlhDsa.private_tb64(keys).to_string()),
        ed448: Some(Entry::Ed448.private_tb64(keys).to_string()),
    }
}

/// The keys `keys` holds.
fn expected_from(keys: &ConfiguredKeys) -> ExpectedKeys {
    ExpectedKeys {
        staking: PrivateSignatureKey::to_tagged_base64(&keys.staking)
            .unwrap()
            .to_string(),
        state: PrivateSignatureKey::to_tagged_base64(&keys.state)
            .unwrap()
            .to_string(),
        x25519: keys
            .x25519
            .clone()
            .map(|key| TaggedBase64::try_from(key).unwrap().to_string()),
        slh_dsa: keys
            .slh_dsa
            .as_ref()
            .map(|key| key.to_tagged_base64().to_string()),
        ed448: keys
            .ed448
            .as_ref()
            .map(|key| key.to_tagged_base64().to_string()),
    }
}

fn assert_keys_eq(keys: &ConfiguredKeys, expected: &ExpectedKeys) {
    assert_eq!(&expected_from(keys), expected, "wrong configured keys");
}

/// A key file without `missing` gives no key for it, and the other four keys as written.
fn assert_missing_entry_stays_missing(missing: Entry) {
    let source = mnemonic_keys(INDEX);
    let entries: Vec<Entry> = Entry::ALL
        .into_iter()
        .filter(|entry| *entry != missing)
        .collect();
    let file = key_file(&source, &entries, Naming::Node);

    let keys = ConfiguredKeys::from_key_file(file.path()).unwrap();

    let mut expected = all_keys(&source);
    match missing {
        Entry::X25519 => expected.x25519 = None,
        Entry::SlhDsa => expected.slh_dsa = None,
        Entry::Ed448 => expected.ed448 = None,
        Entry::Staking | Entry::State => unreachable!("{missing:?} is required"),
    }
    assert_keys_eq(&keys, &expected);
}

/// A key file without the required `missing` entry fails, and the error names the entry.
fn assert_missing_required_entry_fails(missing: Entry) {
    let source = mnemonic_keys(INDEX);
    let entries: Vec<Entry> = Entry::ALL
        .into_iter()
        .filter(|entry| *entry != missing)
        .collect();
    let file = key_file(&source, &entries, Naming::Node);

    let err = ConfiguredKeys::from_key_file(file.path())
        .expect_err("a key file without a required entry was read");

    let name = missing.private_name(Naming::Node);
    assert!(
        format!("{err:#}").contains(&name),
        "the error does not name {name}: {err:#}"
    );
}

/// A key file whose `malformed` entry is not a key fails, and the error says it is malformed.
fn assert_malformed_entry_fails(malformed: Entry) {
    let source = mnemonic_keys(INDEX);
    let mut lines = key_file_lines(&source, &[Entry::Staking, Entry::State], Naming::Node);
    lines.push(format!(
        "{}=not-a-valid-key",
        malformed.private_name(Naming::Node)
    ));
    let file = write_key_file(&lines);

    let err =
        ConfiguredKeys::from_key_file(file.path()).expect_err("a malformed entry was accepted");

    assert!(
        format!("{err:#}").contains("malformed"),
        "the error does not say the entry is malformed: {err:#}"
    );
}

/// The key set has the staking, state, SLH-DSA and Ed448 keys of `source`.
fn assert_key_set_keeps_the_other_keys(key_set: &KeySet, source: &KeySet) {
    assert_eq!(key_set.staking, source.staking, "the staking key changed");
    assert_eq!(
        state_tb64(key_set).to_string(),
        state_tb64(source).to_string(),
        "the state key changed"
    );
    assert_eq!(key_set.slh_dsa, source.slh_dsa, "the SLH-DSA key changed");
    assert_eq!(key_set.ed448, source.ed448, "the Ed448 key changed");
}

/// The staking, state, SLH-DSA and Ed448 keys of `source`, with `x25519`.
fn configured_keys(source: &KeySet, x25519: Option<x25519::SecretKey>) -> ConfiguredKeys {
    ConfiguredKeys {
        staking: source.staking.clone(),
        state: source.state.clone(),
        x25519,
        slh_dsa: source.slh_dsa.clone(),
        ed448: source.ed448.clone(),
    }
}

fn mnemonic(phrase: &str) -> Mnemonic<English> {
    Mnemonic::<English>::new_from_phrase(phrase).unwrap()
}

/// The five keys that `PHRASE` gives at `index`.
fn mnemonic_keys(index: u64) -> KeySet {
    KeySet::from_mnemonic(mnemonic(PHRASE), Some(index)).unwrap()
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

fn key_file_options(path: &Path) -> KeySetOptions {
    KeySetOptions {
        key_file: Some(PathBuf::from(path)),
        ..no_options()
    }
}

/// The lines `keygen` writes for `entries` of `keys`: each public key, then its private key.
fn key_file_lines(keys: &KeySet, entries: &[Entry], naming: Naming) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in entries {
        if let Some(name) = entry.public_name(naming) {
            lines.push(format!("{name}={}", entry.public_key(keys)));
        }
        lines.push(format!(
            "{}={}",
            entry.private_name(naming),
            entry.private_tb64(keys)
        ));
    }
    lines
}

/// A key file with `entries` of `keys`, in the form `keygen` writes.
fn key_file(keys: &KeySet, entries: &[Entry], naming: Naming) -> tempfile::NamedTempFile {
    write_key_file(&key_file_lines(keys, entries, naming))
}

fn write_key_file(lines: &[String]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
    file
}
