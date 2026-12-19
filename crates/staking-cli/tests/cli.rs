use std::{collections::HashMap, time::Duration};

use alloy::{
    primitives::{
        Address, U256,
        utils::{format_ether, parse_ether},
    },
    providers::Provider as _,
};
use anyhow::{Context as _, Result};
use common::{MetadataCommand, Signer, TestSystemExt, base_cmd};
use espresso_contract_deployer::build_signer;
use espresso_keyset::KeySet;
use espresso_types::{
    L1Client,
    v0_3::{Fetcher, RegisteredValidator},
};
use hotshot_contract_adapter::{
    sol_types::{StakeTableV3, StakeTableV4},
    stake_table::StakeTableContractVersion,
};
use hotshot_types::{
    addr::NetAddr,
    ed448::Ed448PrivKey,
    light_client::StateKeyPair,
    signature_key::BLSPubKey,
    slh_dsa::{SlhDsaPrivKey, SlhDsaPubKey},
    x25519,
};
use predicates::{prelude::PredicateBooleanExt, str};
use rand::{SeedableRng as _, rngs::StdRng};
use serde::Deserialize;
use staking_cli::{
    DEMO_VALIDATOR_START_INDEX, DEV_MNEMONIC, NodeSignatures,
    demo::DelegationConfig,
    deploy::{self, TestSystem},
    fetch_metadata,
};
use test_server::serve_on_random_port;
use url::Url;
use warp::Filter as _;

#[derive(Deserialize)]
struct TestConfig {
    rpc_url: Url,
    stake_table_address: Address,
    espresso_url: Option<Url>,
    signer: TestSignerConfig,
}

#[derive(Deserialize)]
struct TestSignerConfig {
    mnemonic: Option<String>,
    private_key: Option<String>,
    account_index: Option<u32>,
    #[serde(default)]
    ledger: bool,
}

mod common;

#[rstest_reuse::template]
#[rstest::rstest]
#[case::v1(StakeTableContractVersion::V1)]
#[case::v2(StakeTableContractVersion::V2)]
#[case::v3(StakeTableContractVersion::V3)]
#[case::v4(StakeTableContractVersion::V4)]
#[tokio::test(flavor = "multi_thread")]
async fn stake_table_versions(#[case] _version: StakeTableContractVersion) {}

const TEST_PRIVATE_KEY: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";

#[test_log::test]
fn test_cli_version() -> Result<()> {
    base_cmd().arg("version").assert().success();
    Ok(())
}

#[rstest::rstest]
#[case::account(&["account"])]
#[case::register_validator(&["register-validator", "--node-signatures", "/dev/null", "--commission", "10", "--metadata-uri", "http://x", "--skip-metadata-validation"])]
#[case::update_consensus_keys(&["update-consensus-keys", "--node-signatures", "/dev/null"])]
#[case::deregister_validator(&["deregister-validator"])]
#[case::update_commission(&["update-commission", "--new-commission", "10"])]
#[case::update_metadata_uri(&["update-metadata-uri", "--metadata-uri", "http://x", "--skip-metadata-validation"])]
#[case::approve(&["approve", "--amount", "100"])]
#[case::delegate(&["delegate", "--validator-address", "0x1111111111111111111111111111111111111111", "--amount", "100"])]
#[case::undelegate(&["undelegate", "--validator-address", "0x1111111111111111111111111111111111111111", "--amount", "100"])]
#[case::claim_withdrawal(&["claim-withdrawal", "--validator-address", "0x1111111111111111111111111111111111111111"])]
#[case::claim_validator_exit(&["claim-validator-exit", "--validator-address", "0x1111111111111111111111111111111111111111"])]
#[case::claim_rewards(&["--espresso-url", "http://localhost:1", "claim-rewards"])]
#[case::transfer(&["transfer", "--amount", "100", "--to", "0x1111111111111111111111111111111111111111"])]
#[case::update_network_config(&["update-network-config", "--x25519-key", "X25519_PK~01L0Noh7twqDRjw9QTuv3HOjsUMB_5HaV9nCSlbzEyXL", "--p2p-addr", "127.0.0.1:8080"])]
#[case::update_x25519_key(&["update-x25519-key", "--x25519-key", "X25519_PK~01L0Noh7twqDRjw9QTuv3HOjsUMB_5HaV9nCSlbzEyXL"])]
#[case::update_p2p_addr(&["update-p2p-addr", "--p2p-addr", "127.0.0.1:8080"])]
#[test_log::test(tokio::test)]
async fn test_cli_missing_signer_error(#[case] args: &[&str]) -> Result<()> {
    let system = deploy::TestSystem::deploy_version(StakeTableContractVersion::V2).await?;
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .args(args)
        .assert()
        .failure()
        .stderr(str::contains("--mnemonic, --private-key, or --ledger"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_private_key_without_account_index() -> Result<()> {
    let system = deploy::TestSystem::deploy().await?;
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--private-key")
        .arg(TEST_PRIVATE_KEY)
        .arg("account")
        .assert()
        .success();

    Ok(())
}

#[test_log::test]
fn test_cli_create_and_remove_config_file_mnemonic() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    let mnemonic = DEV_MNEMONIC.to_string();

    assert!(!config_path.exists());

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "decaf"])
        .args(["--mnemonic", &mnemonic])
        .args(["--account-index", "123"])
        .assert()
        .success();

    assert!(config_path.exists());

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert_eq!(config.signer.mnemonic.as_deref(), Some(mnemonic.as_str()));
    assert_eq!(config.signer.account_index, Some(123));
    assert!(!config.signer.ledger);

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("purge")
        .arg("--force")
        .assert()
        .success();

    assert!(!config_path.exists());

    Ok(())
}

#[test_log::test]
fn test_cli_create_file_ledger() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");

    assert!(!config_path.exists());

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "decaf"])
        .arg("--ledger")
        .args(["--account-index", "42"])
        .assert()
        .success();

    assert!(config_path.exists());

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert!(config.signer.ledger);
    assert_eq!(config.signer.account_index, Some(42));

    Ok(())
}

/// --no-config takes precedence over -c: config file mnemonic is not loaded
#[test_log::test]
fn test_no_config_skips_config_file() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
rpc_url = "http://localhost:8545"
stake_table_address = "0x0000000000000000000000000000000000000001"

[signer]
mnemonic = "{}"
account_index = 0
ledger = false
"#,
            staking_cli::DEV_MNEMONIC,
        ),
    )?;

    // With -c, the config is loaded and `account` prints the derived address
    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("account")
        .assert()
        .success()
        .stdout(str::contains("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"));

    // With --no-config, the mnemonic from the config file is not loaded
    base_cmd()
        .arg("--no-config")
        .arg("-c")
        .arg(&config_path)
        .arg("--stake-table-address")
        .arg("0x0000000000000000000000000000000000000001")
        .arg("account")
        .assert()
        .failure()
        .stderr(str::contains("--mnemonic, --private-key, or --ledger"));

    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ExecutionMode {
    Simulate,
    Execute,
}

#[test_log::test(rstest::rstest)]
#[case::simulate(ExecutionMode::Simulate)]
#[case::execute(ExecutionMode::Execute)]
#[tokio::test]
async fn test_cli_transfer_error_decoding(#[case] mode: ExecutionMode) -> Result<()> {
    let system = TestSystem::deploy().await?;

    let cmd = match mode {
        ExecutionMode::Simulate => system.export_calldata_cmd(),
        ExecutionMode::Execute => system.cmd(Signer::Mnemonic),
    };

    cmd.arg("transfer")
        .arg("--to")
        .arg("0x1111111111111111111111111111111111111111")
        .arg("--amount")
        .arg("1000000000000")
        .assert()
        .failure()
        .stderr(str::contains("ERC20InsufficientBalance"));
    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::simulate(ExecutionMode::Simulate)]
#[case::execute(ExecutionMode::Execute)]
#[tokio::test]
async fn test_cli_delegate_error_decoding(#[case] mode: ExecutionMode) -> Result<()> {
    let system = TestSystem::deploy().await?;

    let cmd = match mode {
        ExecutionMode::Simulate => system.export_calldata_cmd(),
        ExecutionMode::Execute => system.cmd(Signer::Mnemonic),
    };

    cmd.arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("100")
        .assert()
        .failure()
        .stderr(str::contains("ValidatorInactive"));
    Ok(())
}

#[test_log::test(rstest::rstest)]
#[tokio::test]
async fn test_cli_register_validator(
    #[values(
        StakeTableContractVersion::V1,
        StakeTableContractVersion::V2,
        StakeTableContractVersion::V3
    )]
    version: StakeTableContractVersion,
    #[values(Signer::Mnemonic, Signer::BrokeMnemonic)] signer: Signer,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let cmd = system
        .cmd(signer)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg("https://example.com/metadata")
        .arg("--skip-metadata-validation");

    match signer {
        Signer::Mnemonic => {
            cmd.assert()
                .success()
                .stdout(str::contains("ValidatorRegistered"));
        },
        Signer::BrokeMnemonic => {
            cmd.assert()
                .failure()
                .stderr(str::contains("zero Ethereum balance"));
        },
        Signer::Ledger | Signer::PrivateKey => unreachable!(),
    };

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_register_validator_with_no_metadata_uri() -> Result<()> {
    let system = TestSystem::deploy().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--no-metadata-uri")
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::empty("", "relative URL without a base")]
#[case::too_long(&format!("https://example.com/{}", "a".repeat(2030)), "metadata URI cannot exceed 2048 bytes")]
#[tokio::test]
async fn test_cli_register_validator_metadata_uri_validation(
    #[case] uri: &str,
    #[case] expected_error: &str,
) -> Result<()> {
    let system = TestSystem::deploy().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg(uri)
        .assert()
        .failure()
        .stderr(str::contains(expected_error));

    Ok(())
}

// Metadata format for parametrized tests
#[derive(Clone, Copy, Debug)]
enum MetadataFormat {
    Json,
    OpenMetrics,
}

// Content-Type header values for testing wrong content-type scenarios
#[derive(Clone, Copy, Debug)]
enum ContentType {
    Json,       // application/json (correct for JSON)
    Text,       // text/plain (GitHub raw, wrong for JSON)
    Empty,      // empty string
    Unexpected, // completely unexpected/unusual content-type
}

impl ContentType {
    fn as_str(&self) -> &'static str {
        match self {
            ContentType::Json => "application/json",
            ContentType::Text => "text/plain",
            ContentType::Empty => "",
            ContentType::Unexpected => "application/x-unexpected-type; charset=unknown",
        }
    }
}

struct MetadataServer {
    base: Url,
}

impl MetadataServer {
    fn url(&self) -> String {
        self.base.join("metadata").unwrap().to_string()
    }
}

struct MetadataServerBuilder {
    pub_key: BLSPubKey,
    format: MetadataFormat,
    content_type: Option<ContentType>,
    name: String,
}

impl MetadataServerBuilder {
    fn new(pub_key: BLSPubKey) -> Self {
        Self {
            pub_key,
            format: MetadataFormat::Json,
            content_type: None,
            name: "Test Validator".to_string(),
        }
    }

    fn format(mut self, format: MetadataFormat) -> Self {
        self.format = format;
        self
    }

    fn content_type(mut self, content_type: ContentType) -> Self {
        self.content_type = Some(content_type);
        self
    }

    #[allow(dead_code)]
    fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    async fn start(self) -> MetadataServer {
        let content_type = self.content_type.unwrap_or(match self.format {
            MetadataFormat::Json => ContentType::Json,
            MetadataFormat::OpenMetrics => ContentType::Text,
        });

        let base = match self.format {
            MetadataFormat::Json => {
                let metadata_json = serde_json::json!({
                    "pub_key": self.pub_key.to_string(),
                    "name": self.name
                });
                let json_body = serde_json::to_string(&metadata_json).unwrap();

                let route = warp::path("metadata").map(move || {
                    warp::reply::with_header(
                        json_body.clone(),
                        "content-type",
                        content_type.as_str(),
                    )
                });

                serve_on_random_port(route).await
            },
            MetadataFormat::OpenMetrics => {
                let metrics_body = format!(
                    r#"# HELP consensus_node node
# TYPE consensus_node gauge
consensus_node{{key="{}"}} 1
# HELP consensus_node_identity_general node_identity_general
# TYPE consensus_node_identity_general gauge
consensus_node_identity_general{{name="{}"}} 1
"#,
                    self.pub_key, self.name
                );

                let route = warp::path("metadata").map(move || {
                    warp::reply::with_header(
                        metrics_body.clone(),
                        "content-type",
                        content_type.as_str(),
                    )
                });

                serve_on_random_port(route).await
            },
        };

        MetadataServer { base }
    }
}

#[test_log::test(rstest::rstest)]
#[case::json(MetadataFormat::Json)]
#[case::openmetrics(MetadataFormat::OpenMetrics)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_register_validator_metadata_validation_success(
    #[case] format: MetadataFormat,
) -> Result<()> {
    let system = TestSystem::deploy().await?;
    let bls_vk = BLSPubKey::from(system.bls_key_pair.ver_key());
    let server = MetadataServerBuilder::new(bls_vk)
        .format(format)
        .start()
        .await;

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("5.00")
        .arg("--metadata-uri")
        .arg(server.url())
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::json(MetadataFormat::Json)]
#[case::openmetrics(MetadataFormat::OpenMetrics)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_register_validator_metadata_validation_wrong_pub_key(
    #[case] format: MetadataFormat,
) -> Result<()> {
    let system = TestSystem::deploy().await?;

    let mut rng = StdRng::from_seed([99u8; 32]);
    let different_keys = TestSystem::gen_keys(&mut rng);
    let different_bls_vk = BLSPubKey::from(different_keys.bls.ver_key());
    let server = MetadataServerBuilder::new(different_bls_vk)
        .format(format)
        .start()
        .await;

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("5.00")
        .arg("--metadata-uri")
        .arg(server.url())
        .assert()
        .failure()
        .stderr(str::contains("pub_key mismatch"));

    Ok(())
}

/// Integration test against real mainnet node.
/// Ignored by default since it requires network access.
/// Run with: cargo test -p staking-cli --features testing test_real_mainnet_node_metadata -- --ignored
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore]
async fn test_real_mainnet_node_metadata() -> Result<()> {
    let metrics_url = "https://query-0.main.net.espresso.network/status/metrics";
    let parsed_url = Url::parse(metrics_url)?;

    // Fetch and parse the metrics to get the pub_key
    let metadata = fetch_metadata(&parsed_url).await?;
    let pub_key = metadata.pub_key.to_string();

    // Now test that update-metadata-uri validation works with this real endpoint
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    // Validation should succeed: the pub_key from the metrics matches what we provide
    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(metrics_url)
        .arg("--consensus-public-key")
        .arg(&pub_key)
        .assert()
        .success()
        .stdout(str::contains("MetadataUriUpdated"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_register_validator_skip_metadata_validation() -> Result<()> {
    let system = TestSystem::deploy().await?;

    let mut rng = StdRng::from_seed([99u8; 32]);
    let different_keys = TestSystem::gen_keys(&mut rng);
    let different_bls_vk = BLSPubKey::from(different_keys.bls.ver_key());
    let server = MetadataServerBuilder::new(different_bls_vk).start().await;

    let metadata_uri = server.url();

    // With --skip-metadata-validation, should succeed even with wrong pub_key
    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("5.00")
        .arg("--metadata-uri")
        .arg(&metadata_uri)
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_update_consensus_keys(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    let mut rng = StdRng::from_seed([43u8; 32]);
    let new_keys = TestSystem::gen_keys(&mut rng);

    let (bls_key, slh_dsa_args, expected_event) = match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => (
            new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string(),
            vec![],
            "ConsensusKeysUpdated",
        ),
        // V4 cannot change the BLS key, and rotates the SLH-DSA and Ed448 keys with the Schnorr
        // key.
        StakeTableContractVersion::V4 => (
            system.bls_private_key_str()?,
            vec![
                "--slh-dsa-private-key".to_string(),
                new_slh_dsa_key_str()?,
                "--ed448-private-key".to_string(),
                new_ed448_key_str()?,
            ],
            "ConsensusKeysUpdatedV4",
        ),
    };
    system
        .cmd(Signer::Mnemonic)
        .arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(bls_key)
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .args(slh_dsa_args)
        .assert()
        .success()
        .stdout(str::contains(expected_event));
    Ok(())
}

/// A new SLH-DSA key, in the form `--slh-dsa-private-key` takes.
fn new_slh_dsa_key_str() -> Result<String> {
    Ok(SlhDsaPrivKey::generate()?.to_tagged_base64().to_string())
}

/// A new Ed448 key, in the form `--ed448-private-key` takes.
fn new_ed448_key_str() -> Result<String> {
    Ok(Ed448PrivKey::generate()?.to_tagged_base64().to_string())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_commission() -> Result<()> {
    // Only test on V2 since V1 doesn't support commission updates
    let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;
    system.register_validator().await?;

    let new_commission = "8.5".try_into()?;
    assert_ne!(system.fetch_commission().await?, new_commission);

    system
        .cmd(Signer::Mnemonic)
        .arg("update-commission")
        .arg("--new-commission")
        .arg("8.5")
        .assert()
        .success()
        .stdout(str::contains("CommissionUpdated"));
    assert_eq!(system.fetch_commission().await?, new_commission);

    Ok(())
}

#[rstest::rstest]
#[case(StakeTableContractVersion::V2)]
#[case(StakeTableContractVersion::V3)]
#[test_log::test(tokio::test)]
async fn test_cli_increase_commission_too_soon(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    // V1 doesn't support commission updates, so it is not covered here.
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    let old_commission = system.fetch_commission().await?;
    let basis_point = 1u64.try_into()?;
    let first_update = old_commission + basis_point;
    system
        .cmd(Signer::Mnemonic)
        .arg("update-commission")
        .arg("--new-commission")
        .arg(first_update.to_string())
        .assert()
        .success()
        .stdout(str::contains("CommissionUpdated"));
    assert_eq!(system.fetch_commission().await?, first_update);

    let interval = system.get_min_commission_increase_interval().await?;
    // Warp to just before the end of the delay
    system.anvil_increase_time(interval - U256::from(5)).await?;

    let second_update = first_update + basis_point;
    system
        .cmd(Signer::Mnemonic)
        .arg("update-commission")
        .arg("--new-commission")
        .arg(second_update.to_string())
        .assert()
        .failure()
        .stderr(str::contains("TooSoon"));
    assert_eq!(system.fetch_commission().await?, first_update);

    system.anvil_increase_time(U256::from(5)).await?;
    system
        .cmd(Signer::Mnemonic)
        .arg("update-commission")
        .arg("--new-commission")
        .arg(second_update.to_string())
        .assert()
        .success()
        .stdout(str::contains("CommissionUpdated"));
    assert_eq!(system.fetch_commission().await?, second_update);

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_delegate(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("123")
        .assert()
        .success()
        .stdout(str::contains("Delegated"));
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_deregister_validator(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("deregister-validator")
        .assert()
        .success()
        .stdout(str::contains("ValidatorExit"));
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_undelegate(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;
    let amount = "123";
    system.delegate(parse_ether(amount)?).await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("undelegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg(amount)
        .assert()
        .success()
        .stdout(str::contains("Undelegated"));
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_claim_withdrawal(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let amount = parse_ether("1.23")?;
    system.register_validator().await?;
    system.delegate(amount).await?;
    system.undelegate(amount).await?;
    system.warp_to_unlock_time().await?;

    let expected_event = match version {
        StakeTableContractVersion::V1 => "Withdrawal",
        StakeTableContractVersion::V2
        | StakeTableContractVersion::V3
        | StakeTableContractVersion::V4 => "WithdrawalClaimed",
    };
    system
        .cmd(Signer::Mnemonic)
        .arg("claim-withdrawal")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains(expected_event));
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_claim_validator_exit(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let amount = parse_ether("1.23")?;
    system.register_validator().await?;
    system.delegate(amount).await?;
    system.deregister_validator().await?;
    system.warp_to_unlock_time().await?;

    let expected_event = match version {
        StakeTableContractVersion::V1 => "Withdrawal",
        StakeTableContractVersion::V2
        | StakeTableContractVersion::V3
        | StakeTableContractVersion::V4 => "ValidatorExitClaimed",
    };
    system
        .cmd(Signer::Mnemonic)
        .arg("claim-validator-exit")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains(expected_event));
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_for_demo_default_num_validators(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let assert = system
        .cmd(Signer::Mnemonic)
        .arg("demo")
        .arg("stake")
        .assert();
    assert_demo_stake(assert, version);
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_for_demo_three_validators(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let assert = system
        .cmd(Signer::Mnemonic)
        .arg("demo")
        .arg("stake")
        .arg("--num-validators")
        .arg("3")
        .assert();
    assert_demo_stake(assert, version);
    Ok(())
}

/// `demo stake` and `stake-for-demo` succeed on V1 to V3. They cannot register validators on
/// StakeTable V4 yet, which takes an SLH-DSA key, so there they fail and name the key.
fn assert_demo_stake(assert: assert_cmd::assert::Assert, version: StakeTableContractVersion) {
    match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => {
            assert.success();
        },
        StakeTableContractVersion::V4 => {
            assert
                .failure()
                .stderr(str::contains("SLH-DSA").and(str::contains("panicked").not()));
        },
    }
}

/// Assert that a `--metadata-network milk --metadata-hosts query-1,query-2,...` demo run registered
/// `https://query-{i+1}.milk.devnet.espresso.network/v1/status/metrics` for validator `i`.
///
/// V1's `registerValidator` takes no metadataUri, so the URI is dropped rather than recorded; there
/// only the registration count can be asserted.
async fn assert_demo_metadata_uris(
    system: &TestSystem,
    version: StakeTableContractVersion,
    num_validators: u16,
) -> Result<()> {
    let stake_table = StakeTableV3::new(system.stake_table, &system.provider);
    let registered: HashMap<Address, String> = match version {
        StakeTableContractVersion::V1 => {
            let events = stake_table
                .ValidatorRegistered_filter()
                .from_block(0)
                .query()
                .await?;
            assert_eq!(events.len(), num_validators as usize);
            return Ok(());
        },
        StakeTableContractVersion::V2 => stake_table
            .ValidatorRegisteredV2_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| (event.account, event.metadataUri))
            .collect(),
        StakeTableContractVersion::V3 => stake_table
            .ValidatorRegisteredV3_filter()
            .from_block(0)
            .query()
            .await?
            .into_iter()
            .map(|(event, _)| (event.account, event.metadataUri))
            .collect(),
        // The demo cannot register validators on V4 yet (`assert_demo_stake`): none registered.
        StakeTableContractVersion::V4 => {
            let events = StakeTableV4::new(system.stake_table, &system.provider)
                .ValidatorRegisteredV4_filter()
                .from_block(0)
                .query()
                .await?;
            assert_eq!(events.len(), 0);
            return Ok(());
        },
    };

    assert_eq!(registered.len(), num_validators as usize);
    for i in 0..num_validators {
        let address = build_signer(DEV_MNEMONIC, DEMO_VALIDATOR_START_INDEX + i as u32).address();
        let expected = format!(
            "https://query-{}.milk.devnet.espresso.network/v1/status/metrics",
            i + 1
        );
        assert_eq!(
            registered.get(&address),
            Some(&expected),
            "metadata URI mismatch for validator {i}"
        );
    }
    Ok(())
}

/// `--metadata-network` + `--metadata-hosts` register a distinct metadata URI per validator,
/// shaped like `https://{host}.{network}.devnet.espresso.network/v1/status/metrics` and assigned to
/// validators in order. Asserted against the registration events, since a `.success()`-only check
/// also passes when every validator silently gets the placeholder URI.
#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_for_demo_with_metadata_uris(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let num_validators = 3u16;

    let assert = system
        .cmd(Signer::Mnemonic)
        .arg("demo")
        .arg("stake")
        .arg("--num-validators")
        .arg(num_validators.to_string())
        .arg("--metadata-network")
        .arg("milk")
        .arg("--metadata-hosts")
        .arg("query-1,query-2,query-3")
        .assert();
    assert_demo_stake(assert, version);

    assert_demo_metadata_uris(&system, version, num_validators).await
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_for_demo_with_mnemonic_env(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let mut cmd = system.cmd(Signer::Mnemonic).into_inner();
    let assert = cmd
        .env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
        .env_remove("ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_0")
        .env_remove("ESPRESSO_DEMO_NODE_STATE_PRIVATE_KEY_0")
        .env_remove("ESPRESSO_DEMO_NODE_X25519_PRIVATE_KEY_0")
        .arg("demo")
        .arg("stake")
        .arg("--num-validators")
        .arg("1")
        .assert();
    assert_demo_stake(assert, version);
    Ok(())
}

/// `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_HOSTNAME` + `..._BASE_PORT` should let the demo register
/// any number of validators without per-index `ADVERTISE_ADDRESS_N` env vars. Six validators
/// exceeds the five hardcoded per-index addresses in `.env`, so this would fail without the new
/// hostname/base-port feature. Only V3 stake table records p2p addresses.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_for_demo_with_advertise_hostname_and_base_port() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;

    let hostname = "127.0.0.1";
    let base_port: u16 = 47829;
    let num_validators: u16 = 6;

    let mut cmd = system.cmd(Signer::Mnemonic).into_inner();
    cmd.env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
        .env("ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_HOSTNAME", hostname)
        .env(
            "ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_BASE_PORT",
            base_port.to_string(),
        )
        .arg("demo")
        .arg("stake")
        .arg("--num-validators")
        .arg(num_validators.to_string())
        .assert()
        .success();

    let l1 = L1Client::new(vec![system.rpc_url.clone()])?;
    let block = system.provider.get_block_number().await?;
    let (validators, _) =
        Fetcher::fetch_all_validators_from_contract(l1, system.stake_table, block).await?;
    assert_eq!(validators.len(), num_validators as usize);
    for i in 0..num_validators {
        let signer = build_signer(DEV_MNEMONIC, DEMO_VALIDATOR_START_INDEX + i as u32);
        let validator = validators.get(&signer.address()).unwrap_or_else(|| {
            panic!(
                "validator at index {i} ({}) not registered",
                signer.address()
            )
        });
        let expected: NetAddr = format!("{hostname}:{}", base_port + i).parse()?;
        assert_eq!(
            validator.p2p_addr,
            Some(expected),
            "p2p_addr mismatch for validator {i}"
        );
    }
    Ok(())
}

#[test_log::test(rstest::rstest)]
#[tokio::test]
async fn stake_for_demo_delegation_config_helper(
    #[values(
        StakeTableContractVersion::V1,
        StakeTableContractVersion::V2,
        StakeTableContractVersion::V3
    )]
    version: StakeTableContractVersion,
    #[values(
        DelegationConfig::EqualAmounts,
        DelegationConfig::VariableAmounts,
        DelegationConfig::MultipleDelegators
    )]
    config: DelegationConfig,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("demo")
        .arg("stake")
        .arg("--delegation-config")
        .arg(config.to_string())
        .assert()
        .success();
    Ok(())
}

// Tests for deprecated `stake-for-demo` command.
// These can be removed when the deprecated command is removed.
#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_deprecated_stake_for_demo_default(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let assert = system.cmd(Signer::Mnemonic).arg("stake-for-demo").assert();
    assert_demo_stake(assert, version);
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_deprecated_stake_for_demo_three_validators(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let assert = system
        .cmd(Signer::Mnemonic)
        .arg("stake-for-demo")
        .arg("--num-validators")
        .arg("3")
        .assert();
    assert_demo_stake(assert, version);
    Ok(())
}

/// The deprecated `stake-for-demo` command accepts the same per-validator metadata URI options as
/// `demo stake`, and registers the same URIs.
#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_deprecated_stake_for_demo_with_metadata_uris(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let num_validators = 3u16;

    let assert = system
        .cmd(Signer::Mnemonic)
        .arg("stake-for-demo")
        .arg("--num-validators")
        .arg(num_validators.to_string())
        .arg("--metadata-network")
        .arg("milk")
        .arg("--metadata-hosts")
        .arg("query-1,query-2,query-3")
        .assert();
    assert_demo_stake(assert, version);

    assert_demo_metadata_uris(&system, version, num_validators).await
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_approve(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let amount = "123";

    system
        .cmd(Signer::Mnemonic)
        .arg("approve")
        .arg("--amount")
        .arg(amount)
        .assert()
        .success()
        .stdout(str::contains("Approval"));

    assert!(system.allowance(system.deployer_address).await? == parse_ether(amount)?);

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_balance(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    // Check balance of account owner
    system
        .cmd(Signer::Mnemonic)
        .arg("token-balance")
        .assert()
        .success()
        .stdout(str::contains(system.deployer_address.to_string()))
        .stdout(str::contains("3590000000 ESP"));

    // Check balance of other address
    let addr = "0x1111111111111111111111111111111111111111";
    system
        .cmd(Signer::Mnemonic)
        .arg("token-balance")
        .arg("--address")
        .arg(addr)
        .assert()
        .success()
        .stdout(str::contains(addr))
        .stdout(str::contains("0 ESP"));

    Ok(())
}

// This test can be remove when the deprecated argument is removed
#[test_log::test(tokio::test)]
async fn test_deprecated_token_address_cli_arg() -> Result<()> {
    let system = TestSystem::deploy().await?;

    // Add the deprecated --token_address argument
    system
        .cmd(Signer::Mnemonic)
        .arg("--token-address")
        .arg(system.token.to_string())
        .arg("token-balance")
        .assert()
        .success();
    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_allowance(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    // Check allowance of account owner
    system
        .cmd(Signer::Mnemonic)
        .arg("token-allowance")
        .assert()
        .success()
        .stdout(str::contains(system.deployer_address.to_string()))
        .stdout(str::contains("1000000 ESP"));

    // Check allowance of other address
    let addr = "0x1111111111111111111111111111111111111111".to_string();
    system
        .cmd(Signer::Mnemonic)
        .arg("token-allowance")
        .arg("--owner")
        .arg(&addr)
        .assert()
        .success()
        .stdout(str::contains(&addr))
        .stdout(str::contains("0 ESP"));

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_transfer(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    let addr = "0x1111111111111111111111111111111111111111".parse::<Address>()?;
    let amount = parse_ether("1.123")?;
    system
        .cmd(Signer::Mnemonic)
        .arg("transfer")
        .arg("--to")
        .arg(addr.to_string())
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .stdout(str::contains("Transfer"));

    assert_eq!(system.balance(addr).await?, amount);

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::no_balance(None)]
#[case::with_balance(Some(U256::from(1)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_claim_rewards(
    #[case] reward_balance: Option<U256>,
    #[values(StakeTableContractVersion::V2, StakeTableContractVersion::V3)]
    version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let balance_before = system.balance(system.deployer_address).await?;

    let espresso_url = match reward_balance {
        Some(balance) => system.setup_reward_claim_mock(balance).await?,
        None => system.setup_reward_claim_not_found_mock().await,
    };

    tokio::time::sleep(Duration::from_millis(100)).await;

    let cmd = system
        .cmd(Signer::Mnemonic)
        .arg("--espresso-url")
        .arg(espresso_url.to_string())
        .arg("claim-rewards");

    match reward_balance {
        Some(balance) => {
            cmd.assert()
                .success()
                .stdout(str::contains("RewardsClaimed"));
            let balance_after = system.balance(system.deployer_address).await?;
            assert_eq!(balance_after, balance_before + balance);
        },
        None => {
            cmd.assert()
                .failure()
                .stderr(str::contains("No reward claim data found"));
        },
    }

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::no_balance(None, "0 ESP")]
#[case::with_balance(Some(U256::from(1)), "0.000000000000000001 ESP")]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_unclaimed_rewards(
    #[case] reward_balance: Option<U256>,
    #[case] expected_output: &str,
    #[values(StakeTableContractVersion::V2, StakeTableContractVersion::V3)]
    version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    let espresso_url = match reward_balance {
        Some(balance) => system.setup_reward_claim_mock(balance).await?,
        None => system.setup_reward_claim_not_found_mock().await,
    };

    tokio::time::sleep(Duration::from_millis(100)).await;

    system
        .cmd(Signer::Mnemonic)
        .arg("--espresso-url")
        .arg(espresso_url.to_string())
        .arg("unclaimed-rewards")
        .assert()
        .success()
        .stdout(str::contains(expected_output));

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_table_full(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    let amount = parse_ether("1.123")?;
    system.delegate(amount).await?;

    let validator_key = match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => "BLS_VER_KEY~ksjrqSN9jEvKOeCNNySv9Gcg7UjZvROpOm99zHov8SgxfzhLyno8IUfE1nxOBhGnajBmeTbchVI94ZUg5VLgAT2DBKXBnIC6bY9y2FBaK1wPpIQVgx99-fAzWqbweMsiXKFYwiT-0yQjJBXkWyhtCuTHT4l3CRok68mkobI09q0c",
        // V4 registers no BLS key.
        StakeTableContractVersion::V4 => "<no_bls_key>",
    };
    let mut assertion = system
        .cmd(Signer::Mnemonic)
        .arg("stake-table")
        .assert()
        .success()
        .stdout(str::contains(format!(
            "{validator_key} comm=12.34 % stake=1.123000000000000000 ESP"
        )))
        .stdout(str::contains(
            " - Delegator 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266: stake=1.123000000000000000 \
             ESP",
        ));

    if matches!(
        version,
        StakeTableContractVersion::V3 | StakeTableContractVersion::V4
    ) {
        assertion = assertion
            .stdout(str::contains(
                " - X25519_PK~dhmbHhcLwJ8d83fT0i85vp9HMFY_AiOg3YlvTFBlhlft",
            ))
            .stdout(str::contains(" - p2p_addr=127.0.0.1:8080"));
    }

    let stdout = assertion.get_output().stdout.clone();
    println!("{}", String::from_utf8_lossy(&stdout));

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_table_compact(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    let amount = parse_ether("1.123")?;
    system.delegate(amount).await?;

    let validator_key = match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => "BLS_VER_KEY~ksjrqSN9jEvKOeCNNySv9Gcg7UjZ..",
        // V4 registers no BLS key.
        StakeTableContractVersion::V4 => "<no_bls_key>..",
    };
    let mut assertion = system
        .cmd(Signer::Mnemonic)
        .arg("stake-table")
        .arg("--compact")
        .assert()
        .success()
        .stdout(str::contains(format!(
            "{validator_key} comm=12.34 % stake=1.123000000000000000 ESP"
        )))
        .stdout(str::contains(
            " - Delegator 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266: stake=1.123000000000000000 \
             ESP",
        ));

    if matches!(
        version,
        StakeTableContractVersion::V3 | StakeTableContractVersion::V4
    ) {
        assertion = assertion
            .stdout(str::contains(
                " - X25519_PK~dhmbHhcLwJ8d83fT0i85vp9HMFY_Ai..",
            ))
            .stdout(str::contains(" - p2p_addr=127.0.0.1:8080"));
    }

    let stdout = assertion.get_output().stdout.clone();
    println!("{}", String::from_utf8_lossy(&stdout));

    Ok(())
}

async fn address_from_cli(system: &TestSystem) -> Result<Address> {
    println!("Unlock the ledger");
    let stdout = system
        .cmd(Signer::Ledger)
        .arg("account")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    Ok(String::from_utf8(stdout)?
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("non-empty line")
        .parse()?)
}

/// This test requires a ledger device to be connected and unlocked.
/// cargo test -p staking-cli -- --ignored --nocapture transfer_ledger
#[ignore]
#[test_log::test(tokio::test)]
async fn test_cli_transfer_ledger() -> Result<()> {
    let system = TestSystem::deploy().await?;
    let address = address_from_cli(&system).await?;

    let amount = parse_ether("1.123")?;
    system.transfer_eth(address, amount).await?;
    system.transfer(address, amount).await?;

    // Assume the ledger is unlocked and the Ethereum app remains open
    system
        .cmd(Signer::Mnemonic)
        .arg("transfer")
        .arg("--to")
        .arg(address.to_string())
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .stdout(str::contains("Transfer"));

    // Make a token transfer with the ledger
    println!("Sign the transaction in the ledger");
    let addr = "0x1111111111111111111111111111111111111111".parse::<Address>()?;
    system
        .cmd(Signer::Ledger)
        .arg("transfer")
        .arg("--to")
        .arg(addr.to_string())
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .stdout(str::contains("Transfer"));

    assert_eq!(system.balance(addr).await?, amount);

    Ok(())
}

/// This test requires a ledger device to be connected and unlocked.
/// cargo test -p staking-cli -- --ignored --nocapture delegate_ledger
#[ignore]
#[test_log::test(tokio::test)]
async fn test_cli_delegate_ledger() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;
    let address = address_from_cli(&system).await?;

    let amount = parse_ether("1.123")?;
    system.transfer_eth(address, amount).await?;
    system.transfer(address, amount).await?;

    // Assume the ledger is unlocked and the Ethereum app remains open
    println!("Sign the transaction in the ledger");
    system
        .cmd(Signer::Ledger)
        .arg("approve")
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .stdout(str::contains("Approval"));

    println!("Sign the transaction in the ledger (again)");
    system
        .cmd(Signer::Ledger)
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .stdout(str::contains("Delegated"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::empty("", "relative URL without a base")]
#[case::too_long(&format!("https://example.com/{}", "a".repeat(2030)), "metadata URI cannot exceed 2048 bytes")]
#[tokio::test]
async fn test_cli_update_metadata_uri_validation(
    #[case] uri: &str,
    #[case] expected_error: &str,
) -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(uri)
        .assert()
        .failure()
        .stderr(str::contains(expected_error));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_metadata_uri() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let updated_uri = "https://example.com/updated-metadata.json";
    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(updated_uri)
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .stdout(str::contains("MetadataUriUpdated"))
        .stdout(str::contains(system.deployer_address.to_string()))
        .stdout(str::contains(updated_uri));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_metadata_uri_with_no_metadata_uri() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--no-metadata-uri")
        .assert()
        .success()
        .stdout(str::contains("MetadataUriUpdated"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::json(MetadataFormat::Json)]
#[case::openmetrics(MetadataFormat::OpenMetrics)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_update_metadata_uri_validation_success(
    #[case] format: MetadataFormat,
) -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let bls_vk = BLSPubKey::from(system.bls_key_pair.ver_key());
    let server = MetadataServerBuilder::new(bls_vk)
        .format(format)
        .start()
        .await;
    let bls_pub_key = system.bls_public_key_str();

    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(server.url())
        .arg("--consensus-public-key")
        .arg(&bls_pub_key)
        .assert()
        .success()
        .stdout(str::contains("MetadataUriUpdated"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::json(MetadataFormat::Json)]
#[case::openmetrics(MetadataFormat::OpenMetrics)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_update_metadata_uri_validation_wrong_pub_key(
    #[case] format: MetadataFormat,
) -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let mut rng = StdRng::from_seed([99u8; 32]);
    let different_keys = TestSystem::gen_keys(&mut rng);
    let different_bls_vk = BLSPubKey::from(different_keys.bls.ver_key());
    let server = MetadataServerBuilder::new(different_bls_vk)
        .format(format)
        .start()
        .await;
    let bls_pub_key = system.bls_public_key_str();

    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(server.url())
        .arg("--consensus-public-key")
        .arg(&bls_pub_key)
        .assert()
        .failure()
        .stderr(str::contains("pub_key mismatch"))
        .stderr(str::contains("--skip-metadata-validation"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_metadata_uri_requires_consensus_public_key() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg("https://example.com/metadata.json")
        .assert()
        .failure()
        .stderr(str::contains("--consensus-public-key is required"))
        .stderr(str::contains("--skip-metadata-validation"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_update_metadata_uri_skip_validation() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let mut rng = StdRng::from_seed([99u8; 32]);
    let different_keys = TestSystem::gen_keys(&mut rng);
    let different_bls_vk = BLSPubKey::from(different_keys.bls.ver_key());
    let server = MetadataServerBuilder::new(different_bls_vk).start().await;
    let metadata_uri = server.url();

    // With --skip-metadata-validation, should succeed even without --consensus-public-key
    system
        .cmd(Signer::Mnemonic)
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg(&metadata_uri)
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .stdout(str::contains("MetadataUriUpdated"));

    Ok(())
}

#[rstest::rstest]
#[case::register(MetadataCommand::RegisterValidator)]
#[case::update(MetadataCommand::UpdateMetadataUri)]
#[test_log::test(tokio::test)]
async fn test_cli_skip_metadata_validation_conflicts_with_no_metadata(
    #[case] command: MetadataCommand,
) -> Result<()> {
    // --skip-metadata-validation requires --metadata-uri, so using it with --no-metadata-uri should fail
    TestSystem::deploy()
        .await?
        .setup_metadata_cmd(command, Signer::Mnemonic)
        .await?
        .arg("--no-metadata-uri")
        .arg("--skip-metadata-validation")
        .assert()
        .failure()
        .stderr(
            str::contains("cannot be used with")
                .and(str::contains("--skip-metadata-validation"))
                .and(str::contains("--no-metadata-uri")),
        );

    Ok(())
}

#[rstest::rstest]
#[case::register(MetadataCommand::RegisterValidator)]
#[case::update(MetadataCommand::UpdateMetadataUri)]
#[test_log::test(tokio::test)]
async fn test_cli_metadata_uri_required(#[case] command: MetadataCommand) -> Result<()> {
    TestSystem::deploy()
        .await?
        .setup_metadata_cmd(command, Signer::Mnemonic)
        .await?
        .assert()
        .failure()
        .stderr(str::contains("required").and(str::contains("--metadata-uri")));

    Ok(())
}

#[rstest::rstest]
#[case::register(MetadataCommand::RegisterValidator)]
#[case::update(MetadataCommand::UpdateMetadataUri)]
#[test_log::test(tokio::test)]
async fn test_cli_metadata_uri_conflicts_with_no_metadata_uri(
    #[case] command: MetadataCommand,
) -> Result<()> {
    TestSystem::deploy()
        .await?
        .setup_metadata_cmd(command, Signer::Mnemonic)
        .await?
        .arg("--metadata-uri")
        .arg("https://example.com/metadata")
        .arg("--no-metadata-uri")
        .assert()
        .failure()
        .stderr(
            str::contains("cannot be used with")
                .and(str::contains("--metadata-uri"))
                .and(str::contains("--no-metadata-uri")),
        );

    Ok(())
}

#[rstest::rstest]
#[case::register(MetadataCommand::RegisterValidator)]
#[case::update(MetadataCommand::UpdateMetadataUri)]
#[test_log::test(tokio::test)]
async fn test_cli_skip_metadata_validation_requires_metadata_uri(
    #[case] command: MetadataCommand,
) -> Result<()> {
    // --skip-metadata-validation without --metadata-uri should fail (requires it)
    TestSystem::deploy()
        .await?
        .setup_metadata_cmd(command, Signer::Mnemonic)
        .await?
        .arg("--skip-metadata-validation")
        .assert()
        .failure()
        .stderr(str::contains("required").and(str::contains("--metadata-uri")));

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_all_operations_manual_inspect(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;

    // Setup reward claim mock early to avoid nonce synchronization issues. The mock setup uses
    // system.provider which gets out of sync if we do transactions through the CLI.
    let espresso_url = if matches!(version, StakeTableContractVersion::V2) {
        let reward_balance = parse_ether("1.234")?;
        let url = system.setup_reward_claim_mock(reward_balance).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        Some(url)
    } else {
        None
    };

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg("https://example.com/metadata")
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    let addr = "0x1111111111111111111111111111111111111111";
    let output = system
        .cmd(Signer::Mnemonic)
        .arg("transfer")
        .arg("--to")
        .arg(addr)
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("approve")
        .arg("--amount")
        .arg("1000")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("500")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    if matches!(version, StakeTableContractVersion::V2) {
        let output = system
            .cmd(Signer::Mnemonic)
            .arg("update-commission")
            .arg("--new-commission")
            .arg("15.5")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));

        let output = system
            .cmd(Signer::Mnemonic)
            .arg("update-metadata-uri")
            .arg("--metadata-uri")
            .arg("https://example.com/updated-metadata")
            .arg("--skip-metadata-validation")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));
    }

    if matches!(
        version,
        StakeTableContractVersion::V3 | StakeTableContractVersion::V4
    ) {
        let key = x25519::Keypair::generate().unwrap().public_key();

        let output = system
            .cmd(Signer::Mnemonic)
            .arg("update-network-config")
            .arg("--x25519-key")
            .arg(key.to_string())
            .arg("--p2p-addr")
            .arg("10.0.0.1:9090")
            .arg("--skip-reachability-check")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));

        let new_key = x25519::Keypair::generate().unwrap().public_key();
        let output = system
            .cmd(Signer::Mnemonic)
            .arg("update-x25519-key")
            .arg("--x25519-key")
            .arg(new_key.to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));

        let output = system
            .cmd(Signer::Mnemonic)
            .arg("update-p2p-addr")
            .arg("--p2p-addr")
            .arg("192.168.1.1:7070")
            .arg("--skip-reachability-check")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));
    }

    let mut rng = StdRng::from_seed([99u8; 32]);
    let new_keys = TestSystem::gen_keys(&mut rng);
    let slh_dsa_args = match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => vec![],
        StakeTableContractVersion::V4 => vec![
            "--slh-dsa-private-key".to_string(),
            new_slh_dsa_key_str()?,
            "--ed448-private-key".to_string(),
            new_ed448_key_str()?,
        ],
    };
    let output = system
        .cmd(Signer::Mnemonic)
        .arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .args(slh_dsa_args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("undelegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("200")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    system.warp_to_unlock_time().await?;

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("claim-withdrawal")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("deregister-validator")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    system.warp_to_unlock_time().await?;

    let output = system
        .cmd(Signer::Mnemonic)
        .arg("claim-validator-exit")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    if let Some(espresso_url) = espresso_url {
        let output = system
            .cmd(Signer::Mnemonic)
            .arg("--espresso-url")
            .arg(espresso_url.to_string())
            .arg("unclaimed-rewards")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));

        let output = system
            .cmd(Signer::Mnemonic)
            .arg("--espresso-url")
            .arg(espresso_url.to_string())
            .arg("claim-rewards")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        println!("{}", String::from_utf8_lossy(&output));

        let output = system
            .cmd(Signer::Mnemonic)
            .arg("--espresso-url")
            .arg(espresso_url.to_string())
            .arg("claim-rewards")
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        println!("{}", String::from_utf8_lossy(&output));
    }

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_delegate_below_minimum() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    // Set min delegate amount to 100 ESP
    let high_min = parse_ether("100")?;
    system.set_min_delegate_amount(high_min).await?;

    // Try to delegate less than the minimum
    let amount = "50";
    system
        .cmd(Signer::Mnemonic)
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg(amount)
        .assert()
        .failure()
        .stderr(str::contains("below minimum"))
        .stderr(str::contains("100"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_stake_for_demo_below_minimum() -> Result<()> {
    let system = TestSystem::deploy().await?;

    // Set min delegate amount higher than the demo amounts (100-500 ESP range)
    let high_min = parse_ether("2000")?;
    system.set_min_delegate_amount(high_min).await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("stake-for-demo")
        .assert()
        .failure()
        .stderr(str::contains("below minimum"))
        .stderr(str::contains("2000"));

    Ok(())
}

#[test_log::test]
fn test_cli_create_config_file_private_key() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");

    assert!(!config_path.exists());

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "decaf"])
        .args(["--private-key", TEST_PRIVATE_KEY])
        .assert()
        .success();

    assert!(config_path.exists());

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert_eq!(config.signer.private_key.as_deref(), Some(TEST_PRIVATE_KEY));
    assert!(config.signer.mnemonic.is_none());
    assert!(!config.signer.ledger);

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_register_validator_private_key() -> Result<()> {
    let system = TestSystem::deploy().await?;

    system
        .cmd(Signer::PrivateKey)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg("https://example.com/metadata")
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_delegate() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    system
        .export_calldata_cmd()
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("contractMethod"))
        .stdout(str::contains("\"value\": \"0\""));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_json() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let output = system
        .export_calldata_cmd()
        .arg("--format")
        .arg("json")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let json: serde_json::Value = serde_json::from_slice(&output)?;
    assert!(json.get("to").is_some());
    assert!(json.get("data").is_some());
    assert!(json.get("value").is_some());

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_toml() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let output = system
        .export_calldata_cmd()
        .arg("--format")
        .arg("toml")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let output_str = String::from_utf8(output)?;
    assert!(output_str.contains("to = "));
    assert!(output_str.contains("data = "));
    assert!(output_str.contains("value = "));

    Ok(())
}

/// Roundtrip test: export calldata, then execute it directly and verify it works.
/// This ensures exported calldata produces the same result as direct execution.
#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_roundtrip() -> Result<()> {
    use alloy::{
        primitives::Bytes,
        providers::Provider,
        rpc::types::{TransactionInput, TransactionRequest},
        sol_types::SolEventInterface,
    };
    use hotshot_contract_adapter::sol_types::StakeTableV3::StakeTableV3Events;

    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let amount = parse_ether("1.5")?;

    let output = system
        .export_calldata_cmd()
        .arg("--format")
        .arg("json")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg(format_ether(amount))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    // Parse the exported calldata
    let json: serde_json::Value = serde_json::from_slice(&output)?;
    let to: Address = json["to"].as_str().unwrap().parse()?;
    let data: Bytes = json["data"].as_str().unwrap().parse()?;

    // Execute the exported calldata directly
    let tx = TransactionRequest::default()
        .to(to)
        .input(TransactionInput::new(data));
    let receipt = system
        .provider
        .send_transaction(tx)
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status());

    // Verify the Delegated event was emitted with correct amount
    let delegated = receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| {
            StakeTableV3Events::decode_log(log.inner.as_ref())
                .ok()
                .and_then(|e| match e.data {
                    StakeTableV3Events::Delegated(d) => Some(d),
                    _ => None,
                })
        })
        .expect("Delegated event not found");
    assert_eq!(delegated.validator, system.deployer_address);
    assert_eq!(delegated.amount, amount);

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_no_signer() -> Result<()> {
    let system = TestSystem::deploy().await?;

    system
        .export_calldata_cmd()
        .arg("approve")
        .arg("--amount")
        .arg("1000")
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("contractMethod"));

    Ok(())
}

/// Regression test: export-calldata should work with direct key passing (not just --node-signatures)
#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_register_validator_direct_keys() -> Result<()> {
    let system = TestSystem::deploy().await?;

    system
        .export_calldata_cmd()
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("12.34")
        .arg("--no-metadata-uri")
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("\"contractMethod\": null"))
        .stdout(str::contains("\"data\": \"0x"))
        .stdout(str::contains("\"description\": \"Register validator"));

    Ok(())
}

/// Regression test: export-calldata should work with direct key passing for update-consensus-keys
#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_update_consensus_keys_direct_keys() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    let mut rng = StdRng::from_seed([43u8; 32]);
    let new_keys = TestSystem::gen_keys(&mut rng);

    system
        .export_calldata_cmd()
        .arg("update-consensus-keys")
        .arg("--consensus-private-key")
        .arg(new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("\"contractMethod\": null"))
        .stdout(str::contains("\"data\": \"0x"))
        .stdout(str::contains(
            "\"description\": \"Update consensus keys for",
        ));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_requires_sender_address_for_simulation() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    base_cmd()
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("1")
        .assert()
        .failure()
        .stderr(str::contains("--sender-address"))
        .stderr(str::contains("--skip-simulation"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_skip_simulation_does_not_require_sender_address() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;

    base_cmd()
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--skip-simulation")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("1")
        .assert()
        .success()
        .stdout(str::contains("contractMethod"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_claim_rewards_requires_sender_address_even_with_skip_simulation() -> Result<()> {
    let system = TestSystem::deploy().await?;

    base_cmd()
        .arg("--rpc-url")
        .arg(system.rpc_url.to_string())
        .arg("--stake-table-address")
        .arg(system.stake_table.to_string())
        .arg("--export-calldata")
        .arg("--skip-simulation")
        .arg("--espresso-url")
        .arg("http://localhost:12345")
        .arg("claim-rewards")
        .assert()
        .failure()
        .stderr(str::contains("--sender-address"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_export_calldata_claim_rewards() -> Result<()> {
    let system = TestSystem::deploy().await?;
    let reward_balance = parse_ether("1.0")?;
    let espresso_url = system.setup_reward_claim_mock(reward_balance).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    system
        .export_calldata_cmd()
        .arg("--espresso-url")
        .arg(espresso_url.to_string())
        .arg("claim-rewards")
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("contractMethod"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_export_calldata_validation_succeeds() -> Result<()> {
    let system = TestSystem::deploy().await?;
    system.register_validator().await?;
    // Validator registered, delegate validation should pass

    system
        .export_calldata_cmd()
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .stdout(str::contains("transactions"))
        .stdout(str::contains("contractMethod"));

    Ok(())
}

/// Test for manual inspection of calldata export output across all operations.
/// This test exercises all export-calldata commands and prints their output
/// for visual verification - there are no automated assertions on the output.
/// Note: V1 export is not supported (deprecated), so this test only runs on V2.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual inspection only"]
async fn test_cli_export_calldata_all_operations_manual_inspect() -> Result<()> {
    let system = TestSystem::deploy().await?;

    // Setup reward claim mock
    let reward_balance = parse_ether("1.234")?;
    let espresso_url = system.setup_reward_claim_mock(reward_balance).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // First, export node signatures to a temp file (needed for register-validator and
    // update-consensus-keys calldata export)
    let tmpdir = tempfile::tempdir()?;
    let signatures_path = tmpdir.path().join("signatures.json");
    system
        .export_node_signatures_cmd()?
        .arg("--output")
        .arg(&signatures_path)
        .assert()
        .success();

    println!("\n=== register-validator ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("register-validator")
        .arg("--node-signatures")
        .arg(&signatures_path)
        .arg("--commission")
        .arg("12.34")
        .arg("--metadata-uri")
        .arg("https://example.com/metadata")
        .arg("--skip-metadata-validation")
        .arg("--x25519-key")
        .arg(system.x25519_public_key_str())
        .arg("--p2p-addr")
        .arg("127.0.0.1:8080")
        .arg("--skip-reachability-check")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== transfer ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("transfer")
        .arg("--to")
        .arg("0x1111111111111111111111111111111111111111")
        .arg("--amount")
        .arg("100")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== approve ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("approve")
        .arg("--amount")
        .arg("1000")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== delegate ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("delegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("500")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== update-commission ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("update-commission")
        .arg("--new-commission")
        .arg("15.5")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== update-metadata-uri ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("update-metadata-uri")
        .arg("--metadata-uri")
        .arg("https://example.com/updated-metadata")
        .arg("--skip-metadata-validation")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== update-consensus-keys ===");
    // Export new signatures for update-consensus-keys
    let mut rng = StdRng::from_seed([99u8; 32]);
    let new_keys = TestSystem::gen_keys(&mut rng);
    let new_signatures_path = tmpdir.path().join("new_signatures.json");
    base_cmd()
        .arg("export-node-signatures")
        .arg("--address")
        .arg(system.deployer_address.to_string())
        .arg("--consensus-private-key")
        .arg(new_keys.bls.sign_key_ref().to_tagged_base64()?.to_string())
        .arg("--state-private-key")
        .arg(new_keys.state.sign_key().to_tagged_base64()?.to_string())
        .arg("--output")
        .arg(&new_signatures_path)
        .assert()
        .success();

    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("update-consensus-keys")
        .arg("--node-signatures")
        .arg(&new_signatures_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== undelegate ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("undelegate")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .arg("--amount")
        .arg("200")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== claim-withdrawal ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("claim-withdrawal")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== deregister-validator ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("deregister-validator")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== claim-validator-exit ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("claim-validator-exit")
        .arg("--validator-address")
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    println!("\n=== claim-rewards ===");
    let output = system
        .export_calldata_cmd()
        .arg("--skip-simulation")
        .arg("--espresso-url")
        .arg(espresso_url.to_string())
        .arg("claim-rewards")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    println!("{}", String::from_utf8_lossy(&output));

    Ok(())
}

#[test_log::test]
fn test_cli_init_network_mainnet() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    let mnemonic = DEV_MNEMONIC.to_string();

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "mainnet"])
        .args(["--mnemonic", &mnemonic])
        .assert()
        .success();

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert_eq!(
        config.stake_table_address.to_string().to_lowercase(),
        "0xcef474d372b5b09defe2af187bf17338dc704451"
    );
    assert_eq!(
        config.espresso_url.as_ref().map(|u| u.as_str()),
        Some("https://query.main.net.espresso.network/")
    );
    assert_eq!(
        config.rpc_url.as_str(),
        "https://gateway.tenderly.co/public/mainnet"
    );
    assert_eq!(config.signer.mnemonic.as_deref(), Some(mnemonic.as_str()));

    Ok(())
}

#[test_log::test]
fn test_cli_init_network_decaf() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    let mnemonic = DEV_MNEMONIC.to_string();

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "decaf"])
        .args(["--mnemonic", &mnemonic])
        .assert()
        .success();

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert_eq!(
        config.stake_table_address.to_string().to_lowercase(),
        "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037"
    );
    assert_eq!(
        config.espresso_url.as_ref().map(|u| u.as_str()),
        Some("https://query.decaf.testnet.espresso.network/")
    );
    assert_eq!(
        config.rpc_url.as_str(),
        "https://gateway.tenderly.co/public/sepolia"
    );
    assert_eq!(config.signer.mnemonic.as_deref(), Some(mnemonic.as_str()));

    Ok(())
}

#[test_log::test]
fn test_cli_init_network_required() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    let mnemonic = DEV_MNEMONIC.to_string();

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--mnemonic", &mnemonic])
        .assert()
        .failure()
        .stderr(str::contains("--network"));

    Ok(())
}

#[test_log::test]
fn test_cli_init_network_invalid() -> anyhow::Result<()> {
    let mnemonic = DEV_MNEMONIC.to_string();

    base_cmd()
        .arg("init")
        .args(["--network", "invalid"])
        .args(["--mnemonic", &mnemonic])
        .assert()
        .failure()
        .stderr(str::contains("possible values"));

    Ok(())
}

#[test_log::test]
fn test_cli_init_network_local() -> anyhow::Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    let mnemonic = DEV_MNEMONIC.to_string();

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("init")
        .args(["--network", "local"])
        .args(["--mnemonic", &mnemonic])
        .assert()
        .success();

    let config: TestConfig = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
    assert_eq!(config.rpc_url.as_str(), "http://127.0.0.1:8545/");
    assert_eq!(
        config.espresso_url.as_ref().map(|u| u.as_str()),
        Some("http://localhost:24000/")
    );
    assert_eq!(config.signer.mnemonic.as_deref(), Some(mnemonic.as_str()));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[case::json(MetadataFormat::Json)]
#[case::openmetrics(MetadataFormat::OpenMetrics)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_preview_metadata(#[case] format: MetadataFormat) -> Result<()> {
    let mut rng = StdRng::from_seed([42u8; 32]);
    let keys = TestSystem::gen_keys(&mut rng);
    let bls_vk = BLSPubKey::from(keys.bls.ver_key());

    let server = MetadataServerBuilder::new(bls_vk)
        .format(format)
        .start()
        .await;

    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg(server.url())
        .assert()
        .success()
        .stdout(str::contains(format!("\"pub_key\": \"{}\"", bls_vk)))
        .stdout(str::contains("\"name\": \"Test Validator\""));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_preview_metadata_invalid_url() -> Result<()> {
    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg("not-a-valid-url")
        .assert()
        .failure()
        .stderr(str::contains("Invalid URL"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_preview_metadata_connection_refused() -> Result<()> {
    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg("http://127.0.0.1:59999/metadata")
        .assert()
        .failure()
        .stderr(str::contains("failed to fetch metadata"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_register_validator_metadata_with_wrong_content_type(
    #[values(MetadataFormat::Json, MetadataFormat::OpenMetrics)] format: MetadataFormat,
    #[values(
        ContentType::Text,
        ContentType::Empty,
        ContentType::Json,
        ContentType::Unexpected
    )]
    content_type: ContentType,
) -> Result<()> {
    let system = TestSystem::deploy().await?;
    let bls_vk = BLSPubKey::from(system.bls_key_pair.ver_key());

    let server = MetadataServerBuilder::new(bls_vk)
        .format(format)
        .content_type(content_type)
        .start()
        .await;

    let metadata_uri = server.url();

    // Should succeed despite wrong content-type (content-based detection)
    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .with_keys()
        .arg("--commission")
        .arg("5.00")
        .arg("--metadata-uri")
        .arg(&metadata_uri)
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    Ok(())
}

#[test_log::test(rstest::rstest)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cli_preview_metadata_with_wrong_content_type(
    #[values(MetadataFormat::Json, MetadataFormat::OpenMetrics)] format: MetadataFormat,
    #[values(
        ContentType::Text,
        ContentType::Empty,
        ContentType::Json,
        ContentType::Unexpected
    )]
    content_type: ContentType,
) -> Result<()> {
    let mut rng = StdRng::from_seed([42u8; 32]);
    let keys = TestSystem::gen_keys(&mut rng);
    let bls_vk = BLSPubKey::from(keys.bls.ver_key());

    let server = MetadataServerBuilder::new(bls_vk)
        .format(format)
        .content_type(content_type)
        .start()
        .await;

    let metadata_uri = server.url();

    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg(&metadata_uri)
        .assert()
        .success()
        .stdout(str::contains(format!("\"pub_key\": \"{}\"", bls_vk)))
        .stdout(str::contains("Test Validator"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_preview_metadata_invalid_both_formats_shows_both_errors() -> Result<()> {
    // Serve content that's neither valid JSON nor valid OpenMetrics
    let route = warp::path("metadata")
        .map(|| warp::reply::with_header("<html>Not metadata</html>", "content-type", "text/html"));

    let base = serve_on_random_port(route).await;

    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg(base.join("metadata").unwrap().as_str())
        .assert()
        .failure()
        .stderr(str::contains("JSON"))
        .stderr(str::contains("OpenMetrics"));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_preview_metadata_valid_json_wrong_schema() -> Result<()> {
    let invalid_json = r#"{"name": "Some Service", "version": "1.0"}"#;

    let route = warp::path("metadata")
        .map(move || warp::reply::with_header(invalid_json, "content-type", "application/json"));

    let base = serve_on_random_port(route).await;
    let url = base.join("metadata").unwrap().to_string();

    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg(&url)
        .assert()
        .failure()
        .stderr(str::contains(&url))
        .stderr(str::contains("valid JSON but incorrect schema"))
        .stderr(str::contains("missing field"))
        .stderr(str::contains("pub_key"))
        .stderr(str::contains("OpenMetrics").not());

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_preview_metadata_invalid_both_formats_shows_url() -> Result<()> {
    let invalid_content = "<html>Not JSON or OpenMetrics</html>";

    let route = warp::path("metadata")
        .map(move || warp::reply::with_header(invalid_content, "content-type", "text/html"));

    let base = serve_on_random_port(route).await;
    let url = base.join("metadata").unwrap().to_string();

    base_cmd()
        .arg("preview-metadata")
        .arg("--metadata-uri")
        .arg(&url)
        .assert()
        .failure()
        .stderr(str::contains(&url))
        .stderr(str::contains("failed to parse as JSON"))
        .stderr(str::contains("OpenMetrics"));

    Ok(())
}

#[test_log::test]
fn test_cli_conflicting_signers() {
    base_cmd()
        .arg("--stake-table-address")
        .arg("0x1111111111111111111111111111111111111111")
        .arg("--mnemonic")
        .arg("test test test test test test test test test test test junk")
        .arg("--private-key")
        .arg("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80")
        .arg("account")
        .assert()
        .failure()
        .stderr(str::contains("cannot be used with"));
}

#[test_log::test]
fn test_cli_config_file_conflicting_signers() {
    let tmpdir = tempfile::tempdir().unwrap();
    let config_path = tmpdir.path().join("config.toml");
    let config_content = format!(
        r#"
rpc_url = "http://localhost:8545"
stake_table_address = "0x1111111111111111111111111111111111111111"

[signer]
mnemonic = "{}"
private_key = "{}"
ledger = false
"#,
        staking_cli::DEV_MNEMONIC,
        staking_cli::DEV_PRIVATE_KEY,
    );
    std::fs::write(&config_path, config_content).unwrap();

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("account")
        .assert()
        .failure()
        .stderr(str::contains("Multiple signers"));
}

#[test_log::test(tokio::test)]
async fn test_cli_update_network_config() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    let key = x25519::Keypair::generate().unwrap().public_key();
    system
        .cmd(Signer::Mnemonic)
        .arg("update-network-config")
        .arg("--x25519-key")
        .arg(key.to_string())
        .arg("--p2p-addr")
        .arg("10.0.0.1:9090")
        .arg("--skip-reachability-check")
        .assert()
        .success();

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_x25519_key() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    let key = x25519::Keypair::generate().unwrap().public_key();
    system
        .cmd(Signer::Mnemonic)
        .arg("update-x25519-key")
        .arg("--x25519-key")
        .arg(key.to_string())
        .assert()
        .success();

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_p2p_addr() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-p2p-addr")
        .arg("--p2p-addr")
        .arg("192.168.1.1:7070")
        .arg("--skip-reachability-check")
        .assert()
        .success();

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_update_p2p_addr_unreachable() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("update-p2p-addr")
        .arg("--p2p-addr")
        .arg("192.168.1.1:7070")
        .assert()
        .failure()
        .stderr(str::contains("not publicly routable"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_register_v2_rejects_v3_flags() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;

    let key = x25519::Keypair::generate().unwrap().public_key();
    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--commission")
        .arg("12.34")
        .arg("--no-metadata-uri")
        .arg("--x25519-key")
        .arg(key.to_string())
        .assert()
        .failure()
        .stderr(str::contains("V3"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_register_v3_missing_x25519_key() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--commission")
        .arg("12.34")
        .arg("--no-metadata-uri")
        .arg("--p2p-addr")
        .arg("127.0.0.1:8080")
        .assert()
        .failure()
        .stderr(str::contains("--x25519-key"));

    Ok(())
}

#[test_log::test(tokio::test)]
async fn test_cli_register_v3_missing_p2p_addr() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;

    let key = x25519::Keypair::generate().unwrap().public_key();
    system
        .cmd(Signer::Mnemonic)
        .arg("register-validator")
        .arg("--consensus-private-key")
        .arg(system.bls_private_key_str()?)
        .arg("--state-private-key")
        .arg(system.state_private_key_str()?)
        .arg("--commission")
        .arg("12.34")
        .arg("--no-metadata-uri")
        .arg("--x25519-key")
        .arg(key.to_string())
        .assert()
        .failure()
        .stderr(str::contains("--p2p-addr"));

    Ok(())
}

/// `stake-table-entry` reports the validator registration and totals, and lists the delegators
/// only with `--delegations`.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_validator() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1.5")?).await?;

    let summary = system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Status: active"))
        .stdout(str::contains("  Stake: 1.5 ESP"))
        .stdout(str::contains("  Commission: 12.34 %"))
        .stdout(str::contains("  Authenticated: true"))
        .stdout(str::contains(format!(
            "  Consensus public key: {}",
            system.bls_public_key_str()
        )))
        .stdout(str::contains(format!(
            "  x25519 public key: {}",
            system.x25519_public_key_str()
        )))
        .stdout(str::contains("  p2p address: 127.0.0.1:8080"))
        .stdout(str::contains(
            "  Metadata URI: https://example.com/metadata",
        ))
        .stdout(str::contains(
            "  Delegators: 1, 1.5 ESP total (use --delegations to list)",
        ));
    println!("{}", String::from_utf8_lossy(&summary.get_output().stdout));

    system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Delegators: 1, 1.5 ESP total:"))
        .stdout(str::contains(format!(
            "  - {}: 1.5 ESP",
            system.deployer_address
        )));

    Ok(())
}

/// An address that never touched the stake table has no validator and no delegations.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_unknown_address() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .args([
            "stake-table-entry",
            "--address",
            "0x1111111111111111111111111111111111111111",
        ])
        .assert()
        .success()
        .stdout(str::contains("Validator: not registered"))
        .stdout(str::contains("Delegations: none"));

    Ok(())
}

/// Without `--address` the command reports the signer's own entry.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_defaults_to_signer() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("2")?).await?;

    system
        .cmd(Signer::Mnemonic)
        .arg("stake-table-entry")
        .assert()
        .success()
        .stdout(str::contains(format!(
            "Address: {}",
            system.deployer_address
        )))
        .stdout(str::contains("  Status: active"))
        .stdout(str::contains("Delegations: 1, 2 ESP total"));

    Ok(())
}

/// An undelegation moves stake into a pending withdrawal on both sides of the position.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_pending_withdrawal() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("3")?).await?;
    system.undelegate(parse_ether("1")?).await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Stake: 2 ESP"))
        .stdout(str::contains(
            "  Delegators: 1, 2 ESP total, 1 pending withdrawal(s) totalling 1 ESP:",
        ))
        .stdout(str::contains(format!(
            "  - {}: 2 ESP, pending withdrawal 1 ESP unlocking at ",
            system.deployer_address
        )));

    Ok(())
}

/// A deregistered validator reports as exited, with the time its delegators can claim.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_exited_validator() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1")?).await?;
    system.deregister_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Status: exited"))
        .stdout(str::contains("  Exit unlocks at: "))
        .stdout(str::contains(", validator exited, claimable at "));

    Ok(())
}

/// `--format json` emits the same data as a machine readable document, with the delegator and
/// delegation lists present only when requested.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_json() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1.5")?).await?;

    let entry: serde_json::Value = serde_json::from_slice(
        &system
            .cmd(Signer::Mnemonic)
            .args(["stake-table-entry", "--format", "json", "--address"])
            .arg(system.deployer_address.to_string())
            .output()?
            .stdout,
    )?;

    assert_eq!(
        entry["address"],
        system.deployer_address.to_string().to_lowercase()
    );
    let validator = &entry["validator"];
    assert_eq!(validator["status"], "active");
    assert_eq!(validator["stake"], "1.5");
    assert_eq!(validator["commission"], "12.34 %");
    assert_eq!(validator["authenticated"], true);
    assert_eq!(
        validator["consensus_public_key"],
        system.bls_public_key_str()
    );
    assert_eq!(
        validator["x25519_public_key"],
        system.x25519_public_key_str()
    );
    assert_eq!(validator["p2p_addr"], "127.0.0.1:8080");
    assert_eq!(validator["metadata_uri"], "https://example.com/metadata");
    assert_eq!(validator["exit_unlocks_at"], serde_json::Value::Null);
    assert_eq!(validator["delegators"]["count"], 1);
    assert_eq!(validator["delegators"]["total_stake"], "1.5");
    assert_eq!(validator["delegators"]["pending_withdrawal_count"], 0);
    // Summarized by default, so the lists are absent rather than null.
    assert!(validator["delegators"].get("entries").is_none());
    assert_eq!(entry["delegations"]["count"], 1);
    assert!(entry["delegations"].get("entries").is_none());

    let full: serde_json::Value = serde_json::from_slice(
        &system
            .cmd(Signer::Mnemonic)
            .args([
                "stake-table-entry",
                "--delegations",
                "--format",
                "json",
                "--address",
            ])
            .arg(system.deployer_address.to_string())
            .output()?
            .stdout,
    )?;

    let delegators = full["validator"]["delegators"]["entries"]
        .as_array()
        .expect("delegator entries");
    assert_eq!(delegators.len(), 1);
    assert_eq!(
        delegators[0]["address"],
        system.deployer_address.to_string().to_lowercase()
    );
    assert_eq!(delegators[0]["stake"], "1.5");
    let delegations = full["delegations"]["entries"]
        .as_array()
        .expect("delegation entries");
    assert_eq!(delegations.len(), 1);
    assert_eq!(delegations[0]["validator_status"], "active");

    Ok(())
}

/// `stake-table --format json` serializes the whole stake table.
#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_table_json(#[case] version: StakeTableContractVersion) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1.123")?).await?;

    let stake_table: serde_json::Value = serde_json::from_slice(
        &system
            .cmd(Signer::Mnemonic)
            .args(["stake-table", "--format", "json"])
            .output()?
            .stdout,
    )?;

    let validators = stake_table.as_array().expect("validator array");
    assert_eq!(validators.len(), 1);
    let validator = &validators[0];
    assert_eq!(
        validator["account"],
        system.deployer_address.to_string().to_lowercase()
    );
    match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => {
            assert_eq!(validator["stake_table_key"], system.bls_public_key_str())
        },
        // V4 registers no BLS key.
        StakeTableContractVersion::V4 => {
            assert_eq!(validator["stake_table_key"], serde_json::Value::Null)
        },
    }
    assert_eq!(validator["commission"], 1234);
    assert_eq!(
        validator["delegators"][system.deployer_address.to_string().to_lowercase()],
        format!("{:#x}", parse_ether("1.123")?)
    );
    if matches!(
        version,
        StakeTableContractVersion::V3 | StakeTableContractVersion::V4
    ) {
        assert!(!validator["x25519_key"].is_null());
        assert_eq!(validator["p2p_addr"], "127.0.0.1:8080");
    }

    Ok(())
}

/// `--network` supplies the built-in defaults without a config file.
#[rstest::rstest]
#[case::mainnet(
    "mainnet",
    "https://gateway.tenderly.co/public/mainnet",
    "0xcef474d372b5b09defe2af187bf17338dc704451"
)]
#[case::decaf(
    "decaf",
    "https://gateway.tenderly.co/public/sepolia",
    "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037"
)]
#[test_log::test]
fn test_cli_network_defaults(
    #[case] network: &str,
    #[case] rpc_url: &str,
    #[case] stake_table_address: &str,
) -> Result<()> {
    let config: TestConfig = parse_config(&["--no-config", "--network", network])?;

    assert_eq!(config.rpc_url.as_str(), rpc_url);
    assert_eq!(
        config.stake_table_address,
        stake_table_address.parse::<Address>()?
    );
    assert!(config.espresso_url.is_some());

    Ok(())
}

/// Without `--network` the defaults stay local and the stake table address unset.
#[test_log::test]
fn test_cli_no_network_keeps_defaults() -> Result<()> {
    let config: TestConfig = parse_config(&["--no-config"])?;

    assert_eq!(config.rpc_url.as_str(), "http://localhost:8545/");
    assert_eq!(config.stake_table_address, Address::ZERO);

    Ok(())
}

/// A config file left over from another network must not silently change what `--network` means.
#[test_log::test]
fn test_cli_network_conflicts_with_config_file() -> Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    std::fs::write(&config_path, "rpc_url = \"http://config-file:8545\"\n")?;
    let path = config_path.display().to_string();

    base_cmd()
        .args(["-c", &path, "--network", "decaf", "config"])
        .assert()
        .failure()
        .stderr(str::contains(
            "--network cannot be used with the config file",
        ));

    Ok(())
}

/// Flags override the `--network` defaults.
#[test_log::test]
fn test_cli_network_flag_precedence() -> Result<()> {
    let config: TestConfig = parse_config(&[
        "--no-config",
        "--network",
        "decaf",
        "--rpc-url",
        "http://flag:1",
    ])?;

    assert_eq!(config.rpc_url.as_str(), "http://flag:1/");
    // Not set by a flag, so it comes from the network defaults.
    assert_eq!(
        config.stake_table_address,
        "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037".parse::<Address>()?
    );

    Ok(())
}

/// Overriding the stake table address would mean a different network, so the two conflict.
#[test_log::test]
fn test_cli_network_conflicts_with_stake_table_address() {
    base_cmd()
        .args([
            "--no-config",
            "--network",
            "decaf",
            "--stake-table-address",
            "0x1111111111111111111111111111111111111111",
            "config",
        ])
        .assert()
        .failure()
        .stderr(str::contains("cannot be used with"));
}

/// `--network` requires a value rather than silently applying no defaults.
#[test_log::test]
fn test_cli_network_requires_a_value() {
    base_cmd()
        .args(["--no-config", "--network", "config"])
        .assert()
        .failure()
        .stderr(str::contains("possible values: mainnet, decaf, local"));
}

/// Run `config` with the given global arguments and parse the merged configuration it prints.
fn parse_config(args: &[&str]) -> Result<TestConfig> {
    let stdout = base_cmd()
        .args(args)
        .arg("config")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(stdout)?;
    // The merged config is preceded by a line naming the config file.
    let toml = text
        .split_once("\n\n")
        .map(|(_, config)| config)
        .unwrap_or(&text);
    Ok(toml::from_str(toml)?)
}

/// A config file that names a mnemonic without an account index must still be rejected rather
/// than silently signing with index 0.
#[test_log::test]
fn test_cli_partial_signer_config_is_rejected() -> Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "rpc_url = \"http://localhost:8545\"\nstake_table_address = \
             \"0x0000000000000000000000000000000000000001\"\n\n[signer]\nmnemonic = \
             \"{DEV_MNEMONIC}\"\nledger = false\n"
        ),
    )?;

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .arg("account")
        .assert()
        .failure()
        .stderr(str::contains("--account-index"));

    Ok(())
}

/// Claiming a withdrawal clears the pending amount instead of leaving it outstanding.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_claimed_withdrawal() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("3")?).await?;
    system.undelegate(parse_ether("1")?).await?;
    system.warp_to_unlock_time().await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["claim-withdrawal", "--validator-address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success();

    system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Stake: 2 ESP"))
        .stdout(str::contains("  Delegators: 1, 2 ESP total:"))
        .stdout(str::contains("pending withdrawal").not());

    Ok(())
}

/// Claiming after a validator exit empties the delegation, matching the contract zeroing it.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_claimed_validator_exit() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1")?).await?;
    system.deregister_validator().await?;
    system.warp_to_unlock_time().await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["claim-validator-exit", "--validator-address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success();

    system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Status: exited"))
        .stdout(str::contains("  Stake: 0 ESP"))
        .stdout(str::contains("  Delegators: none"))
        .stdout(str::contains("Delegations: none"));

    Ok(())
}

/// Registration folding must work for the V1 and V2 event shapes too, not just V3.
#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_stake_table_entry_all_versions(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1.5")?).await?;

    let assertion = system
        .cmd(Signer::Mnemonic)
        .args(["stake-table-entry", "--delegations", "--address"])
        .arg(system.deployer_address.to_string())
        .assert()
        .success()
        .stdout(str::contains("  Status: active"))
        .stdout(str::contains("  Stake: 1.5 ESP"))
        .stdout(str::contains("  Commission: 12.34 %"))
        .stdout(str::contains(format!(
            "  - {}: 1.5 ESP",
            system.deployer_address
        )));
    let bls_key_line = format!("  Consensus public key: {}", system.bls_public_key_str());

    // V1 has no metadata URI, V3 is the first version with network config in the event, and V4
    // registers no BLS key.
    match version {
        StakeTableContractVersion::V1 => {
            assertion
                .stdout(str::contains(bls_key_line))
                .stdout(str::contains("  Metadata URI: not set"));
        },
        StakeTableContractVersion::V2 => {
            assertion
                .stdout(str::contains(bls_key_line))
                .stdout(str::contains(
                    "  Metadata URI: https://example.com/metadata",
                ));
        },
        StakeTableContractVersion::V3 => {
            assertion
                .stdout(str::contains(bls_key_line))
                .stdout(str::contains(
                    "  Metadata URI: https://example.com/metadata",
                ))
                .stdout(str::contains("  p2p address: 127.0.0.1:8080"));
        },
        StakeTableContractVersion::V4 => {
            assertion
                .stdout(str::contains("  Consensus public key: not set"))
                .stdout(str::contains(
                    "  Metadata URI: https://example.com/metadata",
                ))
                .stdout(str::contains("  p2p address: 127.0.0.1:8080"))
                .stdout(str::contains(format!(
                    "  SLH-DSA public key: {}",
                    system.slh_dsa_key.public_key()
                )));
        },
    }

    Ok(())
}

/// Pinning the block range splits the event queries, and must produce the same result as fetching
/// the whole range at once.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_entry_split_block_range() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("2")?).await?;
    system.undelegate(parse_ether("1")?).await?;

    let entry = |range: Option<&str>| -> Result<serde_json::Value> {
        let mut cmd = system
            .cmd(Signer::Mnemonic)
            .args(["stake-table-entry", "--delegations", "--format", "json"])
            .arg("--address")
            .arg(system.deployer_address.to_string());
        if let Some(range) = range {
            cmd = cmd.env("ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE", range);
        }
        Ok(serde_json::from_slice(&cmd.output()?.stdout)?)
    };

    // One block per request forces a separate request for every event.
    assert_eq!(entry(Some("1"))?, entry(None)?);
    // A range the provider would accept anyway takes the single request path.
    assert_eq!(entry(Some("100000"))?, entry(None)?);

    Ok(())
}

/// A block range that is not a positive integer fails both commands the same way. `stake-table`
/// also builds an `L1Client`, which parses the variable with clap and would otherwise exit with a
/// usage error where `stake-table-entry` carried on.
#[rstest::rstest]
#[case::malformed("not-a-number")]
#[case::zero("0")]
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_invalid_block_range(#[case] value: &str) -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    let address = system.deployer_address.to_string();

    for args in [
        vec!["stake-table"],
        vec!["stake-table-entry", "--address", &address],
    ] {
        system
            .cmd(Signer::Mnemonic)
            .args(args)
            .env("ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE", value)
            .assert()
            .failure()
            .stderr(str::contains(
                "ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE must be a positive integer",
            ));
    }

    Ok(())
}

/// `stake-table` splits its range the same way.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_stake_table_split_block_range() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;
    system.delegate(parse_ether("1.5")?).await?;

    let table = |range: Option<&str>| -> Result<serde_json::Value> {
        let mut cmd = system
            .cmd(Signer::Mnemonic)
            .args(["stake-table", "--format", "json"]);
        if let Some(range) = range {
            cmd = cmd.env("ESPRESSO_L1_EVENTS_MAX_BLOCK_RANGE", range);
        }
        Ok(serde_json::from_slice(&cmd.output()?.stdout)?)
    };

    assert_eq!(table(Some("1"))?, table(None)?);

    Ok(())
}

/// The keys `espresso-node` derives from `DEV_MNEMONIC` at `index`. The CLI must produce exactly
/// these, otherwise the registered validator record would not match the running node.
fn espresso_keys(index: u64) -> KeySet {
    KeySet::from_mnemonic(DEV_MNEMONIC.parse().unwrap(), Some(index)).unwrap()
}

async fn fetch_validator(system: &TestSystem) -> Result<RegisteredValidator<BLSPubKey>> {
    let l1 = L1Client::new(vec![system.rpc_url.clone()])?;
    let block = system.provider.get_block_number().await?;
    let (validators, _) =
        Fetcher::fetch_all_validators_from_contract(l1, system.stake_table, block).await?;
    validators
        .get(&system.deployer_address)
        .cloned()
        .context("validator not registered")
}

const ESPRESSO_KEY_INDEX: u64 = 7;

/// `--espresso-mnemonic` replaces the BLS, Schnorr and x25519 keys at registration.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_register_validator_with_espresso_mnemonic() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["register-validator", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .args(["--commission", "12.34", "--no-metadata-uri"])
        .args(["--p2p-addr", "127.0.0.1:8080", "--skip-reachability-check"])
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    let keys = espresso_keys(ESPRESSO_KEY_INDEX);
    let validator = fetch_validator(&system).await?;
    assert_eq!(
        validator.stake_table_key,
        Some(BLSPubKey::from(&keys.staking))
    );
    assert_eq!(
        validator.state_ver_key,
        Some(StateKeyPair::from_sign_key(keys.state).ver_key())
    );
    assert_eq!(validator.x25519_key, Some(keys.x25519.into()));

    Ok(())
}

/// The mnemonic and its index are also accepted as the environment variables `espresso-node`
/// itself reads, so the same configuration serves both.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_register_validator_with_espresso_mnemonic_env() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;

    system
        .cmd(Signer::Mnemonic)
        .env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
        .env("ESPRESSO_NODE_KEY_INDEX", ESPRESSO_KEY_INDEX.to_string())
        .args(["register-validator", "--commission", "12.34"])
        .args(["--no-metadata-uri", "--p2p-addr", "127.0.0.1:8080"])
        .arg("--skip-reachability-check")
        .assert()
        .success()
        .stdout(str::contains("ValidatorRegistered"));

    let keys = espresso_keys(ESPRESSO_KEY_INDEX);
    assert_eq!(
        fetch_validator(&system).await?.stake_table_key,
        Some(BLSPubKey::from(&keys.staking))
    );

    Ok(())
}

/// Without `--espresso-key-index` the keys come from index 0.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_espresso_mnemonic_defaults_to_index_zero() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["register-validator", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--commission", "12.34", "--no-metadata-uri"])
        .assert()
        .success();

    let validator = fetch_validator(&system).await?;
    assert_eq!(
        validator.stake_table_key,
        Some(BLSPubKey::from(&espresso_keys(0).staking))
    );
    // V2 does not record an x25519 key, so the mnemonic must not supply one.
    assert_eq!(validator.x25519_key, None);

    Ok(())
}

#[test_log::test(rstest_reuse::apply(stake_table_versions))]
async fn test_cli_update_consensus_keys_with_espresso_mnemonic(
    #[case] version: StakeTableContractVersion,
) -> Result<()> {
    let system = TestSystem::deploy_version(version).await?;
    system.register_validator().await?;

    let cmd = system
        .cmd(Signer::Mnemonic)
        .args(["update-consensus-keys", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()]);

    let keys = espresso_keys(ESPRESSO_KEY_INDEX);
    match version {
        StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3 => {
            cmd.assert()
                .success()
                .stdout(str::contains("ConsensusKeysUpdated"));

            assert_eq!(
                fetch_validator(&system).await?.stake_table_key,
                Some(BLSPubKey::from(&keys.staking))
            );
        },
        // The validator registered on V4 without a BLS key, so the mnemonic's is not sent.
        StakeTableContractVersion::V4 => {
            cmd.assert()
                .success()
                .stdout(str::contains("ConsensusKeysUpdatedV4"))
                .stderr(str::contains(
                    "registered without a BLS key, so the BLS key given is not sent",
                ));

            let validator = fetch_validator(&system).await?;
            assert_eq!(validator.stake_table_key, None);
            assert_eq!(
                validator.state_ver_key,
                Some(StateKeyPair::from_sign_key(keys.state).ver_key())
            );
            let slh_dsa = keys
                .slh_dsa
                .context("the mnemonic derives an SLH-DSA key")?;
            assert_eq!(
                validator.slh_dsa_key.map(SlhDsaPubKey::from),
                Some(slh_dsa.public_key())
            );
        },
    }

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_update_x25519_key_with_espresso_mnemonic() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["update-x25519-key", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .assert()
        .success()
        .stdout(str::contains("X25519KeyUpdated"));

    let expected: x25519::PublicKey = espresso_keys(ESPRESSO_KEY_INDEX).x25519.into();
    assert_eq!(fetch_validator(&system).await?.x25519_key, Some(expected));

    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_update_network_config_with_espresso_mnemonic() -> Result<()> {
    let system = TestSystem::deploy_version(StakeTableContractVersion::V3).await?;
    system.register_validator().await?;

    system
        .cmd(Signer::Mnemonic)
        .args(["update-network-config", "--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .args(["--p2p-addr", "127.0.0.1:8081", "--skip-reachability-check"])
        .assert()
        .success();

    let expected: x25519::PublicKey = espresso_keys(ESPRESSO_KEY_INDEX).x25519.into();
    let validator = fetch_validator(&system).await?;
    assert_eq!(validator.x25519_key, Some(expected));
    assert_eq!(validator.p2p_addr, Some("127.0.0.1:8081".parse()?));

    Ok(())
}

/// Signatures exported from the mnemonic are the same as those exported from the private keys it
/// derives, the post-quantum proofs included. SLH-DSA signs with fresh randomness, so its signature
/// is verified rather than compared.
#[test_log::test(tokio::test)]
async fn test_cli_export_node_signatures_with_espresso_mnemonic() -> Result<()> {
    let address = "0x1234567890123456789012345678901234567890";
    let keys = espresso_keys(ESPRESSO_KEY_INDEX);
    let slh_dsa = keys
        .slh_dsa
        .clone()
        .context("the mnemonic derives an SLH-DSA key")?;
    let ed448 = keys
        .ed448
        .clone()
        .context("the mnemonic derives an Ed448 key")?;

    let from_mnemonic = base_cmd()
        .args(["export-node-signatures", "--address", address])
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args(["--espresso-key-index", &ESPRESSO_KEY_INDEX.to_string()])
        .output()?;
    assert!(from_mnemonic.status.success());

    let from_keys = base_cmd()
        .args(["export-node-signatures", "--address", address])
        .args([
            "--consensus-private-key",
            &keys.staking.to_tagged_base64()?.to_string(),
        ])
        .args([
            "--state-private-key",
            &StateKeyPair::from_sign_key(keys.state)
                .sign_key_ref()
                .to_tagged_base64()?
                .to_string(),
        ])
        .args([
            "--slh-dsa-private-key",
            &slh_dsa.to_tagged_base64().to_string(),
        ])
        .args(["--ed448-private-key", &ed448.to_tagged_base64().to_string()])
        .output()?;
    assert!(from_keys.status.success());

    let from_mnemonic: NodeSignatures = serde_json::from_slice(&from_mnemonic.stdout)?;
    let mut from_keys: NodeSignatures = serde_json::from_slice(&from_keys.stdout)?;
    from_mnemonic.verify_signatures(address.parse()?)?;
    from_keys.verify_signatures(address.parse()?)?;
    let mnemonic_proofs = from_mnemonic
        .pq
        .as_ref()
        .context("the mnemonic export has no post-quantum proofs")?;
    from_keys
        .pq
        .as_mut()
        .context("the export from the keys has no post-quantum proofs")?
        .slh_dsa
        .slh_dsa_signature = mnemonic_proofs.slh_dsa.slh_dsa_signature.clone();
    assert_eq!(from_mnemonic, from_keys);

    Ok(())
}

/// A value for `flag` that parses, so that clap reaches conflict validation rather than
/// rejecting the value first.
fn conflicting_value(flag: &str) -> Result<String> {
    let keys = TestSystem::gen_keys(&mut StdRng::from_seed([45u8; 32]));
    Ok(match flag {
        "--consensus-private-key" => keys.bls.sign_key_ref().to_tagged_base64()?.to_string(),
        "--state-private-key" => keys.state.sign_key().to_tagged_base64()?.to_string(),
        "--node-signatures" => "/dev/null".to_string(),
        "--x25519-key" => keys.x25519.public_key().to_string(),
        "--slh-dsa-private-key" => new_slh_dsa_key_str()?,
        _ => unreachable!("no value for {flag}"),
    })
}

/// Mixing the mnemonic with a key it would derive is ambiguous and rejected, so a stale key
/// cannot silently replace a derived one. Every command that accepts both must reject the
/// combination, whether the mnemonic arrives as a flag or in the environment.
#[rstest::rstest]
#[case::register_consensus(&["register-validator", "--commission", "12.34"], "--consensus-private-key")]
#[case::register_state(&["register-validator", "--commission", "12.34"], "--state-private-key")]
#[case::register_signatures(&["register-validator", "--commission", "12.34"], "--node-signatures")]
#[case::register_x25519(&["register-validator", "--commission", "12.34"], "--x25519-key")]
#[case::update_consensus_keys(&["update-consensus-keys"], "--consensus-private-key")]
#[case::update_consensus_keys_signatures(&["update-consensus-keys"], "--node-signatures")]
#[case::update_x25519_key(&["update-x25519-key"], "--x25519-key")]
#[case::update_network_config(
    &["update-network-config", "--p2p-addr", "127.0.0.1:8080", "--skip-reachability-check"],
    "--x25519-key"
)]
#[case::export_node_signatures(
    &["export-node-signatures", "--address", "0x1234567890123456789012345678901234567890"],
    "--consensus-private-key"
)]
#[case::export_node_signatures_state(
    &["export-node-signatures", "--address", "0x1234567890123456789012345678901234567890"],
    "--state-private-key"
)]
#[case::register_slh_dsa(&["register-validator", "--commission", "12.34"], "--slh-dsa-private-key")]
#[case::update_consensus_keys_slh_dsa(&["update-consensus-keys"], "--slh-dsa-private-key")]
#[case::update_slh_dsa_key(&["update-slh-dsa-key"], "--slh-dsa-private-key")]
#[test_log::test]
fn test_cli_espresso_mnemonic_conflicts(
    #[case] command: &[&str],
    #[case] flag: &str,
) -> Result<()> {
    let value = conflicting_value(flag)?;
    // clap names the two arguments in the order it saw them, so assert on the parts.
    let rejected = || {
        str::contains("cannot be used with")
            .and(str::contains("--espresso-mnemonic"))
            .and(str::contains(flag.to_string()))
    };

    base_cmd()
        .args(command)
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .args([flag, &value])
        .assert()
        .failure()
        .stderr(rejected());

    base_cmd()
        .env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
        .args(command)
        .args([flag, &value])
        .assert()
        .failure()
        .stderr(rejected());

    Ok(())
}

/// `espresso-node` resolves these ahead of its own mnemonic, so a host setting one would run a
/// key the CLI never derives. Rejected rather than silently registering the derived key.
#[rstest::rstest]
#[case::staking("ESPRESSO_NODE_PRIVATE_STAKING_KEY", "BLS_SIGNING_KEY~AAAA")]
#[case::state("ESPRESSO_NODE_PRIVATE_STATE_KEY", "SCHNORR_SIGNING_KEY~AAAA")]
#[case::x25519("ESPRESSO_NODE_PRIVATE_X25519_KEY", "X25519_PRIV_KEY~AAAA")]
#[case::slh_dsa(
    "ESPRESSO_NODE_PRIVATE_SLH_DSA_KEY",
    "SLH_DSA_SHA2_128F_SIGNING_KEY~AAAA"
)]
#[case::key_file("ESPRESSO_NODE_KEY_FILE", "/dev/null")]
#[test_log::test]
fn test_cli_espresso_mnemonic_rejects_node_key_overrides(
    #[case] var: &str,
    #[case] value: &str,
) -> Result<()> {
    let output = base_cmd()
        .env(var, value)
        .args(["export-node-signatures", "--address"])
        .arg("0x1234567890123456789012345678901234567890")
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(var), "{stderr}");
    // The variable holds key material, so only its name may appear.
    assert!(!stderr.contains(value), "{stderr}");

    Ok(())
}

/// clap interpolates an environment variable's value into `--help` unless told not to.
#[test_log::test]
fn test_cli_help_does_not_echo_espresso_mnemonic() -> Result<()> {
    let output = base_cmd()
        .env("ESPRESSO_NODE_KEY_MNEMONIC", DEV_MNEMONIC)
        .args(["register-validator", "--help"])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(DEV_MNEMONIC), "{stdout}");
    assert!(stdout.contains("ESPRESSO_NODE_KEY_MNEMONIC"), "{stdout}");

    Ok(())
}

/// The key index is meaningless without a mnemonic, matching `espresso-node`, which rejects the
/// same combination. Like the mnemonic, the index counts when it comes from the environment.
#[rstest::rstest]
#[case::flag(false)]
#[case::env(true)]
#[test_log::test]
fn test_cli_espresso_key_index_requires_mnemonic(#[case] from_env: bool) {
    let mut cmd = base_cmd();
    cmd.arg("update-consensus-keys");
    if from_env {
        cmd.env("ESPRESSO_NODE_KEY_INDEX", "1");
    } else {
        cmd.args(["--espresso-key-index", "1"]);
    }

    cmd.assert()
        .failure()
        .stderr(str::contains("--espresso-mnemonic <ESPRESSO_MNEMONIC>"));
}

/// `SLH_DSA_PRIVATE_KEY` in the environment conflicts with `--espresso-mnemonic` as the flag does,
/// so a stale key there cannot replace the mnemonic's. The error does not echo the key.
#[rstest::rstest]
#[case::register_validator(&["register-validator", "--commission", "12.34"])]
#[case::update_consensus_keys(&["update-consensus-keys"])]
#[case::update_slh_dsa_key(&["update-slh-dsa-key"])]
#[test_log::test]
fn test_cli_espresso_mnemonic_conflicts_with_slh_dsa_key_env(
    #[case] command: &[&str],
) -> Result<()> {
    let key = new_slh_dsa_key_str()?;
    let (_, secret) = key.split_once('~').context("a tagged base64 key")?;

    base_cmd()
        .env("SLH_DSA_PRIVATE_KEY", &key)
        .args(command)
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .assert()
        .failure()
        .stderr(
            str::contains("cannot be used with")
                .and(str::contains("--espresso-mnemonic"))
                .and(str::contains("--slh-dsa-private-key"))
                .and(str::contains(secret).not()),
        );

    Ok(())
}

/// A mistyped phrase must not be echoed: stderr reaches shell history, CI logs and journals.
#[test_log::test(tokio::test)]
async fn test_cli_invalid_espresso_mnemonic_is_not_echoed() -> Result<()> {
    let phrase = "test test test test test test test test test test test wrongword";

    let output = base_cmd()
        .args(["export-node-signatures", "--address"])
        .arg("0x1234567890123456789012345678901234567890")
        .args(["--espresso-mnemonic", phrase])
        .output()?;

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("wrongword"), "{stderr}");
    assert!(stderr.contains("--espresso-mnemonic"), "{stderr}");

    Ok(())
}

/// The Espresso mnemonic is a per-command flag, never persisted: `init` rejects it, and a config
/// file that contains one does not satisfy the key requirement.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_cli_espresso_mnemonic_not_in_config_file() -> Result<()> {
    let tmpdir = tempfile::tempdir()?;
    let config_path = tmpdir.path().join("config.toml");

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .args(["init", "--network", "local", "--mnemonic", DEV_MNEMONIC])
        .args(["--espresso-mnemonic", DEV_MNEMONIC])
        .assert()
        .failure()
        .stderr(str::contains(
            "unexpected argument '--espresso-mnemonic' found",
        ));

    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .args(["init", "--network", "local", "--mnemonic", DEV_MNEMONIC])
        .assert()
        .success();

    let config = std::fs::read_to_string(&config_path)?;
    assert!(!config.contains("espresso_mnemonic"), "{config}");

    // Prepend, so the key lands at the top level rather than inside the trailing `[signer]`.
    std::fs::write(
        &config_path,
        format!("espresso_mnemonic = \"{DEV_MNEMONIC}\"\n{config}"),
    )?;
    base_cmd()
        .arg("-c")
        .arg(&config_path)
        .args(["register-validator", "--commission", "12.34"])
        .args(["--no-metadata-uri"])
        .assert()
        .failure()
        .stderr(str::contains("--consensus-private-key"));

    Ok(())
}
