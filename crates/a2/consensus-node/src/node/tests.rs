use std::{sync::Arc, time::Duration};

use consensus_store_redb::RedbStore;
use espresso_genesis::Genesis;
use espresso_types::{Leaf2, NodeState, SeqTypes, ValidatedState};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    light_client::StateKeyPair,
    signature_key::BLSPubKey,
    simple_certificate::QuorumCertificate2,
    traits::{signature_key::SignatureKey, states::ValidatedState as _},
    x25519,
};
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use super::{Config, run};
use crate::{
    payloads::DEFAULT_CAPACITY,
    store::{Anchor, ConsensusStore, Import},
    writer::DEFAULT_DECIDE_LOG_HEIGHTS,
};

/// A node that decided before does not start without state peers: it resumes from a state that
/// holds only what its anchor's header commits to, and could not fill in the rest.
#[tokio::test]
async fn refuses_a_stored_anchor_without_state_peers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("consensus.redb");
    let state = NodeState::mock();
    let genesis_state = ValidatedState::genesis(&state).0;
    let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
    let anchor = Anchor {
        leaf: Leaf2::genesis(&genesis_state, &state, upgrade.base).await,
        cert1: QuorumCertificate2::genesis(&genesis_state, &state, upgrade).await,
        cert2: None,
    };
    let store = Arc::new(RedbStore::open(&path).unwrap());
    ConsensusStore::<SeqTypes, _>::open(store, async || {
        Ok(Import {
            proposals: Vec::new(),
            locked_qc: None,
            boundary_qc: None,
            acted_view: None,
            restart_view: None,
            upgrade_cert: None,
            state_cert: None,
            pending_state_certs: Vec::new(),
            anchor: Some(anchor),
        })
    })
    .await
    .unwrap();

    let err = run(config(path), Box::new(NoMetrics)).await.unwrap_err();
    assert!(format!("{err:#}").contains("needs state peers"), "{err:#}");
}

fn config(store: std::path::PathBuf) -> Config {
    let genesis = Genesis::from_file(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../data/genesis/demo-ff.toml"
    ))
    .unwrap();
    Config {
        genesis,
        staking_key: BLSPubKey::generated_from_seed_indexed([0; 32], 0)
            .1
            .bls()
            .clone(),
        state_key: StateKeyPair::generate_from_seed_indexed([0; 32], 0).sign_key(),
        x25519_key: x25519::Keypair::generated_from_seed_indexed([0; 32], 0)
            .unwrap()
            .secret_key(),
        l1: vec!["http://localhost:1".parse().unwrap()],
        store,
        bind: "127.0.0.1:0".parse().unwrap(),
        api: "127.0.0.1:0".parse().unwrap(),
        api_url: "http://localhost:1".parse().unwrap(),
        state_peers: Vec::new(),
        catchup_base_timeout: Duration::from_secs(1),
        decide_log_heights: DEFAULT_DECIDE_LOG_HEIGHTS,
        max_unacked_payloads: DEFAULT_CAPACITY,
        empty_block_delay: Duration::from_secs(1),
        relay: None,
    }
}
