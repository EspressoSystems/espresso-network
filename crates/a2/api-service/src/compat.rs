//! The v1 paths that the state relay server and the light client prover read from a node's API.
//!
//! The API service serves v2, but the relay server and the prover ask for v1: the stake table of an
//! epoch and the hotshot config, to know whose signatures count, and the state certificate of an
//! epoch, which a proof carries across an epoch boundary. These paths answer them, in the format
//! their clients decode, and nothing else of v1. For main's nodes, which list the service among
//! their config peers and start from what it answers, the hotshot config is the whole network
//! config, which they complete from their genesis file as they would main's.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use espresso_api::error::to_status;
use espresso_types::{SeqTypes, config::PublicNetworkConfig, v0_4::StateCertQueryDataV2};
use hotshot_types::{
    data::{BlockNumber, EpochNumber},
    network::NetworkConfig,
    utils::root_block_in_epoch,
};
use serde_json::json;
use store_api::Store;

use crate::repair::{Certs, certs::Busy};

/// What the v1 paths answer from.
pub struct Compat {
    store: Arc<dyn Store>,

    /// The chain's configuration from its genesis file: its epochs and genesis stake table.
    config: NetworkConfig<SeqTypes>,

    /// The certificates the store lacks, from peers, if the API asks them.
    certs: Option<Arc<Certs>>,
}

impl Compat {
    pub fn new(store: Arc<dyn Store>, config: NetworkConfig<SeqTypes>) -> Self {
        Self {
            store,
            config,
            certs: None,
        }
    }

    /// Reads the certificates the store lacks from `certs`.
    pub fn with_certs(mut self, certs: Arc<Certs>) -> Self {
        self.certs = Some(certs);
        self
    }

    /// The DA committee of `epoch` on a chain that runs `version`, as main's nodes choose it.
    ///
    /// It is the committee of the genesis file's DA committees whose version the chain runs that
    /// starts latest by `epoch`, the later one in the file if two start together, or the genesis
    /// DA committee if none does. Without a version, it is the genesis DA committee.
    #[cfg(feature = "compat")]
    pub(crate) fn da_committee(
        &self,
        epoch: EpochNumber,
        version: Option<versions::Version>,
    ) -> Vec<hotshot_types::PeerConfig<SeqTypes>> {
        let chosen = version.and_then(|version| {
            self.config
                .config
                .da_committees
                .iter()
                .filter(|da| da.start_version <= version && da.start_epoch <= epoch.u64())
                .max_by_key(|da| da.start_epoch)
        });
        match chosen {
            Some(da) => da.committee.clone(),
            None => self.genesis_da_committee(),
        }
    }

    /// The genesis DA committee, of the views before the first epoch: its members with stake, as
    /// main's nodes keep it.
    #[cfg(feature = "compat")]
    pub(crate) fn genesis_da_committee(&self) -> Vec<hotshot_types::PeerConfig<SeqTypes>> {
        use hotshot_types::traits::signature_key::StakeTableEntryType;

        let members = self.config.config.known_da_nodes.iter();
        members
            .filter(|peer| !peer.stake_table_entry.stake().is_zero())
            .cloned()
            .collect()
    }

    /// Whether main's nodes hold the committees of `epoch` from their start: epochs 0 and 1, and
    /// the first epoch and the one after, which run on the genesis stake table.
    #[cfg(feature = "compat")]
    pub(crate) fn seeded(&self, epoch: EpochNumber) -> bool {
        let first = self.first_epoch();
        [0, 1, first, first + 1].contains(&epoch.u64())
    }

    /// How many blocks an epoch has, 0 without epochs.
    #[cfg(feature = "compat")]
    pub(crate) fn epoch_height(&self) -> u64 {
        self.config.config.epoch_height
    }

    /// The first epoch, which runs on the genesis stake table; 0 without epochs.
    #[cfg(feature = "compat")]
    pub(crate) fn first_epoch(&self) -> u64 {
        let config = &self.config.config;
        match config.epoch_height {
            0 => 0,
            height => {
                hotshot_types::utils::epoch_from_block_number(config.epoch_start_block, height)
            },
        }
    }

    /// The v1 paths, with the `/v1` prefix, the legacy `/v0` one, and without, as main's API
    /// serves them.
    ///
    /// For `main_nodes` the hotshot config is the whole network config. With `v1` the v1 API
    /// serves the stake table and the state certificate, so only the hotshot config is here.
    pub(crate) fn router(self: Arc<Self>, main_nodes: bool, v1: bool) -> Router {
        let config = if main_nodes {
            get(network_config)
        } else {
            get(hotshot_config)
        };
        let mut routes = Router::new().route("/config/hotshot", config);
        if !v1 {
            routes = routes
                .route("/node/stake-table/{epoch}", get(stake_table))
                .route("/availability/state-cert-v2/{epoch}", get(state_cert));
        }
        let routes = routes.with_state(self);
        Router::new()
            .merge(routes.clone())
            .nest("/v0", routes.clone())
            .nest("/v1", routes)
    }
}

async fn stake_table(State(compat): State<Arc<Compat>>, Path(epoch): Path<u64>) -> Response {
    match compat.store.stake_table(EpochNumber::new(epoch)).await {
        Ok(Some(table)) => Json(table).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            format!("no stake table of epoch {epoch} yet"),
        )
            .into_response(),
        Err(err) => internal(err),
    }
}

/// The parts of the hotshot config the relay server and the prover read: the epoch layout and the
/// genesis stake table.
async fn hotshot_config(State(compat): State<Arc<Compat>>) -> Response {
    let config = &compat.config.config;
    Json(json!({
        "config": {
            "epoch_height": config.epoch_height,
            "epoch_start_block": config.epoch_start_block,
            "known_nodes_with_stake": config.known_nodes_with_stake,
            "known_da_nodes": config.known_da_nodes,
        }
    }))
    .into_response()
}

/// The whole network config, in the format main's API serves it.
///
/// It is the config of the genesis file's stake table and epochs. Main's nodes apply the rest of
/// what their genesis file decides before they use it, as they do to the config main's API serves.
async fn network_config(State(compat): State<Arc<Compat>>) -> Response {
    Json(PublicNetworkConfig::from(compat.config.clone())).into_response()
}

async fn state_cert(State(compat): State<Arc<Compat>>, Path(epoch): Path<u64>) -> Response {
    let root = root_block_in_epoch(epoch, compat.config.config.epoch_height);
    let cert = match &compat.certs {
        Some(certs) => certs.state_cert(root).await,
        None => compat.store.state_cert(BlockNumber::new(root)).await,
    };
    match cert {
        Ok(Some(cert)) => Json(StateCertQueryDataV2::<SeqTypes>(cert)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            format!("no state certificate of epoch {epoch}"),
        )
            .into_response(),
        Err(err) => match err.downcast_ref::<Busy>() {
            Some(busy) => (StatusCode::SERVICE_UNAVAILABLE, busy.to_string()).into_response(),
            None => internal(err),
        },
    }
}

/// A failure of the store, without credentials its message may hold.
fn internal(err: anyhow::Error) -> Response {
    let message = to_status(err).message().to_string();
    (StatusCode::INTERNAL_SERVER_ERROR, message).into_response()
}

#[cfg(test)]
mod tests {
    use alloy::primitives::U256;
    use espresso_contract_deployer::network_config::{
        fetch_epoch_config_from_sequencer, fetch_stake_table_from_sequencer,
    };
    use espresso_types::PubKey;
    use hotshot_types::{
        PeerConfig,
        light_client::{StateKeyPair, StateVerKey},
        simple_certificate::LightClientStateUpdateCertificateV2,
        traits::signature_key::SignatureKey,
    };
    use http_client::{Client, error::ClientErr};
    use store_api::Parts;
    use store_service::LocalStore;
    use tokio::net::TcpListener;
    use url::Url;
    use vbs::version::StaticVersion;

    use super::*;
    use crate::{
        ApiService,
        tests::{item_at, memory_store},
    };

    const EPOCH_HEIGHT: u64 = 10;

    /// The URL paths the API may be given as, as main's API serves them.
    const PREFIXES: [&str; 3] = ["", "v0/", "v1/"];

    /// The relay server reads the epoch layout and the stake tables with these very functions,
    /// under each prefix it may be given.
    #[tokio::test]
    async fn answers_the_relay_server() {
        let store = memory_store();
        let epoch = EpochNumber::new(2);
        store.save_stake_table(epoch, &committee()).await.unwrap();
        let base = serve(&store, |api| api).await;
        for prefix in PREFIXES {
            let url = base.join(prefix).unwrap();
            let config = fetch_epoch_config_from_sequencer(&url).await.unwrap();
            assert_eq!(config, (EPOCH_HEIGHT, 1), "{prefix}");
            let genesis = fetch_stake_table_from_sequencer(&url, None).await.unwrap();
            assert_eq!(genesis.0, committee(), "{prefix}");
            let table = fetch_stake_table_from_sequencer(&url, Some(epoch))
                .await
                .unwrap();
            assert_eq!(table.0, committee(), "{prefix}");
            // The fetch function retries for a while on a missing table, so ask directly, and
            // tell a missing table from a missing route by the answer.
            let next = url.join("node/stake-table/3").unwrap();
            let response = reqwest::get(next).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{prefix}");
            let text = response.text().await.unwrap();
            assert_eq!(text, "no stake table of epoch 3 yet", "{prefix}");
        }
    }

    /// A node of main's that lists the service among its config peers reads its whole network
    /// config, and finds itself in the stake table, under each prefix it may be given. The relay
    /// server reads it too. Without `with_main_nodes` only what the relay server reads is served.
    #[cfg(feature = "compat")]
    #[tokio::test]
    async fn answers_a_main_node_for_its_config() {
        let base = serve(&memory_store(), ApiService::with_main_nodes).await;
        for prefix in PREFIXES {
            let url = base.join(prefix).unwrap().join("config/hotshot").unwrap();
            let public: PublicNetworkConfig = reqwest::get(url)
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let validator = hotshot_types::ValidatorConfig::generated_from_seed_indexed(
                [0; 32],
                2,
                U256::from(100),
                true,
            );
            let config = public.into_network_config(validator).unwrap();
            assert_eq!(config.node_index, 2, "{prefix}");
            assert_eq!(
                config.config.known_nodes_with_stake,
                committee(),
                "{prefix}"
            );
            assert_eq!(config.config.known_da_nodes, committee(), "{prefix}");
            assert_eq!(config.config.epoch_height, EPOCH_HEIGHT, "{prefix}");
            assert_eq!(config.config.epoch_start_block, 1, "{prefix}");
            let relayed = fetch_epoch_config_from_sequencer(&base.join(prefix).unwrap()).await;
            assert_eq!(relayed.unwrap(), (EPOCH_HEIGHT, 1), "{prefix}");
        }
        let base = serve(&memory_store(), |api| api).await;
        let url = base.join("v1/config/hotshot").unwrap();
        let partial = reqwest::get(url)
            .await
            .unwrap()
            .json::<PublicNetworkConfig>()
            .await;
        assert!(partial.is_err());
    }

    /// The prover reads the state certificate of an epoch as JSON, as here, under each prefix it
    /// may be given. The certificate is at the root block inside the epoch.
    #[tokio::test]
    async fn answers_the_prover() {
        let store = memory_store();
        let epoch = 2;
        // Epoch 2 ends at block 20, and its root is five blocks before.
        let root = 15;
        assert_eq!(root_block_in_epoch(epoch, EPOCH_HEIGHT), root);
        store
            .save_block(&item_at(root).await, &Parts::default())
            .await
            .unwrap();
        let cert = LightClientStateUpdateCertificateV2::<SeqTypes> {
            epoch: EpochNumber::new(epoch),
            light_client_state: Default::default(),
            next_stake_table_state: Default::default(),
            signatures: Vec::<(StateVerKey, _, _)>::new(),
            auth_root: Default::default(),
        };
        let parts = Parts {
            state_cert: Some(cert.clone()),
            ..Default::default()
        };
        store
            .save_parts(BlockNumber::new(root), &parts)
            .await
            .unwrap();
        let base = serve(&store, |api| api).await;

        for prefix in PREFIXES {
            let client = Client::<ClientErr, StaticVersion<0, 1>>::new(base.join(prefix).unwrap());
            let get = |epoch: u64| {
                client
                    .get::<StateCertQueryDataV2<SeqTypes>>(&format!(
                        "availability/state-cert-v2/{epoch}"
                    ))
                    .header("Accept", "application/json")
                    .send()
            };
            assert_eq!(get(epoch).await.unwrap().0, cert, "{prefix}");
            let missing = get(epoch + 1).await.unwrap_err().to_string();
            assert!(
                missing.contains("no state certificate of epoch 3"),
                "{prefix}: {missing}"
            );
        }
    }

    fn committee() -> Vec<PeerConfig<SeqTypes>> {
        (0..4)
            .map(|i| PeerConfig {
                stake_table_entry: PubKey::generated_from_seed_indexed([0; 32], i)
                    .0
                    .stake_table_entry(U256::from(100)),
                state_ver_key: StateKeyPair::generate_from_seed_indexed([0; 32], i).ver_key(),
                connect_info: None,
            })
            .collect()
    }

    /// Serves the API with the v1 paths over `store`, as `configure` makes it, returning its URL as
    /// the relay server is given it.
    async fn serve(store: &LocalStore, configure: fn(ApiService) -> ApiService) -> Url {
        let mut config = NetworkConfig::<SeqTypes>::default();
        config.config.known_nodes_with_stake = committee();
        config.config.known_da_nodes = committee();
        config.config.epoch_height = EPOCH_HEIGHT;
        config.config.epoch_start_block = 1;
        let store: Arc<dyn Store> = Arc::new(store.clone());
        let consensus = "http://127.0.0.1:1".parse().unwrap();
        let service = ApiService::new(store.clone(), &consensus, EPOCH_HEIGHT)
            .unwrap()
            .with_compat(Compat::new(store, config));
        let service = configure(service);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(service.serve(listener));
        url.parse().unwrap()
    }
}
