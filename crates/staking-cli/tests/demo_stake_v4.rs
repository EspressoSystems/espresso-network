//! `demo stake` (and the deprecated `stake-for-demo`) on StakeTable V4: every demo validator is
//! registered through `registerValidatorV4`, with the SLH-DSA key its node derives.

mod common;

use alloy::{
    primitives::{Address, U256},
    providers::Provider as _,
};
use anyhow::{Context as _, Result};
use assert_cmd::Command;
use common::{Signer, TestSystemExt};
use espresso_contract_deployer::{HttpProviderWithWallet, build_signer};
use espresso_keyset::KeySet;
use hotshot_contract_adapter::{
    sol_types::StakeTableV4,
    stake_table::{SlhDsaKeyBytes, StakeTableContractVersion},
};
use hotshot_types::{
    light_client::{StateKeyPair, StateVerKey},
    slh_dsa::SlhDsaPrivKey,
    x25519,
};
use predicates::{prelude::PredicateBooleanExt as _, str};
use rand::{SeedableRng as _, rngs::StdRng};
use staking_cli::{
    DEMO_VALIDATOR_START_INDEX, DEV_MNEMONIC,
    demo::{CreateTransactionsError, DelegationConfig, StakingKeySet, StakingTransactions},
    deploy::TestSystem,
};

/// The node key mnemonic. It differs from the Ethereum mnemonic `DEV_MNEMONIC`, so a key derived
/// from the wrong mnemonic does not match.
const NODE_KEY_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

const DEMO_STAKE: &[&str] = &["demo", "stake"];
const DEPRECATED_STAKE_FOR_DEMO: &[&str] = &["stake-for-demo"];

/// With the node key mnemonic, `demo stake` registers every demo validator on V4 with the keys its
/// node derives, through `ValidatorRegisteredV4` only, and stakes to it.
#[test_log::test(tokio::test)]
async fn test_demo_stake_v4_registers_node_keys() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;

    demo_stake_cmd(&system, DEMO_STAKE, 2).assert().success();

    let registrations = v4_registrations(&system).await?;
    assert_eq!(registrations.len(), 2, "one V4 registration per validator");
    for index in 0..2 {
        assert_registered_with_node_keys(&registrations, index)?;
    }
    assert_eq!(
        older_registrations(&system).await?,
        0,
        "V4 registers no validator through V1 to V3 registration"
    );
    for index in 0..2 {
        let address = demo_validator_address(index);
        assert!(
            delegated_amount(&system, address).await? > U256::ZERO,
            "validator {index} ({address}) has no stake"
        );
    }
    Ok(())
}

/// Without the node key mnemonic the demo keys come from `ESPRESSO_DEMO_NODE_*_PRIVATE_KEY_N`,
/// which hold no SLH-DSA key: on V4 `demo stake` fails, names the SLH-DSA key and the variable
/// that gives one, and sends nothing.
#[test_log::test(tokio::test)]
async fn test_demo_stake_v4_without_node_key_mnemonic_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let block_before = system.provider.get_block_number().await?;
    let balance_before = system
        .provider
        .get_balance(demo_validator_address(0))
        .await?;

    let mut cmd = demo_stake_cmd(&system, DEMO_STAKE, 2);
    cmd.env_remove("ESPRESSO_NODE_KEY_MNEMONIC");
    let assert = cmd.assert().failure();

    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(!stderr.contains("panicked"), "{stderr}");
    let report = error_report(&stderr);
    assert!(report.contains("SLH-DSA"), "{report}");
    assert!(report.contains("ESPRESSO_NODE_KEY_MNEMONIC"), "{report}");
    assert!(v4_registrations(&system).await?.is_empty());
    assert_eq!(
        system
            .provider
            .get_balance(demo_validator_address(0))
            .await?,
        balance_before,
        "validator 0 was funded before the failure"
    );
    assert_eq!(
        system.provider.get_block_number().await?,
        block_before,
        "a transaction was sent before the failure"
    );
    Ok(())
}

/// The deprecated `stake-for-demo` runs the same code: on V4 it registers through
/// `ValidatorRegisteredV4` with the derived SLH-DSA key.
#[test_log::test(tokio::test)]
async fn test_deprecated_stake_for_demo_v4_registers_node_keys() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;

    demo_stake_cmd(&system, DEPRECATED_STAKE_FOR_DEMO, 1)
        .assert()
        .success();

    let registrations = v4_registrations(&system).await?;
    assert_eq!(registrations.len(), 1);
    assert_registered_with_node_keys(&registrations, 0)?;
    Ok(())
}

/// After `demo stake` on V4, `demo update-slh-dsa-keys` with the same mnemonic finds every key
/// registered already: it succeeds and sends no update.
#[test_log::test(tokio::test)]
async fn test_demo_stake_v4_then_update_slh_dsa_keys_is_noop() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    demo_stake_cmd(&system, DEMO_STAKE, 2).assert().success();

    system
        .cmd(Signer::Mnemonic)
        .env("ESPRESSO_NODE_KEY_MNEMONIC", NODE_KEY_MNEMONIC)
        .args(["demo", "update-slh-dsa-keys", "--num-validators", "2"])
        .assert()
        .success()
        .stderr(str::contains("panicked").not());

    let updates = StakeTableV4::new(system.stake_table, &system.provider)
        .SlhDsaKeyUpdated_filter()
        .from_block(0)
        .query()
        .await?;
    assert!(
        updates.is_empty(),
        "unexpected SLH-DSA key updates: {updates:?}"
    );
    Ok(())
}

/// On V4, `create` refuses a key set without an SLH-DSA key, and names its validator.
#[test_log::test(tokio::test)]
async fn test_create_v4_without_slh_dsa_key_fails() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let mut rng = StdRng::from_seed([42u8; 32]);
    let keys = TestSystem::gen_keys(&mut rng);
    let address = keys.signer.address();

    let result = create(&system, vec![keys]).await;

    assert_missing_slh_dsa_key(result, address);
    Ok(())
}

/// With several key sets, the error names the one without an SLH-DSA key, and nothing is sent.
#[test_log::test(tokio::test)]
async fn test_create_v4_names_validator_without_slh_dsa_key() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let mut rng = StdRng::from_seed([42u8; 32]);
    let with_key = with_slh_dsa_key(TestSystem::gen_keys(&mut rng));
    let without_key = TestSystem::gen_keys(&mut rng);
    let address = without_key.signer.address();
    let block_before = system.provider.get_block_number().await?;

    let result = create(&system, vec![with_key, without_key]).await;

    assert_missing_slh_dsa_key(result, address);
    assert_eq!(system.provider.get_block_number().await?, block_before);
    Ok(())
}

/// On V4, `create` and `apply_all` register each key set through `ValidatorRegisteredV4` with its
/// own SLH-DSA key and Schnorr key.
#[test_log::test(tokio::test)]
async fn test_create_v4_registers_slh_dsa_key() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let mut rng = StdRng::from_seed([42u8; 32]);
    let keys = vec![
        with_slh_dsa_key(TestSystem::gen_keys(&mut rng)),
        with_slh_dsa_key(TestSystem::gen_keys(&mut rng)),
    ];
    let expected: Vec<(Address, StateVerKey, SlhDsaKeyBytes)> = keys
        .iter()
        .map(|keys| {
            let slh_dsa = keys.slh_dsa.as_ref().expect("an SLH-DSA key");
            (
                keys.signer.address(),
                keys.state.ver_key(),
                key_bytes(slh_dsa),
            )
        })
        .collect();

    create(&system, keys)
        .await
        .map_err(anyhow::Error::from)?
        .apply_all()
        .await?;

    let registrations = v4_registrations(&system).await?;
    assert_eq!(registrations.len(), 2, "one V4 registration per key set");
    for (address, schnorr, slh_dsa) in expected {
        let event = only_registration_of(&registrations, address)?;
        assert_eq!(event.authenticate_schnorr()?, schnorr);
        assert_eq!(event.authenticate_slh_dsa()?, slh_dsa);
    }
    assert_eq!(older_registrations(&system).await?, 0);
    Ok(())
}

/// `demo stake` (or the deprecated command) for `num_validators` with the node key mnemonic set.
fn demo_stake_cmd(system: &TestSystem, command: &[&str], num_validators: u16) -> Command {
    system
        .cmd(Signer::Mnemonic)
        .env("ESPRESSO_NODE_KEY_MNEMONIC", NODE_KEY_MNEMONIC)
        .args(command)
        .arg("--num-validators")
        .arg(num_validators.to_string())
        .into_inner()
}

/// `StakingTransactions::create` for `validators`, funded by the deployer.
async fn create(
    system: &TestSystem,
    validators: Vec<StakingKeySet>,
) -> Result<StakingTransactions<HttpProviderWithWallet>, CreateTransactionsError> {
    StakingTransactions::create(
        system.rpc_url.clone(),
        &system.provider,
        system.stake_table,
        validators,
        None,
        DelegationConfig::default(),
    )
    .await
}

fn with_slh_dsa_key(keys: StakingKeySet) -> StakingKeySet {
    StakingKeySet {
        slh_dsa: Some(SlhDsaPrivKey::generate().expect("generate an SLH-DSA key")),
        ..keys
    }
}

fn assert_missing_slh_dsa_key<T>(result: Result<T, CreateTransactionsError>, address: Address) {
    match result {
        Err(CreateTransactionsError::MissingSlhDsaKey { validator }) => {
            assert_eq!(validator, address, "the error names the wrong validator")
        },
        Err(err) => panic!("expected MissingSlhDsaKey for {address}, got {err:?}"),
        Ok(_) => panic!("expected MissingSlhDsaKey for {address}, got Ok"),
    }
}

/// `registrations` hold exactly one registration of demo validator `index`, with the Schnorr,
/// x25519 and SLH-DSA keys its node derives from `NODE_KEY_MNEMONIC`.
fn assert_registered_with_node_keys(
    registrations: &[StakeTableV4::ValidatorRegisteredV4],
    index: u16,
) -> Result<()> {
    let address = demo_validator_address(index);
    let event = only_registration_of(registrations, address)?;
    let keyset = KeySet::from_mnemonic(
        NODE_KEY_MNEMONIC.parse()?,
        Some(u64::from(DEMO_VALIDATOR_START_INDEX) + u64::from(index)),
    )?;
    let slh_dsa = keyset
        .slh_dsa
        .context("the node key mnemonic derives an SLH-DSA key")?;
    let x25519_key: x25519::PublicKey = keyset.x25519.into();

    assert_eq!(
        event.slhDsaVK.as_slice(),
        slh_dsa.public_key().as_bytes(),
        "validator {index} has the wrong SLH-DSA key"
    );
    assert_eq!(event.authenticate_slh_dsa()?, key_bytes(&slh_dsa));
    assert_eq!(
        event.authenticate_schnorr()?,
        StateKeyPair::from_sign_key(keyset.state).ver_key(),
        "validator {index} has the wrong Schnorr key"
    );
    assert_eq!(
        event.x25519Key.0,
        x25519_key.as_bytes(),
        "validator {index} has the wrong x25519 key"
    );
    Ok(())
}

/// The one registration of `address` in `registrations`.
fn only_registration_of(
    registrations: &[StakeTableV4::ValidatorRegisteredV4],
    address: Address,
) -> Result<&StakeTableV4::ValidatorRegisteredV4> {
    let mut matching = registrations
        .iter()
        .filter(|event| event.account == address);
    let event = matching
        .next()
        .with_context(|| format!("{address} is not registered on V4"))?;
    assert!(
        matching.next().is_none(),
        "{address} is registered more than once"
    );
    Ok(event)
}

/// All `ValidatorRegisteredV4` events of the stake table.
async fn v4_registrations(system: &TestSystem) -> Result<Vec<StakeTableV4::ValidatorRegisteredV4>> {
    Ok(StakeTableV4::new(system.stake_table, &system.provider)
        .ValidatorRegisteredV4_filter()
        .from_block(0)
        .query()
        .await?
        .into_iter()
        .map(|(event, _)| event)
        .collect())
}

/// The number of `ValidatorRegistered`, `ValidatorRegisteredV2` and `ValidatorRegisteredV3`
/// events of the stake table.
async fn older_registrations(system: &TestSystem) -> Result<usize> {
    let stake_table = StakeTableV4::new(system.stake_table, &system.provider);
    let v1 = stake_table
        .ValidatorRegistered_filter()
        .from_block(0)
        .query()
        .await?;
    let v2 = stake_table
        .ValidatorRegisteredV2_filter()
        .from_block(0)
        .query()
        .await?;
    let v3 = stake_table
        .ValidatorRegisteredV3_filter()
        .from_block(0)
        .query()
        .await?;
    Ok(v1.len() + v2.len() + v3.len())
}

/// The stake delegated to `validator`.
async fn delegated_amount(system: &TestSystem, validator: Address) -> Result<U256> {
    Ok(StakeTableV4::new(system.stake_table, &system.provider)
        .validators(validator)
        .call()
        .await?
        .delegatedAmount)
}

/// The error report the command printed when it exited, without the log lines before it.
fn error_report(stderr: &str) -> &str {
    let start = stderr
        .match_indices("Error: ")
        .map(|(start, _)| start)
        .find(|&start| start == 0 || stderr.as_bytes()[start - 1] == b'\n')
        .unwrap_or_else(|| panic!("no error report in stderr:\n{stderr}"));
    &stderr[start..]
}

/// The Ethereum account of demo validator `index`, as `demo stake` registers it.
fn demo_validator_address(index: u16) -> Address {
    build_signer(DEV_MNEMONIC, DEMO_VALIDATOR_START_INDEX + u32::from(index)).address()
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
