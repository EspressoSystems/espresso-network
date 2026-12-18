//! The `keygen` and `pub-key` binaries handle the node's Ed448 key.

use std::{
    ffi::OsStr,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use alloy::signers::local::coins_bip39::{English, Mnemonic};
use espresso_node::keyset::{KeySet, KeySetOptions};
use hotshot_types::{
    ed448::{Ed448PrivKey, Ed448PubKey},
    light_client::StateKeyPair,
    signature_key::BLSPubKey,
    x25519,
};
use tagged_base64::TaggedBase64;
use tempfile::{NamedTempFile, TempDir};

const DEV_PHRASE: &str = "test test test test test test test test test test test junk";

const PUBLIC_ED448: &str = "ESPRESSO_NODE_PUBLIC_ED448_KEY";
const PRIVATE_ED448: &str = "ESPRESSO_NODE_PRIVATE_ED448_KEY";
const PRIVATE_STAKING: &str = "ESPRESSO_NODE_PRIVATE_STAKING_KEY";
const PRIVATE_STATE: &str = "ESPRESSO_NODE_PRIVATE_STATE_KEY";

/// Every key line that `keygen --scheme all` writes.
const ALL_KEY_NAMES: [&str; 10] = [
    "ESPRESSO_NODE_PUBLIC_STAKING_KEY",
    PRIVATE_STAKING,
    "ESPRESSO_NODE_PUBLIC_STATE_KEY",
    PRIVATE_STATE,
    "ESPRESSO_NODE_PUBLIC_X25519_KEY",
    "ESPRESSO_NODE_PRIVATE_X25519_KEY",
    "ESPRESSO_NODE_PUBLIC_SLH_DSA_KEY",
    "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY",
    PUBLIC_ED448,
    PRIVATE_ED448,
];

/// `keygen --scheme ed448` writes the Ed448 key pair and no other key.
#[test]
fn keygen_ed448_scheme_writes_only_the_ed448_pair() {
    let dir = keygen_to_dir(&["--scheme", "ed448", "--mnemonic", DEV_PHRASE]);

    let lines = key_file_lines(dir.path(), 0);
    assert_eq!(sorted_names(&lines), [PRIVATE_ED448, PUBLIC_ED448]);
}

/// `keygen` with the default scheme writes the Ed448 pair along with the BLS, Schnorr, x25519 and
/// SLH-DSA pairs.
#[test]
fn keygen_default_scheme_adds_the_ed448_pair_to_the_other_keys() {
    let dir = keygen_to_dir(&["--mnemonic", DEV_PHRASE]);

    let lines = key_file_lines(dir.path(), 0);
    let not_once: Vec<_> = ALL_KEY_NAMES
        .into_iter()
        .filter(|name| lines.iter().filter(|(n, _)| n == name).count() != 1)
        .collect();
    assert!(
        not_once.is_empty(),
        "key lines missing or repeated: {not_once:?}; the file has {:?}",
        sorted_names(&lines)
    );
}

/// With `-n 2`, each file holds the Ed448 key that the mnemonic derives at the file's index.
#[test]
fn keygen_writes_the_ed448_key_derived_at_each_index() {
    let dir = keygen_to_dir(&["--scheme", "ed448", "-n", "2", "--mnemonic", DEV_PHRASE]);

    let keys: Vec<_> = (0..2)
        .map(|index| ed448_secret(value(&key_file_lines(dir.path(), index), PRIVATE_ED448)))
        .collect();
    for (index, key) in keys.iter().enumerate() {
        assert_eq!(*key, derived_ed448(index as u64), "file {index}.env");
    }
    assert_ne!(keys[0], keys[1]);
}

/// The public Ed448 line that keygen writes is the public key of its private Ed448 line.
#[test]
fn keygen_ed448_public_line_is_the_public_key_of_the_private_line() {
    let dir = keygen_to_dir(&["--scheme", "ed448"]);

    let lines = key_file_lines(dir.path(), 0);
    let public = ed448_public(value(&lines, PUBLIC_ED448));
    let secret = ed448_secret(value(&lines, PRIVATE_ED448));
    assert_eq!(public, secret.public_key());
}

/// A file from `keygen --scheme all` with a given mnemonic loads as a key file with its Ed448 key.
#[test]
fn keygen_all_file_from_mnemonic_loads_with_its_ed448_key() {
    let dir = keygen_to_dir(&["--scheme", "all", "--mnemonic", DEV_PHRASE]);

    assert_loads_with_its_ed448_key(dir.path());
}

/// A file from `keygen --scheme all` with a random mnemonic loads as a key file with its Ed448 key.
#[test]
fn keygen_all_file_from_random_mnemonic_loads_with_its_ed448_key() {
    let dir = keygen_to_dir(&["--scheme", "all"]);

    assert_loads_with_its_ed448_key(dir.path());
}

/// Without `-o`, `keygen --scheme ed448` prints the Ed448 pair of the mnemonic to stdout.
#[test]
fn keygen_without_out_dir_prints_the_ed448_pair() {
    let stdout = run_ok(keygen().args(["--scheme", "ed448", "--mnemonic", DEV_PHRASE]));

    let lines = key_lines(&stdout);
    assert_eq!(sorted_names(&lines), [PRIVATE_ED448, PUBLIC_ED448]);
    let expected = derived_ed448(0);
    assert_eq!(ed448_secret(value(&lines, PRIVATE_ED448)), expected);
    assert_eq!(
        ed448_public(value(&lines, PUBLIC_ED448)),
        expected.public_key()
    );
}

/// The public Ed448 key that keygen writes is what `pub-key --scheme ed448` prints for that file.
#[test]
fn keygen_public_ed448_key_matches_pub_key_on_its_file() {
    let dir = keygen_to_dir(&["--scheme", "all", "--mnemonic", DEV_PHRASE]);
    let path = dir.path().join("0.env");
    let written = ed448_public(value(&key_file_lines(dir.path(), 0), PUBLIC_ED448));

    let stdout = run_ok(
        pub_key()
            .args(["--scheme", "ed448"])
            .arg("--key-file")
            .arg(&path),
    );
    assert_eq!(ed448_public(single_line(&stdout)), written);
}

/// `pub-key --scheme ed448` prints the Ed448 public key that a mnemonic derives at `--index`.
#[test]
fn pub_key_ed448_prints_the_mnemonic_key_at_index() {
    let stdout = run_ok(pub_key().args([
        "--scheme",
        "ed448",
        "--mnemonic",
        DEV_PHRASE,
        "--index",
        "3",
    ]));

    assert_eq!(
        ed448_public(single_line(&stdout)),
        derived_ed448(3).public_key()
    );
}

/// `pub-key --scheme ed448` prints the public key of the Ed448 secret in a key file.
#[test]
fn pub_key_ed448_prints_the_key_file_key() {
    let ed448 = Ed448PrivKey::generate().unwrap();
    let (staking, state) = staking_and_state_secrets();
    let file = write_key_file(&[
        (PRIVATE_STAKING, staking),
        (PRIVATE_STATE, state),
        (PRIVATE_ED448, ed448.to_tagged_base64().to_string()),
    ]);

    let stdout = run_ok(
        pub_key()
            .args(["--scheme", "ed448", "--key-file"])
            .arg(file.path()),
    );
    assert_eq!(ed448_public(single_line(&stdout)), ed448.public_key());
}

/// `pub-key --scheme ed448` prints the public key of the secret given with `--private-ed448-key`.
#[test]
fn pub_key_ed448_prints_the_key_of_the_private_ed448_key_flag() {
    let ed448 = Ed448PrivKey::generate().unwrap();
    let (staking, state) = staking_and_state_secrets();

    let stdout = run_ok(pub_key().args([
        "--scheme",
        "ed448",
        "--private-staking-key",
        &staking,
        "--private-state-key",
        &state,
        "--private-ed448-key",
        &ed448.to_tagged_base64().to_string(),
    ]));
    assert_eq!(ed448_public(single_line(&stdout)), ed448.public_key());
}

/// `pub-key --scheme ed448` prints the public key of the secret in
/// `ESPRESSO_NODE_PRIVATE_ED448_KEY`.
#[test]
fn pub_key_ed448_prints_the_key_of_the_private_ed448_env_var() {
    let ed448 = Ed448PrivKey::generate().unwrap();
    let (staking, state) = staking_and_state_secrets();

    let stdout = run_ok(
        pub_key()
            .args(["--scheme", "ed448"])
            .env(PRIVATE_STAKING, staking)
            .env(PRIVATE_STATE, state)
            .env(PRIVATE_ED448, ed448.to_tagged_base64().to_string()),
    );
    assert_eq!(ed448_public(single_line(&stdout)), ed448.public_key());
}

/// `pub-key --scheme ed448` on a key set without an Ed448 key fails with an error, not a panic, that
/// names Ed448.
#[test]
fn pub_key_ed448_without_an_ed448_key_fails_with_an_error() {
    let (staking, state) = staking_and_state_secrets();
    let file = write_key_file(&[(PRIVATE_STAKING, staking), (PRIVATE_STATE, state)]);

    let output = pub_key()
        .args(["--scheme", "ed448", "--key-file"])
        .arg(file.path())
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "pub-key succeeded: {}",
        describe(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "pub-key must report the missing key as an error, not panic: {}",
        describe(&output)
    );
    assert!(
        stderr.contains("Ed448"),
        "the error does not name Ed448: {}",
        describe(&output)
    );
}

/// `pub-key --scheme all` prints exactly the BLS, Schnorr and x25519 public keys, in that order.
#[test]
fn pub_key_all_prints_only_the_bls_schnorr_and_x25519_keys() {
    let keys = KeySet::from_mnemonic(dev_mnemonic(), Some(2)).unwrap();

    let stdout =
        run_ok(pub_key().args(["--scheme", "all", "--mnemonic", DEV_PHRASE, "--index", "2"]));
    let expected = [
        BLSPubKey::from(&keys.staking).to_string(),
        StateKeyPair::from_sign_key(keys.state.clone())
            .ver_key()
            .to_string(),
        x25519::Keypair::from(&keys.x25519).public_key().to_string(),
    ];
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
}

/// Checks that `dir/0.env` loads as a key file into a key set with the Ed448 secret the file holds.
fn assert_loads_with_its_ed448_key(dir: &Path) {
    let loaded = load_key_file(&dir.join("0.env"))
        .ed448
        .expect("the key file loads without an Ed448 key");
    let written = ed448_secret(value(&key_file_lines(dir, 0), PRIVATE_ED448));
    assert_eq!(loaded, written);
}

fn keygen() -> Command {
    command(binary_path("keygen", env!("CARGO_BIN_EXE_keygen")))
}

fn pub_key() -> Command {
    command(binary_path("pub-key", env!("CARGO_BIN_EXE_pub-key")))
}

/// The path of the binary `name`.
///
/// CI runs these tests from a nextest archive on another machine, where the compile-time path
/// `compiled` does not exist, so nextest's run-time variable comes first.
fn binary_path(name: &str, compiled: &str) -> PathBuf {
    [
        format!("NEXTEST_BIN_EXE_{name}"),
        format!("NEXTEST_BIN_EXE_{}", name.replace('-', "_")),
    ]
    .iter()
    .find_map(std::env::var_os)
    .map(PathBuf::from)
    .unwrap_or_else(|| PathBuf::from(compiled))
}

/// A command for `bin` without the host's `ESPRESSO_*` variables, so no key of the host leaks in.
fn command(bin: PathBuf) -> Command {
    let mut cmd = Command::new(bin);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("ESPRESSO_") {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// Runs `cmd`, checks that it succeeds, and returns its stdout.
fn run_ok(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{:?} {:?} failed: {}",
        cmd.get_program(),
        cmd.get_args().collect::<Vec<&OsStr>>(),
        describe(&output)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn describe(output: &Output) -> String {
    format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Runs keygen with `args` and `-o` a new directory, and returns the directory.
fn keygen_to_dir(args: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    run_ok(keygen().args(args).arg("-o").arg(dir.path()));
    dir
}

/// The key lines of the file that keygen wrote for `index` under `dir`.
fn key_file_lines(dir: &Path, index: usize) -> Vec<(String, String)> {
    let path = dir.join(format!("{index}.env"));
    key_lines(&fs::read_to_string(&path).unwrap())
}

/// The `ESPRESSO_NODE_<NAME>=<value>` lines of `text`, in order. Other lines, such as comments and
/// logs, are skipped.
fn key_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            let suffix = name.strip_prefix("ESPRESSO_NODE_")?;
            let is_key_name = !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            is_key_name.then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

fn sorted_names(lines: &[(String, String)]) -> Vec<&str> {
    let mut names: Vec<_> = lines.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    names
}

/// The value of the one line named `name`.
fn value<'a>(lines: &'a [(String, String)], name: &str) -> &'a str {
    let values: Vec<_> = lines
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(
        values.len(),
        1,
        "expected one {name} line among {:?}",
        sorted_names(lines)
    );
    values[0]
}

/// The one line of `stdout`.
fn single_line(stdout: &str) -> &str {
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected one line, got {stdout:?}");
    lines[0]
}

fn ed448_public(value: &str) -> Ed448PubKey {
    Ed448PubKey::try_from(&TaggedBase64::parse(value).unwrap()).unwrap()
}

fn ed448_secret(value: &str) -> Ed448PrivKey {
    Ed448PrivKey::try_from(&TaggedBase64::parse(value).unwrap()).unwrap()
}

fn dev_mnemonic() -> Mnemonic<English> {
    Mnemonic::new_from_phrase(DEV_PHRASE).unwrap()
}

/// The Ed448 secret that the dev mnemonic derives at `index`.
fn derived_ed448(index: u64) -> Ed448PrivKey {
    KeySet::from_mnemonic(dev_mnemonic(), Some(index))
        .unwrap()
        .ed448
        .expect("a mnemonic derives an Ed448 key")
}

/// The staking and state secrets of the dev mnemonic at index 0, in their TaggedBase64 form.
fn staking_and_state_secrets() -> (String, String) {
    let keys = KeySet::from_mnemonic(dev_mnemonic(), Some(0)).unwrap();
    let staking = keys.staking.to_tagged_base64().unwrap().to_string();
    let state = StateKeyPair::from_sign_key(keys.state)
        .sign_key_ref()
        .to_tagged_base64()
        .unwrap()
        .to_string();
    (staking, state)
}

fn write_key_file(lines: &[(&str, String)]) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    for (name, value) in lines {
        writeln!(file, "{name}={value}").unwrap();
    }
    file
}

/// Loads `path` as a key file, with no other key source.
fn load_key_file(path: &Path) -> KeySet {
    KeySet::try_from(KeySetOptions {
        mnemonic: None,
        index: None,
        key_file: Some(path.to_owned()),
        private_staking_key: None,
        private_state_key: None,
        private_x25519_key: None,
        private_slh_dsa_key: None,
        private_ed448_key: None,
    })
    .unwrap()
}
