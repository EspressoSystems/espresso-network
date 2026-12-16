//! Consensus and query service types rendered as v2 proto messages.

use std::{borrow::Borrow, collections::HashMap, ops::Range};

use ark_serialize::CanonicalSerialize;
use bytes::Bytes;
use committable::Committable;
use espresso_types::{
    BuilderSignature, FeeAccount, FeeInfo, FeeMerkleTree, Header, L1BlockInfo, NUM_TXS_BYTE_LEN,
    NamespaceId, NamespaceProofQueryData, NsProof, Payload, PubKey, SeqTypes, Transaction, TxProof,
    config::PublicNetworkConfig,
    v0_3::{
        self, AvidMIncorrectEncodingNsProof, AvidMNsProof, RegisteredValidator,
        ResolvableChainConfig, StakeTableEvent, StateCertQueryDataV1,
    },
    v0_4::{
        RewardAccountProofV2, RewardAccountQueryDataV2, RewardMerkleProofV2, StateCertQueryDataV2,
    },
    v0_6::AvidmGf2NsProof,
};
use hotshot_contract_adapter::{
    sol_types::{EdOnBN254PointSol, G2PointSol, stake_table_v3::BN254::G1Point as G1PointSol},
    stake_table::SlhDsaKeyBytes,
};
use hotshot_query_service_types::{
    availability::{
        BlockQueryData, BlockSummaryQueryData, LeafQueryData, PayloadQueryData,
        TransactionQueryData, TransactionWithProofQueryData, VidCommonQueryData,
    },
    explorer,
    node::{
        Limits as NodeLimits, ResourceSyncStatus, SyncStatus, SyncStatusQueryData,
        TimeWindowQueryData,
    },
};
use hotshot_types::{
    HotShotConfig, PeerConfig,
    consensus_signature::ConsensusQc,
    data::{Leaf2, VidCommon, VidShare, ViewChangeEvidence2},
    light_client::LCV3StateSignatureRequestBody,
    network::BuilderType,
    signature_key::BLSPubKey,
    simple_certificate::{
        Certificate2, CertificatePair, LightClientStateUpdateCertificateV2, SimpleCertificate,
        SuccessThreshold, Threshold, TimeoutCertificate2, TimeoutCertificate3, UpgradeCertificate,
        ViewSyncFinalizeCertificate2,
    },
    simple_vote::{LockView, QuorumData2, Voteable},
    slh_dsa::SlhDsaPubKey,
    traits::{EncodeBytes as _, signature_key::SignatureKey},
    vid::advz::{LargeRangeProofType, SmallRangeProofType},
};
use jf_merkle_tree_compat::{
    Element, Index, NodeValue,
    prelude::{MerkleNode, MerkleProof},
};
use light_client::consensus::{
    leaf::{FinalityProof, LeafProof},
    namespace::NamespaceProof,
    payload::PayloadProof,
};
use tagged_base64::TaggedBase64;

use crate::{
    proto::{
        self, advz_merkle_node::Node, header_response::Header as Shape,
        resolvable_chain_config::ChainConfig,
    },
    v1::node::StakeTableWithEpochNumber,
};

impl From<ResolvableChainConfig> for proto::ResolvableChainConfig {
    fn from(chain_config: ResolvableChainConfig) -> Self {
        // `commit` would hash a full config too; only `resolve` tells the two apart.
        let resolved = match chain_config.resolve() {
            Some(config) => ChainConfig::Full((&config).into()),
            None => ChainConfig::Commitment(chain_config.commit().to_string()),
        };
        proto::ResolvableChainConfig {
            chain_config: Some(resolved),
        }
    }
}

impl From<&v0_3::ChainConfig> for proto::ChainConfig {
    fn from(config: &v0_3::ChainConfig) -> Self {
        proto::ChainConfig {
            chain_id: config.chain_id.to_string(),
            max_block_size: *config.max_block_size,
            base_fee: config.base_fee.to_string(),
            // v1 renders addresses as lowercase hex through `ethers_core::H160` and
            // `FixedBytes`; alloy's `Display` prints them EIP-55 checksummed instead.
            fee_contract: config.fee_contract.map(|address| format!("{address:#x}")),
            fee_recipient: format!("{:#x}", config.fee_recipient.0),
            stake_table_contract: config
                .stake_table_contract
                .map(|address| format!("{address:#x}")),
        }
    }
}

impl From<L1BlockInfo> for proto::L1BlockInfo {
    fn from(info: L1BlockInfo) -> Self {
        proto::L1BlockInfo {
            number: info.number,
            timestamp: format!("{:#x}", info.timestamp),
            hash: format!("{:#x}", info.hash),
        }
    }
}

impl From<&FeeInfo> for proto::FeeInfo {
    fn from(fee: &FeeInfo) -> Self {
        proto::FeeInfo {
            account: format!("{:#x}", fee.account.0),
            amount: fee.amount.to_string(),
        }
    }
}

impl From<&BuilderSignature> for proto::BuilderSignature {
    fn from(signature: &BuilderSignature) -> Self {
        proto::BuilderSignature {
            r: format!("{:#x}", signature.r()),
            s: format!("{:#x}", signature.s()),
            // alloy's parity bool; v1 accepts only 27 or 28.
            v: if signature.v() { 28 } else { 27 },
        }
    }
}

/// The proto message per protocol version, mirroring the `Header` enum. Versions sharing a shape
/// share a message, so only the arm distinguishes 0.1 from 0.2 and 0.5 from 0.6 and 0.7.
impl From<&Header> for proto::HeaderResponse {
    fn from(header: &Header) -> Self {
        let shape = match header {
            Header::V1(_) => Shape::V1(header.into()),
            Header::V2(_) => Shape::V2(header.into()),
            Header::V3(_) => Shape::V3(header.into()),
            Header::V4(_) => Shape::V4(header_v4(header)),
            Header::V5(_) => Shape::V5(header_v5(header)),
            Header::V6(_) => Shape::V6(header_v5(header)),
            Header::V7(_) => Shape::V7(header_v5(header)),
        };
        proto::HeaderResponse {
            header: Some(shape),
        }
    }
}

/// Empty from 0.7, when the header stopped carrying a builder commitment but kept the 0.5 shape.
fn builder_commitment(header: &Header) -> String {
    header
        .builder_commitment()
        .map(ToString::to_string)
        .unwrap_or_default()
}

impl From<&Header> for proto::HeaderV1 {
    fn from(header: &Header) -> Self {
        proto::HeaderV1 {
            chain_config: Some(header.chain_config().into()),
            height: header.height(),
            timestamp: header.timestamp_internal(),
            l1_head: header.l1_head(),
            l1_finalized: header.l1_finalized().map(Into::into),
            payload_commitment: header.payload_commitment().to_string(),
            builder_commitment: builder_commitment(header),
            ns_table: Some(proto::NsTable {
                bytes: Bytes::copy_from_slice(&header.ns_table().encode()),
            }),
            block_merkle_tree_root: header.block_merkle_tree_root().to_string(),
            fee_merkle_tree_root: header.fee_merkle_tree_root().to_string(),
            fee_info: header.fee_info().first().map(Into::into),
            // The accessor smooths `Option` into a `Vec` across versions; empty means unsigned.
            builder_signature: header.builder_signature().first().map(Into::into),
        }
    }
}

impl From<&Header> for proto::HeaderV3 {
    fn from(header: &Header) -> Self {
        proto::HeaderV3 {
            chain_config: Some(header.chain_config().into()),
            height: header.height(),
            timestamp: header.timestamp_internal(),
            l1_head: header.l1_head(),
            l1_finalized: header.l1_finalized().map(Into::into),
            payload_commitment: header.payload_commitment().to_string(),
            builder_commitment: builder_commitment(header),
            ns_table: Some(proto::NsTable {
                bytes: Bytes::copy_from_slice(&header.ns_table().encode()),
            }),
            block_merkle_tree_root: header.block_merkle_tree_root().to_string(),
            fee_merkle_tree_root: header.fee_merkle_tree_root().to_string(),
            fee_info: header.fee_info().first().map(Into::into),
            builder_signature: header.builder_signature().first().map(Into::into),
            reward_merkle_tree_root: reward_merkle_tree_root(header),
        }
    }
}

/// Private, unlike the 0.1 and 0.3 shapes above, because the two `expect`s are sound only under
/// the variant match in [`proto::HeaderResponse`]'s impl. A `From<&Header>` would let a 0.1 header
/// reach them.
fn header_v4(header: &Header) -> proto::HeaderV4 {
    proto::HeaderV4 {
        chain_config: Some(header.chain_config().into()),
        height: header.height(),
        timestamp: header.timestamp_internal(),
        timestamp_millis: header.timestamp_millis_internal(),
        l1_head: header.l1_head(),
        l1_finalized: header.l1_finalized().map(Into::into),
        payload_commitment: header.payload_commitment().to_string(),
        builder_commitment: builder_commitment(header),
        ns_table: Some(proto::NsTable {
            bytes: Bytes::copy_from_slice(&header.ns_table().encode()),
        }),
        block_merkle_tree_root: header.block_merkle_tree_root().to_string(),
        fee_merkle_tree_root: header.fee_merkle_tree_root().to_string(),
        fee_info: header.fee_info().first().map(Into::into),
        builder_signature: header.builder_signature().first().map(Into::into),
        reward_merkle_tree_root: reward_merkle_tree_root(header),
        total_reward_distributed: header
            .total_reward_distributed()
            .expect("0.4 and later headers carry total_reward_distributed")
            .to_string(),
        next_stake_table_hash: header.next_stake_table_hash().map(|hash| hash.to_string()),
    }
}

/// See [`header_v4`] for why this is not a `From` impl.
fn header_v5(header: &Header) -> proto::HeaderV5 {
    proto::HeaderV5 {
        chain_config: Some(header.chain_config().into()),
        height: header.height(),
        timestamp: header.timestamp_internal(),
        timestamp_millis: header.timestamp_millis_internal(),
        l1_head: header.l1_head(),
        l1_finalized: header.l1_finalized().map(Into::into),
        payload_commitment: header.payload_commitment().to_string(),
        builder_commitment: builder_commitment(header),
        ns_table: Some(proto::NsTable {
            bytes: Bytes::copy_from_slice(&header.ns_table().encode()),
        }),
        block_merkle_tree_root: header.block_merkle_tree_root().to_string(),
        fee_merkle_tree_root: header.fee_merkle_tree_root().to_string(),
        fee_info: header.fee_info().first().map(Into::into),
        builder_signature: header.builder_signature().first().map(Into::into),
        reward_merkle_tree_root: reward_merkle_tree_root(header),
        total_reward_distributed: header
            .total_reward_distributed()
            .expect("0.4 and later headers carry total_reward_distributed")
            .to_string(),
        next_stake_table_hash: header.next_stake_table_hash().map(|hash| hash.to_string()),
        leader_counts: header
            .leader_counts()
            .expect("0.5 and later headers carry leader_counts")
            .iter()
            .map(|count| *count as u32)
            .collect(),
    }
}

/// 0.3 uses the first reward tree (Left), later versions the second (Right). 0.1 and 0.2 have
/// none, and the accessor would fabricate an empty tree's commitment for them.
fn reward_merkle_tree_root(header: &Header) -> String {
    match header.reward_merkle_tree_root() {
        either::Either::Left(root) => root.to_string(),
        either::Either::Right(root) => root.to_string(),
    }
}

impl From<ResourceSyncStatus> for proto::ResourceSyncStatus {
    fn from(status: ResourceSyncStatus) -> Self {
        proto::ResourceSyncStatus {
            missing: status.missing as u64,
            ranges: status
                .ranges
                .into_iter()
                .map(|range| proto::SyncStatusRange {
                    start: range.start as u64,
                    end: range.end as u64,
                    status: match range.status {
                        SyncStatus::Present => proto::SyncStatus::Present,
                        SyncStatus::Missing => proto::SyncStatus::Missing,
                        SyncStatus::Pruned => proto::SyncStatus::Pruned,
                    }
                    .into(),
                })
                .collect(),
        }
    }
}

impl From<SyncStatusQueryData> for proto::SyncStatusResponse {
    fn from(status: SyncStatusQueryData) -> Self {
        proto::SyncStatusResponse {
            blocks: Some(status.blocks.into()),
            leaves: Some(status.leaves.into()),
            vid_common: Some(status.vid_common.into()),
            pruned_height: status.pruned_height.map(|height| height as u64),
        }
    }
}

impl From<&TimeWindowQueryData<Header>> for proto::HeaderWindowResponse {
    fn from(window: &TimeWindowQueryData<Header>) -> Self {
        proto::HeaderWindowResponse {
            window: window.window.iter().map(Into::into).collect(),
            prev: window.prev.as_ref().map(Into::into),
            next: window.next.as_ref().map(Into::into),
        }
    }
}

impl From<NodeLimits> for proto::NodeLimitsResponse {
    fn from(limits: NodeLimits) -> Self {
        proto::NodeLimitsResponse {
            window_limit: limits.window_limit as u64,
        }
    }
}

impl From<PeerConfig<SeqTypes>> for proto::PeerConfig {
    fn from(peer: PeerConfig<SeqTypes>) -> Self {
        proto::PeerConfig {
            stake_table_entry: Some(proto::StakeTableEntry {
                stake_key: Some(proto::BlsPublicKey {
                    key: peer.stake_table_entry.stake_key.to_string(),
                }),
                stake_amount: format!("{:#x}", peer.stake_table_entry.stake_amount),
            }),
            state_ver_key: Some(proto::SchnorrPublicKey {
                key: peer.state_ver_key.to_string(),
            }),
            connect_info: peer.connect_info.map(|info| proto::PeerConnectInfo {
                p2p_addr: info.p2p_addr.unbracketed_string(),
                x25519_key: info.x25519_key.to_string(),
            }),
        }
    }
}

impl From<StakeTableWithEpochNumber<SeqTypes>> for proto::StakeTableResponse {
    fn from(table: StakeTableWithEpochNumber<SeqTypes>) -> Self {
        Self {
            epoch: table.epoch.map(|epoch| *epoch),
            stake_table: table.stake_table.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<RegisteredValidator<BLSPubKey>> for proto::Validator {
    fn from(registered: RegisteredValidator<BLSPubKey>) -> Self {
        let mut delegators: Vec<_> = registered
            .delegators
            .into_iter()
            .map(|(account, amount)| proto::Delegator {
                account: format!("{account:#x}"),
                amount: format!("{amount:#x}"),
            })
            .collect();
        // v1 serves a map, so the order is undefined.
        delegators.sort_by(|a, b| a.account.cmp(&b.account));

        proto::Validator {
            account: format!("{:#x}", registered.account),
            stake_table_key: registered.stake_table_key.map(|key| proto::BlsPublicKey {
                key: key.to_string(),
            }),
            state_ver_key: registered.state_ver_key.map(|key| proto::SchnorrPublicKey {
                key: key.to_string(),
            }),
            stake: format!("{:#x}", registered.stake),
            commission: registered.commission.into(),
            delegators,
            authenticated: registered.authenticated,
            x25519_key: registered.x25519_key.as_ref().map(ToString::to_string),
            p2p_addr: registered
                .p2p_addr
                .as_ref()
                .map(|addr| addr.unbracketed_string()),
            slh_dsa_key: registered.slh_dsa_key.map(Into::into),
        }
    }
}

impl From<HashMap<PubKey, f64>> for proto::ParticipationResponse {
    fn from(fractions: HashMap<PubKey, f64>) -> Self {
        let mut entries: Vec<(String, f64)> = fractions
            .into_iter()
            .map(|(key, participation)| (key.to_string(), participation))
            .collect();
        // v1 serves a map, so the order is undefined.
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        proto::ParticipationResponse {
            participation: entries
                .into_iter()
                .map(|(key, participation)| proto::ParticipationEntry {
                    key: Some(proto::BlsPublicKey { key }),
                    participation,
                })
                .collect(),
        }
    }
}

/// The key in the tagged form of [`SlhDsaPubKey`], which an SLH-DSA consensus key also takes, so
/// a client can compare the two.
impl From<SlhDsaKeyBytes> for proto::SlhDsaPublicKey {
    fn from(key: SlhDsaKeyBytes) -> Self {
        proto::SlhDsaPublicKey {
            key: SlhDsaPubKey::from(key).to_string(),
        }
    }
}

/// v1's serialized form is the source for the ADVZ and AvidM arms: jellyfish keeps the ADVZ
/// share's fields private, and the AvidM payload is ark-serialized into single TaggedBase64
/// strings that only its serde impl produces. The gf2 arm maps from the share's own accessors,
/// because its payload is raw bytes that a JSON round trip would inflate into one number per byte.
impl TryFrom<&VidShare> for proto::VidShareResponse {
    type Error = tonic::Status;

    fn try_from(share: &VidShare) -> Result<Self, Self::Error> {
        // Matched on the enum rather than sniffed from the JSON, so a fourth scheme fails to
        // compile instead of surfacing as a 500.
        let arm = match share {
            VidShare::V0(_) => {
                let json = to_json(share)?;
                let share = json_entry(&json, "V0")?;
                let evals_proof = json_entry(share, "evals_proof")?;
                proto::vid_share_response::Share::V0(proto::AdvzVidShare {
                    index: json_field(share, "index")?,
                    aggregate_proofs: json_field(share, "aggregate_proofs")?,
                    evals: json_field(share, "evals")?,
                    evals_proof: Some(proto::AdvzMerkleProof {
                        pos: json_field(evals_proof, "pos")?,
                        proof: json_array(evals_proof, "proof")?
                            .iter()
                            .map(advz_merkle_node)
                            .collect::<Result<_, _>>()?,
                    }),
                })
            },
            VidShare::V1(_) => {
                let json = to_json(share)?;
                let share = json_entry(&json, "V1")?;
                proto::vid_share_response::Share::V1(proto::AvidmVidShare {
                    index: json_field(share, "index")?,
                    ns_commits: json_field(share, "ns_commits")?,
                    ns_lens: json_field(share, "ns_lens")?,
                    content: json_array(share, "content")?
                        .iter()
                        .map(|content| {
                            let range = json_entry(content, "range")?;
                            Ok(proto::AvidmShareContent {
                                range: Some(proto::ShardRange {
                                    start: json_field(range, "start")?,
                                    end: json_field(range, "end")?,
                                }),
                                payload: json_field(content, "payload")?,
                                mt_proofs: json_field(content, "mt_proofs")?,
                            })
                        })
                        .collect::<Result<_, tonic::Status>>()?,
                })
            },
            VidShare::V2(gf2) => proto::vid_share_response::Share::V2(proto::AvidmGf2VidShare {
                namespaces: gf2
                    .ns_shares()
                    .iter()
                    .map(|namespace| proto::AvidmGf2Namespace {
                        range: Some(proto::ShardRange {
                            start: namespace.range().start as u64,
                            end: namespace.range().end as u64,
                        }),
                        payload: namespace
                            .payload()
                            .iter()
                            .map(|p| Bytes::copy_from_slice(p))
                            .collect(),
                        mt_proofs: namespace
                            .mt_proofs()
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                    })
                    .collect(),
            }),
        };
        Ok(proto::VidShareResponse { share: Some(arm) })
    }
}

fn advz_merkle_node(value: &serde_json::Value) -> Result<proto::AdvzMerkleNode, tonic::Status> {
    let node = if let Some(leaf) = value.get("Leaf") {
        Node::Leaf(proto::AdvzMerkleNodeLeaf {
            elem: json_field(leaf, "elem")?,
            pos: json_field(leaf, "pos")?,
            value: json_field(leaf, "value")?,
        })
    } else if let Some(branch) = value.get("Branch") {
        Node::Branch(proto::AdvzMerkleNodeBranch {
            children: json_array(branch, "children")?
                .iter()
                .map(advz_merkle_node)
                .collect::<Result<_, _>>()?,
            value: json_field(branch, "value")?,
        })
    } else if let Some(subtree) = value.get("ForgettenSubtree") {
        // Upstream's spelling, which the proto field name corrects.
        Node::ForgottenSubtree(proto::AdvzMerkleNodeForgottenSubtree {
            value: json_field(subtree, "value")?,
        })
    } else if value.as_str() == Some("Empty") {
        // A unit variant, so v1 writes it as a bare string.
        Node::Empty(proto::AdvzMerkleNodeEmpty {})
    } else {
        let arms: Vec<&str> = value
            .as_object()
            .map(|node| node.keys().map(String::as_str).collect())
            .unwrap_or_default();
        return Err(tonic::Status::internal(format!(
            "VID share JSON has an unknown Merkle node arm: {arms:?}"
        )));
    };
    Ok(proto::AdvzMerkleNode { node: Some(node) })
}

impl From<&[Header]> for proto::HeaderRangeResponse {
    fn from(headers: &[Header]) -> Self {
        proto::HeaderRangeResponse {
            headers: headers.iter().map(Into::into).collect(),
        }
    }
}

impl From<&[LeafQueryData<SeqTypes>]> for proto::LeafRangeResponse {
    fn from(leaves: &[LeafQueryData<SeqTypes>]) -> Self {
        proto::LeafRangeResponse {
            leaves: leaves.iter().map(Into::into).collect(),
        }
    }
}

impl From<&[BlockQueryData<SeqTypes>]> for proto::BlockRangeResponse {
    fn from(blocks: &[BlockQueryData<SeqTypes>]) -> Self {
        proto::BlockRangeResponse {
            blocks: blocks.iter().map(Into::into).collect(),
        }
    }
}

impl From<&[PayloadQueryData<SeqTypes>]> for proto::PayloadRangeResponse {
    fn from(payloads: &[PayloadQueryData<SeqTypes>]) -> Self {
        proto::PayloadRangeResponse {
            payloads: payloads.iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<&[VidCommonQueryData<SeqTypes>]> for proto::VidCommonRangeResponse {
    type Error = tonic::Status;

    fn try_from(items: &[VidCommonQueryData<SeqTypes>]) -> Result<Self, Self::Error> {
        Ok(proto::VidCommonRangeResponse {
            vid_common: items
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<&[BlockSummaryQueryData<SeqTypes>]> for proto::BlockSummaryRangeResponse {
    fn from(summaries: &[BlockSummaryQueryData<SeqTypes>]) -> Self {
        proto::BlockSummaryRangeResponse {
            summaries: summaries.iter().map(Into::into).collect(),
        }
    }
}

/// The leaves, oldest first, with the certificate deciding the last one, which a chain before the
/// new protocol does not have.
impl TryFrom<(&[Leaf2<SeqTypes>], Option<&Certificate2<SeqTypes>>)>
    for proto::CatchupLeafChainResponse
{
    type Error = tonic::Status;

    fn try_from(
        (leaves, certificate): (&[Leaf2<SeqTypes>], Option<&Certificate2<SeqTypes>>),
    ) -> Result<Self, Self::Error> {
        let leaves = leaves
            .iter()
            .map(|leaf| {
                Ok(proto::CatchupLeaf {
                    leaf: Some(proto::catchup_leaf::Leaf::Leaf2(bincode_bytes(leaf)?)),
                })
            })
            .collect::<Result<_, tonic::Status>>()?;
        let certificate = certificate
            .map(|certificate| {
                Ok::<_, tonic::Status>(proto::CatchupCertificate2 {
                    certificate: Some(proto::catchup_certificate2::Certificate::Certificate2(
                        bincode_bytes(certificate)?,
                    )),
                })
            })
            .transpose()?;
        Ok(proto::CatchupLeafChainResponse {
            leaves,
            certificate,
        })
    }
}

impl proto::CatchupLeafChainResponse {
    /// The leaves, oldest first; an error for a leaf of a type this reader does not know.
    pub fn decode_leaves(&self) -> anyhow::Result<Vec<Leaf2<SeqTypes>>> {
        self.leaves
            .iter()
            .map(|leaf| match &leaf.leaf {
                Some(proto::catchup_leaf::Leaf::Leaf2(bytes)) => Ok(bincode::deserialize(bytes)?),
                None => anyhow::bail!("a leaf of no type this reader knows"),
            })
            .collect()
    }

    /// The certificate deciding the last leaf, if there is one; an error for a certificate of a
    /// type this reader does not know.
    pub fn decode_certificate(&self) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        self.certificate
            .as_ref()
            .map(|certificate| match &certificate.certificate {
                Some(proto::catchup_certificate2::Certificate::Certificate2(bytes)) => {
                    Ok(bincode::deserialize(bytes)?)
                },
                None => anyhow::bail!("a Certificate2 of no type this reader knows"),
            })
            .transpose()
    }
}

impl TryFrom<&LightClientStateUpdateCertificateV2<SeqTypes>> for proto::CatchupStateCertResponse {
    type Error = tonic::Status;

    fn try_from(cert: &LightClientStateUpdateCertificateV2<SeqTypes>) -> Result<Self, Self::Error> {
        Ok(proto::CatchupStateCertResponse {
            certificate: Some(
                proto::catchup_state_cert_response::Certificate::LightClientStateUpdateCertificateV2(
                    bincode_bytes(cert)?,
                ),
            ),
        })
    }
}

impl proto::CatchupStateCertResponse {
    /// The certificate; an error for a certificate of a type this reader does not know.
    pub fn decode_certificate(
        &self,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        match &self.certificate {
            Some(
                proto::catchup_state_cert_response::Certificate::LightClientStateUpdateCertificateV2(
                    bytes,
                ),
            ) => Ok(bincode::deserialize(bytes)?),
            None => anyhow::bail!("a state certificate of no type this reader knows"),
        }
    }
}

impl TryFrom<&FeeMerkleTree> for proto::FeeMerkleTreeResponse {
    type Error = tonic::Status;

    fn try_from(tree: &FeeMerkleTree) -> Result<Self, Self::Error> {
        Ok(proto::FeeMerkleTreeResponse {
            tree: Some(proto::fee_merkle_tree_response::Tree::FeeMerkleTree(
                bincode_bytes(tree)?,
            )),
        })
    }
}

impl proto::FeeMerkleTreeResponse {
    /// The fee tree; an error for a tree of a type this reader does not know.
    pub fn decode_tree(&self) -> anyhow::Result<FeeMerkleTree> {
        match &self.tree {
            Some(proto::fee_merkle_tree_response::Tree::FeeMerkleTree(bytes)) => {
                Ok(bincode::deserialize(bytes)?)
            },
            None => anyhow::bail!("a fee tree of no type this reader knows"),
        }
    }
}

impl proto::RewardMerkleTreeV2Response {
    /// The response carrying `data`, a bincode-encoded `RewardMerkleTreeV2Data`.
    pub fn reward_merkle_tree_v2_data(data: impl Into<Bytes>) -> Self {
        Self {
            tree: Some(
                proto::reward_merkle_tree_v2_response::Tree::RewardMerkleTreeV2Data(data.into()),
            ),
        }
    }

    /// The bincode-encoded `RewardMerkleTreeV2Data`; an error for a tree of a type this reader
    /// does not know.
    pub fn data(&self) -> anyhow::Result<&Bytes> {
        match &self.tree {
            Some(proto::reward_merkle_tree_v2_response::Tree::RewardMerkleTreeV2Data(bytes)) => {
                Ok(bytes)
            },
            None => anyhow::bail!("a reward tree of no type this reader knows"),
        }
    }
}

/// `value` in bincode, as catchup answers values that only clients decode.
fn bincode_bytes<T: serde::Serialize + ?Sized>(value: &T) -> Result<Bytes, tonic::Status> {
    bincode::serialize(value)
        .map(Bytes::from)
        .map_err(|err| tonic::Status::internal(format!("encoding: {err}")))
}

impl TryFrom<&[NamespaceProofQueryData]> for proto::NamespaceProofRangeResponse {
    type Error = tonic::Status;

    fn try_from(proofs: &[NamespaceProofQueryData]) -> Result<Self, Self::Error> {
        Ok(proto::NamespaceProofRangeResponse {
            proofs: proofs
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl<E, I, T, const ARITY: usize> From<&MerkleProof<E, I, T, ARITY>> for proto::MerklePathResponse
where
    E: Element + CanonicalSerialize,
    I: Index + CanonicalSerialize,
    T: NodeValue,
{
    fn from(proof: &MerkleProof<E, I, T, ARITY>) -> Self {
        proto::MerklePathResponse {
            pos: field_tb64(&proof.pos),
            proof: proof.proof.iter().map(Into::into).collect(),
        }
    }
}

impl<E, I, T> From<&MerkleNode<E, I, T>> for proto::AdvzMerkleNode
where
    E: Element + CanonicalSerialize,
    I: Index + CanonicalSerialize,
    T: NodeValue,
{
    fn from(node: &MerkleNode<E, I, T>) -> Self {
        let node = match node {
            MerkleNode::Empty => Node::Empty(proto::AdvzMerkleNodeEmpty {}),
            MerkleNode::Branch { value, children } => Node::Branch(proto::AdvzMerkleNodeBranch {
                value: field_tb64(value),
                children: children
                    .iter()
                    .map(|child| proto::AdvzMerkleNode::from(&**child))
                    .collect(),
            }),
            MerkleNode::Leaf { value, pos, elem } => Node::Leaf(proto::AdvzMerkleNodeLeaf {
                value: field_tb64(value),
                pos: field_tb64(pos),
                elem: field_tb64(elem),
            }),
            MerkleNode::ForgettenSubtree { value } => {
                Node::ForgottenSubtree(proto::AdvzMerkleNodeForgottenSubtree {
                    value: field_tb64(value),
                })
            },
        };
        proto::AdvzMerkleNode { node: Some(node) }
    }
}

impl From<RewardAccountQueryDataV2> for proto::RewardAccountProofResponse {
    fn from(query: RewardAccountQueryDataV2) -> proto::RewardAccountProofResponse {
        let RewardAccountQueryDataV2 {
            balance,
            proof: RewardAccountProofV2 { account, proof },
        } = query;
        let proof = match proof {
            RewardMerkleProofV2::Presence(proof) => {
                proto::reward_merkle_proof::Proof::Presence(proto::MerklePathResponse::from(&proof))
            },
            RewardMerkleProofV2::Absence(proof) => {
                proto::reward_merkle_proof::Proof::Absence(proto::MerklePathResponse::from(&proof))
            },
        };
        proto::RewardAccountProofResponse {
            balance: balance.to_string(),
            proof: Some(proto::RewardAccountProof {
                account: format!("{account:#x}"),
                proof: Some(proto::RewardMerkleProof { proof: Some(proof) }),
            }),
        }
    }
}

/// As the [`RewardAccountQueryDataV2`] impl, for the v1 tree. The two proof types share no trait,
/// so the match cannot be written once over both.
impl From<v0_3::RewardAccountQueryDataV1> for proto::RewardAccountProofResponse {
    fn from(query: v0_3::RewardAccountQueryDataV1) -> proto::RewardAccountProofResponse {
        let v0_3::RewardAccountQueryDataV1 {
            balance,
            proof: v0_3::RewardAccountProofV1 { account, proof },
        } = query;
        let proof = match proof {
            v0_3::RewardMerkleProofV1::Presence(proof) => {
                proto::reward_merkle_proof::Proof::Presence(proto::MerklePathResponse::from(&proof))
            },
            v0_3::RewardMerkleProofV1::Absence(proof) => {
                proto::reward_merkle_proof::Proof::Absence(proto::MerklePathResponse::from(&proof))
            },
        };
        proto::RewardAccountProofResponse {
            balance: balance.to_string(),
            proof: Some(proto::RewardAccountProof {
                account: format!("{account:#x}"),
                proof: Some(proto::RewardMerkleProof { proof: Some(proof) }),
            }),
        }
    }
}

/// The encoding jellyfish's `canonical` serde helper gives every hash, index and element of a
/// proof: ark-compressed bytes under the `FIELD` tag, whatever the underlying type is.
/// `block_state_path_mirrors_its_v1_rendering` pins the two to the same bytes.
fn field_tb64<T>(value: &T) -> String
where
    T: CanonicalSerialize,
{
    let mut bytes = Vec::new();
    value
        .serialize_compressed(&mut bytes)
        .expect("serializing to a Vec cannot fail");
    TaggedBase64::new("FIELD", &bytes)
        .expect("FIELD is a valid tag")
        .to_string()
}

/// jellyfish keeps the fields of the VID shares and common, the range proofs and the bad-encoding
/// proof private, so v1's serde encoding is their one public view.
fn to_json(value: &impl serde::Serialize) -> Result<serde_json::Value, tonic::Status> {
    serde_json::to_value(value)
        .map_err(|err| tonic::Status::internal(format!("v1 encoding failed: {err}")))
}

/// A missing or mistyped field means the upstream type changed, which is a 500 rather than an
/// empty value. v1 writes byte fields as integer arrays, which read back as `Vec<u8>`.
fn json_field<T>(value: &serde_json::Value, field: &str) -> Result<T, tonic::Status>
where
    T: serde::de::DeserializeOwned,
{
    T::deserialize(json_entry(value, field)?)
        .map_err(|err| tonic::Status::internal(format!("v1 JSON {field}: {err}")))
}

fn json_entry<'a>(
    value: &'a serde_json::Value,
    field: &str,
) -> Result<&'a serde_json::Value, tonic::Status> {
    value
        .get(field)
        .ok_or_else(|| tonic::Status::internal(format!("v1 JSON has no {field}")))
}

fn json_array<'a>(
    value: &'a serde_json::Value,
    field: &str,
) -> Result<&'a [serde_json::Value], tonic::Status> {
    json_entry(value, field)?
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| tonic::Status::internal(format!("v1 JSON {field}: not an array")))
}

// Not beside the runtime config in the node crate: both types are foreign there, so the orphan
// rule refuses the impl. The destructure below reaches only the inner config, because the
// wrapper's fields are private; a test in espresso-types guards those.
impl From<PublicNetworkConfig> for proto::HotshotConfigResponse {
    fn from(public_config: PublicNetworkConfig) -> Self {
        let config = public_config.hotshot_config().into_hotshot_config();
        // Destructured without `..` so that a field added to HotShotConfig fails to compile here
        // instead of becoming a parameter v2 silently never serves.
        let HotShotConfig {
            start_threshold: (start_threshold_numerator, start_threshold_denominator),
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
        } = config;
        proto::HotshotConfigResponse {
            start_threshold_numerator,
            start_threshold_denominator,
            num_nodes_with_stake: num_nodes_with_stake.get() as u64,
            da_staked_committee_size: da_staked_committee_size as u64,
            next_view_timeout_ms: next_view_timeout,
            view_sync_timeout_ms: view_sync_timeout.as_millis() as u64,
            builder_timeout_ms: builder_timeout.as_millis() as u64,
            data_request_delay_ms: data_request_delay.as_millis() as u64,
            builder_urls: builder_urls.iter().map(ToString::to_string).collect(),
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
            stake_table_capacity: stake_table_capacity as u64,
            drb_difficulty,
            drb_upgrade_difficulty,
            known_nodes_with_stake: known_nodes_with_stake.into_iter().map(Into::into).collect(),
            known_da_nodes: known_da_nodes.into_iter().map(Into::into).collect(),
            da_committees: da_committees
                .into_iter()
                .map(|da_committee| proto::VersionedDaCommittee {
                    start_version: da_committee.start_version.to_string(),
                    start_epoch: da_committee.start_epoch,
                    committee: da_committee.committee.into_iter().map(Into::into).collect(),
                })
                .collect(),
            fixed_leader_for_gpuvid: fixed_leader_for_gpuvid as u64,
            num_bootstrap: num_bootstrap as u64,
            commit_sha: public_config.commit_sha().to_string(),
            indexed_da: public_config.indexed_da(),
            builder: match public_config.builder() {
                BuilderType::External => proto::BuilderType::External,
                BuilderType::Simple => proto::BuilderType::Simple,
                BuilderType::Random => proto::BuilderType::Random,
            }
            .into(),
            // The deprecated CDN and libp2p fields stay at their empty defaults.
            ..Default::default()
        }
    }
}

fn quorum_signatures<V, T>(
    cert: &SimpleCertificate<SeqTypes, V, T>,
) -> Option<proto::QuorumSignatures>
where
    V: Voteable<SeqTypes>,
    T: Threshold<SeqTypes>,
{
    cert.signatures.as_ref().map(qc_signatures)
}

/// An aggregate signature and who signed it.
fn qc_signatures(qc: &<PubKey as SignatureKey>::QcType) -> proto::QuorumSignatures {
    // `SignatureKey` has no accessor for the aggregate, which only a scheme that aggregates has.
    let signature = match qc {
        ConsensusQc::Bls(signature, _) => signature.to_string(),
        // Nothing builds one before SLH-DSA epochs exist. How the API reports it is open.
        ConsensusQc::SlhDsa(_) => String::new(),
    };
    // v1 serializes the bitvec crate's memory layout, the API publishes who signed instead.
    proto::QuorumSignatures {
        signature,
        signers: PubKey::signer_bits(qc).iter().by_vals().collect(),
    }
}

impl From<&QuorumData2<SeqTypes>> for proto::QuorumData2 {
    fn from(data: &QuorumData2<SeqTypes>) -> Self {
        proto::QuorumData2 {
            leaf_commit: data.leaf_commit.to_string(),
            epoch: data.epoch.map(|epoch| epoch.u64()),
            block_number: data.block_number,
        }
    }
}

/// The QC and the next-epoch QC, which vote on the same data.
impl<V> From<&SimpleCertificate<SeqTypes, V, SuccessThreshold>> for proto::QuorumCertificate2
where
    V: Voteable<SeqTypes> + Borrow<QuorumData2<SeqTypes>>,
{
    fn from(cert: &SimpleCertificate<SeqTypes, V, SuccessThreshold>) -> Self {
        proto::QuorumCertificate2 {
            data: Some(cert.data.borrow().into()),
            vote_commitment: cert.vote_commitment().to_string(),
            view_number: cert.view_number.u64(),
            signatures: quorum_signatures(cert),
        }
    }
}

impl From<&CertificatePair<SeqTypes>> for proto::CertificatePair {
    fn from(pair: &CertificatePair<SeqTypes>) -> Self {
        proto::CertificatePair {
            qc: Some(pair.qc().into()),
            next_epoch_qc: pair.next_epoch_qc().map(Into::into),
        }
    }
}

impl From<&Certificate2<SeqTypes>> for proto::Certificate2 {
    fn from(cert: &Certificate2<SeqTypes>) -> Self {
        proto::Certificate2 {
            data: Some(proto::Vote2Data {
                leaf_commit: cert.data.leaf_commit.to_string(),
                epoch: cert.data.epoch.u64(),
                block_number: cert.data.block_number,
            }),
            vote_commitment: cert.vote_commitment().to_string(),
            view_number: cert.view_number.u64(),
            signatures: quorum_signatures(cert),
        }
    }
}

impl From<vbs::version::Version> for proto::ProtocolVersion {
    fn from(version: vbs::version::Version) -> Self {
        proto::ProtocolVersion {
            major: u32::from(version.major),
            minor: u32::from(version.minor),
        }
    }
}

impl From<&UpgradeCertificate<SeqTypes>> for proto::UpgradeCertificate {
    fn from(cert: &UpgradeCertificate<SeqTypes>) -> Self {
        proto::UpgradeCertificate {
            data: Some(proto::UpgradeProposalData {
                old_version: Some(cert.data.old_version.into()),
                new_version: Some(cert.data.new_version.into()),
                decide_by: cert.data.decide_by.u64(),
                new_version_hash: cert.data.new_version_hash.clone().into(),
                old_version_last_view: cert.data.old_version_last_view.u64(),
                new_version_first_view: cert.data.new_version_first_view.u64(),
            }),
            vote_commitment: cert.vote_commitment().to_string(),
            view_number: cert.view_number.u64(),
            signatures: quorum_signatures(cert),
        }
    }
}

impl From<&ViewChangeEvidence2<SeqTypes>> for proto::ViewChangeEvidence2 {
    fn from(evidence: &ViewChangeEvidence2<SeqTypes>) -> Self {
        use proto::view_change_evidence2::Evidence;

        let evidence = match evidence {
            ViewChangeEvidence2::Timeout(cert) => Evidence::Timeout(cert.into()),
            ViewChangeEvidence2::Timeout3(cert) => Evidence::Timeout3(cert.into()),
            ViewChangeEvidence2::ViewSync(cert) => Evidence::ViewSync(cert.into()),
        };
        proto::ViewChangeEvidence2 {
            evidence: Some(evidence),
        }
    }
}

impl From<&TimeoutCertificate2<SeqTypes>> for proto::TimeoutCertificate2 {
    fn from(cert: &TimeoutCertificate2<SeqTypes>) -> Self {
        proto::TimeoutCertificate2 {
            data: Some(proto::TimeoutData2 {
                view: cert.data.view.u64(),
                epoch: cert.data.epoch.map(|epoch| epoch.u64()),
            }),
            vote_commitment: cert.vote_commitment().to_string(),
            view_number: cert.view_number.u64(),
            signatures: quorum_signatures(cert),
        }
    }
}

impl From<&TimeoutCertificate3<SeqTypes>> for proto::TimeoutCertificate3 {
    fn from(cert: &TimeoutCertificate3<SeqTypes>) -> Self {
        let lock_view = |lock: &LockView| proto::LockView {
            epoch: lock.epoch.u64(),
            view: lock.view.u64(),
        };
        proto::TimeoutCertificate3 {
            view_number: cert.view_number.u64(),
            epoch: cert.epoch.u64(),
            lock_cert: cert.lock_cert().map(Into::into),
            signatures: Some(qc_signatures(&cert.latest.signatures)),
            earlier: cert
                .earlier
                .iter()
                .map(|group| proto::TimeoutSignatures {
                    lock: group.lock.as_ref().map(lock_view),
                    signatures: Some(qc_signatures(&group.signatures)),
                })
                .collect(),
        }
    }
}

impl From<&ViewSyncFinalizeCertificate2<SeqTypes>> for proto::ViewSyncFinalizeCertificate2 {
    fn from(cert: &ViewSyncFinalizeCertificate2<SeqTypes>) -> Self {
        proto::ViewSyncFinalizeCertificate2 {
            data: Some(proto::ViewSyncFinalizeData2 {
                relay: cert.data.relay,
                round: cert.data.round.u64(),
                epoch: cert.data.epoch.map(|epoch| epoch.u64()),
            }),
            vote_commitment: cert.vote_commitment().to_string(),
            view_number: cert.view_number.u64(),
            signatures: quorum_signatures(cert),
        }
    }
}

impl From<&Payload> for proto::Payload {
    fn from(payload: &Payload) -> Self {
        proto::Payload {
            raw_payload: Bytes::copy_from_slice(payload.raw_payload()),
            ns_table: Some(proto::NsTable {
                bytes: Bytes::copy_from_slice(&payload.ns_table().encode()),
            }),
        }
    }
}

impl From<&Leaf2<SeqTypes>> for proto::Leaf2 {
    fn from(leaf: &Leaf2<SeqTypes>) -> Self {
        proto::Leaf2 {
            view_number: leaf.view_number().u64(),
            justify_qc: Some(leaf.justify_qc().into()),
            next_epoch_justify_qc: leaf.next_epoch_justify_qc().map(Into::into),
            parent_commitment: leaf.parent_commitment().to_string(),
            block_header: Some(leaf.block_header().into()),
            upgrade_certificate: leaf.upgrade_certificate().map(Into::into),
            block_payload: leaf.block_payload_ref().map(Into::into),
            view_change_evidence: leaf.view_change_evidence.as_ref().map(Into::into),
            next_drb_result: leaf
                .next_drb_result
                .map(|result| Bytes::copy_from_slice(&result))
                .unwrap_or_default(),
            with_epoch: leaf.with_epoch,
        }
    }
}

impl From<&LeafQueryData<SeqTypes>> for proto::LeafResponse {
    fn from(leaf: &LeafQueryData<SeqTypes>) -> Self {
        proto::LeafResponse {
            leaf: Some(leaf.leaf().into()),
            qc: Some(leaf.qc().into()),
        }
    }
}

/// `block` without its payload, whose bytes it hashes.
impl From<&BlockQueryData<SeqTypes>> for proto::BlockResponse {
    fn from(block: &BlockQueryData<SeqTypes>) -> Self {
        proto::BlockResponse {
            header: Some(block.header().into()),
            hash: block.hash().to_string(),
            size: block.size(),
            num_transactions: block.num_transactions(),
            payload_blake3: blake3::hash(block.payload().raw_payload())
                .to_hex()
                .to_string(),
        }
    }
}

/// `payload` without its bytes, which it hashes.
impl From<&PayloadQueryData<SeqTypes>> for proto::PayloadResponse {
    fn from(payload: &PayloadQueryData<SeqTypes>) -> Self {
        proto::PayloadResponse {
            height: payload.height,
            block_hash: payload.block_hash().to_string(),
            hash: payload.hash().to_string(),
            size: payload.size(),
            blake3: blake3::hash(payload.data().raw_payload())
                .to_hex()
                .to_string(),
        }
    }
}

/// The block whose header is `header`, from what describes its payload: the BLAKE3 hash `blake3`
/// and `size` of its raw bytes, and how many transactions it holds.
pub fn block_by_info(
    header: &Header,
    blake3: &[u8; 32],
    size: u64,
    num_transactions: u64,
) -> proto::BlockResponse {
    proto::BlockResponse {
        header: Some(header.into()),
        hash: header.commit().to_string(),
        size,
        num_transactions,
        payload_blake3: blake3::Hash::from_bytes(*blake3).to_hex().to_string(),
    }
}

/// The payload of the block whose header is `header`, from the BLAKE3 hash `blake3` and `size` of
/// its raw bytes.
pub fn payload_by_info(header: &Header, blake3: &[u8; 32], size: u64) -> proto::PayloadResponse {
    proto::PayloadResponse {
        height: header.height(),
        block_hash: header.commit().to_string(),
        hash: header.payload_commitment().to_string(),
        size,
        blake3: blake3::Hash::from_bytes(*blake3).to_hex().to_string(),
    }
}

/// The summary of the block whose header is `header`, from what describes its payload: its `size`
/// in bytes, how many transactions it holds, and how many transactions and bytes each of its
/// `namespaces` with a transaction holds.
pub fn block_summary_by_info(
    header: &Header,
    size: u64,
    num_transactions: u64,
    namespaces: impl IntoIterator<Item = (NamespaceId, proto::NamespaceInfo)>,
) -> proto::BlockSummaryResponse {
    proto::BlockSummaryResponse {
        header: Some(header.into()),
        hash: header.commit().to_string(),
        size,
        num_transactions,
        namespaces: namespaces
            .into_iter()
            .map(|(namespace, info)| (namespace.0, info))
            .collect(),
    }
}

/// The transaction `transaction` of the block whose header is `header`, at `index` of the block
/// and at `pos_in_namespace` of its namespace.
pub fn transaction_by_place(
    header: &Header,
    transaction: &Transaction,
    index: u64,
    pos_in_namespace: u32,
) -> proto::TransactionResponse {
    proto::TransactionResponse {
        transaction: Some(transaction.into()),
        hash: transaction.commit().to_string(),
        index,
        block_hash: header.commit().to_string(),
        block_height: header.height(),
        namespace: transaction.namespace().0,
        pos_in_namespace,
    }
}

/// The AvidmGf2 proof of the transaction at `pos_in_namespace` of the namespace that `ns_proof`
/// proves.
pub fn avidm_gf2_tx_proof(
    pos_in_namespace: u32,
    ns_proof: proto::NsProofPayload,
) -> proto::TxProof {
    // As `TxIndex::to_bytes` encodes it.
    let tx_index = u64::from(pos_in_namespace).to_le_bytes()[..NUM_TXS_BYTE_LEN].to_vec();
    proto::TxProof {
        proof: Some(proto::tx_proof::Proof::V2(proto::AvidmGf2TxProof {
            tx_index: tx_index.into(),
            ns_proof: Some(ns_proof),
        })),
    }
}

impl TryFrom<&VidCommonQueryData<SeqTypes>> for proto::VidCommonResponse {
    type Error = tonic::Status;

    fn try_from(common: &VidCommonQueryData<SeqTypes>) -> Result<Self, Self::Error> {
        Ok(proto::VidCommonResponse {
            height: common.height,
            block_hash: common.block_hash().to_string(),
            payload_hash: common.payload_hash().to_string(),
            common: Some(common.common().try_into()?),
        })
    }
}

impl TryFrom<&VidCommon> for proto::vid_common::Common {
    type Error = tonic::Status;

    fn try_from(common: &VidCommon) -> Result<Self, Self::Error> {
        use proto::vid_common::Common;

        Ok(match common {
            VidCommon::V0(advz) => {
                let value = to_json(advz)?;
                Common::V0(proto::AdvzCommon {
                    poly_commits: json_field(&value, "poly_commits")?,
                    all_evals_digest: json_field(&value, "all_evals_digest")?,
                    payload_byte_len: json_field(&value, "payload_byte_len")?,
                    num_storage_nodes: json_field(&value, "num_storage_nodes")?,
                    multiplicity: json_field(&value, "multiplicity")?,
                })
            },
            VidCommon::V1(param) => Common::V1(proto::AvidmCommon {
                total_weights: param.total_weights as u64,
                recovery_threshold: param.recovery_threshold as u64,
            }),
            VidCommon::V2(namespaced) => Common::V2(proto::AvidmGf2Common {
                param: Some(proto::AvidmGf2Param {
                    total_weights: namespaced.param.total_weights as u64,
                    recovery_threshold: namespaced.param.recovery_threshold as u64,
                }),
                ns_commits: namespaced
                    .ns_commits
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                ns_lens: namespaced.ns_lens().iter().map(|len| *len as u64).collect(),
            }),
        })
    }
}

impl TryFrom<&VidCommon> for proto::VidCommon {
    type Error = tonic::Status;

    fn try_from(common: &VidCommon) -> Result<Self, Self::Error> {
        Ok(proto::VidCommon {
            common: Some(common.try_into()?),
        })
    }
}

impl From<&LeafProof> for proto::LightClientLeafProofResponse {
    fn from(proof: &LeafProof) -> Self {
        proto::LightClientLeafProofResponse {
            leaves: proof.leaves().iter().map(Into::into).collect(),
            proof: Some(proof.proof().into()),
        }
    }
}

impl From<&FinalityProof> for proto::FinalityProof {
    fn from(proof: &FinalityProof) -> Self {
        use proto::finality_proof::Proof;

        let arm = match proof {
            FinalityProof::Assumption => Proof::Assumption(proto::FinalityAssumption {}),
            FinalityProof::HotStuff2 {
                committing_qc,
                deciding_qc,
                deciding_leaf,
            } => Proof::HotStuff2(proto::HotStuff2Finality {
                committing_qc: Some(committing_qc.as_ref().into()),
                deciding_qc: Some(deciding_qc.as_ref().into()),
                deciding_leaf: Some(deciding_leaf.as_ref().into()),
            }),
            FinalityProof::NewProtocol { cert2, leaf_qc } => {
                Proof::NewProtocol(proto::NewProtocolFinality {
                    cert2: Some(cert2.as_ref().into()),
                    leaf_qc: Some(leaf_qc.as_ref().into()),
                })
            },
            FinalityProof::HotStuff {
                precommit_qc,
                committing_qc,
                deciding_qc,
                committing_leaf,
                deciding_leaf,
            } => Proof::HotStuff(proto::HotStuffFinality {
                precommit_qc: Some(precommit_qc.as_ref().into()),
                committing_qc: Some(committing_qc.as_ref().into()),
                deciding_qc: Some(deciding_qc.as_ref().into()),
                committing_leaf: Some(committing_leaf.as_ref().into()),
                deciding_leaf: Some(deciding_leaf.as_ref().into()),
            }),
        };
        proto::FinalityProof { proof: Some(arm) }
    }
}

impl TryFrom<&PayloadProof> for proto::LightClientPayloadProofResponse {
    type Error = tonic::Status;

    fn try_from(proof: &PayloadProof) -> Result<Self, Self::Error> {
        Ok(proto::LightClientPayloadProofResponse {
            payload: Some(proof.payload().into()),
            vid_common: Some(proof.vid_common().try_into()?),
        })
    }
}

impl TryFrom<&NamespaceProof> for proto::LightClientNamespaceProofResponse {
    type Error = tonic::Status;

    fn try_from(proof: &NamespaceProof) -> Result<Self, Self::Error> {
        Ok(proto::LightClientNamespaceProofResponse {
            contents: proof.contents().map(TryInto::try_into).transpose()?,
        })
    }
}

/// The pair [`NamespaceProof::contents`] returns.
impl TryFrom<(&NsProof, &VidCommon)> for proto::LightClientNamespaceProofContents {
    type Error = tonic::Status;

    fn try_from((proof, common): (&NsProof, &VidCommon)) -> Result<Self, Self::Error> {
        Ok(proto::LightClientNamespaceProofContents {
            proof: Some(proof.try_into()?),
            vid_common: Some(common.try_into()?),
        })
    }
}

impl From<&StakeTableEvent> for proto::StakeTableEvent {
    fn from(event: &StakeTableEvent) -> Self {
        use proto::stake_table_event::Event;

        let arm = match event {
            StakeTableEvent::Register(event) => Event::Register(proto::ValidatorRegistered {
                account: format!("{:#x}", event.account),
                bls_vk: Some((&event.blsVk).into()),
                schnorr_vk: Some((&event.schnorrVk).into()),
                commission: u32::from(event.commission),
            }),
            StakeTableEvent::RegisterV2(event) => Event::RegisterV2(proto::ValidatorRegisteredV2 {
                account: format!("{:#x}", event.account),
                bls_vk: Some((&event.blsVK).into()),
                schnorr_vk: Some((&event.schnorrVK).into()),
                commission: u32::from(event.commission),
                bls_sig: Some((&event.blsSig).into()),
                schnorr_sig: Bytes::copy_from_slice(&event.schnorrSig),
                metadata_uri: event.metadataUri.clone(),
            }),
            StakeTableEvent::RegisterV3(event) => Event::RegisterV3(proto::ValidatorRegisteredV3 {
                account: format!("{:#x}", event.account),
                bls_vk: Some((&event.blsVK).into()),
                schnorr_vk: Some((&event.schnorrVK).into()),
                commission: u32::from(event.commission),
                bls_sig: Some((&event.blsSig).into()),
                schnorr_sig: Bytes::copy_from_slice(&event.schnorrSig),
                metadata_uri: event.metadataUri.clone(),
                x25519_key: Bytes::copy_from_slice(event.x25519Key.as_slice()),
                p2p_addr: event.p2pAddr.clone(),
            }),
            StakeTableEvent::Deregister(event) => Event::Deregister(proto::ValidatorExit {
                validator: format!("{:#x}", event.validator),
            }),
            StakeTableEvent::DeregisterV2(event) => Event::DeregisterV2(proto::ValidatorExitV2 {
                validator: format!("{:#x}", event.validator),
                unlocks_at: event.unlocksAt.to_string(),
            }),
            StakeTableEvent::Delegate(event) => Event::Delegate(proto::Delegated {
                delegator: format!("{:#x}", event.delegator),
                validator: format!("{:#x}", event.validator),
                amount: event.amount.to_string(),
            }),
            StakeTableEvent::Undelegate(event) => Event::Undelegate(proto::Undelegated {
                delegator: format!("{:#x}", event.delegator),
                validator: format!("{:#x}", event.validator),
                amount: event.amount.to_string(),
            }),
            StakeTableEvent::UndelegateV2(event) => Event::UndelegateV2(proto::UndelegatedV2 {
                delegator: format!("{:#x}", event.delegator),
                validator: format!("{:#x}", event.validator),
                undelegation_id: event.undelegationId,
                amount: event.amount.to_string(),
                unlocks_at: event.unlocksAt.to_string(),
            }),
            StakeTableEvent::KeyUpdate(event) => Event::KeyUpdate(proto::ConsensusKeysUpdated {
                account: format!("{:#x}", event.account),
                bls_vk: Some((&event.blsVK).into()),
                schnorr_vk: Some((&event.schnorrVK).into()),
            }),
            StakeTableEvent::KeyUpdateV2(event) => {
                Event::KeyUpdateV2(proto::ConsensusKeysUpdatedV2 {
                    account: format!("{:#x}", event.account),
                    bls_vk: Some((&event.blsVK).into()),
                    schnorr_vk: Some((&event.schnorrVK).into()),
                    bls_sig: Some((&event.blsSig).into()),
                    schnorr_sig: Bytes::copy_from_slice(&event.schnorrSig),
                })
            },
            StakeTableEvent::CommissionUpdate(event) => {
                Event::CommissionUpdate(proto::CommissionUpdated {
                    validator: format!("{:#x}", event.validator),
                    timestamp: event.timestamp.to_string(),
                    old_commission: u32::from(event.oldCommission),
                    new_commission: u32::from(event.newCommission),
                })
            },
            StakeTableEvent::X25519KeyUpdate(event) => {
                Event::X25519KeyUpdate(proto::X25519KeyUpdated {
                    validator: format!("{:#x}", event.validator),
                    x25519_key: Bytes::copy_from_slice(event.x25519Key.as_slice()),
                })
            },
            StakeTableEvent::P2pAddrUpdate(event) => Event::P2pAddrUpdate(proto::P2pAddrUpdated {
                validator: format!("{:#x}", event.validator),
                p2p_addr: event.p2pAddr.clone(),
            }),
        };
        proto::StakeTableEvent { event: Some(arm) }
    }
}

impl From<&G1PointSol> for proto::Bn254G1Point {
    fn from(point: &G1PointSol) -> Self {
        proto::Bn254G1Point {
            x: format!("{:#x}", point.x),
            y: format!("{:#x}", point.y),
        }
    }
}

impl From<&G2PointSol> for proto::Bn254G2Point {
    fn from(point: &G2PointSol) -> Self {
        proto::Bn254G2Point {
            x0: format!("{:#x}", point.x0),
            x1: format!("{:#x}", point.x1),
            y0: format!("{:#x}", point.y0),
            y1: format!("{:#x}", point.y1),
        }
    }
}

impl From<&EdOnBN254PointSol> for proto::EdOnBn254Point {
    fn from(point: &EdOnBN254PointSol) -> Self {
        proto::EdOnBn254Point {
            x: format!("{:#x}", point.x),
            y: format!("{:#x}", point.y),
        }
    }
}

impl From<&AvidMNsProof> for proto::NsProofPayload {
    fn from(proof: &AvidMNsProof) -> Self {
        proto::NsProofPayload {
            ns_index: proof.0.ns_index as u64,
            ns_payload: Bytes::copy_from_slice(&proof.0.ns_payload),
            ns_proof: proof.0.ns_proof.to_string(),
            ns_payload_ref: None,
        }
    }
}

impl From<&AvidmGf2NsProof> for proto::NsProofPayload {
    fn from(proof: &AvidmGf2NsProof) -> Self {
        proto::NsProofPayload {
            ns_index: proof.0.ns_index as u64,
            ns_payload: Bytes::copy_from_slice(&proof.0.ns_payload),
            ns_proof: proof.0.ns_proof.to_string(),
            ns_payload_ref: None,
        }
    }
}

impl TryFrom<&TxProof> for proto::TxProof {
    type Error = tonic::Status;

    fn try_from(proof: &TxProof) -> Result<Self, Self::Error> {
        use proto::tx_proof::Proof;

        let arm = match proof {
            TxProof::V0(advz) => Proof::V0(proto::AdvzTxProof {
                tx_index: Bytes::copy_from_slice(&advz.tx_index().to_bytes()),
                payload_num_txs: Bytes::copy_from_slice(&advz.payload_num_txs().to_payload_bytes()),
                payload_proof_num_txs: Some(advz.payload_proof_num_txs().try_into()?),
                payload_tx_table_entries: advz.payload_tx_table_entries().to_payload_bytes().into(),
                payload_proof_tx_table_entries: Some(
                    advz.payload_proof_tx_table_entries().try_into()?,
                ),
                payload_proof_tx: advz.payload_proof_tx().map(TryInto::try_into).transpose()?,
            }),
            TxProof::V1(avidm) => Proof::V1(proto::AvidmTxProof {
                tx_index: Bytes::copy_from_slice(&avidm.tx_index().to_bytes()),
                ns_proof: Some(avidm.ns_proof().into()),
            }),
            TxProof::V2(gf2) => Proof::V2(proto::AvidmGf2TxProof {
                tx_index: Bytes::copy_from_slice(&gf2.tx_index().to_bytes()),
                ns_proof: Some(gf2.ns_proof().into()),
            }),
        };
        Ok(proto::TxProof { proof: Some(arm) })
    }
}

impl TryFrom<&SmallRangeProofType> for proto::SmallRangeProof {
    type Error = tonic::Status;

    fn try_from(proof: &SmallRangeProofType) -> Result<Self, Self::Error> {
        let value = to_json(proof)?;
        Ok(proto::SmallRangeProof {
            proofs: json_field(&value, "proofs")?,
            prefix_bytes: json_field(&value, "prefix_bytes")?,
            suffix_bytes: json_field(&value, "suffix_bytes")?,
        })
    }
}

impl TryFrom<&LargeRangeProofType> for proto::LargeRangeProof {
    type Error = tonic::Status;

    fn try_from(proof: &LargeRangeProofType) -> Result<Self, Self::Error> {
        let value = to_json(proof)?;
        Ok(proto::LargeRangeProof {
            prefix_elems: json_field(&value, "prefix_elems")?,
            suffix_elems: json_field(&value, "suffix_elems")?,
            prefix_bytes: json_field(&value, "prefix_bytes")?,
            suffix_bytes: json_field(&value, "suffix_bytes")?,
        })
    }
}

impl From<&Transaction> for proto::Transaction {
    fn from(tx: &Transaction) -> Self {
        proto::Transaction {
            namespace: tx.namespace().0,
            payload: Bytes::copy_from_slice(tx.payload()),
        }
    }
}

impl From<&TransactionQueryData<SeqTypes>> for proto::TransactionResponse {
    fn from(tx: &TransactionQueryData<SeqTypes>) -> Self {
        proto::TransactionResponse {
            transaction: Some(tx.transaction().into()),
            hash: tx.hash().to_string(),
            index: tx.index(),
            block_hash: tx.block_hash().to_string(),
            block_height: tx.block_height(),
            namespace: tx.namespace().0,
            pos_in_namespace: tx.pos_in_namespace(),
        }
    }
}

impl TryFrom<&TransactionWithProofQueryData<SeqTypes>> for proto::TransactionWithProofResponse {
    type Error = tonic::Status;

    fn try_from(tx: &TransactionWithProofQueryData<SeqTypes>) -> Result<Self, Self::Error> {
        Ok(proto::TransactionWithProofResponse {
            transaction: Some(tx.transaction().into()),
            hash: tx.hash().to_string(),
            index: tx.index(),
            block_hash: tx.block_hash().to_string(),
            block_height: tx.block_height(),
            namespace: tx.namespace().0,
            pos_in_namespace: tx.pos_in_namespace(),
            proof: Some(tx.proof().try_into()?),
        })
    }
}

impl From<&BlockSummaryQueryData<SeqTypes>> for proto::BlockSummaryResponse {
    fn from(summary: &BlockSummaryQueryData<SeqTypes>) -> Self {
        let namespaces = summary.namespaces.iter().map(|(namespace, info)| {
            let info = proto::NamespaceInfo {
                num_transactions: info.num_transactions,
                size: info.size,
            };
            (*namespace, info)
        });
        block_summary_by_info(
            &summary.header,
            summary.size,
            summary.num_transactions,
            namespaces,
        )
    }
}

impl TryFrom<&AvidMIncorrectEncodingNsProof> for proto::AvidmBadEncodingNsProof {
    type Error = tonic::Status;

    fn try_from(proof: &AvidMIncorrectEncodingNsProof) -> Result<Self, Self::Error> {
        let inner = &proof.0;
        let value = to_json(&inner.ns_proof)?;
        Ok(proto::AvidmBadEncodingNsProof {
            ns_index: inner.ns_index as u64,
            ns_commit: inner.ns_commit.to_string(),
            ns_mt_proof: inner.ns_mt_proof.to_string(),
            ns_proof: Some(proto::AvidmBadEncodingProof {
                recovered_poly: json_field(&value, "recovered_poly")?,
                raw_shares: json_field(&value, "raw_shares")?,
            }),
        })
    }
}

impl TryFrom<&NsProof> for proto::NsProof {
    type Error = tonic::Status;

    fn try_from(proof: &NsProof) -> Result<Self, Self::Error> {
        use proto::ns_proof::Proof;

        let arm = match proof {
            NsProof::V0(advz) => Proof::V0(proto::AdvzNsProof {
                ns_index: Bytes::copy_from_slice(&advz.ns_index.to_bytes()),
                ns_payload: Bytes::copy_from_slice(advz.ns_payload.as_bytes_slice()),
                ns_proof: advz.ns_proof.as_ref().map(TryInto::try_into).transpose()?,
            }),
            NsProof::V1(avidm) => Proof::V1(avidm.into()),
            NsProof::V1IncorrectEncoding(bad) => Proof::V1IncorrectEncoding(bad.try_into()?),
            NsProof::V2(gf2) => Proof::V2(gf2.into()),
        };
        Ok(proto::NsProof { proof: Some(arm) })
    }
}

impl TryFrom<&NamespaceProofQueryData> for proto::NamespaceProofResponse {
    type Error = tonic::Status;

    /// The response carrying the namespace's bytes inline, whatever their size; see
    /// [`proto::NamespaceProofResponse::of`] for one that references large namespaces.
    fn try_from(data: &NamespaceProofQueryData) -> Result<Self, Self::Error> {
        Ok(proto::NamespaceProofResponse {
            proof: data.proof.as_ref().map(TryInto::try_into).transpose()?,
        })
    }
}

/// The most bytes of a namespace that a namespace proof carries. The bytes of a larger namespace
/// are referenced instead, and clients fetch them from the payload route with a range request, so
/// that an API server does not carry them in every proof.
pub const NS_PAYLOAD_INLINE_LIMIT: u64 = 64 << 10;

/// Where a namespace's bytes are: the payload's VID commitment, as the payload route takes it, and
/// the namespace's byte range in the payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NsPlace {
    pub payload_commitment: String,
    pub range: Range<u64>,
}

impl NsPlace {
    /// Whether the namespace is too large to carry inline.
    pub fn is_large(&self) -> bool {
        self.range.end.saturating_sub(self.range.start) > NS_PAYLOAD_INLINE_LIMIT
    }

    fn reference(&self) -> proto::NsPayloadRef {
        proto::NsPayloadRef {
            payload_commitment: self.payload_commitment.clone(),
            start: self.range.start,
            end: self.range.end,
        }
    }
}

impl proto::NsProofPayload {
    /// Replaces the namespace's bytes by a reference to `place`, where they are, if the namespace
    /// is too large to carry inline.
    pub fn reference_if_large(&mut self, place: &NsPlace) {
        if place.is_large() {
            self.ns_payload = Bytes::new();
            self.ns_payload_ref = Some(place.reference());
        }
    }
}

impl proto::NamespaceProofResponse {
    /// The response for `data`, whose namespace is at `place`, referencing the namespace's bytes
    /// if it is too large to carry inline. A legacy ADVZ proof carries them whatever their size.
    pub fn of(
        data: &NamespaceProofQueryData,
        place: Option<&NsPlace>,
    ) -> Result<Self, tonic::Status> {
        let mut response = Self::try_from(data)?;
        if let (Some(place), Some(proto::NsProof { proof: Some(proof) })) =
            (place, response.proof.as_mut())
        {
            match proof {
                proto::ns_proof::Proof::V1(payload) | proto::ns_proof::Proof::V2(payload) => {
                    payload.reference_if_large(place)
                },
                proto::ns_proof::Proof::V0(_) | proto::ns_proof::Proof::V1IncorrectEncoding(_) => {
                },
            }
        }
        Ok(response)
    }
}

impl From<&StateCertQueryDataV1<SeqTypes>> for proto::StateCertV1Response {
    fn from(cert: &StateCertQueryDataV1<SeqTypes>) -> Self {
        let cert = &cert.0;
        proto::StateCertV1Response {
            epoch: cert.epoch.u64(),
            light_client_state: cert.light_client_state.to_string(),
            next_stake_table_state: cert.next_stake_table_state.to_string(),
            signatures: cert
                .signatures
                .iter()
                .map(|(key, signature)| proto::StateSignatureV1 {
                    key: key.to_string(),
                    signature: signature.to_string(),
                })
                .collect(),
        }
    }
}

impl From<&StateCertQueryDataV2<SeqTypes>> for proto::StateCertV2Response {
    fn from(cert: &StateCertQueryDataV2<SeqTypes>) -> Self {
        let cert = &cert.0;
        proto::StateCertV2Response {
            epoch: cert.epoch.u64(),
            light_client_state: cert.light_client_state.to_string(),
            next_stake_table_state: cert.next_stake_table_state.to_string(),
            signatures: cert
                .signatures
                .iter()
                .map(|(key, lcv3, lcv2)| proto::StateSignatureV2 {
                    key: key.to_string(),
                    lcv3_signature: lcv3.to_string(),
                    lcv2_signature: lcv2.to_string(),
                })
                .collect(),
            auth_root: format!("{:#x}", cert.auth_root),
        }
    }
}

impl From<&LCV3StateSignatureRequestBody> for proto::StateSignatureResponse {
    fn from(body: &LCV3StateSignatureRequestBody) -> Self {
        proto::StateSignatureResponse {
            key: body.key.to_string(),
            light_client_state: body.state.to_string(),
            next_stake_table_state: body.next_stake.to_string(),
            auth_root: format!("{:#x}", body.auth_root),
            lcv3_signature: body.signature.to_string(),
            lcv2_signature: body.v2_signature.to_string(),
        }
    }
}

impl From<&explorer::BlockDetail<SeqTypes>> for proto::ExplorerBlockDetail {
    fn from(block: &explorer::BlockDetail<SeqTypes>) -> Self {
        proto::ExplorerBlockDetail {
            hash: block.hash.to_string(),
            height: block.height,
            time: explorer_time(block.time),
            num_transactions: block.num_transactions,
            proposer_id: explorer_accounts(&block.proposer_id),
            fee_recipient: explorer_accounts(&block.fee_recipient),
            size: block.size,
            // `MonetaryValue`'s `Serialize` writes its `Display`.
            block_reward: block.block_reward.iter().map(ToString::to_string).collect(),
        }
    }
}

impl From<&explorer::BlockSummary<SeqTypes>> for proto::ExplorerBlockSummary {
    fn from(block: &explorer::BlockSummary<SeqTypes>) -> Self {
        proto::ExplorerBlockSummary {
            hash: block.hash.to_string(),
            height: block.height,
            proposer_id: explorer_accounts(&block.proposer_id),
            num_transactions: block.num_transactions,
            size: block.size,
            time: explorer_time(block.time),
        }
    }
}

impl From<&explorer::TransactionSummary<SeqTypes>> for proto::ExplorerTransactionSummary {
    fn from(transaction: &explorer::TransactionSummary<SeqTypes>) -> Self {
        proto::ExplorerTransactionSummary {
            hash: transaction.hash.to_string(),
            rollups: transaction
                .rollups
                .iter()
                .map(|namespace| u64::from(*namespace))
                .collect(),
            height: transaction.height,
            offset: transaction.offset,
            num_transactions: transaction.num_transactions,
            time: explorer_time(transaction.time),
        }
    }
}

impl From<&explorer::TransactionDetail<SeqTypes>> for proto::ExplorerTransactionDetail {
    fn from(details: &explorer::TransactionDetail<SeqTypes>) -> Self {
        proto::ExplorerTransactionDetail {
            hash: details.hash.to_string(),
            height: details.height,
            block_confirmed: details.block_confirmed,
            offset: details.offset,
            num_transactions: details.num_transactions,
            size: details.size,
            time: explorer_time(details.time),
            sequencing_fees: details
                .sequencing_fees
                .iter()
                .map(ToString::to_string)
                .collect(),
            fee_details: details.fee_details.iter().map(Into::into).collect(),
        }
    }
}

impl From<&explorer::FeeAttribution> for proto::ExplorerFeeAttribution {
    fn from(attribution: &explorer::FeeAttribution) -> Self {
        proto::ExplorerFeeAttribution {
            target: attribution.target.clone(),
            fees: attribution.fees.iter().map(ToString::to_string).collect(),
        }
    }
}

impl From<&explorer::ExplorerSummary<SeqTypes>> for proto::ExplorerSummaryResponse {
    fn from(summary: &explorer::ExplorerSummary<SeqTypes>) -> Self {
        let explorer::GenesisOverview {
            rollups,
            transactions,
            blocks,
        } = summary.genesis_overview;
        // v1's four histogram arrays are parallel, built and trimmed together, so they zip into
        // one point per block.
        let histograms = &summary.histograms;
        let histograms = histograms
            .block_heights
            .iter()
            .zip(&histograms.block_time)
            .zip(&histograms.block_size)
            .zip(&histograms.block_transactions)
            .map(|(((height, block_time), block_size), block_transactions)| {
                proto::ExplorerHistogramPoint {
                    height: *height,
                    block_time: *block_time,
                    block_size: *block_size,
                    block_transactions: *block_transactions,
                }
            })
            .collect();
        proto::ExplorerSummaryResponse {
            latest_block: Some((&summary.latest_block).into()),
            genesis_overview: Some(proto::ExplorerGenesisOverview {
                rollups,
                transactions,
                blocks,
            }),
            latest_blocks: summary.latest_blocks.iter().map(Into::into).collect(),
            latest_transactions: summary.latest_transactions.iter().map(Into::into).collect(),
            histograms,
        }
    }
}

impl From<&explorer::SearchResult<SeqTypes>> for proto::ExplorerSearchResponse {
    fn from(results: &explorer::SearchResult<SeqTypes>) -> Self {
        proto::ExplorerSearchResponse {
            blocks: results.blocks.iter().map(Into::into).collect(),
            transactions: results.transactions.iter().map(Into::into).collect(),
        }
    }
}

/// The same `Rfc3339` format `Timestamp`'s own `Serialize` uses, so v1 and v2 agree on the string.
fn explorer_time(time: explorer::Timestamp) -> String {
    time.0
        .format(&time::format_description::well_known::Rfc3339)
        .expect("a Timestamp is built from a unix time inside RFC 3339's year range")
}

/// `FeeAccount`'s `Display` drops the `0x` that its serde writes.
fn explorer_accounts(accounts: &[FeeAccount]) -> Vec<String> {
    accounts
        .iter()
        .map(|account| format!("{:#x}", account.0))
        .collect()
}
