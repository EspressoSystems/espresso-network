//! Catchup from the store, for nodes that fall behind and for other API services.
//!
//! It serves the v2 catchup service and the v1 catchup paths main's nodes ask, both by decided
//! height: a v1 path's view is ignored. The state after a height is served only while the store
//! keeps it, for its newest [`KEPT_STATES`](store_api::KEPT_STATES) heights, as the state
//! follower of [`repair`](crate::repair) wrote it after checking it against the height's header.
//! Older heights are not found. The v1 paths over the v1 reward tree and over single reward
//! accounts are not found either, since the store keeps the v2 reward balances only.

use std::sync::Arc;

use anyhow::Context;
use committable::Commitment;
use either::Either;
use espresso_api::{
    error::{AvailabilityError, to_status},
    proto::{self, catchup_service_server::CatchupService},
    v1,
};
use espresso_types::{
    AccountQueryData, BlockMerkleTree, ChainConfig, FEE_MERKLE_TREE_HEIGHT, FeeAccount,
    FeeAccountProof, FeeMerkleTree, Header, Leaf2, SeqTypes,
    v0_3::{RewardAccountQueryDataV1, RewardAccountV1, RewardMerkleTreeV1},
    v0_4::{RewardAccountQueryDataV2, StateCertQueryDataV2},
};
use hotshot_types::{
    data::{BlockNumber, VidCommitment},
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
    utils::root_block_in_epoch,
};
use jf_merkle_tree_compat::MerkleTreeScheme;
use store_api::{RewardBalances, StateRow, Store};
use tonic::{Request, Response, Status};

use crate::{
    availability::cert_status,
    repair::Certs,
    request::{parse, required},
};

/// How many heights a leaf chain spans at most, from its first leaf to the one a Certificate2
/// decides directly.
const LEAF_CHAIN_LIMIT: u64 = 256;

/// Catchup answered from one store.
pub(crate) struct Catchup {
    store: Arc<dyn Store>,

    /// The certificates the store lacks, from peers, if the API asks them.
    certs: Option<Arc<Certs>>,

    /// How many blocks an epoch has.
    epoch_height: u64,

    /// For payloads the store answers with where they are.
    http: reqwest::Client,
}

impl Catchup {
    pub(crate) fn new(store: Arc<dyn Store>, certs: Option<Arc<Certs>>, epoch_height: u64) -> Self {
        Self {
            store,
            certs,
            epoch_height,
            http: crate::payload::client(),
        }
    }

    /// The frontier of the block tree after `height`.
    async fn frontier(
        &self,
        height: u64,
    ) -> anyhow::Result<<BlockMerkleTree as MerkleTreeScheme>::MembershipProof> {
        self.row(height)
            .await?
            .frontier
            .ok_or_else(|| not_found(format!("the block tree is empty after height {height}")))
    }

    /// The fee tree after `height`, if the fee balances the store keeps are those of `height`.
    async fn fee_tree(&self, height: u64) -> anyhow::Result<FeeMerkleTree> {
        self.row(height).await?;
        let header = self.header(height).await?;
        let balances = self
            .store
            .fee_balances()
            .await?
            .ok_or_else(|| not_found("the store keeps no fee balances"))?;
        let tree = FeeMerkleTree::from_kv_set(FEE_MERKLE_TREE_HEIGHT, balances)
            .context("building the fee tree")?;
        if tree.commitment() != header.fee_merkle_tree_root() {
            return Err(not_found(format!(
                "the store keeps the fee balances of another height than {height}"
            )));
        }
        Ok(tree)
    }

    /// The v2 reward balances after `height`.
    async fn reward_balances(&self, height: u64) -> anyhow::Result<RewardBalances> {
        if let Either::Left(_) = self.header(height).await?.reward_merkle_tree_root() {
            return Err(not_found(format!("height {height} has no v2 reward tree")));
        }
        let row = self.row(height).await?;
        self.store
            .reward_balances(row.rewards_at)
            .await?
            .ok_or_else(|| not_found(format!("no reward balances after height {height}")))
    }

    async fn chain_config(&self, commitment: &str) -> anyhow::Result<ChainConfig> {
        let commitment: Commitment<ChainConfig> = commitment.parse().map_err(|err| {
            bad_request(format!(
                "malformed chain config commitment {commitment}: {err}"
            ))
        })?;
        self.store
            .chain_config(commitment)
            .await?
            .ok_or_else(|| not_found(format!("no chain config {commitment}")))
    }

    /// The leaves from `height` to the first one a Certificate2 the store holds decides
    /// directly, with that certificate.
    async fn leaf_chain(
        &self,
        height: u64,
    ) -> anyhow::Result<(Vec<Leaf2>, Certificate2<SeqTypes>)> {
        let mut leaves = Vec::new();
        for h in height..height.saturating_add(LEAF_CHAIN_LIMIT) {
            let item = self
                .store
                .item(BlockNumber::new(h))
                .await?
                .ok_or_else(|| not_found(format!("no leaf at height {h}")))?;
            leaves.push(item.proposal);
            if let Some(cert2) = self.store.cert2(BlockNumber::new(h)).await? {
                return Ok((leaves, cert2));
            }
        }
        Err(not_found(format!(
            "no Certificate2 within {LEAF_CHAIN_LIMIT} heights from {height}"
        )))
    }

    /// The Certificate2 that decided the block of `height` directly.
    async fn cert2(&self, height: u64) -> anyhow::Result<Certificate2<SeqTypes>> {
        let cert2 = match &self.certs {
            Some(certs) => certs.cert2(height).await?,
            None => self.store.cert2(BlockNumber::new(height)).await?,
        };
        cert2.ok_or_else(|| not_found(format!("no Certificate2 of height {height}")))
    }

    async fn state_cert(
        &self,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        let root = root_block_in_epoch(epoch, self.epoch_height);
        let cert = match &self.certs {
            Some(certs) => certs.state_cert(root).await?,
            None => self.store.state_cert(BlockNumber::new(root)).await?,
        };
        cert.ok_or_else(|| not_found(format!("no state certificate of epoch {epoch}")))
    }

    async fn header(&self, height: u64) -> anyhow::Result<Header> {
        let item = self
            .store
            .item(BlockNumber::new(height))
            .await?
            .ok_or_else(|| not_found(format!("no header at height {height}")))?;
        Ok(item.proposal.block_header().clone())
    }

    async fn row(&self, height: u64) -> anyhow::Result<StateRow> {
        self.store
            .state_row(BlockNumber::new(height))
            .await?
            .ok_or_else(|| not_found(format!("no state kept after height {height}")))
    }
}

#[tonic::async_trait]
impl CatchupService for Catchup {
    async fn get_catchup_leaf_chain(
        &self,
        request: Request<proto::GetCatchupLeafChainRequest>,
    ) -> Result<Response<proto::CatchupLeafChainResponse>, Status> {
        let height = required(request.into_inner().height, "height")?;
        let (leaves, cert2) = self.leaf_chain(height).await.map_err(to_status)?;
        Ok(Response::new((leaves.as_slice(), Some(&cert2)).into()))
    }

    /// The whole fee tree: it holds every account asked for, or proves it absent.
    async fn get_catchup_fee_accounts(
        &self,
        request: Request<proto::GetCatchupFeeAccountsRequest>,
    ) -> Result<Response<proto::FeeMerkleTreeResponse>, Status> {
        let request = request.into_inner();
        for address in &request.addresses {
            parse::<FeeAccount>(address, "address")?;
        }
        let height = required(request.height, "height")?;
        let tree = self.fee_tree(height).await.map_err(to_status)?;
        Ok(Response::new(proto::FeeMerkleTreeResponse {
            tree: bincode::serialize(&tree)
                .map_err(|err| Status::internal(err.to_string()))?
                .into(),
        }))
    }

    async fn get_catchup_fee_balances(
        &self,
        request: Request<proto::GetCatchupFeeBalancesRequest>,
    ) -> Result<Response<proto::FeeMerkleTreeResponse>, Status> {
        let height = required(request.into_inner().height, "height")?;
        let tree = self.fee_tree(height).await.map_err(to_status)?;
        Ok(Response::new(proto::FeeMerkleTreeResponse {
            tree: bincode::serialize(&tree)
                .map_err(|err| Status::internal(err.to_string()))?
                .into(),
        }))
    }

    async fn get_catchup_blocks_frontier(
        &self,
        request: Request<proto::GetCatchupBlocksFrontierRequest>,
    ) -> Result<Response<proto::MerklePathResponse>, Status> {
        let height = required(request.into_inner().height, "height")?;
        let frontier = self.frontier(height).await.map_err(to_status)?;
        Ok(Response::new((&frontier).into()))
    }

    async fn get_catchup_chain_config(
        &self,
        request: Request<proto::GetCatchupChainConfigRequest>,
    ) -> Result<Response<proto::CatchupChainConfigResponse>, Status> {
        let commitment = required(request.into_inner().commitment, "commitment")?;
        let config = self.chain_config(&commitment).await.map_err(to_status)?;
        Ok(Response::new(proto::CatchupChainConfigResponse {
            chain_config: Some((&config).into()),
        }))
    }

    async fn get_catchup_reward_merkle_tree_v2(
        &self,
        request: Request<proto::GetCatchupRewardMerkleTreeV2Request>,
    ) -> Result<Response<proto::RewardMerkleTreeV2Response>, Status> {
        let height = required(request.into_inner().height, "height")?;
        let balances = self.reward_balances(height).await.map_err(to_status)?;
        Ok(Response::new(proto::RewardMerkleTreeV2Response {
            tree: reward_tree_bytes(balances)
                .map_err(|err| Status::internal(err.to_string()))?
                .into(),
        }))
    }

    async fn get_catchup_state_cert(
        &self,
        request: Request<proto::GetCatchupStateCertRequest>,
    ) -> Result<Response<proto::StateCertV2Response>, Status> {
        let epoch = required(request.into_inner().epoch, "epoch")?;
        let cert = self.state_cert(epoch).await.map_err(cert_status)?;
        Ok(Response::new((&StateCertQueryDataV2(cert)).into()))
    }

    async fn get_catchup_payload(
        &self,
        request: Request<proto::GetCatchupPayloadRequest>,
    ) -> Result<Response<proto::CatchupPayloadResponse>, Status> {
        let commitment = required(request.into_inner().commitment, "commitment")?;
        let commitment: VidCommitment = parse(&commitment, "commitment")?;
        let payload = crate::payload::read(&*self.store, &self.http, &commitment, None)
            .await
            .map_err(to_status)?
            .ok_or_else(|| Status::not_found(format!("no payload {commitment}")))?;
        Ok(Response::new(proto::CatchupPayloadResponse { payload }))
    }

    async fn has_catchup_payload(
        &self,
        request: Request<proto::HasCatchupPayloadRequest>,
    ) -> Result<Response<proto::HasCatchupPayloadResponse>, Status> {
        let commitment = required(request.into_inner().commitment, "commitment")?;
        let commitment: VidCommitment = parse(&commitment, "commitment")?;
        let status = self
            .store
            .payload_status(&commitment)
            .await
            .map_err(to_status)?;
        Ok(Response::new(proto::HasCatchupPayloadResponse {
            has: status.stored,
            held: status.held,
        }))
    }
}

#[tonic::async_trait]
impl v1::CatchupApi for Catchup {
    async fn get_account(
        &self,
        height: u64,
        _view: u64,
        address: String,
    ) -> anyhow::Result<AccountQueryData> {
        let account: FeeAccount = address
            .parse()
            .map_err(|err| bad_request(format!("malformed fee account {address}: {err}")))?;
        let tree = self.fee_tree(height).await?;
        let proven = FeeAccountProof::prove(&tree, account.into())
            .context("the fee tree forgot an account")?;
        Ok(proven.into())
    }

    async fn get_accounts(
        &self,
        height: u64,
        _view: u64,
        _accounts: Vec<FeeAccount>,
    ) -> anyhow::Result<FeeMerkleTree> {
        self.fee_tree(height).await
    }

    async fn get_blocks_frontier(
        &self,
        height: u64,
        _view: u64,
    ) -> anyhow::Result<<BlockMerkleTree as MerkleTreeScheme>::MembershipProof> {
        self.frontier(height).await
    }

    async fn get_chain_config(&self, commitment: String) -> anyhow::Result<ChainConfig> {
        self.chain_config(&commitment).await
    }

    async fn get_leaf_chain(&self, height: u64) -> anyhow::Result<Vec<Leaf2>> {
        Ok(self.leaf_chain(height).await?.0)
    }

    async fn get_cert2(&self, height: u64) -> anyhow::Result<Certificate2<SeqTypes>> {
        self.cert2(height).await
    }

    async fn get_reward_account_v1(
        &self,
        _height: u64,
        _view: u64,
        _address: String,
    ) -> anyhow::Result<RewardAccountQueryDataV1> {
        Err(not_found("this API service keeps no v1 reward state"))
    }

    async fn get_reward_accounts_v1(
        &self,
        _height: u64,
        _view: u64,
        _accounts: Vec<RewardAccountV1>,
    ) -> anyhow::Result<RewardMerkleTreeV1> {
        Err(not_found("this API service keeps no v1 reward state"))
    }

    async fn get_reward_account_v2(
        &self,
        _height: u64,
        _view: u64,
        _address: String,
    ) -> anyhow::Result<RewardAccountQueryDataV2> {
        Err(not_found(
            "this API service serves the whole reward tree only",
        ))
    }

    /// The tree's bytes as a JSON array, the form main's nodes send.
    async fn get_reward_merkle_tree_v2(
        &self,
        height: u64,
        _view: u64,
    ) -> anyhow::Result<serde_json::Value> {
        let bytes = reward_tree_bytes(self.reward_balances(height).await?)?;
        Ok(serde_json::to_value(bytes)?)
    }

    async fn get_state_cert(
        &self,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        self.state_cert(epoch).await
    }
}

/// The reward tree as main's catchup sends it: a bincode `RewardMerkleTreeV2Data`, a struct of
/// the balances alone, which bincode encodes as the balances.
fn reward_tree_bytes(balances: RewardBalances) -> anyhow::Result<Vec<u8>> {
    Ok(bincode::serialize(&balances)?)
}

fn not_found(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::NotFound(message.into()).into()
}

fn bad_request(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::BadRequest(message.into()).into()
}
