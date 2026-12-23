use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use client::SequencerClient;
use espresso_node::Genesis;
use espresso_types::{PubKey, SeqTypes, UpgradeMode};
use futures::{StreamExt, future::join_all};
use hotshot_types::{
    PeerConfig,
    slh_dsa::SlhDsaPrivKey,
    traits::{
        block_contents::BlockHeader,
        signature_key::{SchemeId, SignatureKey},
    },
    utils::{epoch_from_block_number, is_epoch_root},
};
use tagged_base64::TaggedBase64;
use tokio::time::sleep;
use url::Url;
use versions::{
    DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, LARGE_BLOCK_VERSION,
    NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, Upgrade,
};

use crate::{
    common::{NativeDemo, TestRequirements, TestRuntime, load_genesis_file},
    smoke::assert_native_demo_works,
};

async fn assert_upgrade_happens(genesis: &Genesis, upgrade: Upgrade) -> Result<()> {
    dotenvy::dotenv()?;

    let mut runtime = TestRuntime::from_requirements(Default::default())
        .await
        .unwrap();
    println!("Testing upgrade {runtime:?}");

    let initial = runtime.test_state().await;
    println!("Initial State:{initial}");

    let clients = runtime.config.sequencer_clients.clone();

    // Test is limited to those sequencers with correct modules
    // enabled. It would be less fragile if we could discover them.
    let subscriptions = join_all(clients.iter().map(|c| c.subscribe_headers(0)))
        .await
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut stream = futures::stream::iter(subscriptions).flatten_unordered(None);
    let mut iteration = 0u64;
    let mut last_base_block: Option<(u64, u64)> = None;

    while let Some(header) = stream.next().await {
        let header = header.unwrap();
        iteration += 1;

        if iteration.is_power_of_two() {
            println!(
                "block: height={}, version={}",
                header.height(),
                header.version()
            );
        }

        // TODO is it possible to discover the view at which upgrade should be finished?
        // First few views should be `Base` version.
        // The genesis header has the genesis version, which can be older than the base version.
        if (1..=20).contains(&header.height()) {
            assert_eq!(header.version(), upgrade.base);
        }

        if header.version() == upgrade.base {
            last_base_block = Some((header.height(), header.timestamp_millis()));
        }

        if header.version() == upgrade.target {
            if let Some((prev_height, prev_ts)) = last_base_block {
                let gap_ms = header.timestamp_millis().saturating_sub(prev_ts);
                println!(
                    "upgrade gap: {:.2}s between block {} (v{}) and block {} (v{})",
                    gap_ms as f64 / 1000.0,
                    prev_height,
                    upgrade.base,
                    header.height(),
                    upgrade.target,
                );
            }
            println!("header version matched! height={:?}", header.height());
            break;
        }

        let wait_until_view = match genesis.upgrades[&upgrade.target].mode.clone() {
            // It usually takes about 120 blocks to get to the upgrade, wait a bit longer.
            UpgradeMode::View(upgrade) => upgrade.start_proposing_view + 200,
            UpgradeMode::Time(_time_based_upgrade) => {
                unimplemented!("Time based upgrade not supported yet")
            },
        };

        if header.height() > wait_until_view {
            panic!("Waited until {wait_until_view} but upgrade did not happen");
        }
    }

    Ok(())
}

/// Returns the running demo, so that a test can check more after the upgrade.
async fn run_upgrade_test(genesis_path: &str, upgrade: Upgrade) -> Result<NativeDemo> {
    let genesis = load_genesis_file(genesis_path)?;
    // The only transactions that land come from the load generators, one per
    // ESPRESSO_SUBMIT_TRANSACTIONS_DELAY each. At the default 2s the txn requirement
    // (2 * block_height) would dominate runtime; submit faster.
    let env_overrides = vec![
        (
            "ESPRESSO_NODE_GENESIS_FILE".to_string(),
            genesis_path.to_string(),
        ),
        (
            "ESPRESSO_SUBMIT_TRANSACTIONS_DELAY".to_string(),
            "200ms".to_string(),
        ),
    ];
    let demo = NativeDemo::run(None, Some(env_overrides))?;

    assert_native_demo_works(Default::default()).await?;
    assert_upgrade_happens(&genesis, upgrade).await?;

    let epoch_length = genesis.epoch_height.expect("epoch_height set in genesis");
    let epoch_start_block = genesis.epoch_start_block.unwrap_or(1);

    let first_epoch = epoch_from_block_number(epoch_start_block, epoch_length);

    let first_reward_block = if upgrade.target >= EPOCH_REWARD_VERSION {
        Some((first_epoch + 3) * epoch_length + 1)
    } else if upgrade.target >= DRB_AND_HEADER_UPGRADE_VERSION {
        Some((first_epoch + 1) * epoch_length + 1)
    } else {
        None
    };

    let expected_block_height = if upgrade.target >= EPOCH_REWARD_VERSION {
        (first_epoch + 3) * epoch_length + 10
    } else {
        (first_epoch + 2) * epoch_length + 10
    };

    println!("Upgrade test config:");
    println!("  epoch_start_block: {epoch_start_block}");
    println!("  epoch_length: {epoch_length}");
    println!("  first_epoch: {first_epoch}");
    println!("  first_reward_block: {first_reward_block:?}");
    println!("  expected_block_height: {expected_block_height}");

    let progress_requirements = TestRequirements {
        block_height_increment: expected_block_height,
        txn_count_increment: 2 * expected_block_height,
        // The light client proves one epoch after the other, which takes minutes on CI.
        global_timeout: Duration::from_secs(900),
        first_reward_block,
        // For V5 (EPOCH_REWARD_VERSION), require a claim whose merkle proof was built against
        // an LC state at or after first_reward_block, proving the new per-epoch reward tree
        // is in use.
        claim_after_lc_block: if upgrade.target >= EPOCH_REWARD_VERSION {
            first_reward_block
        } else {
            None
        },
        ..Default::default()
    };

    assert_native_demo_works(progress_requirements).await?;

    Ok(demo)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_native_demo_large_block_upgrade() -> Result<()> {
    run_upgrade_test(
        "data/genesis/demo-large-block-upgrade.toml",
        Upgrade::new(NEW_PROTOCOL_VERSION, LARGE_BLOCK_VERSION),
    )
    .await?;
    Ok(())
}

/// The local demo upgrades to the signing version, and a committee named by the SLH-DSA keys of
/// `.env` then produces blocks, light client updates and claimable rewards.
#[tokio::test(flavor = "multi_thread")]
async fn test_native_demo_signing_upgrade() -> Result<()> {
    let genesis_path = "data/genesis/demo-signing-upgrade.toml";
    let epoch_height = load_genesis_file(genesis_path)?
        .epoch_height
        .expect("epoch_height set in genesis");

    let _demo = run_upgrade_test(
        genesis_path,
        Upgrade::new(LARGE_BLOCK_VERSION, SLH_DSA_VERSION),
    )
    .await?;

    let epoch = assert_slh_dsa_committee_takes_over(epoch_height).await?;
    let first_slh_dsa_block = (epoch - 1) * epoch_height + 1;
    assert_native_demo_works(TestRequirements {
        first_reward_block: Some(first_slh_dsa_block),
        claim_after_lc_block: Some(first_slh_dsa_block),
        global_timeout: Duration::from_secs(600),
        ..Default::default()
    })
    .await
}

/// Returns the first epoch that signs with SLH-DSA.
async fn assert_slh_dsa_committee_takes_over(epoch_height: u64) -> Result<u64> {
    let runtime = TestRuntime::from_requirements(Default::default()).await?;
    let api_url = &runtime.config.sequencer_api_url;

    let epoch = wait_for_first_slh_dsa_epoch(api_url, epoch_height).await?;

    let last_bls_table = stake_table_keys(api_url, epoch - 1).await?;
    ensure!(
        last_bls_table.iter().all(|k| k.scheme() == SchemeId::Bls),
        "epoch {} is before the switch but its stake table is {last_bls_table:?}",
        epoch - 1
    );

    let slh_dsa_table = stake_table_keys(api_url, epoch).await?;
    let node_keys = demo_node_slh_dsa_keys()?;
    ensure!(
        slh_dsa_table == node_keys,
        "stake table of epoch {epoch} is {slh_dsa_table:?}, but the nodes sign with {node_keys:?}"
    );
    println!("epoch {epoch} signs with the SLH-DSA keys of the demo nodes");
    Ok(epoch)
}

/// Waits for a block of the first epoch that signs with SLH-DSA, and returns that epoch.
///
/// The stake table of an epoch is selected at the root block two epochs before it.
async fn wait_for_first_slh_dsa_epoch(api_url: &Url, epoch_height: u64) -> Result<u64> {
    let mut headers = SequencerClient::new(api_url.clone())
        .subscribe_headers(0)
        .await?;
    let mut first_slh_dsa_epoch = None;

    while let Some(header) = headers.next().await {
        let header = header?;
        let height = header.height();
        let epoch = epoch_from_block_number(height, epoch_height);

        if first_slh_dsa_epoch.is_none()
            && is_epoch_root(height, epoch_height)
            && header.version() >= SLH_DSA_VERSION
        {
            println!("first epoch root of v{SLH_DSA_VERSION}: block {height}, epoch {epoch}");
            first_slh_dsa_epoch = Some(epoch + 2);
        }
        if first_slh_dsa_epoch == Some(epoch) {
            println!("first block of SLH-DSA epoch {epoch}: {height}");
            return Ok(epoch);
        }
    }
    Err(anyhow!("header stream ended before an SLH-DSA epoch"))
}

/// The keys that name the validators in the stake table of `epoch`.
async fn stake_table_keys(api_url: &Url, epoch: u64) -> Result<HashSet<PubKey>> {
    let url = api_url.join(&format!("v1/node/stake-table/{epoch}"))?;
    let mut attempt = 1;
    let peers = loop {
        match fetch_stake_table(url.clone()).await {
            Ok(peers) => break peers,
            Err(err) if attempt == 5 => return Err(err).context(format!("fetching {url}")),
            Err(err) => println!("fetching {url}, attempt {attempt}: {err:#}"),
        }
        attempt += 1;
        sleep(Duration::from_secs(1)).await;
    };
    ensure!(!peers.is_empty(), "stake table of epoch {epoch} is empty");
    Ok(peers
        .iter()
        .map(|peer| PubKey::public_key(&peer.stake_table_entry))
        .collect())
}

async fn fetch_stake_table(url: Url) -> Result<Vec<PeerConfig<SeqTypes>>> {
    let response = reqwest::Client::new()
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// The public keys of the SLH-DSA secrets the demo nodes read from `.env`.
fn demo_node_slh_dsa_keys() -> Result<HashSet<PubKey>> {
    (0..5)
        .map(|node| {
            let name = format!("ESPRESSO_DEMO_NODE_SLH_DSA_PRIVATE_KEY_{node}");
            let secret = TaggedBase64::parse(&dotenvy::var(&name).context(name.clone())?)
                .map_err(|err| anyhow!("{name}: {err}"))?;
            let secret =
                SlhDsaPrivKey::try_from(&secret).map_err(|err| anyhow!("{name}: {err}"))?;
            Ok(PubKey::SlhDsa(secret.public_key()))
        })
        .collect()
}
