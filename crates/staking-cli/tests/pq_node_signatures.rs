//! The post-quantum proofs in node signatures: `NodeSignatures::pq` and its serialized forms,
//! `export-node-signatures` with the post-quantum keys, `--node-signatures` with proofs on
//! StakeTable V4 and V3, and the check that refuses a post-quantum key the stake table already
//! marked used.

mod common;

use std::path::{Path, PathBuf};

use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    sol_types::SolValue as _,
};
use anyhow::{Context as _, Result};
use assert_cmd::Command;
use common::{Signer, TestSystemExt, base_cmd};
use espresso_keyset::KeySet;
use hotshot_contract_adapter::{
    sol_types::{StakeTableV3, StakeTableV4},
    stake_table::{Ed448KeyBytes, StakeTableContractVersion},
};
use hotshot_types::{
    ed448::{Ed448PrivKey, Ed448PubKey, Ed448Signature},
    slh_dsa::SlhDsaPrivKey,
};
use predicates::{prelude::PredicateBooleanExt as _, str};
use rand::{SeedableRng as _, rngs::StdRng};
use staking_cli::{
    DEV_MNEMONIC, Ed448Proof, NodeSignatures, PqProofs, SlhDsaProof, demo::StakingKeySet,
    deploy::TestSystem,
};

const METADATA_URI: &str = "https://example.com/metadata";
const P2P_ADDR: &str = "127.0.0.1:9123";
const ESPRESSO_KEY_INDEX: u64 = 7;
/// An address that the tests' payloads do not name.
const OTHER_ADDRESS: Address = Address::repeat_byte(0x22);

/// `sign_pq` adds proofs with both public keys that verify for the payload's address, and keeps
/// the BLS and Schnorr parts.
#[test_log::test]
fn test_sign_pq_adds_proofs_that_verify_for_the_address() -> Result<()> {
    let address = Address::random();
    let unsigned = payload_without_proofs(address);
    let (slh_dsa, ed448) = pq_keys()?;

    let signed = unsigned.clone().sign_pq(&slh_dsa, &ed448)?;

    let pq = signed.pq.as_ref().context("no post-quantum proofs")?;
    assert_eq!(pq.slh_dsa.slh_dsa_vk, slh_dsa.public_key());
    assert_eq!(pq.ed448.ed448_vk, ed448.public_key());
    assert!(
        NodeSignatures {
            pq: None,
            ..signed.clone()
        } == unsigned,
        "sign_pq changed the BLS or Schnorr part"
    );
    signed.verify_signatures(address)
}

/// `verify_signatures` rejects a payload whose SLH-DSA or Ed448 proof signs another address, though
/// its BLS and Schnorr signatures sign the address.
#[rstest::rstest]
#[case::slh_dsa(BadProof::SlhDsa)]
#[case::ed448(BadProof::Ed448)]
#[test_log::test]
fn test_verify_signatures_rejects_pq_proof_over_other_address(#[case] bad: BadProof) -> Result<()> {
    let address = Address::random();
    let payload = NodeSignatures {
        pq: Some(bad.proofs(address)?),
        ..payload_without_proofs(address)
    };

    assert!(payload.verify_signatures(address).is_err());
    Ok(())
}

/// `PqProofs::verify` accepts the address that both proofs sign.
#[test_log::test]
fn test_pq_proofs_verify_accepts_signed_address() -> Result<()> {
    let address = Address::random();
    let (slh_dsa, ed448) = pq_keys()?;

    PqProofs::create(address, &slh_dsa, &ed448)?.verify(address)
}

/// `PqProofs::verify` rejects the proofs when the SLH-DSA or the Ed448 proof signs another address.
#[rstest::rstest]
#[case::slh_dsa(BadProof::SlhDsa)]
#[case::ed448(BadProof::Ed448)]
#[test_log::test]
fn test_pq_proofs_verify_rejects_proof_over_other_address(#[case] bad: BadProof) -> Result<()> {
    let address = Address::random();

    assert!(bad.proofs(address)?.verify(address).is_err());
    Ok(())
}

/// `Ed448Proof::verify` accepts the address the proof signed.
#[test_log::test]
fn test_ed448_proof_verify_accepts_signed_address() -> Result<()> {
    let key = Ed448PrivKey::generate()?;
    let address = Address::random();

    Ed448Proof::create(address, &key)?.verify(address)
}

/// `Ed448Proof::verify` rejects an address the proof did not sign.
#[test_log::test]
fn test_ed448_proof_verify_rejects_other_address() -> Result<()> {
    let key = Ed448PrivKey::generate()?;
    let proof = Ed448Proof::create(Address::random(), &key)?;

    assert!(proof.verify(OTHER_ADDRESS).is_err());
    Ok(())
}

/// `Ed448Proof::verify` rejects a signature made by a key other than `ed448_vk`.
#[test_log::test]
fn test_ed448_proof_verify_rejects_other_key() -> Result<()> {
    let key = Ed448PrivKey::generate()?;
    let other_key = Ed448PrivKey::generate()?;
    let address = Address::random();
    let proof = Ed448Proof {
        ed448_vk: other_key.public_key(),
        ..Ed448Proof::create(address, &key)?
    };

    assert!(proof.verify(address).is_err());
    Ok(())
}

/// `Ed448Proof::key_bytes` gives the 57 bytes of the public key.
#[test_log::test]
fn test_ed448_proof_key_bytes_are_the_public_key() -> Result<()> {
    let key = Ed448PrivKey::generate()?;
    let proof = Ed448Proof::create(Address::random(), &key)?;

    let bytes: Ed448KeyBytes = proof.key_bytes()?;

    assert_eq!(bytes.as_slice(), key.public_key().as_bytes());
    Ok(())
}

/// A payload without proofs writes no `pq` key, as payloads did before the proofs, and that text
/// reads back with no proofs; a payload with proofs writes a `pq` key.
#[rstest::rstest]
#[case::json(Format::Json)]
#[case::toml(Format::Toml)]
#[test_log::test]
fn test_payload_text_has_pq_key_only_with_proofs(#[case] format: Format) -> Result<()> {
    let address = Address::random();
    let old_text = format.write(&payload_without_proofs(address))?;
    let new_text = format.write(&payload_with_proofs(address)?)?;

    assert!(!format.has_pq_key(&old_text)?, "a `pq` key in:\n{old_text}");
    assert_eq!(format.read(&old_text)?.pq, None);
    assert!(format.has_pq_key(&new_text)?, "no `pq` key in:\n{new_text}");
    Ok(())
}

/// A payload with proofs reads back equal from the text it writes.
#[rstest::rstest]
#[case::json(Format::Json)]
#[case::toml(Format::Toml)]
#[test_log::test]
fn test_payload_with_proofs_round_trips(#[case] format: Format) -> Result<()> {
    let payload = payload_with_proofs(Address::random())?;

    let read = format.read(&format.write(&payload)?)?;

    assert!(read.pq.is_some(), "the proofs were lost");
    assert!(read == payload, "the payload changed in the round trip");
    Ok(())
}

/// `export-node-signatures` with the post-quantum keys adds proofs with those keys that verify for
/// `--address`; without the post-quantum keys it adds none.
#[rstest::rstest]
#[case::json(Format::Json)]
#[case::toml(Format::Toml)]
#[test_log::test]
fn test_export_node_signatures_adds_proofs_only_with_pq_keys(#[case] format: Format) -> Result<()> {
    let address = Address::random();
    let keys = node_keys();
    let (slh_dsa, ed448) = pq_keys()?;

    let without = exported_payload(
        &mut export_node_signatures_cmd(address, &keys, format)?,
        format,
    )?;
    let with = exported_payload(
        export_node_signatures_cmd(address, &keys, format)?.args(pq_key_args(&slh_dsa, &ed448)),
        format,
    )?;

    assert!(without.pq.is_none(), "proofs without post-quantum keys");
    let pq = with.pq.as_ref().context("no post-quantum proofs")?;
    assert_eq!(pq.slh_dsa.slh_dsa_vk, slh_dsa.public_key());
    assert_eq!(pq.ed448.ed448_vk, ed448.public_key());
    with.verify_signatures(address)
}

/// `export-node-signatures --espresso-mnemonic` adds the proofs of the two post-quantum keys that
/// the mnemonic derives, and they verify for `--address`.
#[rstest::rstest]
#[case::json(Format::Json)]
#[case::toml(Format::Toml)]
#[test_log::test]
fn test_export_node_signatures_with_espresso_mnemonic_adds_derived_proofs(
    #[case] format: Format,
) -> Result<()> {
    let address = Address::random();
    let mut cmd = base_cmd();
    cmd.arg("export-node-signatures")
        .args(["--address", &address.to_string()])
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .args(["--format", format.name()]);

    let payload = exported_payload(&mut cmd, format)?;

    let keys = KeySet::from_mnemonic(DEV_MNEMONIC.parse()?, Some(ESPRESSO_KEY_INDEX))?;
    let slh_dsa = keys
        .slh_dsa
        .context("the mnemonic derives an SLH-DSA key")?;
    let ed448 = keys.ed448.context("the mnemonic derives an Ed448 key")?;
    let pq = payload.pq.as_ref().context("no post-quantum proofs")?;
    assert_eq!(pq.slh_dsa.slh_dsa_vk, slh_dsa.public_key());
    assert_eq!(pq.ed448.ed448_vk, ed448.public_key());
    payload.verify_signatures(address)
}

/// On V4, a `--node-signatures` file with post-quantum proofs is enough without the post-quantum
/// key flags: the event carries the file's SLH-DSA key and Ed448 key.
#[rstest::rstest]
#[test_log::test(tokio::test)]
async fn test_v4_command_sends_pq_proofs_from_node_signatures(
    #[values(V4Command::RegisterValidator, V4Command::UpdateConsensusKeys)] command: V4Command,
    #[values(Format::Json, Format::Toml)] format: Format,
) -> Result<()> {
    let system = v4_system(command).await?;
    let (slh_dsa, ed448) = pq_keys()?;
    let pq = PqProofs::create(system.deployer_address, &slh_dsa, &ed448)?;
    let dir = tempfile::tempdir()?;
    let path = write_payload(
        dir.path(),
        &wallet_payload(&system, command, Some(pq)),
        format,
    )?;

    node_signatures_cmd(&system, command, Mode::Wallet, &path)
        .assert()
        .success();

    let event = only_pq_keys_event(&system, command).await?;
    assert_eq!(event.slh_dsa_vk.as_slice(), slh_dsa.public_key().as_bytes());
    assert_ed448_proof(&event, &ed448.public_key(), system.deployer_address)
}

/// On V4, the post-quantum key flags with a `--node-signatures` file that has proofs fail the
/// command, which names both sources and sends nothing.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_consensus_keys(V4Command::UpdateConsensusKeys)]
#[test_log::test(tokio::test)]
async fn test_v4_command_rejects_pq_key_flags_with_pq_proofs_in_node_signatures(
    #[case] command: V4Command,
) -> Result<()> {
    let system = v4_system(command).await?;
    let (slh_dsa, ed448) = pq_keys()?;
    let pq = PqProofs::create(system.deployer_address, &slh_dsa, &ed448)?;
    let dir = tempfile::tempdir()?;
    let path = write_payload(
        dir.path(),
        &wallet_payload(&system, command, Some(pq)),
        Format::Json,
    )?;
    let mut cmd = node_signatures_cmd(&system, command, Mode::Wallet, &path);
    cmd.args(pq_key_args(
        &SlhDsaPrivKey::generate()?,
        &Ed448PrivKey::generate()?,
    ));

    let stderr = failure_stderr(&mut cmd)?;

    assert_names_both_key_sources(&stderr);
    assert_no_pq_keys_event(&system, command).await
}

/// On V4, a `--node-signatures` file without post-quantum proofs and no post-quantum key flags
/// fail the command, which names both ways to give the keys and sends nothing.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_consensus_keys(V4Command::UpdateConsensusKeys)]
#[test_log::test(tokio::test)]
async fn test_v4_command_without_pq_proofs_or_pq_key_flags_fails(
    #[case] command: V4Command,
) -> Result<()> {
    let system = v4_system(command).await?;
    let dir = tempfile::tempdir()?;
    let path = write_payload(
        dir.path(),
        &wallet_payload(&system, command, None),
        Format::Json,
    )?;

    let stderr = failure_stderr(&mut node_signatures_cmd(
        &system,
        command,
        Mode::Wallet,
        &path,
    ))?;

    assert_names_both_key_sources(&stderr);
    assert_no_pq_keys_event(&system, command).await
}

/// On V4, a `--node-signatures` file whose post-quantum proofs sign another address fails the
/// command, from the wallet and as a calldata export: the error names the bad proof, and the
/// command sends and prints nothing.
#[rstest::rstest]
#[test_log::test(tokio::test)]
async fn test_v4_command_rejects_pq_proofs_over_other_address(
    #[values(V4Command::RegisterValidator, V4Command::UpdateConsensusKeys)] command: V4Command,
    #[values(Mode::Wallet, Mode::ExportCalldata)] mode: Mode,
) -> Result<()> {
    let system = v4_system(command).await?;
    let (slh_dsa, ed448) = pq_keys()?;
    let pq = PqProofs::create(OTHER_ADDRESS, &slh_dsa, &ed448)?;
    let dir = tempfile::tempdir()?;
    let path = write_payload(
        dir.path(),
        &wallet_payload(&system, command, Some(pq)),
        Format::Json,
    )?;

    let stderr = failure_stderr(&mut node_signatures_cmd(&system, command, mode, &path))?;

    assert!(
        stderr.contains("SLH-DSA signature") || stderr.contains("Ed448 signature"),
        "no bad post-quantum proof named in:\n{stderr}"
    );
    assert_no_pq_keys_event(&system, command).await
}

/// On V3, `register-validator` with a `--node-signatures` file that has post-quantum proofs
/// registers as V3 and warns that the proofs are not sent.
#[test_log::test(tokio::test)]
async fn test_v3_register_validator_with_pq_proofs_warns_they_are_not_sent() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    let command = V4Command::RegisterValidator;
    let (slh_dsa, ed448) = pq_keys()?;
    let pq = PqProofs::create(system.deployer_address, &slh_dsa, &ed448)?;
    let dir = tempfile::tempdir()?;
    let path = write_payload(
        dir.path(),
        &wallet_payload(&system, command, Some(pq)),
        Format::Json,
    )?;

    node_signatures_cmd(&system, command, Mode::Wallet, &path)
        .assert()
        .success()
        .stderr(str::contains("not sent"));

    let events = StakeTableV3::new(system.stake_table, &system.provider)
        .ValidatorRegisteredV3_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0.account, system.deployer_address);
    Ok(())
}

/// A post-quantum key the stake table already marked used fails the V4 calldata export before it
/// prints calldata, and the error names the contract's error. `--skip-simulation` leaves the check
/// to the CLI.
#[rstest::rstest]
#[test_log::test(tokio::test)]
async fn test_v4_export_with_used_pq_key_fails(
    #[values(
        V4Command::RegisterValidator,
        V4Command::UpdateConsensusKeys,
        V4Command::UpdateSlhDsaKey
    )]
    command: V4Command,
    #[values(UsedKey::SlhDsa, UsedKey::Ed448)] used: UsedKey,
) -> Result<()> {
    let system = v4_system_with_registered_pq_keys().await?;
    let mut cmd = export_with_keys_cmd(&system, command)?;
    cmd.args(used.key_args(&system)?);

    let stderr = failure_stderr(&mut cmd)?;

    let error = used.contract_error();
    assert!(stderr.contains(error), "no {error} in:\n{stderr}");
    Ok(())
}

/// Control for the used-key check: new post-quantum keys pass it, and the V4 calldata export prints
/// the call to the stake table.
#[rstest::rstest]
#[test_log::test(tokio::test)]
async fn test_v4_export_with_new_pq_keys_prints_calldata(
    #[values(
        V4Command::RegisterValidator,
        V4Command::UpdateConsensusKeys,
        V4Command::UpdateSlhDsaKey
    )]
    command: V4Command,
) -> Result<()> {
    let system = v4_system_with_registered_pq_keys().await?;
    let (slh_dsa, ed448) = pq_keys()?;

    let stdout = export_with_keys_cmd(&system, command)?
        .args(pq_key_args(&slh_dsa, &ed448))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let json: serde_json::Value = serde_json::from_slice(&stdout)?;
    let to: Address = json["to"].as_str().context("no `to`")?.parse()?;
    assert_eq!(to, system.stake_table);
    let data: Bytes = json["data"].as_str().context("no `data`")?.parse()?;
    assert!(!data.is_empty(), "{json}");
    Ok(())
}

/// A StakeTableV4 command that sets both post-quantum keys.
#[derive(Clone, Copy, Debug)]
enum V4Command {
    RegisterValidator,
    UpdateConsensusKeys,
    UpdateSlhDsaKey,
}

/// How the command reaches the stake table.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// The wallet sends the transaction.
    Wallet,
    /// `--export-calldata --sender-address <wallet address> --skip-simulation --format json`.
    ExportCalldata,
}

/// The serialized forms of node signatures.
#[derive(Clone, Copy, Debug)]
enum Format {
    Json,
    Toml,
}

impl Format {
    /// The name `--format` takes, which is also the file extension.
    fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Toml => "toml",
        }
    }

    /// `payload` as `export-node-signatures` writes it.
    fn write(self, payload: &NodeSignatures) -> Result<String> {
        Ok(match self {
            Self::Json => serde_json::to_string_pretty(payload)?,
            Self::Toml => toml::to_string_pretty(payload)?,
        })
    }

    /// The payload of `text`, as `--node-signatures` reads it.
    fn read(self, text: &str) -> Result<NodeSignatures> {
        Ok(match self {
            Self::Json => serde_json::from_str(text)?,
            Self::Toml => toml::from_str(text)?,
        })
    }

    /// Whether the top level of `text` has a `pq` key.
    fn has_pq_key(self, text: &str) -> Result<bool> {
        Ok(match self {
            Self::Json => serde_json::from_str::<serde_json::Value>(text)?
                .get("pq")
                .is_some(),
            Self::Toml => toml::from_str::<toml::Table>(text)?.contains_key("pq"),
        })
    }
}

/// Which post-quantum proof signs [`OTHER_ADDRESS`] instead of the payload's address.
#[derive(Clone, Copy, Debug)]
enum BadProof {
    SlhDsa,
    Ed448,
}

impl BadProof {
    /// Proofs with new keys over `address`, except the bad one, which signs [`OTHER_ADDRESS`].
    fn proofs(self, address: Address) -> Result<PqProofs> {
        let (slh_dsa, ed448) = pq_keys()?;
        let (slh_dsa_signs, ed448_signs) = match self {
            Self::SlhDsa => (OTHER_ADDRESS, address),
            Self::Ed448 => (address, OTHER_ADDRESS),
        };
        Ok(PqProofs {
            slh_dsa: SlhDsaProof::create(slh_dsa_signs, &slh_dsa)?,
            ed448: Ed448Proof::create(ed448_signs, &ed448)?,
        })
    }
}

/// Which post-quantum key of the registered validator a command reuses.
#[derive(Clone, Copy, Debug)]
enum UsedKey {
    SlhDsa,
    Ed448,
}

impl UsedKey {
    /// The post-quantum key flags with the registered key this names and a new key of the other
    /// scheme.
    fn key_args(self, system: &TestSystem) -> Result<[String; 4]> {
        Ok(match self {
            Self::SlhDsa => pq_key_args(&system.slh_dsa_key, &Ed448PrivKey::generate()?),
            Self::Ed448 => pq_key_args(&SlhDsaPrivKey::generate()?, &system.ed448_key),
        })
    }

    /// The contract's error for the reused key.
    fn contract_error(self) -> &'static str {
        match self {
            Self::SlhDsa => "SlhDsaKeyAlreadyUsed",
            Self::Ed448 => "Ed448KeyAlreadyUsed",
        }
    }
}

/// The post-quantum keys that a StakeTableV4 event carries, and the account it names.
#[derive(Debug)]
struct PqKeysEvent {
    account: Address,
    slh_dsa_vk: FixedBytes<32>,
    ed448_vk: Bytes,
    ed448_sig: Bytes,
}

/// Seeded BLS and Schnorr keys, made without a stake table.
fn node_keys() -> StakingKeySet {
    TestSystem::gen_keys(&mut StdRng::from_seed([42u8; 32]))
}

/// Node signatures for `address` with [`node_keys`], without post-quantum proofs.
fn payload_without_proofs(address: Address) -> NodeSignatures {
    let keys = node_keys();
    NodeSignatures::create(address, &keys.bls, &keys.state)
}

/// Node signatures for `address` with [`node_keys`] and proofs of new post-quantum keys.
fn payload_with_proofs(address: Address) -> Result<NodeSignatures> {
    let (slh_dsa, ed448) = pq_keys()?;
    Ok(NodeSignatures {
        pq: Some(PqProofs::create(address, &slh_dsa, &ed448)?),
        ..payload_without_proofs(address)
    })
}

/// Node signatures for the wallet's address with the system's BLS key, the Schnorr key `command`
/// sends, and `pq`. A key update keeps the registered BLS key, which StakeTable V4 cannot change.
fn wallet_payload(system: &TestSystem, command: V4Command, pq: Option<PqProofs>) -> NodeSignatures {
    let state = match command {
        V4Command::RegisterValidator => system.state_key_pair.clone(),
        V4Command::UpdateConsensusKeys | V4Command::UpdateSlhDsaKey => {
            TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32])).state
        },
    };
    NodeSignatures {
        pq,
        ..NodeSignatures::create(system.deployer_address, &system.bls_key_pair, &state)
    }
}

/// `payload` written to a file in `dir` with the extension of `format`.
fn write_payload(dir: &Path, payload: &NodeSignatures, format: Format) -> Result<PathBuf> {
    let path = dir.join(format!("node-signatures.{}", format.name()));
    std::fs::write(&path, format.write(payload)?)?;
    Ok(path)
}

/// New SLH-DSA and Ed448 keys.
fn pq_keys() -> Result<(SlhDsaPrivKey, Ed448PrivKey)> {
    Ok((SlhDsaPrivKey::generate()?, Ed448PrivKey::generate()?))
}

/// `--slh-dsa-private-key` and `--ed448-private-key` with `slh_dsa` and `ed448`.
fn pq_key_args(slh_dsa: &SlhDsaPrivKey, ed448: &Ed448PrivKey) -> [String; 4] {
    [
        "--slh-dsa-private-key".to_string(),
        slh_dsa.to_tagged_base64().to_string(),
        "--ed448-private-key".to_string(),
        ed448.to_tagged_base64().to_string(),
    ]
}

/// `export-node-signatures --address <address>` with the BLS and Schnorr keys of `keys`, writing
/// `format` to stdout.
fn export_node_signatures_cmd(
    address: Address,
    keys: &StakingKeySet,
    format: Format,
) -> Result<Command> {
    let mut cmd = base_cmd();
    cmd.arg("export-node-signatures")
        .args(["--address", &address.to_string()])
        .arg("--consensus-private-key")
        .arg(keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(keys.state.sign_key().to_tagged_base64()?.to_string())
        .args(["--format", format.name()]);
    Ok(cmd)
}

/// The payload that a successful `export-node-signatures` command wrote to stdout in `format`.
fn exported_payload(cmd: &mut Command, format: Format) -> Result<NodeSignatures> {
    let stdout = cmd.assert().success().get_output().stdout.clone();
    format.read(&String::from_utf8(stdout)?)
}

/// A stake table that `command` can run on: V4 with no validator for `register-validator`,
/// otherwise a validator registered on V3 and the stake table upgraded to V4.
async fn v4_system(command: V4Command) -> Result<TestSystem> {
    match command {
        V4Command::RegisterValidator => {
            TestSystem::deploy_version(StakeTableContractVersion::V4).await
        },
        V4Command::UpdateConsensusKeys | V4Command::UpdateSlhDsaKey => {
            let mut system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
            system.register_validator().await?;
            system.upgrade_to_v4().await?;
            Ok(system)
        },
    }
}

/// A V4 stake table with the wallet registered as a validator with the system's SLH-DSA key and
/// Ed448 key, which the stake table then marks used.
async fn v4_system_with_registered_pq_keys() -> Result<TestSystem> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    system.register_validator().await?;
    Ok(system)
}

/// The CLI with the system's stake table, sending from the wallet or exporting calldata for
/// `sender` without simulation.
fn cli(system: &TestSystem, mode: Mode, sender: Address) -> Command {
    match mode {
        Mode::Wallet => system.cmd(Signer::Mnemonic).into_inner(),
        Mode::ExportCalldata => {
            let mut cmd = base_cmd();
            cmd.arg("--rpc-url")
                .arg(system.rpc_url.to_string())
                .arg("--stake-table-address")
                .arg(system.stake_table.to_string())
                .arg("--export-calldata")
                .args(["--sender-address", &sender.to_string()])
                .arg("--skip-simulation")
                .args(["--format", "json"]);
            cmd
        },
    }
}

/// The subcommand of `command` and its arguments other than the keys.
fn add_subcommand(cmd: &mut Command, command: V4Command, x25519_key: &str) {
    match command {
        V4Command::RegisterValidator => cmd
            .arg("register-validator")
            .args(["--commission", "12.34", "--metadata-uri", METADATA_URI])
            .arg("--skip-metadata-validation")
            .args(["--x25519-key", x25519_key])
            .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"]),
        V4Command::UpdateConsensusKeys => cmd.arg("update-consensus-keys"),
        V4Command::UpdateSlhDsaKey => cmd.arg("update-slh-dsa-key"),
    };
}

/// `command` for the wallet's address with `--node-signatures <path>` and no other keys.
fn node_signatures_cmd(
    system: &TestSystem,
    command: V4Command,
    mode: Mode,
    path: &Path,
) -> Command {
    let mut cmd = cli(system, mode, system.deployer_address);
    add_subcommand(&mut cmd, command, &system.x25519_public_key_str());
    cmd.arg("--node-signatures").arg(path);
    cmd
}

/// The V4 calldata export of `command` for its validator, with the BLS and Schnorr keys but not
/// the post-quantum keys. `register-validator` registers a new validator; the key updates are for
/// the registered one, and keep its BLS key.
fn export_with_keys_cmd(system: &TestSystem, command: V4Command) -> Result<Command> {
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([44u8; 32]));
    let (sender, bls) = match command {
        V4Command::RegisterValidator => (Address::random(), &new_keys.bls),
        V4Command::UpdateConsensusKeys | V4Command::UpdateSlhDsaKey => {
            (system.deployer_address, &system.bls_key_pair)
        },
    };
    let mut cmd = cli(system, Mode::ExportCalldata, sender);
    add_subcommand(&mut cmd, command, &new_keys.x25519.public_key().to_string());
    if !matches!(command, V4Command::UpdateSlhDsaKey) {
        cmd.arg("--consensus-private-key")
            .arg(bls.sign_key_ref().to_tagged_base64()?.to_string())
            .arg("--state-private-key")
            .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string());
    }
    Ok(cmd)
}

/// Run `cmd`, which must fail without a panic and without printing calldata, and return its
/// stderr.
fn failure_stderr(cmd: &mut Command) -> Result<String> {
    let output = cmd
        .assert()
        .failure()
        .stdout(str::contains("\"data\"").not())
        .get_output()
        .clone();
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!stderr.contains("panicked"), "{stderr}");
    Ok(stderr)
}

/// The error names both ways to give the post-quantum keys: the file and the flags.
fn assert_names_both_key_sources(stderr: &str) {
    for source in ["--node-signatures", "--ed448-private-key"] {
        assert!(stderr.contains(source), "no {source} in:\n{stderr}");
    }
}

/// The post-quantum keys of every event of `command` that the stake table emitted.
async fn pq_keys_events(system: &TestSystem, command: V4Command) -> Result<Vec<PqKeysEvent>> {
    let stake_table = StakeTableV4::new(system.stake_table, &system.provider);
    Ok(match command {
        V4Command::RegisterValidator => stake_table
            .ValidatorRegisteredV4_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| PqKeysEvent {
                account: event.account,
                slh_dsa_vk: event.slhDsaVK,
                ed448_vk: event.ed448VK,
                ed448_sig: event.ed448Sig,
            })
            .collect(),
        V4Command::UpdateConsensusKeys => stake_table
            .ConsensusKeysUpdatedV4_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| PqKeysEvent {
                account: event.account,
                slh_dsa_vk: event.slhDsaVK,
                ed448_vk: event.ed448VK,
                ed448_sig: event.ed448Sig,
            })
            .collect(),
        V4Command::UpdateSlhDsaKey => {
            anyhow::bail!("no test reads the events of update-slh-dsa-key")
        },
    })
}

/// The only event of `command`, which the wallet's account sent.
async fn only_pq_keys_event(system: &TestSystem, command: V4Command) -> Result<PqKeysEvent> {
    let mut events = pq_keys_events(system, command).await?;
    assert_eq!(events.len(), 1, "{events:?}");
    let event = events.remove(0);
    assert_eq!(event.account, system.deployer_address);
    Ok(event)
}

/// The stake table emitted no event of `command`.
async fn assert_no_pq_keys_event(system: &TestSystem, command: V4Command) -> Result<()> {
    let events = pq_keys_events(system, command).await?;
    assert!(events.is_empty(), "{events:?}");
    Ok(())
}

/// The event carries the Ed448 key `expected`, and its signature verifies over `signer` and no
/// other address.
fn assert_ed448_proof(event: &PqKeysEvent, expected: &Ed448PubKey, signer: Address) -> Result<()> {
    let key = Ed448PubKey::try_from(event.ed448_vk.as_ref())?;
    assert_eq!(key, *expected);
    let signature = Ed448Signature::try_from(event.ed448_sig.as_ref())?;
    key.verify(&signer.abi_encode(), &signature)?;
    assert!(key.verify(&OTHER_ADDRESS.abi_encode(), &signature).is_err());
    Ok(())
}
