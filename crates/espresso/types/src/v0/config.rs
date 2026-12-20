use std::{num::NonZeroUsize, time::Duration};

use hotshot_types::{
    HotShotConfig, PeerConfig, ValidatorConfig, VersionedDaCommittee,
    addr::NetAddr,
    network::{BuilderType, NetworkConfig, RandomBuilderConfig},
    traits::signature_key::{SchemeId, SignatureKey},
    x25519,
};
use serde::{Deserialize, Serialize};
use url::Url;
use vec1::Vec1;

use crate::{PubKey, SeqTypes};

/// This struct defines the public Hotshot validator configuration.
/// Private key and state key pairs are excluded for security reasons.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PublicValidatorConfig {
    public_key: PubKey,
    stake_value: u64,
    is_da: bool,
    private_key: String,
    state_public_key: String,
    state_key_pair: String,
    x25519_key: Option<x25519::PublicKey>,
    p2p_addr: Option<NetAddr>,
}

impl From<ValidatorConfig<SeqTypes>> for PublicValidatorConfig {
    fn from(v: ValidatorConfig<SeqTypes>) -> Self {
        let ValidatorConfig::<SeqTypes> {
            public_key,
            private_key: _,
            stake_value,
            state_public_key,
            state_private_key: _,
            is_da,
            p2p_addr,
            x25519_keypair,
        } = v;

        Self {
            public_key,
            stake_value: stake_value.to::<u64>(),
            is_da,
            state_public_key: state_public_key.to_string(),
            private_key: "*****".into(),
            state_key_pair: "*****".into(),
            x25519_key: x25519_keypair.map(|x| x.public_key()),
            p2p_addr,
        }
    }
}

/// This struct defines the public Hotshot configuration parameters.
/// Our config module features a GET endpoint accessible via the route `/hotshot` to display the hotshot config parameters.
/// Hotshot config has sensitive information like private keys and such fields are excluded from this struct.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PublicHotShotConfig {
    start_threshold: (u64, u64),
    num_nodes_with_stake: NonZeroUsize,
    known_nodes_with_stake: Vec<PeerConfig<SeqTypes>>,
    known_da_nodes: Vec<PeerConfig<SeqTypes>>,
    #[serde(default)]
    da_committees: Vec<VersionedDaCommittee<SeqTypes>>,
    da_staked_committee_size: usize,
    fixed_leader_for_gpuvid: usize,
    next_view_timeout: u64,
    view_sync_timeout: Duration,
    num_bootstrap: usize,
    builder_timeout: Duration,
    data_request_delay: Duration,
    builder_urls: Vec1<Url>,
    start_proposing_view: u64,
    stop_proposing_view: u64,
    start_voting_view: u64,
    stop_voting_view: u64,
    start_proposing_time: u64,
    stop_proposing_time: u64,
    start_voting_time: u64,
    stop_voting_time: u64,
    epoch_height: u64,
    epoch_start_block: u64,
    #[serde(default = "default_stake_table_capacity")]
    stake_table_capacity: usize,
    #[serde(default = "default_drb_difficulty")]
    drb_difficulty: u64,
    #[serde(default = "default_drb_upgrade_difficulty")]
    drb_upgrade_difficulty: u64,
}

fn default_stake_table_capacity() -> usize {
    hotshot_types::light_client::DEFAULT_STAKE_TABLE_CAPACITY
}

/// Default DRB difficulty, set to 0 (intended to be overwritten)
fn default_drb_difficulty() -> u64 {
    0
}

/// Default DRB upgrade difficulty, set to 0 (intended to be overwritten)
fn default_drb_upgrade_difficulty() -> u64 {
    0
}

impl From<HotShotConfig<SeqTypes>> for PublicHotShotConfig {
    fn from(v: HotShotConfig<SeqTypes>) -> Self {
        // Destructure all fields from HotShotConfig to return an error
        // if new fields are added to HotShotConfig. This makes sure that we handle
        // all fields appropriately and do not miss any updates.
        let HotShotConfig::<SeqTypes> {
            start_threshold,
            num_nodes_with_stake,
            known_nodes_with_stake,
            known_da_nodes,
            da_committees,
            da_staked_committee_size,
            fixed_leader_for_gpuvid,
            next_view_timeout,
            view_sync_timeout,
            num_bootstrap,
            builder_timeout,
            data_request_delay,
            builder_urls,
            start_proposing_view,
            stop_proposing_view,
            start_voting_view,
            stop_voting_view,
            start_proposing_time,
            stop_proposing_time,
            start_voting_time,
            stop_voting_time,
            epoch_height,
            epoch_start_block,
            stake_table_capacity,
            drb_difficulty,
            drb_upgrade_difficulty,
        } = v;

        Self {
            start_threshold,
            num_nodes_with_stake,
            known_nodes_with_stake,
            known_da_nodes,
            da_committees,
            da_staked_committee_size,
            fixed_leader_for_gpuvid,
            next_view_timeout,
            view_sync_timeout,
            num_bootstrap,
            builder_timeout,
            data_request_delay,
            builder_urls,
            start_proposing_view,
            stop_proposing_view,
            start_voting_view,
            stop_voting_view,
            start_proposing_time,
            stop_proposing_time,
            start_voting_time,
            stop_voting_time,
            epoch_height,
            epoch_start_block,
            stake_table_capacity,
            drb_difficulty,
            drb_upgrade_difficulty,
        }
    }
}

impl PublicHotShotConfig {
    pub fn into_hotshot_config(self) -> HotShotConfig<SeqTypes> {
        HotShotConfig {
            start_threshold: self.start_threshold,
            num_nodes_with_stake: self.num_nodes_with_stake,
            known_nodes_with_stake: self.known_nodes_with_stake,
            known_da_nodes: self.known_da_nodes,
            da_committees: self.da_committees,
            da_staked_committee_size: self.da_staked_committee_size,
            fixed_leader_for_gpuvid: self.fixed_leader_for_gpuvid,
            next_view_timeout: self.next_view_timeout,
            view_sync_timeout: self.view_sync_timeout,
            num_bootstrap: self.num_bootstrap,
            builder_timeout: self.builder_timeout,
            data_request_delay: self.data_request_delay,
            builder_urls: self.builder_urls,
            start_proposing_view: self.start_proposing_view,
            stop_proposing_view: self.stop_proposing_view,
            start_voting_view: self.start_voting_view,
            stop_voting_view: self.stop_voting_view,
            start_proposing_time: self.start_proposing_time,
            stop_proposing_time: self.stop_proposing_time,
            start_voting_time: self.start_voting_time,
            stop_voting_time: self.stop_voting_time,
            epoch_height: self.epoch_height,
            epoch_start_block: self.epoch_start_block,
            stake_table_capacity: self.stake_table_capacity,
            drb_difficulty: self.drb_difficulty,
            drb_upgrade_difficulty: self.drb_upgrade_difficulty,
        }
    }

    pub fn known_nodes_with_stake(&self) -> Vec<PeerConfig<SeqTypes>> {
        self.known_nodes_with_stake.clone()
    }

    pub fn known_da_nodes(&self) -> Vec<PeerConfig<SeqTypes>> {
        self.known_da_nodes.clone()
    }

    pub fn blocks_per_epoch(&self) -> u64 {
        self.epoch_height
    }

    pub fn epoch_start_block(&self) -> u64 {
        self.epoch_start_block
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PublicNetworkConfig {
    rounds: usize,
    indexed_da: bool,
    transactions_per_round: usize,
    manual_start_password: Option<String>,
    num_bootrap: usize,
    next_view_timeout: u64,
    view_sync_timeout: Duration,
    builder_timeout: Duration,
    data_request_delay: Duration,
    node_index: u64,
    seed: [u8; 32],
    transaction_size: usize,
    key_type_name: String,
    config: PublicHotShotConfig,
    /// Served for peers running a release before this one, which refuse to start without a
    /// libp2p section in the config they fetch; they never read its bootstrap nodes.
    #[serde(default, skip_deserializing)]
    libp2p_config: LegacyLibp2pConfig,
    commit_sha: String,
    builder: BuilderType,
    random_builder: Option<RandomBuilderConfig>,
}

/// Always `{"bootstrap_nodes": []}` on the wire.
#[derive(Clone, Debug, Default, Serialize)]
struct LegacyLibp2pConfig {
    bootstrap_nodes: Vec<()>,
}

impl From<NetworkConfig<SeqTypes>> for PublicNetworkConfig {
    fn from(cfg: NetworkConfig<SeqTypes>) -> Self {
        Self {
            rounds: cfg.rounds,
            indexed_da: cfg.indexed_da,
            transactions_per_round: cfg.transactions_per_round,
            manual_start_password: Some("*****".into()),
            num_bootrap: cfg.num_bootrap,
            next_view_timeout: cfg.next_view_timeout,
            view_sync_timeout: cfg.view_sync_timeout,
            builder_timeout: cfg.builder_timeout,
            data_request_delay: cfg.data_request_delay,
            node_index: cfg.node_index,
            seed: cfg.seed,
            transaction_size: cfg.transaction_size,
            key_type_name: cfg.key_type_name,
            config: cfg.config.into(),
            libp2p_config: LegacyLibp2pConfig::default(),
            commit_sha: cfg.commit_sha,
            builder: cfg.builder,
            random_builder: cfg.random_builder,
        }
    }
}

impl PublicNetworkConfig {
    pub fn into_network_config(
        self,
        my_own_validator_config: ValidatorConfig<SeqTypes>,
    ) -> anyhow::Result<NetworkConfig<SeqTypes>> {
        let slh_dsa_key =
            PubKey::from_private_for(&my_own_validator_config.private_key, SchemeId::Hybrid);
        let node_index = self
            .config
            .known_nodes_with_stake
            .iter()
            .position(|peer| {
                let key = peer.stake_table_entry.stake_key;
                key == my_own_validator_config.public_key || Some(key) == slh_dsa_key
            })
            .unwrap_or_else(|| {
                tracing::info!(
                    bls_key = %my_own_validator_config.public_key,
                    "this node is not in the config's start-up stake table, so its node index is 0"
                );
                0
            }) as u64;

        Ok(NetworkConfig {
            rounds: self.rounds,
            indexed_da: self.indexed_da,
            transactions_per_round: self.transactions_per_round,
            manual_start_password: self.manual_start_password,
            num_bootrap: self.num_bootrap,
            next_view_timeout: self.next_view_timeout,
            view_sync_timeout: self.view_sync_timeout,
            builder_timeout: self.builder_timeout,
            data_request_delay: self.data_request_delay,
            node_index,
            seed: self.seed,
            transaction_size: self.transaction_size,
            key_type_name: self.key_type_name,
            config: self.config.into_hotshot_config(),
            commit_sha: self.commit_sha,
            builder: self.builder,
            random_builder: self.random_builder,
            public_keys: Vec::new(),
        })
    }

    pub fn hotshot_config(&self) -> PublicHotShotConfig {
        self.config.clone()
    }

    // Read-only accessors rather than public fields: `manual_start_password` is masked when a
    // `PublicNetworkConfig` is built, and a public constructor would let a real one through.

    pub fn commit_sha(&self) -> &str {
        &self.commit_sha
    }

    pub fn indexed_da(&self) -> bool {
        self.indexed_da
    }

    pub fn builder(&self) -> BuilderType {
        self.builder
    }
}

#[cfg(test)]
mod tests {
    use super::{NetworkConfig, PublicNetworkConfig};
    use crate::SeqTypes;

    /// `/v2/config/hotshot` renders this struct from the api crate, where these fields are
    /// private and cannot be destructured. Adding one below fails to compile until it is either
    /// served there or listed among the drops in `proto/v2/config.proto`.
    #[test]
    fn every_field_is_accounted_for_by_the_v2_config_api() {
        let PublicNetworkConfig {
            // Served.
            config: _,
            commit_sha: _,
            indexed_da: _,
            builder: _,
            // Dropped: orchestrator run parameters, the masked password, a Rust type name, the
            // timings and bootstrap count repeated here with stale values, and the empty libp2p
            // section served only to older peers.
            libp2p_config: _,
            rounds: _,
            transactions_per_round: _,
            transaction_size: _,
            node_index: _,
            seed: _,
            random_builder: _,
            manual_start_password: _,
            key_type_name: _,
            num_bootrap: _,
            next_view_timeout: _,
            view_sync_timeout: _,
            builder_timeout: _,
            data_request_delay: _,
        } = PublicNetworkConfig::from(NetworkConfig::<SeqTypes>::default());
    }

    /// A node from a release before this one fetches its config from peers and fails to start
    /// unless the JSON carries a libp2p section, so the key is served with no bootstrap nodes.
    #[test]
    fn serves_an_empty_libp2p_section_for_older_peers() {
        let config = PublicNetworkConfig::from(NetworkConfig::<SeqTypes>::default());
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(
            json["libp2p_config"],
            serde_json::json!({ "bootstrap_nodes": [] })
        );
        // Incoming values, including the non-empty lists older peers serve, are ignored.
        let mut with_peers = json.clone();
        with_peers["libp2p_config"] =
            serde_json::json!({ "bootstrap_nodes": [["12D3KooW", "/ip4/10.0.0.1/tcp/1769"]] });
        let parsed: PublicNetworkConfig = serde_json::from_value(with_peers).unwrap();
        assert!(parsed.libp2p_config.bootstrap_nodes.is_empty());
    }

    #[test]
    fn test_deserialize_from_old_config() {
        // pulled from decaf node
        let json_str = r#"
        {
  "rounds": 100,
  "indexed_da": false,
  "transactions_per_round": 10,
  "manual_start_password": "*****",
  "num_bootrap": 5,
  "next_view_timeout": 10,
  "view_sync_timeout": {
    "secs": 2,
    "nanos": 0
  },
  "builder_timeout": {
    "secs": 10,
    "nanos": 0
  },
  "data_request_delay": {
    "secs": 2,
    "nanos": 500000000
  },
  "node_index": 1,
  "seed": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
  "transaction_size": 100,
  "key_type_name": "jf_signature::bls_over_bn254::VerKey",
  "libp2p_config": {
    "bootstrap_nodes": []
  },
  "config": {
    "start_threshold": [100, 100],
    "num_nodes_with_stake": 100,
    "known_nodes_with_stake": [],
    "known_da_nodes": [],
    "da_staked_committee_size": 100,
    "fixed_leader_for_gpuvid": 1,
    "next_view_timeout": 12000,
    "view_sync_timeout": {
      "secs": 1,
      "nanos": 0
    },
    "num_bootstrap": 5,
    "builder_timeout": {
      "secs": 8,
      "nanos": 0
    },
    "data_request_delay": {
      "secs": 5,
      "nanos": 0
    },
    "builder_urls": [
      "https://builder.decaf.testnet.espresso.network/"
    ],
    "start_proposing_view": 0,
    "stop_proposing_view": 0,
    "start_voting_view": 0,
    "stop_voting_view": 0,
    "start_proposing_time": 0,
    "stop_proposing_time": 0,
    "start_voting_time": 0,
    "stop_voting_time": 0,
    "epoch_height": 3000,
    "epoch_start_block": 3160636
  },
  "cdn_marshal_address": null,
  "combined_network_config": null,
  "commit_sha": "",
  "builder": "Simple",
  "random_builder": null
}
        "#;
        let _public_config: PublicNetworkConfig = serde_json::from_str(json_str).unwrap();
    }

    /// A node finds its index in `known_nodes_with_stake` by either of its keys: its BLS key, or
    /// the pair of SLH-DSA and Ed448 keys of the secrets its private key holds.
    mod node_index {
        use alloy::primitives::U256;
        use hotshot_types::{
            PeerConfig, ValidatorConfig,
            consensus_signature::ConsensusPrivKey,
            ed448::{Ed448PrivKey, Ed448PubKey},
            hybrid::HybridPubKey,
            slh_dsa::{SlhDsaPrivKey, SlhDsaPubKey},
            traits::signature_key::SignatureKey,
        };

        use super::{NetworkConfig, PublicNetworkConfig};
        use crate::{PubKey, SeqTypes};

        /// The root of the SLH-DSA-SHA2-128f key whose key seed is the bytes 1 to 48, as
        /// `openssl genpkey -algorithm SLH-DSA-SHA2-128f -pkeyopt hexseed:0102..2f30` (OpenSSL
        /// 3.5) gives it. The key is a real one, so it also parses where hotshot-types derives
        /// the public half again and compares it.
        const NODE_SLH_DSA_ROOT: [u8; 16] = [
            0xa3, 0x35, 0x6a, 0x12, 0x83, 0xac, 0x92, 0xdc, 0xae, 0x6a, 0x36, 0x96, 0x0a, 0xce,
            0x26, 0x00,
        ];

        #[test]
        fn node_named_by_its_slh_dsa_key_takes_its_position() {
            let secret = node_slh_dsa_secret();
            let node = node_config(secret.clone());
            let peers = vec![
                slh_dsa_peer(1),
                slh_dsa_peer(2),
                peer_named(PubKey::Hybrid(HybridPubKey::new(
                    secret.public_key(),
                    node_ed448_secret().public_key(),
                ))),
                slh_dsa_peer(3),
            ];

            assert_eq!(node_index(peers, node), 2);
        }

        #[test]
        fn node_named_by_its_bls_key_takes_its_position() {
            let node = node_config(node_slh_dsa_secret());
            let peers = vec![bls_peer(1), node.public_config(), bls_peer(2)];

            assert_eq!(node_index(peers, node), 1);
        }

        /// The index `into_network_config` gives `node` in a config whose stake table is `peers`.
        fn node_index(peers: Vec<PeerConfig<SeqTypes>>, node: ValidatorConfig<SeqTypes>) -> u64 {
            let mut config = NetworkConfig::<SeqTypes>::default();
            config.config.known_nodes_with_stake = peers;
            PublicNetworkConfig::from(config)
                .into_network_config(node)
                .unwrap()
                .node_index
        }

        /// The node's validator config, whose private key holds `slh_dsa` and the secret of
        /// [`node_ed448_secret`] beside its BLS secret.
        fn node_config(slh_dsa: SlhDsaPrivKey) -> ValidatorConfig<SeqTypes> {
            let config = ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                [7; 32],
                0,
                U256::ONE,
                true,
            );
            let private_key =
                ConsensusPrivKey::new(config.private_key.bls().clone(), Some(slh_dsa))
                    .with_ed448(Some(node_ed448_secret()));
            ValidatorConfig {
                private_key,
                ..config
            }
        }

        fn node_slh_dsa_secret() -> SlhDsaPrivKey {
            let bytes: Vec<u8> = (1..=48).chain(NODE_SLH_DSA_ROOT).collect();
            SlhDsaPrivKey::try_from(bytes.as_slice()).unwrap()
        }

        fn node_ed448_secret() -> Ed448PrivKey {
            Ed448PrivKey::try_from([7; Ed448PrivKey::LEN].as_slice()).unwrap()
        }

        fn bls_peer(seed: u8) -> PeerConfig<SeqTypes> {
            ValidatorConfig::<SeqTypes>::generated_from_seed_indexed([seed; 32], 0, U256::ONE, true)
                .public_config()
        }

        /// A peer named by a pair of SLH-DSA and Ed448 keys that is not the node's.
        fn slh_dsa_peer(seed: u8) -> PeerConfig<SeqTypes> {
            peer_named(PubKey::Hybrid(HybridPubKey::new(
                SlhDsaPubKey::try_from([seed; 32].as_slice()).unwrap(),
                Ed448PubKey::try_from([seed; Ed448PubKey::LEN].as_slice()).unwrap(),
            )))
        }

        fn peer_named(key: PubKey) -> PeerConfig<SeqTypes> {
            PeerConfig {
                stake_table_entry: key.stake_table_entry(U256::ONE),
                ..bls_peer(100)
            }
        }
    }
}
