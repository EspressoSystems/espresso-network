//! The genesis file of an Espresso chain: the parameters it starts with, including the stake
//! table of its first epochs.

use std::{
    cmp::max,
    collections::{BTreeMap, HashMap},
    fmt::{self, Display, Formatter},
    path::{Path, PathBuf},
    str::FromStr,
};

use alloy::primitives::{Address, U256};
use anyhow::{Context, Ok, ensure};
use espresso_types::{
    FeeAccount, FeeAmount, GenesisHeader, L1BlockInfo, L1Client, PubKey, SeqTypes, Timestamp,
    Upgrade, v0_3::ChainConfig,
};
use hotshot_types::{
    PeerConfig, VersionedDaCommittee,
    data::EpochNumber,
    network::{NetworkConfig, PeerConfigKeys},
    traits::signature_key::SignatureKey,
    utils::epoch_from_block_number,
    version_ser,
};
use serde::{Deserialize, Serialize, Serializer};
use url::Url;
use vbs::version::Version;
use versions::{DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION};

/// A location from which to load the genesis file.
///
/// Accepts a plain filesystem path (e.g. `/etc/espresso/genesis.toml`) or an `http://` /
/// `https://` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenesisSource {
    Path(PathBuf),
    Http(Url),
}

impl FromStr for GenesisSource {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        if s.starts_with("http://") || s.starts_with("https://") {
            let url = Url::parse(s).with_context(|| format!("invalid genesis URL: {s}"))?;
            Ok(Self::Http(url))
        } else {
            Ok(Self::Path(PathBuf::from(s)))
        }
    }
}

impl Display for GenesisSource {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(p) => write!(f, "{}", p.display()),
            Self::Http(u) => write!(f, "{u}"),
        }
    }
}

impl Serialize for GenesisSource {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// Initial configuration of an Espresso stake table.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct StakeTableConfig {
    pub capacity: usize,

    /// The stake table the chain starts with, in order, with the DA committee marked in it.
    ///
    /// It governs the blocks before epochs and the first two epochs; later stake tables come
    /// from L1. Its order matters, since certificates of those blocks are verified against it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genesis: Vec<PeerConfigKeys<SeqTypes>>,
}

/// An L1 block from which an Espresso chain should start syncing.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum L1Finalized {
    /// Complete block info.
    ///
    /// This allows a validator to specify the exact, existing L1 block to start syncing from. A
    /// validator that specifies a specific L1 block will not be able to reach consensus with a
    /// malicious validator that starts from a different L1 block.
    Block(L1BlockInfo),

    /// An L1 block number to sync from.
    ///
    /// This allows a validator to specify a future L1 block whose hash is not yet known, and start
    /// syncing only when a finalized block with the given number becomes available. The configured
    /// L1 client will be used to fetch the rest of the block info once available.
    Number { number: u64 },

    /// A time from which to start syncing L1 blocks.
    ///
    /// This allows a validator to specify a future time at which the network should start. The
    /// network will start syncing from the first L1 block with timestamp greater than or equal to
    /// this, once said block is finalized.
    Timestamp { timestamp: Timestamp },
}

/// Genesis of an Espresso chain.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Genesis {
    #[serde(with = "version_ser")]
    pub base_version: Version,
    #[serde(with = "version_ser")]
    pub upgrade_version: Version,
    #[serde(with = "version_ser")]
    pub genesis_version: Version,
    pub epoch_height: Option<u64>,
    pub drb_difficulty: Option<u64>,
    pub drb_upgrade_difficulty: Option<u64>,
    pub epoch_start_block: Option<u64>,
    pub stake_table_capacity: Option<usize>,
    pub chain_config: ChainConfig,
    pub stake_table: StakeTableConfig,
    #[serde(default)]
    pub accounts: HashMap<FeeAccount, FeeAmount>,
    pub l1_finalized: L1Finalized,
    pub header: GenesisHeader,
    #[serde(rename = "upgrade", with = "upgrade_ser")]
    #[serde(default)]
    pub upgrades: BTreeMap<Version, Upgrade>,
    #[serde(default)]
    pub da_committees: Option<Vec<VersionedDaCommittee<SeqTypes>>>,
}

impl Genesis {
    pub fn max_base_fee(&self) -> FeeAmount {
        let mut base_fee = self.chain_config.base_fee;

        let upgrades: Vec<&Upgrade> = self.upgrades.values().collect();

        for upgrade in upgrades {
            let chain_config = upgrade.upgrade_type.chain_config();

            if let Some(cf) = chain_config {
                base_fee = std::cmp::max(cf.base_fee, base_fee);
            }
        }

        base_fee
    }

    /// `max_block_size` per protocol version: base version and upgrades with a chain config.
    pub fn block_sizes(&self) -> BTreeMap<Version, u64> {
        let upgrades = self.upgrades.iter().filter_map(|(version, upgrade)| {
            let cf = upgrade.upgrade_type.chain_config()?;
            Some((*version, *cf.max_block_size))
        });
        std::iter::once((self.base_version, *self.chain_config.max_block_size))
            .chain(upgrades)
            .collect()
    }

    /// The network config of a node with key `node_key`, built from the genesis stake table, or
    /// `None` if the genesis file has none.
    ///
    /// The node's index is its position in the table, or the table's length for a node outside
    /// it. Everything else that genesis decides is applied separately.
    pub fn network_config(&self, node_key: &PubKey) -> Option<NetworkConfig<SeqTypes>> {
        let genesis = &self.stake_table.genesis;
        if genesis.is_empty() {
            return None;
        }
        let peer = |keys: &PeerConfigKeys<SeqTypes>| PeerConfig {
            stake_table_entry: keys
                .stake_table_key
                .stake_table_entry(U256::from(keys.stake)),
            state_ver_key: keys.state_ver_key.clone(),
            connect_info: keys.connect_info.clone(),
        };
        let mut config = NetworkConfig::<SeqTypes> {
            node_index: genesis
                .iter()
                .position(|keys| keys.stake_table_key == *node_key)
                .unwrap_or(genesis.len()) as u64,
            ..Default::default()
        };
        config.config.known_nodes_with_stake = genesis.iter().map(peer).collect();
        config.config.known_da_nodes = genesis.iter().filter(|keys| keys.da).map(peer).collect();
        Some(config)
    }

    /// The network config of a process without stake, such as an API instance: the genesis stake
    /// table, the epochs and the DA committees.
    pub fn unstaked_network_config(&self) -> anyhow::Result<NetworkConfig<SeqTypes>> {
        // Any key outside the stake table reads it.
        let (key, _) = PubKey::generated_from_seed_indexed([0; 32], u64::MAX);
        let mut config = self
            .network_config(&key)
            .context("the genesis file has no stake table")?;
        config.config.epoch_height = self.epoch_height.unwrap_or_default();
        config.config.epoch_start_block = self.epoch_start_block.unwrap_or_default();
        config.config.da_committees = self.da_committees.clone().unwrap_or_default();
        Ok(config)
    }

    /// The first epoch, which runs on the genesis stake table.
    ///
    /// Fails when `epoch_height` is missing or zero.
    pub fn first_epoch(&self) -> anyhow::Result<EpochNumber> {
        let epoch_height = self
            .epoch_height
            .filter(|&height| height > 0)
            .context("genesis needs a positive epoch_height")?;
        let start = self.epoch_start_block.unwrap_or_default();
        Ok(EpochNumber::new(epoch_from_block_number(
            start,
            epoch_height,
        )))
    }
}

impl Genesis {
    /// Validate that required fields are present for the configured protocol versions.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.genesis_version <= self.base_version,
            "genesis_version cannot be greater than base_version"
        );

        let version = max(self.base_version, self.upgrade_version);

        if version >= EPOCH_VERSION {
            self.epoch_height
                .context("epoch_height missing from genesis")?;
            self.epoch_start_block
                .context("epoch_start_block missing from genesis")?;
        }

        if version >= DRB_AND_HEADER_UPGRADE_VERSION {
            self.drb_difficulty
                .context("drb_difficulty missing from genesis")?;
            self.drb_upgrade_difficulty
                .context("drb_upgrade_difficulty missing from genesis")?;
        }

        Ok(())
    }

    pub async fn validate_fee_contract(&self, l1: &L1Client) -> anyhow::Result<()> {
        if let Some(fee_contract_address) = self.chain_config.fee_contract {
            tracing::info!("validating fee contract at {fee_contract_address:x}");

            if !l1
                .retry_on_all_providers(|| l1.is_proxy_contract(fee_contract_address))
                .await
                .context("checking if fee contract is a proxy")?
            {
                anyhow::bail!("Fee contract address {fee_contract_address:x} is not a proxy");
            }
        }

        // now iterate over each upgrade type and validate the fee contract if it exists
        for (version, upgrade) in &self.upgrades {
            let chain_config = &upgrade.upgrade_type.chain_config();

            if chain_config.is_none() {
                continue;
            }

            let chain_config = chain_config.unwrap();

            if let Some(fee_contract_address) = chain_config.fee_contract {
                if fee_contract_address == Address::default() {
                    anyhow::bail!("Fee contract cannot use the zero address");
                } else if !l1
                    .retry_on_all_providers(|| l1.is_proxy_contract(fee_contract_address))
                    .await
                    .context(format!(
                        "checking if fee contract is a proxy in upgrade {version}",
                    ))?
                {
                    anyhow::bail!("Fee contract's address is not a proxy");
                }
            } else {
                // The Fee Contract address has to be provided for an upgrade so return an error
                anyhow::bail!("Fee contract's address for the upgrade is missing");
            }
        }
        // TODO: it's optional for the fee contract to be included in a proxy in v1 so no need to panic but revisit this after v1 https://github.com/EspressoSystems/espresso-network/pull/2000#discussion_r1765174702
        Ok(())
    }
}

mod upgrade_ser {
    use std::{collections::BTreeMap, fmt};

    use espresso_types::{
        Upgrade, UpgradeType,
        v0_1::{TimeBasedUpgrade, UpgradeMode, ViewBasedUpgrade},
    };
    use serde::{
        Deserialize, Deserializer, Serialize, Serializer,
        de::{self, SeqAccess, Visitor},
        ser::SerializeSeq,
    };
    use vbs::version::Version;

    pub fn serialize<S>(map: &BTreeMap<Version, Upgrade>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub struct Fields {
            pub version: String,
            #[serde(flatten)]
            pub mode: UpgradeMode,
            #[serde(flatten)]
            pub upgrade_type: UpgradeType,
        }

        let mut seq = serializer.serialize_seq(Some(map.len()))?;
        for (version, upgrade) in map {
            seq.serialize_element(&Fields {
                version: version.to_string(),
                mode: upgrade.mode.clone(),
                upgrade_type: upgrade.upgrade_type.clone(),
            })?
        }
        seq.end()
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<Version, Upgrade>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct VecToHashMap;

        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub struct Fields {
            pub version: String,
            // If both `time_based` and `view_based` fields are provided
            // and we use an enum for deserialization, then one of the variant fields will be ignored.
            // We want to raise an error in such a case to avoid ambiguity
            #[serde(flatten)]
            pub time_based: Option<TimeBasedUpgrade>,
            #[serde(flatten)]
            pub view_based: Option<ViewBasedUpgrade>,
            #[serde(flatten)]
            pub upgrade_type: UpgradeType,
        }

        impl<'de> Visitor<'de> for VecToHashMap {
            type Value = BTreeMap<Version, Upgrade>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a vector of tuples (key-value pairs)")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<BTreeMap<Version, Upgrade>, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut map = BTreeMap::new();

                while let Some(fields) = seq.next_element::<Fields>()? {
                    // add try_from in Version
                    let version: Vec<_> = fields.version.split('.').collect();

                    let version = Version {
                        major: version[0]
                            .parse()
                            .map_err(|_| de::Error::custom("invalid version format"))?,
                        minor: version[1]
                            .parse()
                            .map_err(|_| de::Error::custom("invalid version format"))?,
                    };

                    match (fields.time_based, fields.view_based) {
                        (Some(_), Some(_)) => {
                            return Err(de::Error::custom(
                                "both view and time mode parameters are set",
                            ));
                        },
                        (None, None) => {
                            return Err(de::Error::custom(
                                "no view or time mode parameters provided",
                            ));
                        },
                        (None, Some(v)) => {
                            if v.start_proposing_view > v.stop_proposing_view {
                                return Err(de::Error::custom(
                                    "stop_proposing_view is less than start_proposing_view",
                                ));
                            }

                            map.insert(
                                version,
                                Upgrade {
                                    mode: UpgradeMode::View(v),
                                    upgrade_type: fields.upgrade_type,
                                },
                            );
                        },
                        (Some(t), None) => {
                            if t.start_proposing_time.unix_timestamp()
                                > t.stop_proposing_time.unix_timestamp()
                            {
                                return Err(de::Error::custom(
                                    "stop_proposing_time is less than start_proposing_time",
                                ));
                            }

                            map.insert(
                                version,
                                Upgrade {
                                    mode: UpgradeMode::Time(t),
                                    upgrade_type: fields.upgrade_type.clone(),
                                },
                            );
                        },
                    }
                }

                Ok(map)
            }
        }

        deserializer.deserialize_seq(VecToHashMap)
    }
}

impl Genesis {
    pub fn to_file(&self, path: impl AsRef<Path>) -> anyhow::Result<()> {
        let toml = toml::to_string_pretty(self)?;
        std::fs::write(path, toml.as_bytes())?;
        Ok(())
    }

    pub fn from_file(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).context(format!("genesis file {}", path.display()))?;
        let text = std::str::from_utf8(&bytes).context("genesis file must be UTF-8")?;
        Self::from_toml(text)
    }

    /// Load a genesis configuration from a local file or HTTP(S) URL.
    pub async fn load(source: &GenesisSource) -> anyhow::Result<Self> {
        match source {
            GenesisSource::Path(p) => Self::from_file(p),
            GenesisSource::Http(url) => {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .context("building HTTP client")?;
                let text = client
                    .get(url.clone())
                    .send()
                    .await
                    .with_context(|| format!("fetching genesis from {url}"))?
                    .error_for_status()
                    .with_context(|| format!("fetching genesis from {url}"))?
                    .text()
                    .await
                    .with_context(|| format!("reading genesis response from {url}"))?;
                Self::from_toml(&text)
            },
        }
    }

    fn from_toml(text: &str) -> anyhow::Result<Self> {
        let genesis: Self = toml::from_str(text).context("malformed genesis file")?;
        genesis.validate().context("validating genesis")?;
        Ok(genesis)
    }
}

#[cfg(test)]
mod test {
    use std::{fs, path::Path, sync::Arc};

    use alloy::{
        node_bindings::Anvil,
        primitives::{B256, U256},
        providers::{ProviderBuilder, layers::AnvilProvider},
    };
    use espresso_contract_deployer::{self as deployer, Contracts};
    use espresso_types::{
        L1BlockInfo, TimeBasedUpgrade, Timestamp, UpgradeMode, UpgradeType, ViewBasedUpgrade,
    };
    use espresso_utils::ser::FromStringOrInteger;
    use tempfile::NamedTempFile;
    use toml::toml;

    use super::*;

    fn minimal_genesis_toml(version: &str, root_fields: &str) -> String {
        format!(
            r#"
            base_version = "{version}"
            upgrade_version = "{version}"
            genesis_version = "{version}"
            {root_fields}

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 0
            "#
        )
    }

    #[test]
    fn test_genesis_validation_allows_pre_epoch_without_epoch_fields() {
        let genesis: Genesis = toml::from_str(&minimal_genesis_toml("0.2", "")).unwrap();
        genesis.validate().unwrap();
    }

    #[test]
    fn test_genesis_validation_requires_epoch_fields() {
        let genesis: Genesis = toml::from_str(&minimal_genesis_toml("0.3", "")).unwrap();
        assert!(genesis.validate().is_err());
    }

    #[test]
    fn test_genesis_validation_requires_drb_fields() {
        let genesis: Genesis = toml::from_str(&minimal_genesis_toml(
            "0.4",
            r#"
                epoch_height = 20
                epoch_start_block = 1
                stake_table_capacity = 200
                "#,
        ))
        .unwrap();
        assert!(genesis.validate().is_err());
    }

    #[test]
    fn test_genesis_from_file_accepts_complete_v04_genesis() {
        let file = NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            minimal_genesis_toml(
                "0.4",
                r#"
                epoch_height = 20
                epoch_start_block = 1
                stake_table_capacity = 200
                drb_difficulty = 10
                drb_upgrade_difficulty = 20
                "#,
            ),
        )
        .unwrap();

        assert!(Genesis::from_file(file.path()).is_ok());
    }

    #[test]
    fn test_committed_genesis_files_validate() {
        let genesis_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/genesis");
        let mut checked = 0;

        for entry in fs::read_dir(&genesis_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }

            Genesis::from_file(&path)
                .unwrap_or_else(|err| panic!("{} failed validation: {err:#}", path.display()));
            checked += 1;
        }

        assert!(checked > 0, "no genesis files found");
    }

    #[test]
    fn block_sizes_cover_upgrades() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../data/genesis/demo-large-block-upgrade.toml");
        let genesis = Genesis::from_file(&path).unwrap();
        assert_eq!(
            genesis.block_sizes(),
            BTreeMap::from([
                (Version { major: 0, minor: 6 }, 1_000_000),
                (Version { major: 0, minor: 7 }, 10_000_000),
            ])
        );
    }

    /// Live networks pin the full genesis L1 block, so startup never fetches it from L1.
    #[test]
    fn test_live_genesis_files_pin_l1_block() {
        let cases = [
            (
                "mainnet.toml",
                21116303,
                0x67291ceb,
                "0x8c580daf96a83884d4fac219dea3c26d7a805e4c92c91e04c5efc26929b4b129",
            ),
            (
                "decaf.toml",
                6758037,
                0x66f43a1c,
                "0x7063208185b352ec9732ee8eda32fa997dffa3a7abac945b9d91b21d85b173e2",
            ),
        ];
        for (file, number, timestamp, hash) in cases {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../data/genesis")
                .join(file);
            let genesis = Genesis::from_file(&path).unwrap();
            assert_eq!(
                genesis.l1_finalized,
                L1Finalized::Block(L1BlockInfo {
                    number,
                    timestamp: U256::from(timestamp),
                    hash: hash.parse::<B256>().unwrap(),
                }),
                "{file}",
            );
        }
    }

    /// A node's network config holds the genesis stake table in order, its DA members, and the
    /// node's position in the table.
    #[test]
    fn network_config_from_the_genesis_stake_table() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/genesis/demo-ff.toml");
        let genesis = Genesis::from_file(&path).unwrap();
        let table = &genesis.stake_table.genesis;
        assert!(table.len() >= 2);

        let second = &table[1].stake_table_key;
        let config = genesis.network_config(second).unwrap();
        assert_eq!(config.node_index, 1);
        let keys = |peers: &[PeerConfig<SeqTypes>]| -> Vec<PubKey> {
            peers
                .iter()
                .map(|peer| peer.stake_table_entry.stake_key)
                .collect()
        };
        assert_eq!(
            keys(&config.config.known_nodes_with_stake),
            table.iter().map(|k| k.stake_table_key).collect::<Vec<_>>()
        );
        assert_eq!(
            keys(&config.config.known_da_nodes),
            table
                .iter()
                .filter(|k| k.da)
                .map(|k| k.stake_table_key)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            config.config.known_nodes_with_stake[1].connect_info,
            table[1].connect_info
        );

        let unstaked = genesis.unstaked_network_config().unwrap();
        assert_eq!(unstaked.node_index, table.len() as u64);
        assert_eq!(unstaked.config.known_nodes_with_stake.len(), table.len());
        assert_eq!(Some(unstaked.config.epoch_height), genesis.epoch_height);
        assert_eq!(
            Some(unstaked.config.epoch_start_block),
            genesis.epoch_start_block
        );

        let mut genesis = genesis;
        genesis.da_committees = Some(vec![VersionedDaCommittee {
            start_version: Version { major: 0, minor: 6 },
            start_epoch: 10,
            committee: config.config.known_da_nodes.clone(),
        }]);
        let unstaked = genesis.unstaked_network_config().unwrap();
        let [committee] = &unstaked.config.da_committees[..] else {
            panic!(
                "one DA committee: {:?}",
                unstaked.config.da_committees.len()
            );
        };
        assert_eq!(committee.start_epoch, 10);
        assert_eq!(committee.committee, config.config.known_da_nodes);
    }

    /// Without a genesis stake table there is no network config to build.
    #[test]
    fn no_network_config_without_a_genesis_stake_table() {
        let mut genesis: Genesis = toml::from_str(&minimal_genesis_toml("0.1", "")).unwrap();
        genesis.stake_table.genesis.clear();
        let (key, _) = PubKey::generated_from_seed_indexed([0; 32], 0);
        assert!(genesis.network_config(&key).is_none());
        assert!(genesis.unstaked_network_config().is_err());
    }

    /// The genesis stake table of a live network is the one its light client contract committed
    /// to at launch: the keys, state keys and stakes, in order. The DA flags are not committed
    /// to. The values are `genesisStakeTableState()` of the light client proxy in
    /// `contracts/rust/deployment-info/addresses/`.
    #[rstest::rstest]
    #[case::mainnet(
        "mainnet.toml",
        [
            "34",
            "1561632536195555148145050274009949812309785157828896392838981322602622136791",
            "20147560324529416943341534119711171689827441694011856532375917186049770295574",
            "349594070000690608819508126396071528924936277306125447047023081215269308099",
        ]
    )]
    #[case::decaf(
        "decaf.toml",
        [
            "34",
            "15537449421586883550836501187501341069881361744652692224778742334033434168971",
            "12120651819981047606962049705781322035296824536283399178128761314374270129498",
            "349594070000690608819508126396071528924936277306125447047023081215269308099",
        ]
    )]
    fn test_live_genesis_stake_table_matches_light_client(
        #[case] file: &str,
        #[case] light_client: [&str; 4],
    ) {
        let [threshold, bls_key_comm, schnorr_key_comm, amount_comm] = light_client;
        use std::str::FromStr;

        use hotshot_types::{
            PeerConfig,
            light_client::{CircuitField, StakeTableState},
            stake_table::HSStakeTable,
            traits::signature_key::SignatureKey,
        };

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../data/genesis")
            .join(file);
        let genesis = Genesis::from_file(&path).unwrap();
        let table: HSStakeTable<SeqTypes> = genesis
            .stake_table
            .genesis
            .iter()
            .map(|keys| PeerConfig {
                stake_table_entry: keys
                    .stake_table_key
                    .stake_table_entry(U256::from(keys.stake)),
                state_ver_key: keys.state_ver_key.clone(),
                connect_info: keys.connect_info.clone(),
            })
            .collect::<Vec<_>>()
            .into();
        let field = |value: &str| CircuitField::from_str(value).unwrap();
        assert_eq!(
            table.commitment(genesis.stake_table.capacity).unwrap(),
            StakeTableState {
                threshold: field(threshold),
                bls_key_comm: field(bls_key_comm),
                schnorr_key_comm: field(schnorr_key_comm),
                amount_comm: field(amount_comm),
            },
            "{file}"
        );
    }

    #[test]
    fn test_genesis_from_toml_with_optional_fields() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        assert_eq!(genesis.genesis_version, Version { major: 0, minor: 1 });
        assert_eq!(
            genesis.stake_table,
            StakeTableConfig {
                capacity: 10,
                genesis: Vec::new(),
            }
        );
        assert_eq!(
            genesis.chain_config,
            ChainConfig {
                chain_id: 12345.into(),
                max_block_size: 30000.into(),
                base_fee: 1.into(),
                fee_recipient: FeeAccount::default(),
                fee_contract: Some(Address::default()),
                stake_table_contract: None
            }
        );
        assert_eq!(
            genesis.header,
            GenesisHeader {
                timestamp: Timestamp::from_integer(123456).unwrap(),
                chain_config: ChainConfig::default(),
            }
        );
        assert_eq!(
            genesis.accounts,
            [
                (
                    FeeAccount::from(Address::from([
                        0x23, 0x61, 0x8e, 0x81, 0xe3, 0xf5, 0xcd, 0xf7, 0xf5, 0x4c, 0x3d, 0x65,
                        0xf7, 0xfb, 0xc0, 0xab, 0xf5, 0xb2, 0x1e, 0x8f
                    ])),
                    100000.into()
                ),
                (FeeAccount::default(), 42.into())
            ]
            .into_iter()
            .collect::<HashMap<_, _>>()
        );
        assert_eq!(
            genesis.l1_finalized,
            L1Finalized::Block(L1BlockInfo {
                number: 64,
                timestamp: U256::from(0x123def),
                // Can't do B256 here directly because it's the wrong endianness
                hash: B256::from([
                    0x80, 0xf5, 0xdd, 0x11, 0xf2, 0xbd, 0xda, 0x28, 0x14, 0xcb, 0x1a, 0xd9, 0x4e,
                    0xf3, 0x0a, 0x47, 0xde, 0x02, 0xcf, 0x28, 0xad, 0x68, 0xc8, 0x9e, 0x10, 0x4c,
                    0x00, 0xc4, 0xe5, 0x1b, 0xb7, 0xa5
                ])
            })
        );
    }

    #[test]
    fn test_genesis_from_toml_without_optional_fields() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456
           [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 0
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        assert_eq!(
            genesis.stake_table,
            StakeTableConfig {
                capacity: 10,
                genesis: Vec::new(),
            }
        );
        assert_eq!(
            genesis.chain_config,
            ChainConfig {
                chain_id: 12345.into(),
                max_block_size: 30000.into(),
                base_fee: 1.into(),
                fee_recipient: FeeAccount::default(),
                fee_contract: None,
                stake_table_contract: None,
            }
        );
        assert_eq!(
            genesis.header,
            GenesisHeader {
                timestamp: Timestamp::from_integer(123456).unwrap(),
                chain_config: ChainConfig::default(),
            }
        );
        assert_eq!(genesis.accounts, HashMap::default());
        assert_eq!(genesis.l1_finalized, L1Finalized::Number { number: 0 });
    }

    #[test]
    fn test_genesis_l1_finalized_number_only() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        assert_eq!(genesis.l1_finalized, L1Finalized::Number { number: 42 });
    }

    #[test]
    fn test_genesis_l1_finalized_timestamp_only() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            timestamp = "2024-01-02T00:00:00Z"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        assert_eq!(
            genesis.l1_finalized,
            L1Finalized::Timestamp {
                timestamp: Timestamp::from_string("2024-01-02T00:00:00Z".to_string()).unwrap()
            }
        );
    }

    // tests for fee contract not being a proxy are removed, since we now only have one function in `deployer.rs` that ensures
    // deploying of the fee contract behind proxy, and this function is being unit tested there.
    // Here, we primarily focus on testing the config and validation logic, not deployment logic.

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_genesis_fee_contract_is_a_proxy() -> anyhow::Result<()> {
        let anvil = Arc::new(Anvil::new().spawn());
        let wallet = anvil.wallet().unwrap();
        let admin = wallet.default_signer().address();
        let inner_provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(anvil.endpoint_url());
        let provider = AnvilProvider::new(inner_provider, Arc::clone(&anvil));
        let mut contracts = Contracts::new();

        let proxy_addr =
            deployer::deploy_fee_contract_proxy(&provider, &mut contracts, admin).await?;

        let toml = format!(
            r#"
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "{proxy_addr:?}"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42
        "#,
        )
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        // Call the validation logic for the fee_contract address
        let result = genesis
            .validate_fee_contract(&L1Client::anvil(&anvil).unwrap())
            .await;

        assert!(
            result.is_ok(),
            "Expected Fee Contract to be a proxy, but it was not"
        );
        Ok(())
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_genesis_fee_contract_is_a_proxy_with_upgrades() -> anyhow::Result<()> {
        let anvil = Arc::new(Anvil::new().spawn());
        let wallet = anvil.wallet().unwrap();
        let admin = wallet.default_signer().address();
        let inner_provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(anvil.endpoint_url());
        let provider = AnvilProvider::new(inner_provider, Arc::clone(&anvil));
        let mut contracts = Contracts::new();

        let proxy_addr =
            deployer::deploy_fee_contract_proxy(&provider, &mut contracts, admin).await?;

        let toml = format!(
            r#"
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 5
            stop_proposing_view = 15

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "{proxy_addr:?}"


        "#,
        )
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        // Call the validation logic for the fee_contract address
        let result = genesis
            .validate_fee_contract(&L1Client::anvil(&anvil).unwrap())
            .await;

        assert!(
            result.is_ok(),
            "Expected Fee Contract to be a proxy, but it was not"
        );
        Ok(())
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_genesis_missing_fee_contract_with_upgrades() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 5
            stop_proposing_view = 15

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [[upgrade]]
            version = "0.3"
            start_proposing_view = 5
            stop_proposing_view = 15

            [upgrade.epoch]
            [upgrade.epoch.chain_config]
            chain_id = 999999999
            max_block_size = 3000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            bid_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0xa15bb66138824a1c7167f5e85b957d04dd34e468" //not a proxy
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        let rpc_url = "https://ethereum-sepolia.publicnode.com";

        // validate the fee_contract address
        let result = genesis
            .validate_fee_contract(&L1Client::new(vec![rpc_url.parse().unwrap()]).unwrap())
            .await;

        // check if the result from the validation is an error
        if let Err(e) = result {
            // assert that the error message contains "Fee contract's address is not a proxy"
            assert!(
                e.to_string()
                    .contains("Fee contract's address for the upgrade is missing")
            );
        } else {
            panic!("Expected the fee contract to be missing, but the validation succeeded");
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_genesis_upgrade_fee_contract_address_is_zero() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 5
            stop_proposing_view = 15

            [upgrade.fee]
            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        let rpc_url = "https://ethereum-sepolia.publicnode.com";

        // validate the fee_contract address
        let result = genesis
            .validate_fee_contract(&L1Client::new(vec![rpc_url.parse().unwrap()]).unwrap())
            .await;

        // check if the result from the validation is an error
        if let Err(e) = result {
            // assert that the error message contains "Fee contract's address is not a proxy"
            assert!(
                e.to_string()
                    .contains("Fee contract cannot use the zero address")
            );
        } else {
            panic!(
                "Expected the fee contract to complain about the zero address but the validation \
                 succeeded"
            );
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_genesis_fee_contract_l1_failover() -> anyhow::Result<()> {
        let anvil = Arc::new(Anvil::new().spawn());
        let wallet = anvil.wallet().unwrap();
        let admin = wallet.default_signer().address();
        let inner_provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(anvil.endpoint_url());
        let provider = AnvilProvider::new(inner_provider, Arc::clone(&anvil));
        let mut contracts = Contracts::new();

        let proxy_addr =
            deployer::deploy_fee_contract_proxy(&provider, &mut contracts, admin).await?;

        let toml = format!(
            r#"
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "{proxy_addr:?}"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 42
        "#
        )
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        genesis
            .validate_fee_contract(
                &L1Client::new(vec![
                    "http://notareall1provider".parse().unwrap(),
                    anvil.endpoint().parse().unwrap(),
                ])
                .unwrap(),
            )
            .await
            .unwrap();

        Ok(())
    }

    #[test]
    fn test_genesis_from_toml_units() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = "30mb"
            base_fee = "1 gwei"
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = "2024-05-16T11:20:28-04:00"



           [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 0
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));
        assert_eq!(
            genesis.stake_table,
            StakeTableConfig {
                capacity: 10,
                genesis: Vec::new(),
            }
        );
        assert_eq!(*genesis.chain_config.max_block_size, 30000000);
        assert_eq!(genesis.chain_config.base_fee, 1_000_000_000.into());
        assert_eq!(
            genesis.header,
            GenesisHeader {
                timestamp: Timestamp::from_integer(1715872828).unwrap(),
                chain_config: ChainConfig::default(),
            }
        )
    }

    #[test]
    fn test_genesis_toml_fee_upgrade_view_mode() {
        // without optional fields
        // with view settings
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 1
            stop_proposing_view = 15

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        let (version, genesis_upgrade) = genesis.upgrades.last_key_value().unwrap();
        println!("{genesis_upgrade:?}");

        assert_eq!(*version, Version { major: 0, minor: 2 });

        let upgrade = Upgrade {
            mode: UpgradeMode::View(ViewBasedUpgrade {
                start_voting_view: None,
                stop_voting_view: None,
                start_proposing_view: 1,
                stop_proposing_view: 15,
            }),
            upgrade_type: UpgradeType::Fee {
                chain_config: genesis.chain_config,
            },
        };

        assert_eq!(*genesis_upgrade, upgrade);
    }

    #[test]
    fn test_genesis_toml_large_block_upgrade_view_mode() {
        let toml = toml! {
            base_version = "0.6"
            upgrade_version = "0.7"
            genesis_version = "0.6"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
            stake_table_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.7"
            start_proposing_view = 1
            stop_proposing_view = 15

            [upgrade.large_block]

            [upgrade.large_block.chain_config]
            chain_id = 12345
            max_block_size = 10485760
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
            stake_table_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        let (version, genesis_upgrade) = genesis.upgrades.last_key_value().unwrap();

        assert_eq!(*version, Version { major: 0, minor: 7 });

        let UpgradeType::LargeBlock { chain_config } = genesis_upgrade.upgrade_type else {
            panic!("expected large_block upgrade, got {genesis_upgrade:?}");
        };
        assert_eq!(chain_config.max_block_size, (10 * 1024 * 1024).into());

        let upgrade = Upgrade {
            mode: UpgradeMode::View(ViewBasedUpgrade {
                start_voting_view: None,
                stop_voting_view: None,
                start_proposing_view: 1,
                stop_proposing_view: 15,
            }),
            upgrade_type: UpgradeType::LargeBlock { chain_config },
        };

        assert_eq!(*genesis_upgrade, upgrade);
    }

    #[test]
    fn test_genesis_toml_fee_upgrade_time_mode() {
        // without optional fields
        // with time settings
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.2"
            start_proposing_time = "2024-01-01T00:00:00Z"
            stop_proposing_time = "2024-01-02T00:00:00Z"

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        let genesis: Genesis = toml::from_str(&toml).unwrap_or_else(|err| panic!("{err:#}"));

        let (version, genesis_upgrade) = genesis.upgrades.last_key_value().unwrap();

        assert_eq!(*version, Version { major: 0, minor: 2 });

        let upgrade = Upgrade {
            mode: UpgradeMode::Time(TimeBasedUpgrade {
                start_voting_time: None,
                stop_voting_time: None,
                start_proposing_time: Timestamp::from_string("2024-01-01T00:00:00Z".to_string())
                    .unwrap(),
                stop_proposing_time: Timestamp::from_string("2024-01-02T00:00:00Z".to_string())
                    .unwrap(),
            }),
            upgrade_type: UpgradeType::Fee {
                chain_config: genesis.chain_config,
            },
        };

        assert_eq!(*genesis_upgrade, upgrade);
    }

    #[test]
    fn test_genesis_toml_fee_upgrade_view_and_time_mode() {
        // set both time and view parameters
        // this should err
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 1
            stop_proposing_view = 10
            start_proposing_time = 1
            stop_proposing_time = 10

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        toml::from_str::<Genesis>(&toml).unwrap_err();
    }

    #[test]
    fn test_fee_and_epoch_upgrade_toml() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.1"
            epoch_height = 20
            drb_difficulty = 10
            drb_upgrade_difficulty = 20
            epoch_start_block = 1
            stake_table_capacity = 200

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

         [header.chain_config]
            chain_id = 35353
            max_block_size = 30720
            base_fee = 0
            fee_recipient = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.3"
            start_proposing_view = 1
            stop_proposing_view = 10

            [upgrade.epoch]
            [upgrade.epoch.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
            stake_table_contract = "0x0000000000000000000000000000000000000000"

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 1
            stop_proposing_view = 15

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        toml::from_str::<Genesis>(&toml).unwrap();
    }

    #[test]
    fn test_genesis_chain_config() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.2"
            genesis_version = "0.2"
            epoch_height = 20
            drb_difficulty = 10
            drb_upgrade_difficulty = 20
            epoch_start_block = 1
            stake_table_capacity = 200

            [stake_table]
            capacity = 10

            [genesis_chain_config]
            chain_id = 33
            max_block_size = 5000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 33
            max_block_size = 5000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [accounts]
            "0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f" = 100000
            "0x0000000000000000000000000000000000000000" = 42

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [[upgrade]]
            version = "0.3"
            start_proposing_view = 1
            stop_proposing_view = 10

            [upgrade.epoch]
            [upgrade.epoch.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
            stake_table_contract = "0x0000000000000000000000000000000000000000"

            [[upgrade]]
            version = "0.2"
            start_proposing_view = 1
            stop_proposing_view = 15

            [upgrade.fee]

            [upgrade.fee.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
        }
        .to_string();

        let genesis = toml::from_str::<Genesis>(&toml).unwrap();

        assert_eq!(genesis.header.chain_config.chain_id, 33.into());
        assert_eq!(genesis.chain_config.chain_id, 12345.into());

        assert_eq!(genesis.header.chain_config.max_block_size, 5000.into());
        assert_eq!(genesis.chain_config.max_block_size, 30000.into());
    }

    #[test]
    fn test_genesis_da_committees() {
        let toml = toml! {
            base_version = "0.1"
            upgrade_version = "0.5"
            genesis_version = "0.1"
            epoch_height = 20
            drb_difficulty = 10
            drb_upgrade_difficulty = 20
            epoch_start_block = 1
            stake_table_capacity = 200

            [stake_table]
            capacity = 10

            [chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [l1_finalized]
            number = 64
            timestamp = "0x123def"
            hash = "0x80f5dd11f2bdda2814cb1ad94ef30a47de02cf28ad68c89e104c00c4e51bb7a5"

            [header]
            timestamp = 123456

            [header.chain_config]
            chain_id = 33
            max_block_size = 5000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"

            [[upgrade]]
            version = "0.5"
            start_proposing_view = 1
            stop_proposing_view = 15

            [upgrade.new_protocol]
            [upgrade.new_protocol.chain_config]
            chain_id = 12345
            max_block_size = 30000
            base_fee = 1
            fee_recipient = "0x0000000000000000000000000000000000000000"
            fee_contract = "0x0000000000000000000000000000000000000000"
            stake_table_contract = "0x0000000000000000000000000000000000000000"

            [[da_committees]]
            start_version = "0.6"
            start_epoch = 10
            committee = [
                { stake_table_entry = { stake_key = "BLS_VER_KEY~bQszS-QKYvUij2g20VqS8asttGSb95NrTu2PUj0uMh1CBUxNy1FqyPDjZqB29M7ZbjWqj79QkEOWkpga84AmDYUeTuWmy-0P1AdKHD3ehc-dKvei78BDj5USwXPJiDUlCxvYs_9rWYhagaq-5_LXENr78xel17spftNd5MA1Mw5U", stake_amount = "0x1"}, state_ver_key = "SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE"},
                { stake_table_entry = { stake_key = "BLS_VER_KEY~bQszS-QKYvUij2g20VqS8asttGSb95NrTu2PUj0uMh1CBUxNy1FqyPDjZqB29M7ZbjWqj79QkEOWkpga84AmDYUeTuWmy-0P1AdKHD3ehc-dKvei78BDj5USwXPJiDUlCxvYs_9rWYhagaq-5_LXENr78xel17spftNd5MA1Mw5U", stake_amount = "0x1"}, state_ver_key = "SCHNORR_VER_KEY~lJqDaVZyM0hWP2Br52IX5FeE-dCAIC-dPX7bL5-qUx-vjbunwe-ENOeZxj6FuOyvDCFzoGeP7yZ0fM995qF-CRE"}
            ]
        }
        .to_string();

        let genesis = toml::from_str::<Genesis>(&toml).unwrap();

        let da_committees = genesis
            .da_committees
            .expect("DA committees should be present");
        assert_eq!(da_committees.len(), 1);

        let da_committee = &da_committees[0];

        assert_eq!(da_committee.start_version, Version { major: 0, minor: 6 });
        assert_eq!(da_committee.start_epoch, 10);
        assert_eq!(da_committee.committee.len(), 2);
        assert_eq!(
            da_committee.committee[0].stake_table_entry.stake_amount,
            U256::from(1)
        );
        assert_eq!(
            da_committee.committee[1].stake_table_entry.stake_amount,
            U256::from(1)
        );
    }

    /// Verify that every BLS / Schnorr public key referenced in
    /// `data/genesis/demo-da-committees.toml` is derived from `DEV_MNEMONIC` at index
    /// `DEMO_VALIDATOR_START_INDEX + N`. Otherwise the live demo nodes (which use those
    /// mnemonic-derived keys) cannot sign for the genesis-defined DA committees, and the chain
    /// stalls at the first DA-committee epoch transition.
    #[test]
    fn demo_da_committees_match_dev_mnemonic() {
        use std::collections::HashSet;

        use alloy::signers::local::coins_bip39::{English, Mnemonic};
        use espresso_keyset::{KeySet, KeySetOptions};
        use hotshot_types::{
            light_client::StateKeyPair,
            signature_key::{BLSKeyPair, SchnorrPubKey},
        };
        use staking_cli::{DEMO_VALIDATOR_START_INDEX, DEV_MNEMONIC};

        let mnemonic = Mnemonic::<English>::new_from_phrase(DEV_MNEMONIC).unwrap();
        let mut expected_bls: HashSet<espresso_types::PubKey> = HashSet::new();
        let mut expected_schnorr: HashSet<SchnorrPubKey> = HashSet::new();
        for val_index in 0..5u64 {
            let keyset = KeySet::try_from(KeySetOptions {
                mnemonic: Some(mnemonic.clone()),
                index: Some(u64::from(DEMO_VALIDATOR_START_INDEX) + val_index),
                key_file: None,
                private_staking_key: None,
                private_state_key: None,
                private_x25519_key: None,
            })
            .unwrap();
            expected_bls.insert(BLSKeyPair::from(keyset.staking).ver_key().into());
            expected_schnorr.insert(StateKeyPair::from_sign_key(keyset.state).ver_key());
        }

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../data/genesis/demo-da-committees.toml");
        let genesis = Genesis::from_file(&path).unwrap();
        let da_committees = genesis.da_committees.expect("da_committees in genesis");
        assert!(!da_committees.is_empty());
        for committee in &da_committees {
            for entry in &committee.committee {
                assert!(
                    expected_bls.contains(&entry.stake_table_entry.stake_key),
                    "{path:?} epoch {} references a BLS key not derived from DEV_MNEMONIC at \
                     indices {DEMO_VALIDATOR_START_INDEX}..{}",
                    committee.start_epoch,
                    u64::from(DEMO_VALIDATOR_START_INDEX) + 5,
                );
                assert!(
                    expected_schnorr.contains(&entry.state_ver_key),
                    "{path:?} epoch {} references a Schnorr key not derived from DEV_MNEMONIC at \
                     indices {DEMO_VALIDATOR_START_INDEX}..{}",
                    committee.start_epoch,
                    u64::from(DEMO_VALIDATOR_START_INDEX) + 5,
                );
            }
        }
    }

    /// A genesis with the given epoch fields. The other fields do not matter.
    fn genesis_with_epochs(epoch_height: Option<u64>, epoch_start_block: Option<u64>) -> Genesis {
        let mut genesis: Genesis = toml::from_str(&minimal_genesis_toml("0.4", "")).unwrap();
        genesis.epoch_height = epoch_height;
        genesis.epoch_start_block = epoch_start_block;
        genesis
    }

    // The first epoch is the epoch that holds `epoch_start_block`. Epochs are
    // numbered from 1: block 0 is in epoch 1, and block b > 0 is in epoch
    // ceil(b / epoch_height).
    #[rstest::rstest]
    #[case::mainnet(40000, Some(10960201), 275)]
    #[case::decaf(3000, Some(3160636), 1054)]
    #[case::last_block_of_epoch(300, Some(600), 2)]
    #[case::first_block_of_epoch(300, Some(601), 3)]
    #[case::block_one(300, Some(1), 1)]
    #[case::block_zero(300, Some(0), 1)]
    #[case::start_block_missing(300, None, 1)]
    fn first_epoch_holds_epoch_start_block(
        #[case] epoch_height: u64,
        #[case] epoch_start_block: Option<u64>,
        #[case] expected: u64,
    ) {
        let genesis = genesis_with_epochs(Some(epoch_height), epoch_start_block);
        assert_eq!(
            genesis.first_epoch().unwrap(),
            EpochNumber::new(expected),
            "epoch_height={epoch_height}, epoch_start_block={epoch_start_block:?}"
        );
    }

    #[rstest::rstest]
    #[case::missing(None)]
    #[case::zero(Some(0))]
    fn first_epoch_needs_nonzero_epoch_height(#[case] epoch_height: Option<u64>) {
        let genesis = genesis_with_epochs(epoch_height, Some(600));
        assert!(
            genesis.first_epoch().is_err(),
            "epoch_height={epoch_height:?} must be rejected"
        );
    }

    #[rstest::rstest]
    #[case::mainnet("mainnet.toml", 275)]
    #[case::decaf("decaf.toml", 1054)]
    fn first_epoch_of_committed_genesis_files(#[case] file: &str, #[case] expected: u64) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../data/genesis")
            .join(file);
        let genesis = Genesis::from_file(&path).unwrap();
        assert_eq!(genesis.first_epoch().unwrap(), EpochNumber::new(expected));
    }
}
