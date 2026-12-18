//! StakeTable V4 takes an Ed448 key with every SLH-DSA key: `--ed448-private-key` of
//! `register-validator`, `update-consensus-keys` and `update-slh-dsa-key`, the key that
//! `--espresso-mnemonic` derives, and the Ed448 proof the CLI sends for it.

mod common;

use alloy::{
    primitives::{Address, Bytes, FixedBytes},
    sol_types::{SolCall as _, SolValue as _},
};
use anyhow::{Context as _, Result};
use assert_cmd::Command;
use common::{Signer, TestCommand, TestSystemExt, base_cmd};
use espresso_keyset::KeySet;
use hotshot_contract_adapter::{
    sol_types::{StakeTableV3, StakeTableV4},
    stake_table::StakeTableContractVersion,
};
use hotshot_types::{
    ed448::{Ed448PrivKey, Ed448PubKey, Ed448Signature},
    slh_dsa::SlhDsaPrivKey,
};
use predicates::{prelude::PredicateBooleanExt as _, str};
use rand::{SeedableRng as _, rngs::StdRng};
use staking_cli::{DEV_MNEMONIC, demo::StakingKeySet, deploy::TestSystem};

const METADATA_URI: &str = "https://example.com/metadata";
const P2P_ADDR: &str = "127.0.0.1:9123";
const ESPRESSO_KEY_INDEX: u64 = 7;

/// A command that sets both post-quantum keys on StakeTable V4.
#[derive(Clone, Copy, Debug)]
enum V4Command {
    RegisterValidator,
    UpdateConsensusKeys,
    UpdateSlhDsaKey,
}

/// Each command sends the Ed448 key it is given, with a proof that the validator's address signs.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_consensus_keys(V4Command::UpdateConsensusKeys)]
#[case::update_slh_dsa_key(V4Command::UpdateSlhDsaKey)]
#[test_log::test(tokio::test)]
async fn test_v4_command_sends_the_ed448_key_and_its_proof(
    #[case] command: V4Command,
) -> Result<()> {
    let system = v4_system(command).await?;
    let (slh_dsa, ed448) = pq_keys()?;

    v4_cmd(&system, command)?
        .args(pq_key_args(&slh_dsa, &ed448))
        .assert()
        .success();

    let event = only_pq_keys_event(&system, command).await?;
    assert_eq!(event.slh_dsa_vk.as_slice(), slh_dsa.public_key().as_bytes());
    assert_ed448_proof(&event.ed448, &ed448.public_key(), system.deployer_address)
}

/// The event each command prints names the Ed448 key in its tagged base64 form.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_consensus_keys(V4Command::UpdateConsensusKeys)]
#[case::update_slh_dsa_key(V4Command::UpdateSlhDsaKey)]
#[test_log::test(tokio::test)]
async fn test_v4_command_output_names_the_ed448_key(#[case] command: V4Command) -> Result<()> {
    let system = v4_system(command).await?;
    let (slh_dsa, ed448) = pq_keys()?;

    let output = v4_cmd(&system, command)?
        .args(pq_key_args(&slh_dsa, &ed448))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let stdout = String::from_utf8(output)?;
    let line = event_line(&stdout, command)?;
    let key = ed448.public_key().to_string();
    assert!(key.starts_with("ED448_VER_KEY~"), "{key}");
    assert!(line.contains(&key), "no {key} in:\n{line}");
    Ok(())
}

/// With `--espresso-mnemonic` the command sends both post-quantum keys that `espresso-node`
/// derives from the mnemonic, and the Ed448 proof signs the validator's address.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_slh_dsa_key(V4Command::UpdateSlhDsaKey)]
#[test_log::test(tokio::test)]
async fn test_v4_command_with_espresso_mnemonic_sends_the_derived_ed448_key(
    #[case] command: V4Command,
) -> Result<()> {
    let system = v4_system(command).await?;

    mnemonic_cmd(&system, command)?.assert().success();

    let keys = KeySet::from_mnemonic(DEV_MNEMONIC.parse()?, Some(ESPRESSO_KEY_INDEX))?;
    let slh_dsa = keys
        .slh_dsa
        .context("the mnemonic derives an SLH-DSA key")?;
    let ed448 = keys.ed448.context("the mnemonic derives an Ed448 key")?;
    let event = only_pq_keys_event(&system, command).await?;
    assert_eq!(event.slh_dsa_vk.as_slice(), slh_dsa.public_key().as_bytes());
    assert_ed448_proof(&event.ed448, &ed448.public_key(), system.deployer_address)
}

/// `update-slh-dsa-key` sets both keys, so a new SLH-DSA key with the validator's current Ed448
/// key fails with the contract's error, and the first keys stay.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_reusing_the_current_ed448_key_fails() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (first_slh_dsa, ed448) = pq_keys()?;
    update_slh_dsa_key_cmd(&system)
        .args(pq_key_args(&first_slh_dsa, &ed448))
        .assert()
        .success();
    let second_slh_dsa = SlhDsaPrivKey::generate()?;

    let cmd = update_slh_dsa_key_cmd(&system).args(pq_key_args(&second_slh_dsa, &ed448));

    assert_fails_with(cmd, "Ed448KeyAlreadyUsed");
    let event = only_pq_keys_event(&system, V4Command::UpdateSlhDsaKey).await?;
    assert_eq!(
        event.slh_dsa_vk.as_slice(),
        first_slh_dsa.public_key().as_bytes()
    );
    Ok(())
}

/// How a bad Ed448 key reaches the CLI.
#[derive(Clone, Copy, Debug)]
enum BadEd448Key {
    /// An Ed448 key with one character changed, as `--ed448-private-key`.
    CorruptedFlag,
    /// The same, in `ED448_PRIVATE_KEY`.
    CorruptedEnv,
    /// A BLS private key as `--ed448-private-key`.
    BlsKeyFlag,
}

/// A bad Ed448 private key is rejected as a bad `--ed448-private-key`, and the error does not
/// show the secret.
#[rstest::rstest]
#[case::corrupted_flag(BadEd448Key::CorruptedFlag)]
#[case::corrupted_env(BadEd448Key::CorruptedEnv)]
#[case::bls_key_flag(BadEd448Key::BlsKeyFlag)]
#[test_log::test(tokio::test)]
async fn test_bad_ed448_key_is_rejected_without_echo(#[case] bad: BadEd448Key) -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let (slh_dsa, ed448) = pq_keys()?;
    let slh_dsa_arg = slh_dsa.to_tagged_base64().to_string();
    let corrupted = corrupt_middle_char(&ed448.to_tagged_base64().to_string());

    let cmd = update_slh_dsa_key_cmd(&system);
    let (cmd, key_arg) = match bad {
        BadEd448Key::CorruptedFlag => (
            cmd.args(["--slh-dsa-private-key", &slh_dsa_arg])
                .args(["--ed448-private-key", &corrupted]),
            corrupted,
        ),
        BadEd448Key::CorruptedEnv => (
            cmd.env("SLH_DSA_PRIVATE_KEY", &slh_dsa_arg)
                .env("ED448_PRIVATE_KEY", &corrupted),
            corrupted,
        ),
        BadEd448Key::BlsKeyFlag => {
            let bls_key = system.bls_private_key_str()?;
            (
                cmd.args(["--slh-dsa-private-key", &slh_dsa_arg])
                    .args(["--ed448-private-key", &bls_key]),
                bls_key,
            )
        },
    };

    assert_fails_without_echo(cmd, &key_arg);
    Ok(())
}

/// A V3 stake table takes no post-quantum key: the command fails, names the deployed version, and
/// changes nothing.
#[rstest::rstest]
#[case::register_validator(V4Command::RegisterValidator)]
#[case::update_consensus_keys(V4Command::UpdateConsensusKeys)]
#[test_log::test(tokio::test)]
async fn test_pq_keys_on_v3_fail_naming_the_version(#[case] command: V4Command) -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    let (slh_dsa, ed448) = pq_keys()?;
    let cmd = match command {
        V4Command::RegisterValidator => system
            .cmd(Signer::Mnemonic)
            .arg("register-validator")
            .with_keys()
            .args(["--commission", "12.34", "--metadata-uri", METADATA_URI])
            .arg("--skip-metadata-validation"),
        V4Command::UpdateConsensusKeys => {
            system.register_validator().await?;
            let new_keys = TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]));
            update_consensus_keys_cmd(&system, &new_keys)?
        },
        V4Command::UpdateSlhDsaKey => anyhow::bail!("update-slh-dsa-key checks the version itself"),
    };

    assert_fails_with(cmd.args(pq_key_args(&slh_dsa, &ed448)), "V3");

    let stake_table = StakeTableV3::new(system.stake_table, &system.provider);
    let registered = stake_table
        .ValidatorRegisteredV3_filter()
        .from_block(0)
        .query()
        .await?;
    let updated = stake_table
        .ConsensusKeysUpdatedV2_filter()
        .from_block(0)
        .query()
        .await?;
    match command {
        V4Command::RegisterValidator => assert!(registered.is_empty(), "{registered:?}"),
        _ => assert!(updated.is_empty(), "{updated:?}"),
    }
    Ok(())
}

/// `update-slh-dsa-key --export-calldata` prints the four-argument `updateSlhDsaKey` call, whose
/// Ed448 key is the one given and whose Ed448 proof signs `--sender-address`.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_export_calldata_carries_the_ed448_key_and_proof() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V4).await?;
    let sender = Address::random();
    let (slh_dsa, ed448) = pq_keys()?;

    let calldata = export_calldata_cmd(&system, sender, Some("json"))
        .arg("update-slh-dsa-key")
        .args(pq_key_args(&slh_dsa, &ed448))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let safe_batch = export_calldata_cmd(&system, sender, None)
        .arg("update-slh-dsa-key")
        .args(pq_key_args(&slh_dsa, &ed448))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let json: serde_json::Value = serde_json::from_slice(&calldata)?;
    let data: Bytes = json["data"].as_str().context("no `data`")?.parse()?;
    let call = StakeTableV4::updateSlhDsaKeyCall::abi_decode(&data)?;
    let proof = Ed448Proof {
        ed448_vk: call.ed448VK,
        ed448_sig: call.ed448Sig,
    };
    assert_ed448_proof(&proof, &ed448.public_key(), sender)?;
    assert_safe_update_slh_dsa_key(&safe_batch, &ed448.public_key(), sender)
}

/// `espresso-node` takes `ESPRESSO_NODE_PRIVATE_ED448_KEY` over the key its mnemonic derives, so
/// `update-slh-dsa-key` with the mnemonic refuses to run while the variable is set: it names the
/// variable, does not show the value, and sets no key.
#[test_log::test(tokio::test)]
async fn test_update_slh_dsa_key_with_espresso_mnemonic_rejects_node_ed448_key() -> Result<()> {
    let system = registered_validator_upgraded_to_v4().await?;
    let value = "ED448_SIGNING_KEY~AAAA";

    update_slh_dsa_key_cmd(&system)
        .env("ESPRESSO_NODE_PRIVATE_ED448_KEY", value)
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .assert()
        .failure()
        .stderr(
            str::contains("ESPRESSO_NODE_PRIVATE_ED448_KEY")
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

/// The Ed448 key and proof that a StakeTableV4 event or call carries.
struct Ed448Proof {
    ed448_vk: Bytes,
    ed448_sig: Bytes,
}

/// The post-quantum keys that a StakeTableV4 event carries.
struct PqKeysEvent {
    slh_dsa_vk: FixedBytes<32>,
    ed448: Ed448Proof,
}

/// The carried key is `expected`, and its signature verifies over `signer` and no other address.
fn assert_ed448_proof(proof: &Ed448Proof, expected: &Ed448PubKey, signer: Address) -> Result<()> {
    let key = Ed448PubKey::try_from(proof.ed448_vk.as_ref())?;
    assert_eq!(key, *expected);
    let signature = Ed448Signature::try_from(proof.ed448_sig.as_ref())?;
    key.verify(&signer.abi_encode(), &signature)?;
    assert!(
        key.verify(&Address::random().abi_encode(), &signature)
            .is_err()
    );
    Ok(())
}

/// The Safe Transaction Builder batch names `updateSlhDsaKey` with its four arguments, the
/// Ed448 key `expected`, and an Ed448 proof that signs `signer`. Its description names the key in
/// its tagged base64 form.
fn assert_safe_update_slh_dsa_key(
    stdout: &[u8],
    expected: &Ed448PubKey,
    signer: Address,
) -> Result<()> {
    let batch: serde_json::Value = serde_json::from_slice(stdout)?;
    let description = batch["meta"]["description"]
        .as_str()
        .context("no `description`")?;
    assert!(
        description.contains(&expected.to_string()),
        "no {expected} in: {description}"
    );
    let transaction = &batch["transactions"][0];
    let method = &transaction["contractMethod"];
    assert_eq!(method["name"], "updateSlhDsaKey", "{batch}");
    let inputs: Vec<(&str, &str)> = method["inputs"]
        .as_array()
        .context("no `inputs`")?
        .iter()
        .map(|input| {
            (
                input["name"].as_str().unwrap_or_default(),
                input["type"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        inputs,
        [
            ("slhDsaVK", "bytes32"),
            ("slhDsaSig", "bytes"),
            ("ed448VK", "bytes"),
            ("ed448Sig", "bytes"),
        ]
    );
    let values = &transaction["contractInputsValues"];
    let value = |name: &str| -> Result<Bytes> {
        Ok(values[name]
            .as_str()
            .with_context(|| format!("no `{name}` in {values}"))?
            .parse()?)
    };
    let proof = Ed448Proof {
        ed448_vk: value("ed448VK")?,
        ed448_sig: value("ed448Sig")?,
    };
    assert_ed448_proof(&proof, expected, signer)
}

/// The keys `pq_key_args` passes: a new SLH-DSA key and a new Ed448 key.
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

/// A stake table that `command` can run on: V4 with no validator for `register-validator`,
/// otherwise a validator registered on V3 and the stake table upgraded to V4.
async fn v4_system(command: V4Command) -> Result<TestSystem> {
    match command {
        V4Command::RegisterValidator => {
            TestSystem::deploy_version(StakeTableContractVersion::V4).await
        },
        V4Command::UpdateConsensusKeys | V4Command::UpdateSlhDsaKey => {
            registered_validator_upgraded_to_v4().await
        },
    }
}

/// `command` from the wallet with every argument but the post-quantum keys. A key update keeps the
/// registered BLS key, which StakeTable V4 cannot change.
fn v4_cmd(system: &TestSystem, command: V4Command) -> Result<TestCommand<'_>> {
    match command {
        V4Command::RegisterValidator => Ok(register_validator_v4_cmd(system)),
        V4Command::UpdateConsensusKeys => {
            let new_keys = StakingKeySet {
                bls: system.bls_key_pair.clone(),
                ..TestSystem::gen_keys(&mut StdRng::from_seed([43u8; 32]))
            };
            update_consensus_keys_cmd(system, &new_keys)
        },
        V4Command::UpdateSlhDsaKey => Ok(update_slh_dsa_key_cmd(system)),
    }
}

/// `command` from the wallet with the keys from `--espresso-mnemonic` at `ESPRESSO_KEY_INDEX`.
fn mnemonic_cmd(system: &TestSystem, command: V4Command) -> Result<TestCommand<'_>> {
    let cmd = match command {
        V4Command::RegisterValidator => system
            .cmd(Signer::Mnemonic)
            .arg("register-validator")
            .args(["--commission", "12.34", "--no-metadata-uri"])
            .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"]),
        V4Command::UpdateSlhDsaKey => update_slh_dsa_key_cmd(system),
        V4Command::UpdateConsensusKeys => {
            anyhow::bail!("the mnemonic derives a BLS key other than the registered one")
        },
    };
    Ok(cmd
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()]))
}

/// The keys of the only event of `command` that the stake table emitted, which the wallet's
/// account sent.
async fn only_pq_keys_event(system: &TestSystem, command: V4Command) -> Result<PqKeysEvent> {
    let stake_table = StakeTableV4::new(system.stake_table, &system.provider);
    let (account, event) = match command {
        V4Command::RegisterValidator => {
            let event = only(
                stake_table
                    .ValidatorRegisteredV4_filter()
                    .from_block(0)
                    .query()
                    .await?,
            )?;
            (
                event.account,
                (event.slhDsaVK, event.ed448VK, event.ed448Sig),
            )
        },
        V4Command::UpdateConsensusKeys => {
            let event = only(
                stake_table
                    .ConsensusKeysUpdatedV4_filter()
                    .from_block(0)
                    .query()
                    .await?,
            )?;
            (
                event.account,
                (event.slhDsaVK, event.ed448VK, event.ed448Sig),
            )
        },
        V4Command::UpdateSlhDsaKey => {
            let event = only(
                stake_table
                    .SlhDsaKeyUpdated_filter()
                    .from_block(0)
                    .query()
                    .await?,
            )?;
            (
                event.validator,
                (event.slhDsaVK, event.ed448VK, event.ed448Sig),
            )
        },
    };
    assert_eq!(account, system.deployer_address);
    let (slh_dsa_vk, ed448_vk, ed448_sig) = event;
    Ok(PqKeysEvent {
        slh_dsa_vk,
        ed448: Ed448Proof {
            ed448_vk,
            ed448_sig,
        },
    })
}

/// The only event of `events`.
fn only<E: std::fmt::Debug, L>(events: Vec<(E, L)>) -> Result<E> {
    let mut events = events.into_iter().map(|(event, _)| event);
    let event = events.next().context("no event")?;
    let rest: Vec<_> = events.collect();
    assert!(rest.is_empty(), "more than one event: {rest:?}");
    Ok(event)
}

/// The line of `stdout` that shows the event of `command`.
fn event_line(stdout: &str, command: V4Command) -> Result<&str> {
    let name = match command {
        V4Command::RegisterValidator => "ValidatorRegisteredV4",
        V4Command::UpdateConsensusKeys => "ConsensusKeysUpdatedV4",
        V4Command::UpdateSlhDsaKey => "SlhDsaKeyUpdated",
    };
    stdout
        .lines()
        .find(|line| line.starts_with(&format!("event: {name} ")))
        .with_context(|| format!("no {name} event in:\n{stdout}"))
}

/// A validator registered on V3, then the stake table upgraded to V4, as on a running network.
async fn registered_validator_upgraded_to_v4() -> Result<TestSystem> {
    let mut system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.upgrade_to_v4().await?;
    Ok(system)
}

/// `register-validator` on a V4 stake table with all arguments but the post-quantum keys.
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
        .args(["--commission", "12.34", "--metadata-uri", METADATA_URI])
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .args(["--p2p-addr", P2P_ADDR, "--skip-reachability-check"])
}

/// `update-consensus-keys` to `keys`, without the post-quantum keys.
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

/// `update-slh-dsa-key` from the wallet, without the keys.
fn update_slh_dsa_key_cmd(system: &TestSystem) -> TestCommand<'_> {
    system.cmd(Signer::Mnemonic).arg("update-slh-dsa-key")
}

/// Calldata export for `sender`, without simulation, in `format` (the Safe Transaction Builder
/// batch when `None`).
fn export_calldata_cmd(system: &TestSystem, sender: Address, format: Option<&str>) -> Command {
    let mut cmd = base_cmd();
    cmd.arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--sender-address")
        .arg(sender.to_string())
        .arg("--skip-simulation");
    if let Some(format) = format {
        cmd.args(["--format", format]);
    }
    cmd
}

/// The command fails with an error that contains `needle`, and does not panic.
fn assert_fails_with(cmd: TestCommand<'_>, needle: &str) {
    cmd.assert()
        .failure()
        .stderr(str::contains(needle).and(str::contains("panicked").not()));
}

/// The command fails on `--ed448-private-key`, and stderr shows no part of the key after its tag.
fn assert_fails_without_echo(cmd: TestCommand<'_>, key_arg: &str) {
    let (_, secret) = key_arg.split_once('~').expect("a tagged base64 key");
    cmd.assert().failure().stderr(
        str::contains("--ed448-private-key")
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
