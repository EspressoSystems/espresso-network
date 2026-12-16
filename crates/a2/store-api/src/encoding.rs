//! How the store encodes the values it keeps and sends.
//!
//! A value is the format byte of its type, [`Stored::FORMAT`], then a message of `stored.proto`,
//! which says how its versions read each other's values. The store keeps values in this encoding
//! and sends them so, and a [`Record`](crate::Record) carries them as the store keeps them.

use alloy::primitives::{Address, U256};
use anyhow::{Context, bail, ensure};
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{
    ChainConfig, FeeAccount, FeeAmount, NamespaceId, SeqTypes, v0_3::RewardAmount,
    v0_4::RewardAccountV2,
};
use hotshot_types::{
    PeerConfig,
    data::VidCommon,
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
};
use prost::Message;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    BlockState, BlocksFrontier, IndexRefusal, Item, PayloadIndex, PayloadInfo, Totals, proto,
    state::{FeeBalances, RewardBalances, RewardWrite, StateRow, StoredRewards},
};

/// `value` as the store keeps and sends it: [`Stored::FORMAT`], then its message.
pub fn encode<T: Stored>(value: &T) -> anyhow::Result<Bytes> {
    let message = value.to_message()?;
    let mut bytes = Vec::with_capacity(1 + message.encoded_len());
    bytes.push(T::FORMAT);
    message.encode(&mut bytes)?;
    Ok(bytes.into())
}

/// The value `bytes` encodes, of the format its first byte names.
pub fn decode<T: Stored>(bytes: &[u8]) -> anyhow::Result<T> {
    match bytes.split_first() {
        Some((&format, rest)) if format == T::FORMAT => T::from_message(T::Message::decode(rest)?),
        Some((&format, rest)) => T::decode_format(format, rest),
        None => bail!("an empty value"),
    }
}

/// The value `bytes` encodes, if there are bytes.
pub fn decode_maybe<T: Stored>(bytes: Option<Bytes>) -> anyhow::Result<Option<T>> {
    bytes.map(|bytes| decode(&bytes)).transpose()
}

/// A value the store keeps or sends, as a message of `stored.proto`.
pub trait Stored: Sized {
    /// The format this version writes, the first byte of the type's values.
    ///
    /// It changes only for a change that readers of the current format cannot read; added fields
    /// and added types are not such changes, and neither is one that only the bincode encoding
    /// of a type inside the message sees, which needs a new field instead. A release that adds a
    /// format reads it in [`Stored::decode_format`] and keeps writing the current one; a later
    /// release writes the new one. So every binary that shares the store with one a release
    /// apart reads what the other writes, and a type's change leaves the values of the other
    /// types as they are.
    const FORMAT: u8 = 1;

    type Message: Message + Default;

    fn to_message(&self) -> anyhow::Result<Self::Message>;

    fn from_message(message: Self::Message) -> anyhow::Result<Self>;

    /// The value of `format`, a format other than [`Stored::FORMAT`], that `bytes` hold after the
    /// format byte.
    fn decode_format(format: u8, _bytes: &[u8]) -> anyhow::Result<Self> {
        bail!(
            "a value of format {format}, this store reads {}",
            Self::FORMAT
        )
    }
}

impl Stored for Item {
    type Message = proto::Item;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::Item {
            proposal: Some(proto::item::Proposal::Leaf2(bincoded(&self.proposal)?)),
            cert1: Some(proto::item::Cert1::Certificate1(bincoded(&self.cert1)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        let proposal = match message.proposal {
            Some(proto::item::Proposal::Leaf2(bytes)) => unbincoded(&bytes)?,
            None => bail!("a proposal of no type this store knows"),
        };
        let cert1 = match message.cert1 {
            Some(proto::item::Cert1::Certificate1(bytes)) => unbincoded(&bytes)?,
            None => bail!("a Certificate1 of no type this store knows"),
        };
        Ok(Self { proposal, cert1 })
    }
}

impl Stored for VidCommon {
    type Message = proto::VidCommon;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::VidCommon {
            common: Some(proto::vid_common::Common::VidCommon(bincoded(self)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.common {
            Some(proto::vid_common::Common::VidCommon(bytes)) => unbincoded(&bytes),
            None => bail!("VID common data of no type this store knows"),
        }
    }
}

impl Stored for Certificate2<SeqTypes> {
    type Message = proto::Cert2;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::Cert2 {
            certificate: Some(proto::cert2::Certificate::Certificate2(bincoded(self)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.certificate {
            Some(proto::cert2::Certificate::Certificate2(bytes)) => unbincoded(&bytes),
            None => bail!("a Certificate2 of no type this store knows"),
        }
    }
}

impl Stored for LightClientStateUpdateCertificateV2<SeqTypes> {
    type Message = proto::StateCert;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        let bytes = bincoded(self)?;
        Ok(proto::StateCert {
            certificate: Some(
                proto::state_cert::Certificate::LightClientStateUpdateCertificateV2(bytes),
            ),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.certificate {
            Some(proto::state_cert::Certificate::LightClientStateUpdateCertificateV2(bytes)) => {
                unbincoded(&bytes)
            },
            None => bail!("a state certificate of no type this store knows"),
        }
    }
}

impl Stored for PayloadInfo {
    type Message = proto::PayloadInfo;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::PayloadInfo {
            blake3: Bytes::copy_from_slice(&self.blake3),
            size: self.size,
            num_transactions: self.num_transactions,
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        Ok(Self {
            blake3: message.blake3[..]
                .try_into()
                .context("a BLAKE3 hash not of 32 bytes")?,
            size: message.size,
            num_transactions: message.num_transactions,
        })
    }
}

impl Stored for PayloadIndex {
    type Message = proto::PayloadIndex;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        let refused = match self.refused {
            None => proto::IndexRefusal::None,
            Some(IndexRefusal::NamespaceTable) => proto::IndexRefusal::NamespaceTable,
            Some(IndexRefusal::OverlappingTransactions) => {
                proto::IndexRefusal::OverlappingTransactions
            },
        };
        Ok(proto::PayloadIndex {
            transactions: Some(proto::payload_index::Transactions::Commitments(
                self.transactions
                    .iter()
                    .flat_map(|commitment| <[u8; 32]>::from(*commitment))
                    .collect(),
            )),
            namespaces: self
                .namespaces
                .iter()
                .map(|(namespace, totals)| proto::IndexedNamespace {
                    namespace: namespace.0,
                    transactions: totals.transactions,
                    bytes: totals.bytes,
                })
                .collect(),
            total_transactions: self.total.transactions,
            total_bytes: self.total.bytes,
            refused: refused.into(),
            starts: self.ranges.iter().map(|range| range.start).collect(),
            ends: self.ranges.iter().map(|range| range.end).collect(),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        let transactions = match message.transactions {
            Some(proto::payload_index::Transactions::Commitments(bytes)) => bytes,
            None => bail!("transaction hashes of no type this store knows"),
        };
        let (hashes, rest) = transactions.as_chunks::<32>();
        ensure!(rest.is_empty(), "transaction hashes not of 32 bytes each");
        ensure!(
            message.starts.len() == message.ends.len(),
            "{} transaction starts with {} ends",
            message.starts.len(),
            message.ends.len()
        );
        let refused = match proto::IndexRefusal::try_from(message.refused) {
            Ok(proto::IndexRefusal::None) => None,
            Ok(proto::IndexRefusal::NamespaceTable) => Some(IndexRefusal::NamespaceTable),
            Ok(proto::IndexRefusal::OverlappingTransactions) => {
                Some(IndexRefusal::OverlappingTransactions)
            },
            Err(_) => bail!("an index refused for a reason this store does not know"),
        };
        Ok(Self {
            transactions: hashes.iter().copied().map(Commitment::from_raw).collect(),
            namespaces: message
                .namespaces
                .into_iter()
                .map(|totals| {
                    let namespace = NamespaceId(totals.namespace);
                    let totals = Totals {
                        transactions: totals.transactions,
                        bytes: totals.bytes,
                    };
                    (namespace, totals)
                })
                .collect(),
            total: Totals {
                transactions: message.total_transactions,
                bytes: message.total_bytes,
            },
            refused,
            ranges: message
                .starts
                .into_iter()
                .zip(message.ends)
                .map(|(start, end)| start..end)
                .collect(),
        })
    }
}

impl Stored for BlockState {
    type Message = proto::BlockState;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::BlockState {
            frontier: self.frontier.as_ref().map(frontier_to).transpose()?,
            config: Some(proto::block_state::Config::ChainConfig(bincoded(
                &self.chain_config,
            )?)),
            reward_changes: reward_balances_to(&self.reward_changes),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        let frontier = message.frontier.map(frontier_from).transpose()?;
        let chain_config = match message.config {
            Some(proto::block_state::Config::ChainConfig(bytes)) => unbincoded(&bytes)?,
            None => bail!("a chain config of no type this store knows"),
        };
        Ok(Self {
            frontier,
            chain_config,
            reward_changes: reward_balances_from(message.reward_changes)?,
        })
    }
}

impl Stored for StateRow {
    type Message = proto::StateRow;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::StateRow {
            frontier: self.frontier.as_ref().map(frontier_to).transpose()?,
            config: Some(proto::state_row::Config::ChainConfig(bincoded(
                &self.chain_config,
            )?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        let frontier = message.frontier.map(frontier_from).transpose()?;
        let chain_config = match message.config {
            Some(proto::state_row::Config::ChainConfig(bytes)) => unbincoded(&bytes)?,
            None => bail!("a chain config of no type this store knows"),
        };
        Ok(Self {
            frontier,
            chain_config,
        })
    }
}

impl Stored for ChainConfig {
    type Message = proto::ChainConfig;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::ChainConfig {
            config: Some(proto::chain_config::Config::ChainConfig(bincoded(self)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.config {
            Some(proto::chain_config::Config::ChainConfig(bytes)) => unbincoded(&bytes),
            None => bail!("a chain config of no type this store knows"),
        }
    }
}

impl Stored for RewardBalances {
    type Message = proto::RewardBalances;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::RewardBalances {
            balances: reward_balances_to(self),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        reward_balances_from(message.balances)
    }
}

impl Stored for RewardWrite {
    type Message = proto::RewardWrite;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        let write = match self {
            Self::Changes(changes) => proto::reward_write::Write::Changes(changes.to_message()?),
            Self::All(balances) => proto::reward_write::Write::All(balances.to_message()?),
        };
        Ok(proto::RewardWrite { write: Some(write) })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.write {
            Some(proto::reward_write::Write::Changes(changes)) => {
                Ok(Self::Changes(RewardBalances::from_message(changes)?))
            },
            Some(proto::reward_write::Write::All(balances)) => {
                Ok(Self::All(RewardBalances::from_message(balances)?))
            },
            None => bail!("a reward write of no kind this store knows"),
        }
    }
}

impl Stored for StoredRewards {
    type Message = proto::StoredRewards;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::StoredRewards {
            balances: Some(self.balances.to_message()?),
            changes: self.changes,
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        Ok(Self {
            balances: RewardBalances::from_message(message.balances.unwrap_or_default())?,
            changes: message.changes,
        })
    }
}

impl Stored for FeeBalances {
    type Message = proto::FeeBalances;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        let balances = self
            .iter()
            .map(|(account, amount)| proto::FeeBalance {
                account: Bytes::copy_from_slice(account.0.as_slice()),
                amount: Bytes::copy_from_slice(&amount.0.to_be_bytes::<32>()),
            })
            .collect();
        Ok(proto::FeeBalances { balances })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        message
            .balances
            .into_iter()
            .map(|balance| {
                let account = FeeAccount(address(&balance.account)?);
                Ok((account, FeeAmount(amount(&balance.amount)?)))
            })
            .collect()
    }
}

impl Stored for Vec<PeerConfig<SeqTypes>> {
    type Message = proto::StakeTable;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::StakeTable {
            table: Some(proto::stake_table::Table::PeerConfigs(bincoded(self)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.table {
            Some(proto::stake_table::Table::PeerConfigs(bytes)) => unbincoded(&bytes),
            None => bail!("a stake table of no type this store knows"),
        }
    }
}

impl Stored for Vec<Bytes> {
    type Message = proto::ServiceRecords;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::ServiceRecords {
            records: self.clone(),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        Ok(message.records)
    }
}

impl Stored for DrbInput {
    type Message = proto::DrbInput;

    fn to_message(&self) -> anyhow::Result<Self::Message> {
        Ok(proto::DrbInput {
            input: Some(proto::drb_input::Input::DrbInput(bincoded(self)?)),
        })
    }

    fn from_message(message: Self::Message) -> anyhow::Result<Self> {
        match message.input {
            Some(proto::drb_input::Input::DrbInput(bytes)) => unbincoded(&bytes),
            None => bail!("DRB progress of no type this store knows"),
        }
    }
}

/// `value` bincode-encoded, as consensus nodes exchange it.
fn bincoded<T: Serialize>(value: &T) -> anyhow::Result<Bytes> {
    Ok(bincode::serialize(value)?.into())
}

/// The value `bytes` bincode-encodes.
fn unbincoded<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(bincode::deserialize(bytes)?)
}

fn frontier_to(frontier: &BlocksFrontier) -> anyhow::Result<proto::BlocksFrontier> {
    Ok(proto::BlocksFrontier {
        frontier: Some(proto::blocks_frontier::Frontier::BlocksFrontier(bincoded(
            frontier,
        )?)),
    })
}

fn frontier_from(message: proto::BlocksFrontier) -> anyhow::Result<BlocksFrontier> {
    match message.frontier {
        Some(proto::blocks_frontier::Frontier::BlocksFrontier(bytes)) => unbincoded(&bytes),
        None => bail!("a frontier of no type this store knows"),
    }
}

fn reward_balances_to(balances: &RewardBalances) -> Vec<proto::RewardBalance> {
    balances
        .iter()
        .map(|(account, amount)| proto::RewardBalance {
            account: Bytes::copy_from_slice(account.0.as_slice()),
            amount: Bytes::copy_from_slice(&amount.0.to_be_bytes::<32>()),
        })
        .collect()
}

fn reward_balances_from(balances: Vec<proto::RewardBalance>) -> anyhow::Result<RewardBalances> {
    balances
        .into_iter()
        .map(|balance| {
            let account = RewardAccountV2(address(&balance.account)?);
            Ok((account, RewardAmount(amount(&balance.amount)?)))
        })
        .collect()
}

fn address(bytes: &[u8]) -> anyhow::Result<Address> {
    Address::try_from(bytes).context("an address not of 20 bytes")
}

fn amount(bytes: &[u8]) -> anyhow::Result<U256> {
    ensure!(bytes.len() == 32, "an amount not of 32 bytes");
    Ok(U256::from_be_slice(bytes))
}

#[cfg(test)]
mod tests {
    use std::{marker::PhantomData, path::Path};

    use alloy::primitives::FixedBytes;
    use committable::Committable;
    use espresso_types::{
        BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, Leaf2, NodeState, Payload, ValidatedState,
        peer_config, v0_3::RegisteredValidator,
    };
    use hotshot_types::{
        data::{EpochNumber, ViewNumber, ns_table::parse_ns_table},
        light_client::{CircuitField, StakeTableState},
        signature_key::{BLSPubKey, SchnorrPubKey},
        simple_certificate::QuorumCertificate2,
        simple_vote::Vote2Data,
        traits::{
            BlockPayload, EncodeBytes,
            block_contents::{BlockHeader, GENESIS_VID_NUM_STORAGE_NODES},
            signature_key::{SchemeId, SignatureKey, StateSignatureKey},
        },
        vid::avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
    };
    use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
    use versions::{NEW_PROTOCOL_VERSION, Upgrade};

    use super::*;

    /// The bytes of each value the store keeps or sends.
    ///
    /// Stores and peers of other versions hold and send them, so they must not change: a change
    /// adds fields or types, which leaves these bytes readable, and needs a new file rather than an
    /// edited one. `data/v<format>/<name>.bin` holds each in the current format of its type; the
    /// files of a format no longer written stay, and must still decode. A release that adds reading
    /// a format adds its files, as the later release that writes the format will encode them. On a
    /// mismatch the test writes the bytes it got to `data/v<format>/<name>-actual.bin`.
    #[tokio::test]
    async fn stored_values_do_not_change() {
        let item = stored(&genesis().await);
        let index = PayloadIndex {
            transactions: vec![Commitment::from_raw([3; 32])],
            namespaces: vec![(
                NamespaceId(9),
                Totals {
                    transactions: 1,
                    bytes: 4,
                },
            )],
            total: Totals {
                transactions: 1,
                bytes: 5,
            },
            refused: None,
            ranges: vec![std::ops::Range { start: 6, end: 10 }],
        };
        let refused = PayloadIndex {
            refused: Some(IndexRefusal::OverlappingTransactions),
            ..Default::default()
        };
        let rewards: RewardBalances = vec![(
            RewardAccountV2(Address::with_last_byte(1)),
            RewardAmount(U256::from(2)),
        )];
        let state = BlockState {
            frontier: None,
            chain_config: ChainConfig::default(),
            reward_changes: rewards.clone(),
        };
        let mut blocks = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        blocks.push(item.proposal.block_header().commit()).unwrap();
        let row = StateRow {
            frontier: Some(blocks.lookup(0).expect_ok().unwrap().1),
            chain_config: ChainConfig::default(),
        };
        let fees: FeeBalances = vec![(
            FeeAccount(Address::with_last_byte(3)),
            FeeAmount(U256::from(4)),
        )];
        let drb_input = DrbInput {
            epoch: 4,
            iteration: 5,
            value: [6; 32],
            difficulty_level: 7,
        };
        let values = [
            check("item", &item),
            check(
                "payload_info",
                &PayloadInfo {
                    blake3: [7; 32],
                    size: 2,
                    num_transactions: 3,
                },
            ),
            check("payload_index", &index),
            check("refused_index", &refused),
            check("block_state", &state),
            check("state_row", &row),
            check("chain_config", &ChainConfig::default()),
            check("reward_balances", &rewards),
            check("reward_write", &RewardWrite::Changes(rewards.clone())),
            check(
                "stored_rewards",
                &StoredRewards {
                    balances: rewards,
                    changes: 8,
                },
            ),
            check("fee_balances", &fees),
            check(
                "service_records",
                &vec![Bytes::from_static(b"one"), Bytes::from_static(b"two")],
            ),
            check("drb_input", &drb_input),
            check(
                "namespace_table_refused_index",
                &PayloadIndex {
                    refused: Some(IndexRefusal::NamespaceTable),
                    ..Default::default()
                },
            ),
            check("reward_write_all", &RewardWrite::All(fees_as_rewards())),
            check("stake_table", &stake_table()),
            check("vid_common", &vid_common(&item)),
            check("certificate2", &certificate2(&item)),
            check("state_cert", &state_cert(&item)),
        ];
        let changed: Vec<_> = values.into_iter().flatten().collect();
        assert!(
            changed.is_empty(),
            "changed: {changed:?}; see data/v*/*-actual.bin"
        );
    }

    #[test]
    fn refuses_a_value_of_another_format() {
        assert!(decode::<PayloadInfo>(&[PayloadInfo::FORMAT + 1]).is_err());
        assert!(decode::<PayloadInfo>(&[]).is_err());
    }

    #[test]
    fn refuses_a_frontier_of_an_unknown_type() {
        // A frontier whose bytes are in a field this store does not know: unlike an absent
        // frontier, which means an empty tree, it is refused.
        let mut bytes = vec![StateRow::FORMAT];
        proto::StateRow {
            frontier: Some(proto::BlocksFrontier { frontier: None }),
            config: Some(proto::state_row::Config::ChainConfig(
                bincoded(&ChainConfig::default()).unwrap(),
            )),
        }
        .encode(&mut bytes)
        .unwrap();
        let err = decode::<StateRow>(&bytes).unwrap_err();
        assert!(
            err.to_string().contains("no type this store knows"),
            "{err:#}"
        );
    }

    #[test]
    fn refuses_an_index_refused_for_an_unknown_reason() {
        let mut bytes = vec![PayloadIndex::FORMAT];
        proto::PayloadIndex {
            transactions: Some(proto::payload_index::Transactions::Commitments(Bytes::new())),
            refused: 9,
            ..Default::default()
        }
        .encode(&mut bytes)
        .unwrap();
        assert!(decode::<PayloadIndex>(&bytes).is_err());
    }

    #[test]
    fn refuses_amounts_and_addresses_of_another_length() {
        for (account, amount) in [(vec![1; 19], vec![2; 32]), (vec![1; 20], vec![2; 31])] {
            let mut bytes = vec![FeeBalances::FORMAT];
            proto::FeeBalances {
                balances: vec![proto::FeeBalance {
                    account: account.into(),
                    amount: amount.into(),
                }],
            }
            .encode(&mut bytes)
            .unwrap();
            assert!(decode::<FeeBalances>(&bytes).is_err());
        }
    }

    #[test]
    fn refuses_a_value_of_an_unknown_type() {
        // An item whose proposal is in a field this store does not know, as a later leaf type is.
        let mut bytes = vec![Item::FORMAT];
        proto::Item {
            proposal: None,
            cert1: Some(proto::item::Cert1::Certificate1(Bytes::new())),
        }
        .encode(&mut bytes)
        .unwrap();
        prost::encoding::bytes::encode(9, &Vec::<u8>::new(), &mut bytes);
        let err = decode::<Item>(&bytes).unwrap_err();
        assert!(
            err.to_string().contains("no type this store knows"),
            "{err:#}"
        );
    }

    #[test]
    fn reads_a_value_with_fields_it_does_not_know() {
        let info = PayloadInfo {
            blake3: [1; 32],
            size: 2,
            num_transactions: 3,
        };
        let mut bytes = encode(&info).unwrap().to_vec();
        // A field a later version added.
        prost::encoding::uint64::encode(99, &5, &mut bytes);
        assert_eq!(decode::<PayloadInfo>(&bytes).unwrap(), info);
    }

    /// Checks the bytes of `value` against `data/v<format>/<name>.bin` of its type's current
    /// format and that they decode to `value`, and that the files of `name` of every format
    /// decode; `name` if the bytes differ.
    fn check<T: Stored + PartialEq + std::fmt::Debug>(
        name: &'static str,
        value: &T,
    ) -> Option<&'static str> {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let current = data.join(format!("v{}", T::FORMAT));
        let expected = std::fs::read(current.join(format!("{name}.bin"))).unwrap_or_default();
        let actual = encode(value).unwrap();
        if actual[..] != expected[..] {
            std::fs::create_dir_all(&current).unwrap();
            std::fs::write(current.join(format!("{name}-actual.bin")), &actual).unwrap();
            return Some(name);
        }
        assert_eq!(&decode::<T>(&expected).unwrap(), value, "{name}");
        for format in std::fs::read_dir(&data).unwrap() {
            let file = format.unwrap().path().join(format!("{name}.bin"));
            if let Ok(bytes) = std::fs::read(&file)
                && let Err(err) = decode::<T>(&bytes)
            {
                panic!("{}: {err:#}", file.display());
            }
        }
        None
    }

    /// The VID common data of the block of `item`, as the genesis block disperses it.
    fn vid_common(item: &Item) -> VidCommon {
        let payload = Payload::empty().0.encode();
        let metadata = item.proposal.block_header().metadata().encode();
        let param = init_avidm_gf2_param(GENESIS_VID_NUM_STORAGE_NODES).unwrap();
        let ns_table = parse_ns_table(payload.len(), &metadata);
        let (_, common) = AvidmGf2Scheme::commit(&param, &payload, ns_table).unwrap();
        VidCommon::V2(common)
    }

    /// A Certificate2 deciding the proposal of `item`, without signatures.
    fn certificate2(item: &Item) -> Certificate2<SeqTypes> {
        let data = Vote2Data {
            leaf_commit: item.proposal.commit(),
            epoch: EpochNumber::new(1),
            block_number: item.proposal.height(),
        };
        Certificate2::new(
            data,
            Commitment::from_raw([1; 32]),
            ViewNumber::new(7),
            None,
            PhantomData,
        )
    }

    /// A state certificate of the light client state of the proposal of `item`, without
    /// signatures.
    fn state_cert(item: &Item) -> LightClientStateUpdateCertificateV2<SeqTypes> {
        let header = item.proposal.block_header();
        LightClientStateUpdateCertificateV2 {
            epoch: EpochNumber::new(1),
            light_client_state: header.get_light_client_state(ViewNumber::new(7)).unwrap(),
            next_stake_table_state: StakeTableState {
                bls_key_comm: CircuitField::from(1u64),
                schnorr_key_comm: CircuitField::from(2u64),
                amount_comm: CircuitField::from(3u64),
                threshold: CircuitField::from(1u64),
            },
            signatures: vec![],
            auth_root: FixedBytes([9; 32]),
        }
    }

    /// Reward balances with the accounts and amounts of fee balances, so that the two differ.
    fn fees_as_rewards() -> RewardBalances {
        vec![(
            RewardAccountV2(Address::with_last_byte(5)),
            RewardAmount(U256::from(6)),
        )]
    }

    /// A stake table of one validator.
    fn stake_table() -> Vec<PeerConfig<SeqTypes>> {
        let validator = RegisteredValidator {
            account: Address::with_last_byte(1),
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([1; 32], 0).0),
            state_ver_key: Some(SchnorrPubKey::generated_from_seed_indexed([1; 32], 0).0),
            stake: U256::from(10),
            commission: 5,
            delegators: Default::default(),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
        };
        let validator = validator.try_into().unwrap();
        vec![peer_config(&validator, SchemeId::Bls).unwrap()]
    }

    async fn genesis() -> Item {
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let state = ValidatedState {
            chain_config: instance.chain_config.into(),
            ..Default::default()
        };
        let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
        Item {
            proposal: Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await,
            cert1: QuorumCertificate2::genesis(&state, &instance, upgrade).await,
        }
    }

    /// `item` as the store keeps it, without the payload of its proposal.
    fn stored(item: &Item) -> Item {
        let mut proposal = item.proposal.clone();
        proposal.unfill_block_payload();
        Item {
            proposal,
            cert1: item.cert1.clone(),
        }
    }
}
