//! `--espresso-key-file` (or `ESPRESSO_NODE_KEY_FILE`): the node's own key file as the source of
//! the validator's Espresso keys, beside `--espresso-mnemonic` and the single-key flags. A key file
//! without an x25519 entry never gives a random x25519 key, and on StakeTable V4 the file must
//! hold both post-quantum keys.

mod common;

use std::{io::Write as _, path::Path};

use alloy::{
    primitives::{Bytes, FixedBytes},
    providers::Provider as _,
};
use anyhow::{Context as _, Result};
use assert_cmd::Command;
use common::{Signer, TestCommand, TestSystemExt, base_cmd};
use espresso_keyset::KeySet;
use espresso_types::{
    L1Client,
    v0_3::{Fetcher, RegisteredValidator},
};
use hotshot_contract_adapter::{sol_types::StakeTableV4, stake_table::StakeTableContractVersion};
use hotshot_types::{
    ed448::Ed448PubKey, light_client::StateKeyPair, signature_key::BLSPubKey,
    slh_dsa::SlhDsaPubKey, traits::signature_key::PrivateSignatureKey, x25519,
};
use predicates::{prelude::PredicateBooleanExt as _, str};
use staking_cli::{DEV_MNEMONIC, NodeSignatures, deploy::TestSystem};
use tagged_base64::TaggedBase64;

/// The index of the keys the key files hold.
const KEY_INDEX: u64 = 7;
/// The index of keys that no key file holds.
const OTHER_INDEX: u64 = 8;
/// The p2p address `register-validator` sends.
const P2P_ADDR: &str = "127.0.0.1:9123";
/// The p2p address `TestSystem::register_validator` registers.
const REGISTERED_P2P_ADDR: &str = "127.0.0.1:8080";
/// The p2p address `update-network-config` sends.
const NEW_P2P_ADDR: &str = "127.0.0.1:8081";
const ADDRESS: &str = "0x1234567890123456789012345678901234567890";
const KEY_FILE_VAR: &str = "ESPRESSO_NODE_KEY_FILE";

// a. A key file gives the keys the mnemonic gives.

/// `register-validator` registers the keys of the key file, which are the keys `DEV_MNEMONIC`
/// gives at `KEY_INDEX`. V2 records no x25519 key, and V4 no BLS key.
#[rstest::rstest]
#[case::v2(StakeTableContractVersion::V2)]
#[case::v3(StakeTableContractVersion::V3)]
#[case::v4(StakeTableContractVersion::V4)]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_register_validator_with_key_file_registers_its_keys(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL)?;

    register_validator_cmd(system.cmd(Signer::Mnemonic), version)
        .arg("--espresso-key-file")
        .arg(file.path())
        .assert()
        .success();

    let validator = registered_validator(&system)
        .await?
        .context("validator not registered")?;
    assert_eq!(
        validator.state_ver_key,
        Some(state_ver_key(&keys)),
        "wrong state key"
    );
    match version {
        StakeTableContractVersion::V1 | StakeTableContractVersion::V2 => {
            assert_eq!(validator.stake_table_key, Some(bls_pub_key(&keys)));
            assert_eq!(validator.x25519_key, None, "V2 records no x25519 key");
        },
        StakeTableContractVersion::V3 => {
            assert_eq!(validator.stake_table_key, Some(bls_pub_key(&keys)));
            assert_eq!(validator.x25519_key, Some(x25519_pub_key(&keys)));
        },
        StakeTableContractVersion::V4 => {
            assert_eq!(validator.stake_table_key, None, "V4 records no BLS key");
            assert_eq!(validator.x25519_key, Some(x25519_pub_key(&keys)));
            assert_pq_event(&system, V4Command::RegisterValidator, &keys).await?;
        },
    }
    Ok(())
}

/// `update-consensus-keys` sends the keys of the key file: the BLS and state keys on V3, the state
/// and post-quantum keys on V4, where the validator registered without a BLS key.
#[rstest::rstest]
#[case::v3(StakeTableContractVersion::V3)]
#[case::v4(StakeTableContractVersion::V4)]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_update_consensus_keys_with_key_file_sends_its_keys(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL)?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-consensus-keys")
        .arg("--espresso-key-file")
        .arg(file.path())
        .assert()
        .success();

    let validator = registered_validator(&system)
        .await?
        .context("validator not registered")?;
    assert_eq!(
        validator.state_ver_key,
        Some(state_ver_key(&keys)),
        "wrong state key"
    );
    match version {
        StakeTableContractVersion::V4 => {
            assert_pq_event(&system, V4Command::UpdateConsensusKeys, &keys).await?
        },
        _ => assert_eq!(validator.stake_table_key, Some(bls_pub_key(&keys))),
    }
    Ok(())
}

/// `update-slh-dsa-key` sends both post-quantum keys of the key file.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_update_slh_dsa_key_with_key_file_sends_its_post_quantum_keys() -> Result<()> {
    let system = v4_system(V4Command::UpdateSlhDsaKey).await?;
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL)?;

    v4_cmd(&system, V4Command::UpdateSlhDsaKey)
        .arg("--espresso-key-file")
        .arg(file.path())
        .assert()
        .success();

    assert_pq_event(&system, V4Command::UpdateSlhDsaKey, &keys).await
}

/// `update-x25519-key` and `update-network-config` send the x25519 key of the key file.
#[rstest::rstest]
#[case::update_x25519_key(X25519Command::UpdateX25519Key)]
#[case::update_network_config(X25519Command::UpdateNetworkConfig)]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_x25519_command_with_key_file_sends_its_x25519_key(
    #[case] command: X25519Command,
) -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL)?;

    x25519_cmd(&system, command)
        .arg("--espresso-key-file")
        .arg(file.path())
        .assert()
        .success();

    let validator = registered_validator(&system)
        .await?
        .context("validator not registered")?;
    assert_eq!(validator.x25519_key, Some(x25519_pub_key(&keys)));
    if let X25519Command::UpdateNetworkConfig = command {
        assert_eq!(validator.p2p_addr, Some(NEW_P2P_ADDR.parse()?));
    }
    Ok(())
}

/// `export-node-signatures` signs with the keys of the key file: the same public keys as with the
/// mnemonic, post-quantum proofs included, and signatures that verify for the address. Signatures
/// may be randomized, so they are verified rather than compared.
#[test_log::test]
fn test_export_node_signatures_with_key_file_signs_with_its_keys() -> Result<()> {
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL)?;

    let from_file = export_node_signatures(
        base_cmd()
            .args(["export-node-signatures", "--address", ADDRESS])
            .arg("--espresso-key-file")
            .arg(file.path()),
    )?;
    let from_mnemonic = export_node_signatures(
        base_cmd()
            .args(["export-node-signatures", "--address", ADDRESS])
            .args(["--espresso-mnemonic", DEV_MNEMONIC])
            .args(["--espresso-key-index", &KEY_INDEX.to_string()]),
    )?;

    from_file.verify_signatures(ADDRESS.parse()?)?;
    from_mnemonic.verify_signatures(ADDRESS.parse()?)?;
    assert!(from_file.pq.is_some(), "no post-quantum proofs");
    assert_eq!(public_keys(&from_file), public_keys(&from_mnemonic));
    assert_eq!(public_keys(&from_file), expected_public_keys(&keys));
    Ok(())
}

// b. A key file without an x25519 entry gives no random x25519 key.

/// On V3 and V4, `register-validator` with a key file without an x25519 entry fails, names the
/// entry and the file, and neither registers a validator nor exports calldata.
#[rstest::rstest]
#[case::v3_send(StakeTableContractVersion::V3, Mode::Send)]
#[case::v3_export_calldata(StakeTableContractVersion::V3, Mode::ExportCalldata)]
#[case::v4_send(StakeTableContractVersion::V4, Mode::Send)]
#[case::v4_export_calldata(StakeTableContractVersion::V4, Mode::ExportCalldata)]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_register_validator_with_key_file_without_x25519_entry_fails(
    #[case] version: StakeTableContractVersion,
    #[case] mode: Mode,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::ALL_BUT_X25519)?;
    let cmd = match mode {
        Mode::Send => system.cmd(Signer::Mnemonic),
        Mode::ExportCalldata => system.export_calldata_cmd(),
    };

    let output = register_validator_cmd(cmd, version)
        .arg("--espresso-key-file")
        .arg(file.path())
        .output()?;

    assert_fails_naming(&output, &[Entry::X25519.var(), &path_str(file.path())]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("data"), "calldata exported:\n{stdout}");
    assert!(
        registered_validator(&system).await?.is_none(),
        "a validator was registered"
    );
    Ok(())
}

/// `update-x25519-key` and `update-network-config` with a key file without an x25519 entry fail,
/// name the entry and the file, and leave the registered x25519 key and p2p address.
#[rstest::rstest]
#[case::update_x25519_key(X25519Command::UpdateX25519Key)]
#[case::update_network_config(X25519Command::UpdateNetworkConfig)]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_x25519_command_with_key_file_without_x25519_entry_fails(
    #[case] command: X25519Command,
) -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::ALL_BUT_X25519)?;

    let output = x25519_cmd(&system, command)
        .arg("--espresso-key-file")
        .arg(file.path())
        .output()?;

    assert_fails_naming(&output, &[Entry::X25519.var(), &path_str(file.path())]);
    let validator = registered_validator(&system)
        .await?
        .context("validator not registered")?;
    assert_eq!(
        validator.x25519_key,
        Some(system.x25519_keypair.public_key()),
        "the x25519 key changed"
    );
    assert_eq!(
        validator.p2p_addr,
        Some(REGISTERED_P2P_ADDR.parse()?),
        "the p2p address changed"
    );
    Ok(())
}

/// V2 records no x25519 key, so `register-validator` on V2 accepts a key file without one.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_register_validator_v2_with_key_file_without_x25519_entry_succeeds() -> Result<()> {
    let version = StakeTableContractVersion::V2;
    let system = TestSystem::deploy_version(version).await?;
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::ALL_BUT_X25519)?;

    register_validator_cmd(system.cmd(Signer::Mnemonic), version)
        .arg("--espresso-key-file")
        .arg(file.path())
        .assert()
        .success();

    let validator = registered_validator(&system)
        .await?
        .context("validator not registered")?;
    assert_eq!(validator.stake_table_key, Some(bls_pub_key(&keys)));
    assert_eq!(validator.x25519_key, None);
    Ok(())
}

// c. On V4 the key file must hold both post-quantum keys.

/// On V4, each command that sets the post-quantum keys fails with a key file without the SLH-DSA
/// or the Ed448 entry, names the entry and the file, and sends nothing.
#[rstest::rstest]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_v4_command_with_key_file_without_post_quantum_entry_fails(
    #[values(
        V4Command::RegisterValidator,
        V4Command::UpdateConsensusKeys,
        V4Command::UpdateSlhDsaKey
    )]
    command: V4Command,
    #[values(Entry::SlhDsa, Entry::Ed448)] missing: Entry,
) -> Result<()> {
    let system = v4_system(command).await?;
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::all_but(missing))?;

    let output = v4_cmd(&system, command)
        .arg("--espresso-key-file")
        .arg(file.path())
        .output()?;

    assert_fails_naming(&output, &[missing.var(), &path_str(file.path())]);
    assert!(
        pq_events(&system, command).await?.is_empty(),
        "the {command:?} call was sent"
    );
    Ok(())
}

/// `export-node-signatures` with a key file without the SLH-DSA or the Ed448 entry exports the BLS
/// and Schnorr signatures without post-quantum proofs.
#[rstest::rstest]
#[case::slh_dsa(Entry::SlhDsa)]
#[case::ed448(Entry::Ed448)]
#[test_log::test]
fn test_export_node_signatures_with_key_file_without_post_quantum_entry_has_no_proofs(
    #[case] missing: Entry,
) -> Result<()> {
    let keys = espresso_keys(KEY_INDEX)?;
    let file = key_file(&keys, &Entry::all_but(missing))?;

    let payload = export_node_signatures(
        base_cmd()
            .args(["export-node-signatures", "--address", ADDRESS])
            .arg("--espresso-key-file")
            .arg(file.path()),
    )?;

    assert!(payload.pq.is_none(), "post-quantum proofs exported");
    payload.verify_signatures(ADDRESS.parse()?)?;
    assert_eq!(payload.bls_vk, bls_pub_key(&keys));
    assert_eq!(payload.schnorr_vk, state_ver_key(&keys));
    Ok(())
}

// d. One source of keys at a time, refused when parsing, before any network call.

/// The key file conflicts with `--espresso-mnemonic` on every command that takes both, whether the
/// file comes from the flag or from `ESPRESSO_NODE_KEY_FILE`.
#[rstest::rstest]
#[case::register_validator(&["register-validator", "--commission", "12.34"])]
#[case::update_consensus_keys(&["update-consensus-keys"])]
#[case::update_slh_dsa_key(&["update-slh-dsa-key"])]
#[case::update_x25519_key(&["update-x25519-key"])]
#[case::update_network_config(
    &["update-network-config", "--p2p-addr", "127.0.0.1:8080", "--skip-reachability-check"]
)]
#[case::export_node_signatures(&["export-node-signatures", "--address", ADDRESS])]
#[test_log::test]
fn test_key_file_conflicts_with_espresso_mnemonic(#[case] command: &[&str]) -> Result<()> {
    assert_conflicts_with_key_file(command, "--espresso-mnemonic", DEV_MNEMONIC)
}

/// The key file conflicts with each key it gives, as `--espresso-mnemonic` does, so a stale key
/// cannot replace one of the file's. Whether the file comes from the flag or from
/// `ESPRESSO_NODE_KEY_FILE`.
#[rstest::rstest]
#[case::register_consensus(&["register-validator", "--commission", "12.34"], "--consensus-private-key")]
#[case::register_state(&["register-validator", "--commission", "12.34"], "--state-private-key")]
#[case::register_signatures(&["register-validator", "--commission", "12.34"], "--node-signatures")]
#[case::register_x25519(&["register-validator", "--commission", "12.34"], "--x25519-key")]
#[case::register_slh_dsa(&["register-validator", "--commission", "12.34"], "--slh-dsa-private-key")]
#[case::register_ed448(&["register-validator", "--commission", "12.34"], "--ed448-private-key")]
#[case::update_consensus_keys(&["update-consensus-keys"], "--consensus-private-key")]
#[case::update_consensus_keys_signatures(&["update-consensus-keys"], "--node-signatures")]
#[case::update_consensus_keys_slh_dsa(&["update-consensus-keys"], "--slh-dsa-private-key")]
#[case::update_consensus_keys_ed448(&["update-consensus-keys"], "--ed448-private-key")]
#[case::update_slh_dsa_key(&["update-slh-dsa-key"], "--slh-dsa-private-key")]
#[case::update_slh_dsa_key_ed448(&["update-slh-dsa-key"], "--ed448-private-key")]
#[case::update_x25519_key(&["update-x25519-key"], "--x25519-key")]
#[case::update_network_config(
    &["update-network-config", "--p2p-addr", "127.0.0.1:8080", "--skip-reachability-check"],
    "--x25519-key"
)]
#[case::export_node_signatures(
    &["export-node-signatures", "--address", ADDRESS],
    "--consensus-private-key"
)]
#[case::export_node_signatures_state(
    &["export-node-signatures", "--address", ADDRESS],
    "--state-private-key"
)]
#[case::export_node_signatures_slh_dsa(
    &["export-node-signatures", "--address", ADDRESS],
    "--slh-dsa-private-key"
)]
#[case::export_node_signatures_ed448(
    &["export-node-signatures", "--address", ADDRESS],
    "--ed448-private-key"
)]
#[test_log::test]
fn test_key_file_conflicts_with_key_flags(
    #[case] command: &[&str],
    #[case] flag: &str,
) -> Result<()> {
    assert_conflicts_with_key_file(command, flag, &conflicting_value(flag)?)
}

/// CONTROL (passes before the change): `--espresso-key-index` without `--espresso-mnemonic` is a
/// usage error with a key file too.
#[rstest::rstest]
#[case::flag(KeyFileFrom::Flag)]
#[case::env(KeyFileFrom::Env)]
#[test_log::test]
fn test_espresso_key_index_with_key_file_and_no_mnemonic_fails(
    #[case] from: KeyFileFrom,
) -> Result<()> {
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::ALL)?;
    let mut cmd = base_cmd();
    cmd.arg("update-consensus-keys")
        .args(["--espresso-key-index", "1"]);
    from.apply(&mut cmd, file.path());

    // clap exits with 2 on a usage error.
    cmd.assert().failure().code(2);
    Ok(())
}

// e. Node key variables next to a key file.

/// `espresso-node` refuses its single-key variables next to a key file, so the CLI refuses them
/// too, naming the variable and not its value.
#[rstest::rstest]
#[case::staking(Entry::Staking)]
#[case::state(Entry::State)]
#[case::x25519(Entry::X25519)]
#[case::slh_dsa(Entry::SlhDsa)]
#[case::ed448(Entry::Ed448)]
#[test_log::test]
fn test_key_file_rejects_node_key_variables(#[case] entry: Entry) -> Result<()> {
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::ALL)?;
    let value = entry.private_tb64(&espresso_keys(OTHER_INDEX)?)?;

    for from in KeyFileFrom::ALL {
        let mut cmd = base_cmd();
        cmd.env(entry.var(), &value)
            .args(["export-node-signatures", "--address", ADDRESS]);
        from.apply(&mut cmd, file.path());

        let output = cmd.output()?;

        assert_fails_naming(&output, &[entry.var()]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(&value),
            "{from:?}: stderr shows the value of {}:\n{stderr}",
            entry.var()
        );
    }
    Ok(())
}

// f. Bad key files.

/// A key file line that the `.env` parser rejects is not printed: it may hold a private key. With
/// a missing closing quote the parser would quote every later line of the file too.
#[test_log::test]
fn test_key_file_with_unparsable_line_does_not_print_it() -> Result<()> {
    let keys = espresso_keys(KEY_INDEX)?;
    let staking = Entry::Staking.private_tb64(&keys)?;
    let state = Entry::State.private_tb64(&keys)?;
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(
        file.path(),
        format!(
            "{}=\"{staking}\n{}={state}\n",
            Entry::Staking.var(),
            Entry::State.var()
        ),
    )?;

    let output = base_cmd()
        .args(["export-node-signatures", "--address", ADDRESS])
        .arg("--espresso-key-file")
        .arg(file.path())
        .output()?;

    assert!(
        !output.status.success(),
        "a key file that does not parse was accepted"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&staking), "staking key printed:\n{stderr}");
    assert!(!stderr.contains(&state), "state key printed:\n{stderr}");
    assert!(stderr.contains(&path_str(file.path())), "{stderr}");
    assert!(output.stdout.is_empty(), "something was exported");
    Ok(())
}

/// A key file that does not exist fails, names the path, and exports nothing.
#[rstest::rstest]
#[case::flag(KeyFileFrom::Flag)]
#[case::env(KeyFileFrom::Env)]
#[test_log::test]
fn test_key_file_that_does_not_exist_fails_naming_the_path(
    #[case] from: KeyFileFrom,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("no-such-key-file.env");
    let mut cmd = base_cmd();
    cmd.args(["export-node-signatures", "--address", ADDRESS]);
    from.apply(&mut cmd, &path);

    let output = cmd.output()?;

    assert_fails_naming(&output, &[&path_str(&path)]);
    assert!(output.stdout.is_empty(), "something was exported");
    Ok(())
}

/// A key file without the private staking or state key fails, names the entry, and exports
/// nothing.
#[rstest::rstest]
#[case::staking(Entry::Staking)]
#[case::state(Entry::State)]
#[test_log::test]
fn test_key_file_without_required_entry_fails_naming_it(#[case] missing: Entry) -> Result<()> {
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::all_but(missing))?;

    let output = base_cmd()
        .args(["export-node-signatures", "--address", ADDRESS])
        .arg("--espresso-key-file")
        .arg(file.path())
        .output()?;

    assert_fails_naming(&output, &[missing.var()]);
    assert!(output.stdout.is_empty(), "something was exported");
    Ok(())
}

// g. Help.

/// CONTROL (passes with the local stub, which declares the flag): `--help` of each command that
/// takes the Espresso keys lists the flag and its environment variable.
#[rstest::rstest]
#[case::register_validator("register-validator")]
#[case::update_consensus_keys("update-consensus-keys")]
#[case::update_slh_dsa_key("update-slh-dsa-key")]
#[case::update_x25519_key("update-x25519-key")]
#[case::update_network_config("update-network-config")]
#[case::export_node_signatures("export-node-signatures")]
#[test_log::test]
fn test_help_lists_the_key_file(#[case] command: &str) -> Result<()> {
    let output = base_cmd().args([command, "--help"]).output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--espresso-key-file"), "{stdout}");
    assert!(stdout.contains(KEY_FILE_VAR), "{stdout}");
    Ok(())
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
    const ALL_BUT_X25519: [Self; 4] = [Self::Staking, Self::State, Self::SlhDsa, Self::Ed448];

    /// Every entry but `missing`.
    fn all_but(missing: Self) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|entry| *entry != missing)
            .collect()
    }

    /// The name of the private key's line, which is also the node's environment variable.
    fn var(self) -> &'static str {
        match self {
            Self::Staking => "ESPRESSO_NODE_PRIVATE_STAKING_KEY",
            Self::State => "ESPRESSO_NODE_PRIVATE_STATE_KEY",
            Self::X25519 => "ESPRESSO_NODE_PRIVATE_X25519_KEY",
            Self::SlhDsa => "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY",
            Self::Ed448 => "ESPRESSO_NODE_PRIVATE_ED448_KEY",
        }
    }

    /// The name of the public key's line that `keygen` writes before the private key, if any.
    fn public_var(self) -> Option<&'static str> {
        match self {
            Self::Staking => Some("ESPRESSO_NODE_PUBLIC_STAKING_KEY"),
            Self::State => Some("ESPRESSO_NODE_PUBLIC_STATE_KEY"),
            Self::X25519 => Some("ESPRESSO_NODE_PUBLIC_X25519_KEY"),
            Self::SlhDsa => Some("ESPRESSO_NODE_PUBLIC_SLH_DSA_KEY"),
            Self::Ed448 => None,
        }
    }

    /// The private key of this entry in `keys`, in tagged base64.
    fn private_tb64(self, keys: &KeySet) -> Result<String> {
        Ok(match self {
            Self::Staking => PrivateSignatureKey::to_tagged_base64(&keys.staking)?.to_string(),
            Self::State => PrivateSignatureKey::to_tagged_base64(&keys.state)?.to_string(),
            Self::X25519 => TaggedBase64::try_from(keys.x25519.clone())?.to_string(),
            Self::SlhDsa => slh_dsa_key(keys)?.to_tagged_base64().to_string(),
            Self::Ed448 => keys
                .ed448
                .as_ref()
                .context("no Ed448 key")?
                .to_tagged_base64()
                .to_string(),
        })
    }

    /// The public key of this entry in `keys`, as `keygen` prints it.
    fn public_key(self, keys: &KeySet) -> Result<String> {
        Ok(match self {
            Self::Staking => bls_pub_key(keys).to_string(),
            Self::State => state_ver_key(keys).to_string(),
            Self::X25519 => TaggedBase64::try_from(x25519_pub_key(keys))?.to_string(),
            Self::SlhDsa => slh_dsa_key(keys)?.public_key().to_string(),
            Self::Ed448 => keys
                .ed448
                .as_ref()
                .context("no Ed448 key")?
                .public_key()
                .to_string(),
        })
    }
}

/// Where the command reads the key file's path from.
#[derive(Clone, Copy, Debug)]
enum KeyFileFrom {
    /// `--espresso-key-file`.
    Flag,
    /// `ESPRESSO_NODE_KEY_FILE`.
    Env,
}

impl KeyFileFrom {
    const ALL: [Self; 2] = [Self::Flag, Self::Env];

    fn apply(self, cmd: &mut Command, path: &Path) {
        match self {
            Self::Flag => {
                cmd.arg("--espresso-key-file").arg(path);
            },
            Self::Env => {
                cmd.env(KEY_FILE_VAR, path);
            },
        }
    }
}

/// How a state-changing command reaches the stake table.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// The wallet sends the transaction.
    Send,
    /// `--export-calldata` prints it for the deployer's address.
    ExportCalldata,
}

/// A command that sets both post-quantum keys on StakeTable V4.
#[derive(Clone, Copy, Debug)]
enum V4Command {
    RegisterValidator,
    UpdateConsensusKeys,
    UpdateSlhDsaKey,
}

/// A command that sets the x25519 key.
#[derive(Clone, Copy, Debug)]
enum X25519Command {
    UpdateX25519Key,
    UpdateNetworkConfig,
}

/// The keys `espresso-node` derives from `DEV_MNEMONIC` at `index`.
fn espresso_keys(index: u64) -> Result<KeySet> {
    KeySet::from_mnemonic(DEV_MNEMONIC.parse()?, Some(index))
}

/// A key file with `entries` of `keys`, in the form `keygen` writes: each public key, then its
/// private key.
fn key_file(keys: &KeySet, entries: &[Entry]) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new()?;
    for entry in entries {
        if let Some(var) = entry.public_var() {
            writeln!(file, "{var}={}", entry.public_key(keys)?)?;
        }
        writeln!(file, "{}={}", entry.var(), entry.private_tb64(keys)?)?;
    }
    file.flush()?;
    Ok(file)
}

fn path_str(path: &Path) -> String {
    path.display().to_string()
}

fn bls_pub_key(keys: &KeySet) -> BLSPubKey {
    BLSPubKey::from(&keys.staking)
}

fn state_ver_key(keys: &KeySet) -> hotshot_types::light_client::StateVerKey {
    StateKeyPair::from_sign_key(keys.state.clone()).ver_key()
}

fn x25519_pub_key(keys: &KeySet) -> x25519::PublicKey {
    keys.x25519.clone().into()
}

fn slh_dsa_key(keys: &KeySet) -> Result<&hotshot_types::slh_dsa::SlhDsaPrivKey> {
    keys.slh_dsa.as_ref().context("no SLH-DSA key")
}

/// `register-validator` with every argument but the Espresso keys, for a stake table of
/// `version`.
fn register_validator_cmd(
    cmd: TestCommand<'_>,
    version: StakeTableContractVersion,
) -> TestCommand<'_> {
    let cmd = cmd
        .arg("register-validator")
        .args(["--commission", "12.34", "--no-metadata-uri"]);
    match version {
        StakeTableContractVersion::V1 | StakeTableContractVersion::V2 => cmd,
        StakeTableContractVersion::V3 | StakeTableContractVersion::V4 => {
            cmd.args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"])
        },
    }
}

/// A V4 stake table that `command` can run on: no validator for `register-validator`, otherwise
/// a validator registered on V4, so without a BLS key.
async fn v4_system(command: V4Command) -> Result<TestSystem> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    match command {
        V4Command::RegisterValidator => {},
        V4Command::UpdateConsensusKeys | V4Command::UpdateSlhDsaKey => {
            system.register_validator().await?
        },
    }
    Ok(system)
}

/// `command` from the wallet with every argument but the Espresso keys.
fn v4_cmd(system: &TestSystem, command: V4Command) -> TestCommand<'_> {
    match command {
        V4Command::RegisterValidator => {
            register_validator_cmd(system.cmd(Signer::Mnemonic), StakeTableContractVersion::V4)
        },
        V4Command::UpdateConsensusKeys => system.cmd(Signer::Mnemonic).arg("update-consensus-keys"),
        V4Command::UpdateSlhDsaKey => system.cmd(Signer::Mnemonic).arg("update-slh-dsa-key"),
    }
}

/// `command` from the wallet with every argument but the x25519 key.
fn x25519_cmd(system: &TestSystem, command: X25519Command) -> TestCommand<'_> {
    match command {
        X25519Command::UpdateX25519Key => system.cmd(Signer::Mnemonic).arg("update-x25519-key"),
        X25519Command::UpdateNetworkConfig => system
            .cmd(Signer::Mnemonic)
            .arg("update-network-config")
            .args(["--p2p-addr", NEW_P2P_ADDR, "--skip-reachability-check"]),
    }
}

/// The deployer's validator as the stake table records it, if registered.
async fn registered_validator(
    system: &TestSystem,
) -> Result<Option<RegisteredValidator<BLSPubKey>>> {
    let l1 = L1Client::new(vec![system.rpc_url.clone()])?;
    let block = system.provider.get_block_number().await?;
    let (validators, _) =
        Fetcher::fetch_all_validators_from_contract(l1, system.stake_table, block).await?;
    Ok(validators.get(&system.deployer_address).cloned())
}

/// The SLH-DSA and Ed448 public keys of each event of `command` that the stake table emitted.
async fn pq_events(
    system: &TestSystem,
    command: V4Command,
) -> Result<Vec<(FixedBytes<32>, Bytes)>> {
    let stake_table = StakeTableV4::new(system.stake_table, &system.provider);
    Ok(match command {
        V4Command::RegisterValidator => stake_table
            .ValidatorRegisteredV4_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| (event.slhDsaVK, event.ed448VK))
            .collect(),
        V4Command::UpdateConsensusKeys => stake_table
            .ConsensusKeysUpdatedV4_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| (event.slhDsaVK, event.ed448VK))
            .collect(),
        V4Command::UpdateSlhDsaKey => stake_table
            .SlhDsaKeyUpdated_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| (event.slhDsaVK, event.ed448VK))
            .collect(),
    })
}

/// The last event of `command` carries the post-quantum public keys of `keys`.
async fn assert_pq_event(system: &TestSystem, command: V4Command, keys: &KeySet) -> Result<()> {
    let events = pq_events(system, command).await?;
    let (slh_dsa_vk, ed448_vk) = events.last().context("no event")?;
    assert_eq!(
        slh_dsa_vk.as_slice(),
        slh_dsa_key(keys)?.public_key().as_bytes(),
        "wrong SLH-DSA key"
    );
    let expected_ed448 = keys.ed448.as_ref().context("no Ed448 key")?.public_key();
    assert_eq!(
        Ed448PubKey::try_from(ed448_vk.as_ref())?,
        expected_ed448,
        "wrong Ed448 key"
    );
    Ok(())
}

/// The command failed, and stderr names each of `needles`.
fn assert_fails_naming(output: &std::process::Output, needles: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the command succeeded:\n{stderr}");
    for needle in needles {
        assert!(
            stderr.contains(needle),
            "stderr does not name {needle}:\n{stderr}"
        );
    }
    assert!(
        !stderr.contains("panicked"),
        "the command panicked:\n{stderr}"
    );
}

/// `command` with `flag` set to `value` is refused when parsing, with the key file given as the
/// flag and in `ESPRESSO_NODE_KEY_FILE`.
fn assert_conflicts_with_key_file(command: &[&str], flag: &str, value: &str) -> Result<()> {
    let file = key_file(&espresso_keys(KEY_INDEX)?, &Entry::ALL)?;
    for from in KeyFileFrom::ALL {
        let mut cmd = base_cmd();
        cmd.args(command).args([flag, value]);
        from.apply(&mut cmd, file.path());

        // clap names the arguments in the order it saw them, so assert on the parts.
        cmd.assert().failure().stderr(
            str::contains("cannot be used with")
                .and(str::contains("--espresso-key-file"))
                .and(str::contains(flag.to_string())),
        );
    }
    Ok(())
}

/// A value for `flag` that parses, so that clap reaches conflict validation rather than
/// rejecting the value first.
fn conflicting_value(flag: &str) -> Result<String> {
    let keys = espresso_keys(OTHER_INDEX)?;
    Ok(match flag {
        "--consensus-private-key" => Entry::Staking.private_tb64(&keys)?,
        "--state-private-key" => Entry::State.private_tb64(&keys)?,
        "--node-signatures" => "/dev/null".to_string(),
        "--x25519-key" => x25519_pub_key(&keys).to_string(),
        "--slh-dsa-private-key" => Entry::SlhDsa.private_tb64(&keys)?,
        "--ed448-private-key" => Entry::Ed448.private_tb64(&keys)?,
        _ => unreachable!("no value for {flag}"),
    })
}

/// The node signatures `cmd` exports to stdout.
fn export_node_signatures(cmd: &mut Command) -> Result<NodeSignatures> {
    let output = cmd.output()?;
    assert!(
        output.status.success(),
        "export failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The public keys a payload carries: BLS, Schnorr, and the post-quantum keys if any.
#[derive(Debug, PartialEq)]
struct PublicKeys {
    bls: BLSPubKey,
    schnorr: hotshot_types::light_client::StateVerKey,
    slh_dsa: Option<SlhDsaPubKey>,
    ed448: Option<Ed448PubKey>,
}

fn public_keys(payload: &NodeSignatures) -> PublicKeys {
    PublicKeys {
        bls: payload.bls_vk,
        schnorr: payload.schnorr_vk.clone(),
        slh_dsa: payload.pq.as_ref().map(|pq| pq.slh_dsa.slh_dsa_vk),
        ed448: payload.pq.as_ref().map(|pq| pq.ed448.ed448_vk),
    }
}

/// The public keys of all five keys of `keys`.
fn expected_public_keys(keys: &KeySet) -> PublicKeys {
    PublicKeys {
        bls: bls_pub_key(keys),
        schnorr: state_ver_key(keys),
        slh_dsa: keys.slh_dsa.as_ref().map(|key| key.public_key()),
        ed448: keys.ed448.as_ref().map(|key| key.public_key()),
    }
}
