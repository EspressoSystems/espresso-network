//! StakeTable V4 support: the SLH-DSA key of `register-validator`, `update-consensus-keys` and
//! `update-slh-dsa-key`, and the [`SlhDsaProof`] they send.

mod common;

use std::path::{Path, PathBuf};

use alloy::{
    network::EthereumWallet,
    primitives::{Address, Bytes, FixedBytes, utils::parse_ether},
    providers::ProviderBuilder,
    sol_types::SolCall,
};
use anyhow::{Context as _, Result};
use assert_cmd::Command;
use common::{Signer, TestCommand, TestSystemExt, base_cmd};
use espresso_keyset::KeySet;
use hotshot_contract_adapter::{
    sol_types::{EdOnBN254PointSol, StakeTableV3, StakeTableV4},
    stake_table::{
        SlhDsaKeyBytes, StakeTableContractVersion, StateSignatureSol, authenticate_slh_dsa_sig,
        sign_address_ed448,
    },
};
use hotshot_types::{
    ed448::Ed448PrivKey, light_client::StateKeyPair, slh_dsa::SlhDsaPrivKey, x25519,
};
use predicates::{prelude::PredicateBooleanExt as _, str};
use rand::{SeedableRng as _, rngs::StdRng};
use staking_cli::{
    DEV_MNEMONIC, NodeSignatures, SlhDsaProof,
    demo::StakingKeySet,
    deploy::{AnvilTestProvider, TestSystem},
};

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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .env("ED448_PRIVATE_KEY", ed448_key_arg())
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
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_fails_with(cmd, "V4");
    Ok(())
}

/// Setting the same SLH-DSA key a second time fails with the contract's error.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_same_key_twice_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, key_arg) = slh_dsa_key();
    // A new Ed448 key each time, so that only the SLH-DSA key is used twice.
    let update = || {
        update_slh_dsa_key_cmd(&system)
            .arg("--slh-dsa-private-key")
            .arg(&key_arg)
            .arg("--ed448-private-key")
            .arg(ed448_key_arg())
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
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_fails_with(cmd, "ValidatorInactive");
    Ok(())
}

/// A string that is not a tagged base64 SLH-DSA key is rejected as a bad `--slh-dsa-private-key`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_malformed_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg("not-a-key")
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_fails_with(cmd, "--slh-dsa-private-key");
    Ok(())
}

/// A BLS private key passed as the SLH-DSA key is rejected as a bad `--slh-dsa-private-key`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_bls_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;

    let cmd = update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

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
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success();
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([44u8; 32]));
    let (key, key_arg) = slh_dsa_key();

    update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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

    let cmd = update_slh_dsa_key_cmd(&system)
        .env("SLH_DSA_PRIVATE_KEY", &corrupted)
        .env("ED448_PRIVATE_KEY", ed448_key_arg());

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
        .arg(&bls_key)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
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

/// A new Ed448 key, in the form `--ed448-private-key` takes. StakeTableV4 takes an Ed448 key with
/// every SLH-DSA key, and each Ed448 key only once.
fn ed448_key_arg() -> String {
    Ed448PrivKey::generate()
        .expect("generate an Ed448 key")
        .to_tagged_base64()
        .to_string()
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
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str().expect("bls_private_key_str"))
        .arg("--state-private-key")
        .arg(
            system
                .state_private_key_str()
                .expect("state_private_key_str"),
        )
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

/// `register-validator` on V4 with `--export-calldata` signs both proofs over `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_export_calldata_signs_sender_address() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let (key, key_arg) = slh_dsa_key();

    let output = export_register_validator_v4_cmd(&system, sender)
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::registerValidatorV4Call = exported_call(&system, &output)?;
    assert_register_v4_signs(&system, &call, sender, &key)
}

/// V4 `update-consensus-keys` with `--export-calldata` signs both proofs over `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_export_calldata_signs_sender_address() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (key, key_arg) = slh_dsa_key();

    let output = export_calldata_json_cmd(&system, sender)
        .arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::updateConsensusKeysV4Call = exported_call(&system, &output)?;
    let (schnorr_vk, slh_dsa_vk) = keys_updated_event(&call, sender).authenticate()?;
    assert_eq!(schnorr_vk, new_keys.state.ver_key());
    assert_eq!(slh_dsa_vk, key_bytes(&key));
    Ok(())
}

/// `register-validator` on V4 does not export with node signatures for another address than
/// `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_export_calldata_node_signatures_for_other_address_fails()
-> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let signed = Address::random();
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file(&system, signed, dir.path())?;
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = export_register_validator_v4_cmd(&system, sender);
    cmd.arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_export_fails_on_sender_address(&mut cmd, signed);
    Ok(())
}

/// `update-consensus-keys` on V4 does not export with node signatures for another address than
/// `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_export_calldata_node_signatures_for_other_address_fails()
-> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let signed = Address::random();
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file(&system, signed, dir.path())?;
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = export_calldata_json_cmd(&system, sender);
    cmd.arg("update-consensus-keys")
        .arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_export_fails_on_sender_address(&mut cmd, signed);
    Ok(())
}

/// `register-validator` on V4 exports with node signatures for `--sender-address`, and the SLH-DSA
/// proof signs that address.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_export_calldata_node_signatures_for_sender_address()
-> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file(&system, sender, dir.path())?;
    let (key, key_arg) = slh_dsa_key();

    let output = export_register_validator_v4_cmd(&system, sender)
        .arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::registerValidatorV4Call = exported_call(&system, &output)?;
    assert_register_v4_signs(&system, &call, sender, &key)
}

/// `stake-table-entry` shows a V4 registration whose SLH-DSA proof fails, without the SLH-DSA key.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_register_validator_v4_bad_slh_dsa_proof() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (key, _) = slh_dsa_key();
    let (schnorr_vk, schnorr_sig) = schnorr_proof(&system, &system.state_key_pair);
    let (ed448_vk, ed448_sig) = ed448_proof(system.deployer_address);
    let receipt = StakeTableV4::new(system.stake_table, &system.provider)
        .registerValidatorV4(
            schnorr_vk.into(),
            schnorr_sig,
            1234,
            METADATA_URI.to_string(),
            FixedBytes(system.x25519_keypair.public_key().as_bytes()),
            P2P_ADDR.to_string(),
            slh_dsa_vk_word(&key),
            bad_slh_dsa_sig(),
            ed448_vk,
            ed448_sig,
        )
        .send()
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status(), "registerValidatorV4 reverted");

    let validator = stake_table_entry_validator(&system)?;

    assert!(!validator.is_null(), "no validator entry");
    assert_eq!(
        validator["state_public_key"],
        system.state_key_pair.ver_key().to_string()
    );
    assert_eq!(validator["authenticated"], true);
    assert_eq!(
        validator.get("slh_dsa_public_key"),
        Some(&serde_json::Value::Null),
        "{validator}"
    );
    let text = stake_table_entry_text(&system)?;
    assert!(!text.contains("Validator: not registered"), "{text}");
    assert!(text.contains("  SLH-DSA public key: not set"), "{text}");
    Ok(())
}

/// `stake-table-entry` skips an SLH-DSA key update whose proof fails, and shows the next valid one.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_update_slh_dsa_key_bad_proof() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (key, _) = slh_dsa_key();
    let (ed448_vk, ed448_sig) = ed448_proof(system.deployer_address);
    let receipt = StakeTableV4::new(system.stake_table, &system.provider)
        .updateSlhDsaKey(
            slh_dsa_vk_word(&key),
            bad_slh_dsa_sig(),
            ed448_vk,
            ed448_sig,
        )
        .send()
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status(), "updateSlhDsaKey reverted");

    let validator = stake_table_entry_validator(&system)?;

    assert_eq!(
        validator.get("slh_dsa_public_key"),
        Some(&serde_json::Value::Null),
        "{validator}"
    );
    let (other_key, other_key_arg) = slh_dsa_key();
    update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&other_key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success();
    let validator = stake_table_entry_validator(&system)?;
    assert_eq!(
        validator["slh_dsa_public_key"],
        other_key.public_key().to_string()
    );
    Ok(())
}

/// `stake-table-entry` skips a V4 key update whose SLH-DSA proof fails: both old keys stay.
#[test_log::test(tokio::test)]
async fn test_stake_table_entry_update_consensus_keys_v4_bad_slh_dsa_proof() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (key, key_arg) = slh_dsa_key();
    update_slh_dsa_key_cmd(&system)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success();
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (schnorr_vk, schnorr_sig) = schnorr_proof(&system, &new_keys.state);
    let (other_key, _) = slh_dsa_key();
    let (ed448_vk, ed448_sig) = ed448_proof(system.deployer_address);
    let provider = wallet_provider(&system);
    let receipt = StakeTableV4::new(system.stake_table, &provider)
        .updateConsensusKeysV4(
            schnorr_vk.into(),
            schnorr_sig,
            slh_dsa_vk_word(&other_key),
            bad_slh_dsa_sig(),
            ed448_vk,
            ed448_sig,
        )
        .send()
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status(), "updateConsensusKeysV4 reverted");

    let validator = stake_table_entry_validator(&system)?;

    assert_eq!(
        validator["state_public_key"],
        system.state_key_pair.ver_key().to_string()
    );
    assert_eq!(
        validator["slh_dsa_public_key"],
        key.public_key().to_string()
    );
    Ok(())
}

/// Calldata export for `sender` as JSON, without simulation, so that no wallet is needed.
fn export_calldata_json_cmd(system: &TestSystem, sender: Address) -> Command {
    let mut cmd = base_cmd();
    cmd.arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--sender-address")
        .arg(sender.to_string())
        .arg("--skip-simulation")
        .arg("--format")
        .arg("json");
    cmd
}

/// `register-validator` on V4 exported for `sender`, with all arguments but the node signatures and
/// the SLH-DSA key.
fn export_register_validator_v4_cmd(system: &TestSystem, sender: Address) -> Command {
    let mut cmd = export_calldata_json_cmd(system, sender);
    cmd.arg("register-validator")
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg(METADATA_URI)
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .arg("--p2p-addr")
        .arg(P2P_ADDR)
        .arg("--skip-reachability-check");
    cmd
}

/// A `--node-signatures` file in `dir`, made by `export-node-signatures` with the system's keys
/// for `address`.
fn node_signatures_file(system: &TestSystem, address: Address, dir: &Path) -> Result<PathBuf> {
    let path = dir.join("node-signatures.json");
    base_cmd()
        .arg("export-node-signatures")
        .arg("--address")
        .arg(address.to_string())
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--output")
        .arg(&path)
        .assert()
        .success();
    Ok(path)
}

/// The call in the calldata that `--export-calldata --format json` printed for the stake table.
fn exported_call<C: SolCall>(system: &TestSystem, stdout: &[u8]) -> Result<C> {
    let json: serde_json::Value = serde_json::from_slice(stdout)?;
    let to: Address = json["to"].as_str().context("no `to`")?.parse()?;
    assert_eq!(to, system.stake_table);
    let data: Bytes = json["data"].as_str().context("no `data`")?.parse()?;
    Ok(C::abi_decode(&data)?)
}

/// The `ValidatorRegisteredV4` event that the stake table emits when `account` sends `call`.
fn registered_event(
    call: &StakeTableV4::registerValidatorV4Call,
    account: Address,
) -> StakeTableV4::ValidatorRegisteredV4 {
    StakeTableV4::ValidatorRegisteredV4 {
        account,
        schnorrVK: call.schnorrVK.clone(),
        commission: call.commission,
        schnorrSig: call.schnorrSig.clone(),
        metadataUri: call.metadataUri.clone(),
        x25519Key: call.x25519Key,
        p2pAddr: call.p2pAddr.clone(),
        slhDsaVK: call.slhDsaVK,
        slhDsaSig: call.slhDsaSig.clone(),
        ed448VK: call.ed448VK.clone(),
        ed448Sig: call.ed448Sig.clone(),
    }
}

/// The `ConsensusKeysUpdatedV4` event that the stake table emits when `account` sends `call`.
fn keys_updated_event(
    call: &StakeTableV4::updateConsensusKeysV4Call,
    account: Address,
) -> StakeTableV4::ConsensusKeysUpdatedV4 {
    StakeTableV4::ConsensusKeysUpdatedV4 {
        account,
        schnorrVK: call.schnorrVK.clone(),
        schnorrSig: call.schnorrSig.clone(),
        slhDsaVK: call.slhDsaVK,
        slhDsaSig: call.slhDsaSig.clone(),
        ed448VK: call.ed448VK.clone(),
        ed448Sig: call.ed448Sig.clone(),
    }
}

/// Both proofs of `call` sign `sender`, with the system's Schnorr key and `key`, and the SLH-DSA
/// proof does not sign the wallet's address.
fn assert_register_v4_signs(
    system: &TestSystem,
    call: &StakeTableV4::registerValidatorV4Call,
    sender: Address,
    key: &SlhDsaPrivKey,
) -> Result<()> {
    let event = registered_event(call, sender);
    assert_eq!(
        event.authenticate_schnorr()?,
        system.state_key_pair.ver_key()
    );
    assert_eq!(event.authenticate_slh_dsa()?, key_bytes(key));
    assert!(
        registered_event(call, system.deployer_address)
            .authenticate_slh_dsa()
            .is_err()
    );
    Ok(())
}

/// The export fails on `--sender-address`, names the address the node signatures sign, does not
/// panic, and prints no calldata.
fn assert_export_fails_on_sender_address(cmd: &mut Command, signed: Address) {
    cmd.assert()
        .failure()
        .stderr(
            str::contains("--sender-address")
                .and(str::contains(signed.to_string()))
                .and(str::contains("panicked").not()),
        )
        .stdout(str::contains("\"data\"").not());
}

/// The Schnorr key of `state` and its signature over the wallet's address, as `NodeSignatures`
/// makes them, in the form the stake table takes.
fn schnorr_proof(system: &TestSystem, state: &StateKeyPair) -> (EdOnBN254PointSol, Bytes) {
    let signatures = NodeSignatures::create(system.deployer_address, &system.bls_key_pair, state);
    (
        signatures.schnorr_vk.into(),
        StateSignatureSol::from(signatures.schnorr_signature).into(),
    )
}

/// The public key of `key` as the `bytes32` StakeTableV4 takes.
fn slh_dsa_vk_word(key: &SlhDsaPrivKey) -> FixedBytes<32> {
    FixedBytes(key_bytes(key).into())
}

/// An SLH-DSA signature of the length StakeTableV4 requires, made by no key.
fn bad_slh_dsa_sig() -> Bytes {
    Bytes::from(vec![1u8; 17_088])
}

/// A new Ed448 key and its signature over `account`, in the form StakeTableV4 takes.
fn ed448_proof(account: Address) -> (Bytes, Bytes) {
    let key = Ed448PrivKey::generate().expect("generate an Ed448 key");
    let signature = sign_address_ed448(&key, account).expect("sign the address with Ed448");
    (
        Bytes::copy_from_slice(key.public_key().as_bytes()),
        Bytes::copy_from_slice(signature.as_bytes()),
    )
}

/// A provider with the system's wallet that reads the nonce from the chain: `system.provider`
/// caches it, so it cannot send after a transaction from the CLI.
fn wallet_provider(system: &TestSystem) -> AnvilTestProvider {
    ProviderBuilder::new()
        .wallet(EthereumWallet::from(system.signer.clone()))
        .connect_http(system.rpc_url.clone())
}

#[derive(Clone, Copy, Debug)]
enum DelegateMode {
    /// The wallet sends the transaction.
    Wallet,
    /// `--export-calldata --sender-address <validator> --skip-simulation`.
    ExportCalldata,
}

/// On V4, `delegate` below the contract minimum fails before it sends or exports anything, with
/// the CLI's own message and the minimum, as on V3.
#[rstest::rstest]
#[case::wallet(DelegateMode::Wallet)]
#[case::export_calldata(DelegateMode::ExportCalldata)]
#[test_log::test(tokio::test)]
async fn test_delegate_v4_below_minimum_fails(#[case] mode: DelegateMode) -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    system.set_min_delegate_amount(parse_ether("100")?).await?;

    let mut cmd = match mode {
        DelegateMode::Wallet => system.cmd(Signer::Mnemonic).into_inner(),
        DelegateMode::ExportCalldata => export_calldata_json_cmd(&system, system.deployer_address),
    };
    let output = cmd
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("50")
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("below minimum"), "stderr:\n{stderr}");
    assert!(stderr.contains("100 ESP"), "stderr:\n{stderr}");
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("\"data\""), "stdout:\n{stdout}");
    Ok(())
}

const ESPRESSO_KEY_INDEX: u64 = 7;

/// `register-validator` on V4 takes the Schnorr, x25519 and SLH-DSA keys from
/// `--espresso-mnemonic`.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_with_espresso_mnemonic() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["register-validator", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .args(["--commission", "12.34", "--no-metadata-uri"])
        .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"])
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegisteredV4"));

    let keys = KeySet::from_mnemonic(DEV_MNEMONIC.parse()?, Some(ESPRESSO_KEY_INDEX))?;
    let x25519_key: x25519::PublicKey = keys.x25519.into();
    let slh_dsa = keys
        .slh_dsa
        .context("the mnemonic derives an SLH-DSA key")?;
    let event = only_registered_v4_event(&system).await?;
    assert_eq!(event.account, system.deployer_address);
    assert_eq!(
        event.authenticate_schnorr()?,
        StateKeyPair::from_sign_key(keys.state).ver_key()
    );
    assert_eq!(event.x25519Key.0, x25519_key.as_bytes());
    assert_eq!(event.p2pAddr, P2P_ADDR);
    assert_eq!(event.authenticate_slh_dsa()?, key_bytes(&slh_dsa));
    Ok(())
}

/// `register-validator` on V4 from the wallet takes node signatures that `export-node-signatures`
/// made for the wallet's address.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_node_signatures_from_wallet() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file(&system, system.deployer_address, dir.path())?;
    let (key, key_arg) = slh_dsa_key();

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .arg("--node-signatures")
        .arg(&node_signatures)
        .args(["--commission", "12.34", "--metadata-uri", METADATA_URI])
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"])
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegisteredV4"));

    let event = only_registered_v4_event(&system).await?;
    assert_eq!(event.account, system.deployer_address);
    assert_eq!(
        event.authenticate_schnorr()?,
        system.state_key_pair.ver_key()
    );
    assert_eq!(event.authenticate_slh_dsa()?, key_bytes(&key));
    Ok(())
}

/// `update-consensus-keys` on V4 from the wallet takes node signatures with the registered BLS key
/// and a new Schnorr key; the validator then has the new Schnorr and SLH-DSA keys.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_node_signatures_from_wallet() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let new_keys = StakingKeySet {
        bls: system.bls_key_pair.clone(),
        ..TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]))
    };
    let dir = tempfile::tempdir()?;
    let node_signatures =
        node_signatures_file_with_keys(&new_keys, system.deployer_address, dir.path())?;
    let (key, key_arg) = slh_dsa_key();

    system
        .cmd(Signer::Mnemonic)
        .arg("update-consensus-keys")
        .arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .stdout(str::contains("ConsensusKeysUpdatedV4"));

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

/// `update-consensus-keys` on V4 exports for `--sender-address` with node signatures made for that
/// address, and the SLH-DSA proof signs it.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_export_calldata_node_signatures_for_sender_address()
-> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let sender = system.deployer_address;
    let new_keys = StakingKeySet {
        bls: system.bls_key_pair.clone(),
        ..TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]))
    };
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file_with_keys(&new_keys, sender, dir.path())?;
    let (key, key_arg) = slh_dsa_key();

    let output = export_calldata_json_cmd(&system, sender)
        .arg("update-consensus-keys")
        .arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::updateConsensusKeysV4Call = exported_call(&system, &output)?;
    let (schnorr_vk, slh_dsa_vk) = keys_updated_event(&call, sender).authenticate()?;
    assert_eq!(schnorr_vk, new_keys.state.ver_key());
    assert_eq!(slh_dsa_vk, key_bytes(&key));
    Ok(())
}

/// `update-consensus-keys` on V4 does not export a BLS key other than the one `--sender-address`
/// registered.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_export_calldata_new_bls_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = export_calldata_json_cmd(&system, system.deployer_address);
    cmd.arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_command_fails_with(&mut cmd, "cannot change the BLS key");
    Ok(())
}

/// `register-validator` on V4 does not export with direct keys and no `--sender-address`: the keys
/// need an address to sign.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_export_calldata_direct_keys_without_sender_address_fails()
-> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = export_register_validator_v4_without_sender_cmd(&system);
    cmd.arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_command_fails_with(&mut cmd, "address is required");
    Ok(())
}

/// `register-validator` on V4 exports without `--sender-address` with node signatures, and the
/// SLH-DSA proof signs the address of the node signatures.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_export_calldata_node_signatures_without_sender_address()
-> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let signed = Address::random();
    let dir = tempfile::tempdir()?;
    let node_signatures = node_signatures_file(&system, signed, dir.path())?;
    let (key, key_arg) = slh_dsa_key();

    let output = export_register_validator_v4_without_sender_cmd(&system)
        .arg("--node-signatures")
        .arg(&node_signatures)
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::registerValidatorV4Call = exported_call(&system, &output)?;
    assert_register_v4_signs(&system, &call, signed, &key)
}

/// A simulated `update-slh-dsa-key` export succeeds for a registered validator.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_export_calldata_simulated() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, key_arg) = slh_dsa_key();

    let output = simulated_export_json_cmd(&system, system.deployer_address)
        .arg("update-slh-dsa-key")
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    exported_call::<StakeTableV4::updateSlhDsaKeyCall>(&system, &output)?;
    Ok(())
}

/// A simulated `update-slh-dsa-key` export for an address that is not a validator fails with the
/// decoded StakeTableV4 error.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_export_calldata_simulated_not_a_validator_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = simulated_export_json_cmd(&system, Address::random());
    cmd.arg("update-slh-dsa-key")
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_command_fails_with(&mut cmd, "ValidatorInactive");
    Ok(())
}

/// `update-slh-dsa-key` takes the SLH-DSA key from the Espresso node key mnemonic, as flags or as
/// the environment variables `espresso-node` reads, and sets the key the node derives.
#[rstest::rstest]
#[case::flag(false)]
#[case::env(true)]
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_with_espresso_mnemonic(#[case] from_env: bool) -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let key = mnemonic_slh_dsa_key()?;

    let cmd = update_slh_dsa_key_cmd(&system);
    let cmd = if from_env {
        cmd.env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
            .env("ESPRESSO_NODE_KEY_INDEX", ESPRESSO_KEY_INDEX.to_string())
    } else {
        cmd.args(["--espresso-mnemonic", DEV_MNEMONIC])
            .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
    };
    cmd.assert()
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
    assert_eq!(event.authenticate()?, key_bytes(&key));
    Ok(())
}

/// `update-slh-dsa-key --export-calldata` with the Espresso node key mnemonic prints an
/// `updateSlhDsaKey` call with the mnemonic's SLH-DSA key, whose proof signs `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_export_calldata_with_espresso_mnemonic() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let key = mnemonic_slh_dsa_key()?;

    let output = export_calldata_json_cmd(&system, sender)
        .arg("update-slh-dsa-key")
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let call: StakeTableV4::updateSlhDsaKeyCall = exported_call(&system, &output)?;
    assert_eq!(call.slhDsaVK.as_slice(), key.public_key().as_bytes());
    authenticate_slh_dsa_sig(&key_bytes(&key), sender, &call.slhDsaSig)?;
    Ok(())
}

/// `espresso-node` takes `ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY` over the key its mnemonic derives, so
/// `update-slh-dsa-key` with the mnemonic refuses to run while the variable is set: it names the
/// variable and `--slh-dsa-private-key`, does not show the value, and sets no key.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_with_espresso_mnemonic_rejects_node_slh_dsa_key() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let value = "SLH_DSA_SHA2_128F_SIGNING_KEY~AAAA";

    update_slh_dsa_key_cmd(&system)
        .env("ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY", value)
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .assert()
        .failure()
        .stderr(
            str::contains("ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY")
                .and(str::contains("--slh-dsa-private-key"))
                .and(str::contains(value).not())
                .and(str::contains("panicked").not()),
        );

    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .SlhDsaKeyUpdated_filter()
        .from_block(0)
        .query()
        .await?;
    assert!(events.is_empty(), "{events:?}");
    Ok(())
}

/// The SLH-DSA key that `espresso-node` derives from `DEV_MNEMONIC` at `ESPRESSO_KEY_INDEX`.
fn mnemonic_slh_dsa_key() -> Result<SlhDsaPrivKey> {
    KeySet::from_mnemonic(DEV_MNEMONIC.parse()?, Some(ESPRESSO_KEY_INDEX))?
        .slh_dsa
        .context("the mnemonic derives an SLH-DSA key")
}

/// A second validator cannot register an SLH-DSA key that another validator registered.
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_slh_dsa_key_of_another_validator_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    system.register_validator().await?;
    let other = TestSystem::gen_keys(&mut StdRng::from_seed([44u8; 32]));

    let mut cmd = base_cmd();
    cmd.arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .args(["--mnemonic", DEV_MNEMONIC, "--account-index", "1"])
        .arg("register-validator")
        .arg("--consensus-private-key")
        .arg(other.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(other.state.sign_key().to_tagged_base64()?.to_string())
        .args(["--commission", "12.34", "--no-metadata-uri"])
        .arg("--x25519-key")
        .arg(other.x25519.public_key().to_string())
        .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"])
        .arg("--slh-dsa-private-key")
        .arg(system.slh_dsa_private_key_str())
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_command_fails_with(&mut cmd, "SlhDsaKeyAlreadyUsed");
    only_registered_v4_event(&system).await?;
    Ok(())
}

/// `update-consensus-keys` on V4 from a wallet that is not a registered validator fails with the
/// contract's error.
#[test_log::test(tokio::test)]
async fn test_update_consensus_keys_v4_not_a_validator_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
    let (_, key_arg) = slh_dsa_key();

    let cmd = update_consensus_keys_cmd(&system, &new_keys)?
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());

    assert_fails_with(cmd, "ValidatorInactive");
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum NetworkArg {
    X25519Key,
    P2pAddr,
}

/// `register-validator` on V4 without the x25519 key, or without the p2p address, fails and says
/// what V4 registration needs.
#[rstest::rstest]
#[case::without_x25519_key(NetworkArg::X25519Key)]
#[case::without_p2p_addr(NetworkArg::P2pAddr)]
#[test_log::test(tokio::test)]
async fn test_register_validator_v4_without_network_config_fails(
    #[case] left_out: NetworkArg,
) -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let (_, key_arg) = slh_dsa_key();

    let mut cmd = system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .args(["--commission", "12.34", "--no-metadata-uri"])
        .arg("--slh-dsa-private-key")
        .arg(&key_arg)
        .arg("--ed448-private-key")
        .arg(ed448_key_arg());
    cmd = match left_out {
        NetworkArg::X25519Key => cmd.args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"]),
        NetworkArg::P2pAddr => cmd.arg("--x25519-key").arg(system.x25519_public_key_str()),
    };

    assert_fails_with(
        cmd,
        "V4 stake table requires --p2p-addr and either --x25519-key, --espresso-mnemonic or \
         --espresso-key-file for registration",
    );
    Ok(())
}

/// The only `ValidatorRegisteredV4` event of the stake table.
async fn only_registered_v4_event(
    system: &TestSystem,
) -> Result<StakeTableV4::ValidatorRegisteredV4> {
    let events = StakeTableV4::new(system.stake_table, &system.provider)
        .ValidatorRegisteredV4_filter()
        .from_block(0)
        .query()
        .await?;
    assert_eq!(events.len(), 1);
    Ok(events.into_iter().next().context("no event")?.0)
}

/// The command fails with an error that contains `needle`, does not panic, and prints no calldata.
fn assert_command_fails_with(cmd: &mut Command, needle: &str) {
    cmd.assert()
        .failure()
        .stderr(str::contains(needle).and(str::contains("panicked").not()))
        .stdout(str::contains("\"data\"").not());
}

/// Calldata export for `sender` as JSON, simulated from `sender`.
fn simulated_export_json_cmd(system: &TestSystem, sender: Address) -> Command {
    let mut cmd = base_cmd();
    cmd.arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--sender-address")
        .arg(sender.to_string())
        .arg("--format")
        .arg("json");
    cmd
}

/// `register-validator` on V4 exported as JSON without `--sender-address` and without simulation,
/// with all arguments but the node signatures and the SLH-DSA key.
fn export_register_validator_v4_without_sender_cmd(system: &TestSystem) -> Command {
    let mut cmd = base_cmd();
    cmd.arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--skip-simulation")
        .arg("--format")
        .arg("json")
        .arg("register-validator")
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg(METADATA_URI)
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .arg("--p2p-addr")
        .arg(P2P_ADDR)
        .arg("--skip-reachability-check");
    cmd
}

/// A `--node-signatures` file in `dir`, made by `export-node-signatures` with the BLS and Schnorr
/// keys of `keys` for `address`.
fn node_signatures_file_with_keys(
    keys: &StakingKeySet,
    address: Address,
    dir: &Path,
) -> Result<PathBuf> {
    let path = dir.join("node-signatures.json");
    base_cmd()
        .arg("export-node-signatures")
        .arg("--address")
        .arg(address.to_string())
        .arg("--consensus-private-key")
        .arg(keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(keys.state.sign_key().to_tagged_base64()?.to_string())
        .arg("--output")
        .arg(&path)
        .assert()
        .success();
    Ok(path)
}
