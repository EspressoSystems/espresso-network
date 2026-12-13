//! StakeTable V4 support: the SLH-DSA key of `register-validator`, `update-consensus-keys` and
//! `update-slh-dsa-key`, and the [`SlhDsaProof`] they send.

mod common;

use alloy::{
    primitives::{Address, Bytes},
    sol_types::SolCall as _,
};
use anyhow::{Context as _, Result};
use common::{Signer, TestCommand, TestSystemExt, base_cmd};
use hotshot_contract_adapter::{
    sol_types::{StakeTableV3, StakeTableV4},
    stake_table::{SlhDsaKeyBytes, StakeTableContractVersion, authenticate_slh_dsa_sig},
};
use hotshot_types::slh_dsa::SlhDsaPrivKey;
use predicates::{prelude::PredicateBooleanExt as _, str};
use rand::{SeedableRng as _, rngs::StdRng};
use staking_cli::{SlhDsaProof, demo::StakingKeySet, deploy::TestSystem};

const METADATA_URI: &str = "https://example.com/metadata";
const P2P_ADDR: &str = "127.0.0.1:9123";

/// `create` signs the address with the key, as nodes check it, and carries the public key.
#[test_log::test]
fn test_slh_dsa_proof_create_signs_address() -> Result<()> {
    let (key, _) = slh_dsa_key();
    let address = Address::random();

    let proof = SlhDsaProof::create(address, &key)?;

    assert_eq!(proof.slh_dsa_vk, key.public_key());
    authenticate_slh_dsa_sig(
        &key_bytes(&key),
        address,
        proof.slh_dsa_signature.as_bytes(),
    )?;
    Ok(())
}

/// `verify` accepts the address the proof signed.
#[test_log::test]
fn test_slh_dsa_proof_verify_accepts_signed_address() -> Result<()> {
    let (key, _) = slh_dsa_key();
    let address = Address::random();

    SlhDsaProof::create(address, &key)?.verify(address)
}

/// `verify` rejects an address the proof did not sign.
#[test_log::test]
fn test_slh_dsa_proof_verify_rejects_other_address() -> Result<()> {
    let (key, _) = slh_dsa_key();
    let proof = SlhDsaProof::create(Address::random(), &key)?;

    assert!(proof.verify(Address::random()).is_err());
    Ok(())
}

/// `verify` rejects a signature made by a key other than `slh_dsa_vk`.
#[test_log::test]
fn test_slh_dsa_proof_verify_rejects_other_key() -> Result<()> {
    let (key, _) = slh_dsa_key();
    let (other_key, _) = slh_dsa_key();
    let address = Address::random();
    let proof = SlhDsaProof {
        slh_dsa_vk: other_key.public_key(),
        ..SlhDsaProof::create(address, &key)?
    };

    assert!(proof.verify(address).is_err());
    Ok(())
}

/// A proof survives a JSON round trip unchanged.
#[test_log::test]
fn test_slh_dsa_proof_json_round_trip() -> Result<()> {
    let (key, _) = slh_dsa_key();
    let proof = SlhDsaProof::create(Address::random(), &key)?;

    let json = serde_json::to_string(&proof)?;

    assert_eq!(serde_json::from_str::<SlhDsaProof>(&json)?, proof);
    Ok(())
}

/// Water's case: a validator registered on V3 adds an SLH-DSA key after the upgrade to V4.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_after_upgrade_to_v4() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (key, key_arg) = slh_dsa_key();

    update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success()
        .stdout(str::contains("SlhDsaKeyUpdated"));

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .SlhDsaKeyUpdated_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    let event = &events[0].0;
    assert_eq!(event.validator, system.deployer_address);
    assert_eq!(event.slhDsaVK.as_slice(), key.public_key().as_bytes());
    assert_eq!(event.authenticate()?, key_bytes(&key));
    Ok(())
}

/// The key can come from the `SLH_DSA_PRIVATE_KEY` environment variable instead of the flag.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_from_env() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (key, key_arg) = slh_dsa_key();

    update_slh_dsa_key_cmd(&system)
        .env("SLH_DSA_PRIVATE_KEY", &key_arg)
        .assert()
        .success()
        .stdout(str::contains("SlhDsaKeyUpdated"));

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .SlhDsaKeyUpdated_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0.slhDsaVK.as_slice(), key.public_key().as_bytes());
    Ok(())
}

/// `update-slh-dsa-key` on a V3 stake table fails and says that it needs V4.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_on_v3_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    let (_, key_arg) = slh_dsa_key();

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg);

    assert_fails_with(cmd, "V4");
    Ok(())
}

/// Setting the same SLH-DSA key a second time fails with the contract's error.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_same_key_twice_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, key_arg) = slh_dsa_key();
    let update = || {
        update_slh_dsa_key_cmd(&system)
            .arg("--slh-dsa-private-key")
            .arg(&key_arg)
    };

    update().assert().success();

    assert_fails_with(update(), "SlhDsaKeyAlreadyUsed");
    Ok(())
}

/// A wallet that is not a registered validator cannot set an SLH-DSA key.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_unregistered_validator_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (_, key_arg) = slh_dsa_key();

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg);

    assert_fails_with(cmd, "ValidatorInactive");
    Ok(())
}

/// A string that is not a tagged base64 SLH-DSA key is rejected as a bad `--slh-dsa-private-key`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_malformed_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg("not-a-key");

    assert_fails_with(cmd, "--slh-dsa-private-key");
    Ok(())
}

/// A BLS private key passed as the SLH-DSA key is rejected as a bad `--slh-dsa-private-key`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_bls_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(system.bls_private_key_str()?);

    assert_fails_with(cmd, "--slh-dsa-private-key");
    Ok(())
}

/// `--export-calldata` prints an `updateSlhDsaKey` call whose proof signs `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_export_calldata_signs_sender_address() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let (key, key_arg) = slh_dsa_key();

    let output = base_cmd()
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--sender-address")
        .arg(sender.to_string())
        .arg("--skip-simulation")
        .arg("--format")
        .arg("json")
        .arg("update-slh-dsa-key")
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let json: serde_json::Value = serde_json::from_slice(&output)?;
    let to: Address = json["to"].as_str().context("no `to`")?.parse()?;
    assert_eq!(to, system.stake_table);
    let data: Bytes = json["data"].as_str().context("no `data`")?.parse()?;
    let call = StakeTableV4::updateSlhDsaKeyCall::abi_decode(&data)?;
    assert_eq!(call.slhDsaVK.as_slice(), key.public_key().as_bytes());
    authenticate_slh_dsa_sig(&key_bytes(&key), sender, &call.slhDsaSig)?;
    assert!(
        authenticate_slh_dsa_sig(&key_bytes(&key), system.deployer_address, &call.slhDsaSig)
            .is_err()
    );
    Ok(())
}

/// `register-validator` on V4 registers the Schnorr key, the network keys and the SLH-DSA key.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (key, key_arg) = slh_dsa_key();

    register_validator_v4_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegisteredV4"));

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .ValidatorRegisteredV4_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    let event = &events[0].0;
    assert_eq!(event.account, system.deployer_address);
    assert_eq!(event.commission, 1234);
    assert_eq!(event.metadataUri, METADATA_URI);
    assert_eq!(
        event.x25519Key.0,
        system.x25519_keypair.public_key().as_bytes()
    );
    assert_eq!(event.p2pAddr, P2P_ADDR);
    assert_eq!(event.slhDsaVK.as_slice(), key.public_key().as_bytes());
    assert_eq!(
        event.authenticate_schnorr()?,
        system.state_key_pair.ver_key()
    );
    assert_eq!(event.authenticate_slh_dsa()?, key_bytes(&key));
    Ok(())
}

/// `register-validator` on V4 without an SLH-DSA key fails and names the missing flag.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_without_slh_dsa_key_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;

    assert_fails_with(register_validator_v4_cmd(&system), "--slh-dsa-private-key");
    Ok(())
}

/// `register-validator` on V3 rejects an SLH-DSA key instead of registering without it.
#[test_log::test(tokio::test)]
async fn test_register_validator_v3_with_slh_dsa_key_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    let (_, key_arg) = slh_dsa_key();

    let cmd = system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg(METADATA_URI)
        .arg("--skip-metadata-validation")
        .arg("--slh-dsa-private-key")
        .arg(&key_arg);

    assert_fails_with(cmd, "V4");
    let registered = StakeTableV3::new(system.stake_table, &system.provider)
        .ValidatorRegisteredV3_filter()
        .from_block(0)
        .query()
        .await?;
    assert!(registered.is_empty());
    Ok(())
}

/// `update-consensus-keys` on V4 rotates the Schnorr key and the SLH-DSA key.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let new_keys = StakingKeySet {
        bls: system.bls_key_pair.clone(),
        ..TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]))
    };
    let (key, key_arg) = slh_dsa_key();

    update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success()
        .stdout(str::contains("ConsensusKeysUpdatedV4"));

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .ConsensusKeysUpdatedV4_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    let event = &events[0].0;
    assert_eq!(event.account, system.deployer_address);
    assert_eq!(event.slhDsaVK.as_slice(), key.public_key().as_bytes());
    let (schnorr_vk, slh_dsa_vk) = event.authenticate()?;
    assert_eq!(schnorr_vk, new_keys.state.ver_key());
    assert_eq!(slh_dsa_vk, key_bytes(&key));
    Ok(())
}

/// `update-consensus-keys` on V4 without an SLH-DSA key fails and names the missing flag.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_without_slh_dsa_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));

    let cmd = update_consensus_keys_cmd(&system, &new_keys)?;

    assert_fails_with(cmd, "--slh-dsa-private-key");
    Ok(())
}

/// `update-consensus-keys` on V3 rejects an SLH-DSA key instead of updating without it.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v3_with_slh_dsa_key_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (_, key_arg) = slh_dsa_key();

    let cmd = update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg);

    assert_fails_with(cmd, "V4");
    let updated = StakeTableV3::new(system.stake_table, &system.provider)
        .ConsensusKeysUpdatedV2_filter()
        .from_block(0)
        .query()
        .await?;
    assert!(updated.is_empty());
    Ok(())
}

/// `update-consensus-keys` on V4 rejects a new BLS key, which V4 would drop, instead of sending.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_new_bls_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (_, key_arg) = slh_dsa_key();

    let cmd = update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg);

    assert_fails_with(cmd, "cannot change the BLS key");
    let updated = StakeTableV4::new(system.stake_table, &system.provider)
        .ConsensusKeysUpdatedV4_filter()
        .from_block(0)
        .query()
        .await?;
    assert!(updated.is_empty());
    Ok(())
}

/// `update-consensus-keys` for a validator registered on V4 updates its keys and warns that the
/// BLS key is not sent.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_registered_without_bls_key_warns() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (_, first_key_arg) = slh_dsa_key();
    register_validator_v4_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&first_key_arg)
        .assert()
        .success();
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([44u8; 32]));
    let (key, key_arg) = slh_dsa_key();

    update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success()
        .stdout(str::contains("ConsensusKeysUpdatedV4"))
        .stderr(str::contains("without a BLS key"));

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .ConsensusKeysUpdatedV4_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    let event = &events[0].0;
    assert_eq!(event.account, system.deployer_address);
    let (schnorr_vk, slh_dsa_vk) = event.authenticate()?;
    assert_eq!(schnorr_vk, new_keys.state.ver_key());
    assert_eq!(slh_dsa_vk, key_bytes(&key));
    Ok(())
}

/// A corrupted SLH-DSA key from `SLH_DSA_PRIVATE_KEY` is rejected without echoing the secret.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_corrupted_key_from_env_not_echoed() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, key_arg) = slh_dsa_key();
    let corrupted = corrupt_middle_char(&key_arg);

    let cmd = update_slh_dsa_key_cmd(&system).env("SLH_DSA_PRIVATE_KEY", &corrupted);

    assert_fails_without_echo(cmd, &corrupted);
    Ok(())
}

/// A BLS private key passed as the SLH-DSA key is rejected without echoing the BLS secret.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_bls_key_not_echoed() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let bls_key = system.bls_private_key_str()?;

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&bls_key);

    assert_fails_without_echo(cmd, &bls_key);
    Ok(())
}

/// `stake-table-entry` shows a validator registered on V4, with its Schnorr and SLH-DSA keys.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_register_validator_v4() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (key, key_arg) = slh_dsa_key();
    register_validator_v4_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success();

    let validator = stake_table_entry_validator(&system)?;

    assert!(!validator.is_null(), "no validator entry");
    assert_eq!(
        validator["slh_dsa_public_key"],
        key.public_key().to_string()
    );
    assert_eq!(
        validator["state_public_key"],
        system.state_key_pair.ver_key().to_string()
    );
    assert_eq!(validator["consensus_public_key"], serde_json::Value::Null);
    assert_eq!(validator["authenticated"], true);
    assert_eq!(validator["commission"], "12.34 %");
    assert_eq!(
        validator["x25519_public_key"],
        system.x25519_public_key_str()
    );
    assert_eq!(validator["p2p_addr"], P2P_ADDR);
    assert_eq!(validator["metadata_uri"], METADATA_URI);
    let text = stake_table_entry_text(&system)?;
    assert!(!text.contains("Validator: not registered"), "{text}");
    assert!(
        text.contains(&format!("  SLH-DSA public key: {}", key.public_key())),
        "{text}"
    );
    Ok(())
}

/// `stake-table-entry` shows the SLH-DSA key set after the upgrade to V4, and keeps the BLS key.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_update_slh_dsa_key() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (key, key_arg) = slh_dsa_key();
    update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success();

    let validator = stake_table_entry_validator(&system)?;

    assert_eq!(
        validator["slh_dsa_public_key"],
        key.public_key().to_string()
    );
    assert_eq!(
        validator["consensus_public_key"],
        system.bls_public_key_str()
    );
    let text = stake_table_entry_text(&system)?;
    let state_line = text
        .find("  State public key: ")
        .with_context(|| format!("no state key line in:\n{text}"))?;
    let slh_dsa_line = text
        .find(&format!("  SLH-DSA public key: {}", key.public_key()))
        .with_context(|| format!("no SLH-DSA key line in:\n{text}"))?;
    assert!(state_line < slh_dsa_line, "{text}");
    Ok(())
}

/// `stake-table-entry` replays a V4 key update: the new Schnorr and SLH-DSA keys, the BLS key kept.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_update_consensus_keys_v4() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, first_key_arg) = slh_dsa_key();
    update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&first_key_arg)
        .assert()
        .success();
    let new_keys = StakingKeySet {
        bls: system.bls_key_pair.clone(),
        ..TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]))
    };
    let (key, key_arg) = slh_dsa_key();
    update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .assert()
        .success();

    let validator = stake_table_entry_validator(&system)?;

    assert_eq!(
        validator["state_public_key"],
        new_keys.state.ver_key().to_string()
    );
    assert_eq!(
        validator["slh_dsa_public_key"],
        key.public_key().to_string()
    );
    assert_eq!(
        validator["consensus_public_key"],
        system.bls_public_key_str()
    );
    Ok(())
}

/// `stake-table-entry` reports a validator without an SLH-DSA key as `null` and `not set`.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_without_slh_dsa_key() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;

    let validator = stake_table_entry_validator(&system)?;

    assert_eq!(
        validator.get("slh_dsa_public_key"),
        Some(&serde_json::Value::Null),
        "{validator}"
    );
    let text = stake_table_entry_text(&system)?;
    assert!(text.contains("  SLH-DSA public key: not set"), "{text}");
    Ok(())
}

/// A new SLH-DSA key and its `--slh-dsa-private-key` argument.
fn slh_dsa_key() -> (SlhDsaPrivKey, String) {
    let key = SlhDsaPrivKey::generate().expect("generate an SLH-DSA key");
    let arg = key.to_tagged_base64().to_string();
    (key, arg)
}

/// The public key of `key` as the stake table stores it.
fn key_bytes(key: &SlhDsaPrivKey) -> SlhDsaKeyBytes {
    let bytes: [u8; 32] = key
        .public_key()
        .as_bytes()
        .try_into()
        .expect("a 32-byte SLH-DSA public key");
    SlhDsaKeyBytes::from(bytes)
}

/// A validator registered on V3, then the stake table upgraded to V4, as on a running network.
async fn registered_validator_upgraded_to_v4() -> Result<TestSystem> {
    let mut system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.upgrade_to_v4().await?;
    Ok(system)
}

/// The command fails with an error that contains `needle`, and does not panic.
fn assert_fails_with(cmd: TestCommand<'_>, needle: &str) {
    cmd.assert()
        .failure()
        .stderr(str::contains(needle).and(str::contains("panicked").not()));
}

/// `update-slh-dsa-key` from the wallet, without the key.
fn update_slh_dsa_key_cmd(system: &TestSystem) -> TestCommand<'_> {
    system.cmd(Signer::Mnemonic).arg("update-slh-dsa-key")
}

/// `register-validator` on a V4 stake table with all arguments but the SLH-DSA key.
fn register_validator_v4_cmd(system: &TestSystem) -> TestCommand<'_> {
    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg(METADATA_URI)
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .arg("--p2p-addr")
        .arg(P2P_ADDR)
        .arg("--skip-reachability-check")
}

/// `update-consensus-keys` to `keys`, without the SLH-DSA key.
fn update_consensus_keys_cmd<'a>(
    system: &'a TestSystem,
    keys: &StakingKeySet,
) -> Result<TestCommand<'a>> {
    Ok(system
        .cmd(Signer::Mnemonic)
        .arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(keys.state.sign_key().to_tagged_base64()?.to_string()))
}

/// The command fails on `--slh-dsa-private-key`, and stderr shows no part of the key after its tag.
fn assert_fails_without_echo(cmd: TestCommand<'_>, key_arg: &str) {
    let (_, secret) = key_arg.split_once('~').expect("a tagged base64 key");
    cmd.assert().failure().stderr(
        str::contains("--slh-dsa-private-key")
            .and(str::contains(secret).not())
            .and(str::contains("panicked").not()),
    );
}

/// `key_arg` with the middle character of its base64 part changed, so that it no longer parses.
fn corrupt_middle_char(key_arg: &str) -> String {
    let (tag, body) = key_arg.split_once('~').expect("a tagged base64 key");
    let middle = body.len() / 2;
    let replacement = match &body[middle..=middle] {
        "A" => "B",
        _ => "A",
    };
    format!(
        "{tag}~{}{replacement}{}",
        &body[..middle],
        &body[middle + 1..]
    )
}

/// The `validator` object of `stake-table-entry --format json` for the wallet's address.
fn stake_table_entry_validator(system: &TestSystem) -> Result<serde_json::Value> {
    let output = system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--format", "json", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let entry: serde_json::Value = serde_json::from_slice(&output)?;
    Ok(entry["validator"].clone())
}

/// The human-readable output of `stake-table-entry` for the wallet's address.
fn stake_table_entry_text(system: &TestSystem) -> Result<String> {
    let output = system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    Ok(String::from_utf8(output)?)
}
