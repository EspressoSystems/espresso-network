//! `demo update-slh-dsa-keys`: sets the SLH-DSA key of every demo validator that `demo stake`
//! registered on V3, after the stake table upgrade to V4.

mod common;

use alloy::{
    network::EthereumWallet,
    primitives::Address,
    providers::{ProviderBuilder, WalletProvider as _},
};
use anyhow::{Context as _, Result, ensure};
use assert_cmd::Command;
use common::{Signer, TestSystemExt};
use espresso_contract_deployer::{build_provider, build_signer};
use espresso_keyset::KeySet;
use hotshot_contract_adapter::{
    sol_types::StakeTableV4,
    stake_table::{SlhDsaKeyBytes, StakeTableContractVersion},
};
use hotshot_types::slh_dsa::SlhDsaPrivKey;
use predicates::{prelude::PredicateBooleanExt as _, str};
use staking_cli::{
    DEMO_VALIDATOR_START_INDEX, DEV_MNEMONIC, SlhDsaProof, Transaction, deploy::TestSystem,
};

/// The node key mnemonic. It differs from the Ethereum mnemonic `DEV_MNEMONIC`, so a key derived
/// from the wrong mnemonic does not match.
const NODE_KEY_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// Every demo validator gets the SLH-DSA key its node derives, with a valid proof of possession.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_sets_derived_key_of_every_validator() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(2).await?;

    update_slh_dsa_keys_cmd(&system, 2).assert().success();

    let events = slh_dsa_key_updates(&system).await?;
    assert_eq!(events.len(), 2, "one event per validator");
    for i in 0..2 {
        assert_derived_key_set(&events, i)?;
    }
    Ok(())
}

/// With more validators registered, only the first `--num-validators` get a key.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_updates_only_first_validators() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(3).await?;

    update_slh_dsa_keys_cmd(&system, 2).assert().success();

    let events = slh_dsa_key_updates(&system).await?;
    assert_eq!(events.len(), 2, "one event per updated validator");
    for i in 0..2 {
        assert_derived_key_set(&events, i)?;
    }
    let third = demo_validator_address(2);
    assert!(
        events.iter().all(|event| event.validator != third),
        "validator 2 ({third}) must not be updated"
    );
    Ok(())
}

/// A second run with the same arguments succeeds and sends nothing, because the keys are set.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_second_run_is_noop() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(2).await?;
    update_slh_dsa_keys_cmd(&system, 2).assert().success();
    let first_run = slh_dsa_key_updates(&system).await?;

    update_slh_dsa_keys_cmd(&system, 2).assert().success();

    let second_run = slh_dsa_key_updates(&system).await?;
    assert_eq!(first_run.len(), 2);
    assert_eq!(second_run, first_run, "the second run emits no event");
    Ok(())
}

/// On a V3 stake table the command fails, says that it needs V4, and sends nothing.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_on_v3_fails() -> Result<()> {
    let system = demo_validators_staked(2).await?;

    update_slh_dsa_keys_cmd(&system, 2)
        .assert()
        .failure()
        .stderr(str::contains("V4").and(str::contains("panicked").not()));

    assert!(slh_dsa_key_updates(&system).await?.is_empty());
    Ok(())
}

/// Without `ESPRESSO_NODE_KEY_MNEMONIC` the command fails, names the variable, and sends nothing.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_without_node_key_mnemonic_fails() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(2).await?;
    let mut cmd = update_slh_dsa_keys_cmd(&system, 2);
    cmd.env_remove("ESPRESSO_NODE_KEY_MNEMONIC");

    cmd.assert()
        .failure()
        .stderr(str::contains("ESPRESSO_NODE_KEY_MNEMONIC").and(str::contains("panicked").not()));

    assert!(slh_dsa_key_updates(&system).await?.is_empty());
    Ok(())
}

/// When another account holds the key that validator 0's node derives, the command fails and names
/// validator 0, instead of skipping it as if its key were set, and sends nothing.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_fails_when_another_account_holds_the_key() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(2).await?;
    set_slh_dsa_key(&system, 1, &derived_slh_dsa_key(0)?).await?;
    let before = slh_dsa_key_updates(&system).await?;

    update_slh_dsa_keys_cmd(&system, 2)
        .assert()
        .failure()
        .stderr(
            str::contains(demo_validator_address(0).to_string())
                .and(str::contains("panicked").not()),
        );

    assert_eq!(
        slh_dsa_key_updates(&system).await?,
        before,
        "nothing is sent"
    );
    Ok(())
}

/// When validator 0 replaced its derived key with another key, a second run fails and names
/// validator 0: the contract never takes a used key again, so the derived key cannot come back.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_fails_after_the_key_was_replaced() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(1).await?;
    update_slh_dsa_keys_cmd(&system, 1).assert().success();
    set_slh_dsa_key(&system, 0, &SlhDsaPrivKey::generate()?).await?;
    let before = slh_dsa_key_updates(&system).await?;

    update_slh_dsa_keys_cmd(&system, 1)
        .assert()
        .failure()
        .stderr(
            str::contains(demo_validator_address(0).to_string())
                .and(str::contains("panicked").not()),
        );

    assert_eq!(
        slh_dsa_key_updates(&system).await?,
        before,
        "nothing is sent"
    );
    Ok(())
}

/// When validator 0 already has another SLH-DSA key, the command fails and names validator 0,
/// instead of replacing that key: the stake table would never take the replaced key again.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_fails_when_validator_has_another_key() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(1).await?;
    set_slh_dsa_key(&system, 0, &SlhDsaPrivKey::generate()?).await?;
    let before = slh_dsa_key_updates(&system).await?;

    update_slh_dsa_keys_cmd(&system, 1)
        .assert()
        .failure()
        .stderr(
            str::contains(demo_validator_address(0).to_string())
                .and(str::contains("panicked").not()),
        );

    assert_eq!(
        slh_dsa_key_updates(&system).await?,
        before,
        "nothing is sent"
    );
    Ok(())
}

/// When an update fails, the error names the demo validator it failed for. Here validator 2 was
/// never registered, so its update cannot succeed; validators 0 and 1 still get their keys.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_keys_failure_names_the_validator() -> Result<()> {
    let system = demo_validators_upgraded_to_v4(2).await?;

    update_slh_dsa_keys_cmd(&system, 3)
        .assert()
        .failure()
        .stderr(str::contains("demo validator 2").and(str::contains("panicked").not()));

    let events = slh_dsa_key_updates(&system).await?;
    for i in 0..2 {
        assert_derived_key_set(&events, i)?;
    }
    Ok(())
}

/// `num_validators` demo validators registered by `demo stake` on V3, as on water before the
/// upgrade.
async fn demo_validators_staked(num_validators: u16) -> Result<TestSystem> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system
        .cmd(Signer::Mnemonic)
        .env("ESPRESSO_NODE_KEY_MNEMONIC", NODE_KEY_MNEMONIC)
        .args(["demo", "stake", "--num-validators"])
        .arg(num_validators.to_string())
        .assert()
        .success();
    Ok(system)
}

/// `num_validators` demo validators registered on V3, then the stake table upgraded to V4.
async fn demo_validators_upgraded_to_v4(num_validators: u16) -> Result<TestSystem> {
    let mut system = demo_validators_staked(num_validators).await?;
    // `demo stake` sent transactions from the deployer in another process, so the provider's
    // cached nonce is stale.
    system.provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(system.signer.clone()))
        .connect_http(system.rpc_url.clone());
    system.upgrade_to_v4().await?;
    Ok(system)
}

/// `demo update-slh-dsa-keys --num-validators <num_validators>` with the node key mnemonic set.
fn update_slh_dsa_keys_cmd(system: &TestSystem, num_validators: u16) -> Command {
    system
        .cmd(Signer::Mnemonic)
        .env("ESPRESSO_NODE_KEY_MNEMONIC", NODE_KEY_MNEMONIC)
        .args(["demo", "update-slh-dsa-keys", "--num-validators"])
        .arg(num_validators.to_string())
        .into_inner()
}

/// All `SlhDsaKeyUpdated` events of the stake table.
async fn slh_dsa_key_updates(system: &TestSystem) -> Result<Vec<StakeTableV4::SlhDsaKeyUpdated>> {
    Ok(StakeTableV4::new(system.stake_table, &system.provider)
        .SlhDsaKeyUpdated_filter()
        .from_block(0)
        .query()
        .await?
        .into_iter()
        .map(|(event, _)| event)
        .collect())
}

/// `events` hold exactly one update for demo validator `index`, which sets the key its node
/// derives and proves possession for the validator's address.
fn assert_derived_key_set(events: &[StakeTableV4::SlhDsaKeyUpdated], index: u16) -> Result<()> {
    let address = demo_validator_address(index);
    let key = derived_slh_dsa_key(index)?;
    let updates: Vec<_> = events
        .iter()
        .filter(|event| event.validator == address)
        .collect();
    assert_eq!(
        updates.len(),
        1,
        "validator {index} ({address}) must have exactly one update"
    );
    let event = updates[0];
    assert_eq!(
        event.slhDsaVK.as_slice(),
        key.public_key().as_bytes(),
        "validator {index} has the wrong SLH-DSA key"
    );
    assert_eq!(event.authenticate()?, key_bytes(&key));
    Ok(())
}

/// Sets `key` as the SLH-DSA key of demo validator `index`, sent from its own account.
async fn set_slh_dsa_key(system: &TestSystem, index: u16, key: &SlhDsaPrivKey) -> Result<()> {
    let provider = build_provider(
        DEV_MNEMONIC,
        DEMO_VALIDATOR_START_INDEX + u32::from(index),
        system.rpc_url.clone(),
        None,
    );
    let receipt = Transaction::UpdateSlhDsaKey {
        stake_table: system.stake_table,
        slh_dsa: SlhDsaProof::create(provider.default_signer_address(), key)?,
    }
    .send(&provider)
    .await?
    .get_receipt()
    .await?;
    ensure!(
        receipt.status(),
        "updateSlhDsaKey of validator {index} reverted"
    );
    Ok(())
}

/// The Ethereum account of demo validator `index`, as `demo stake` registers it.
fn demo_validator_address(index: u16) -> Address {
    build_signer(DEV_MNEMONIC, DEMO_VALIDATOR_START_INDEX + u32::from(index)).address()
}

/// The SLH-DSA key a node derives from `NODE_KEY_MNEMONIC` for demo validator `index`.
fn derived_slh_dsa_key(index: u16) -> Result<SlhDsaPrivKey> {
    let keyset = KeySet::from_mnemonic(
        NODE_KEY_MNEMONIC.parse()?,
        Some(u64::from(DEMO_VALIDATOR_START_INDEX) + u64::from(index)),
    )?;
    keyset
        .slh_dsa
        .context("the node key mnemonic derives an SLH-DSA key")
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
