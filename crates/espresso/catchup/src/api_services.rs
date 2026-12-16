//! Catchup from API services over the v2 `CatchupService`: the node's own deployment's first,
//! then those the validators name in their service records and those the own service starts from.
//!
//! Every answer is checked as [`StatePeers`](crate::StatePeers) checks it, so no service needs to
//! be trusted, except that state certificates are taken as given, as `StatePeers` takes them.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use ark_serialize::CanonicalDeserialize;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use committable::{Commitment, Committable};
use espresso_api::{
    payload_data,
    proto::{
        self, GetBootstrapPeersRequest, GetCatchupBlocksFrontierRequest,
        GetCatchupChainConfigRequest, GetCatchupFeeAccountsRequest, GetCatchupLeafChainRequest,
        GetCatchupRewardMerkleTreeV2Request, GetCatchupStateCertRequest, advz_merkle_node::Node,
        catchup_service_client::CatchupServiceClient, node_service_client::NodeServiceClient,
    },
};
use espresso_types::{
    BackoffParams, BlockMerkleTree, Certificate2, ChainId, FeeAccount, FeeAccountProof,
    FeeMerkleCommitment, FeeMerkleTree, Leaf2, NodeState, SeqTypes,
    v0::traits::StateCatchup,
    v0_3::{ChainConfig, RewardAccountProofV1, RewardAccountV1, RewardMerkleCommitmentV1},
    v0_4::{
        PermittedRewardMerkleTreeV2, RewardAccountV2, RewardMerkleCommitmentV2,
        forgotten_accounts_include,
    },
};
use futures::{StreamExt, stream::FuturesUnordered};
use hotshot_new_protocol::{
    fetch::source::PayloadSource, utils::verify_new_protocol_leaf_chain_parts,
};
use hotshot_types::{
    data::{VidCommitment, VidCommitment2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    message::UpgradeLock,
    simple_certificate::LightClientStateUpdateCertificateV2,
};
use jf_merkle_tree_compat::{
    ForgetableMerkleTreeScheme, MerkleTreeScheme,
    prelude::{MerkleNode, MerkleProof},
};
use rand::seq::SliceRandom;
use reqwest::StatusCode;
use tagged_base64::TaggedBase64;
use tokio::time::timeout;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use url::Url;
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use crate::{BlocksFrontier, RewardMerkleTreeV2Data, verify_legacy_leaf_chain};

/// How long connecting to a service, one request to it, or a pause in a payload's body may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How often an idle connection is pinged, so that one that died without closing is dropped.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// How long a ping may go unanswered before the connection is dropped.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the own service may take to name the services it starts from.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the peers last taken are used before they are taken again.
const PEERS_INTERVAL: Duration = Duration::from_secs(10);

/// The largest answer taken, as a reward tree or a payload can be large.
const MAX_ANSWER_SIZE: usize = 256 << 20;

/// How many services besides the node's own are asked for a payload each time, all at once.
///
/// The payload source is asked again and again until the payload arrives, so each time a few
/// random services suffice, and a payload no one has yet costs few requests. Asking them at once
/// keeps one that does not answer from delaying the others past the view's timeout.
const PAYLOAD_PEERS: usize = 2;

/// The API services that state and payloads are asked of.
pub struct ApiServices {
    /// This node's own deployment's service, asked first.
    own: Service,

    /// The URLs of the other services, as the validators' service records name them.
    peers: Box<dyn Fn() -> Vec<Url> + Send + Sync>,

    /// The other services last taken, and when.
    taken: Mutex<Option<Taken>>,

    /// The client of the services' payload routes and of the places they redirect to.
    http: reqwest::Client,

    backoff: BackoffParams,
}

/// The other services as last taken from `peers` and the own service's bootstrap peers, with
/// connections made when first used.
#[derive(Clone)]
struct Taken {
    at: Instant,
    services: Vec<Service>,

    /// The URLs the own service last named as its bootstrap peers, kept while it does not answer.
    bootstrap: Vec<Url>,
}

/// An API service and the connection to it.
#[derive(Clone)]
struct Service {
    url: Url,
    channel: Channel,
}

impl ApiServices {
    /// The service at `own`, then those whose URLs `peers` gives and those `own` starts from, in
    /// random order.
    pub fn new(
        own: Url,
        peers: impl Fn() -> Vec<Url> + Send + Sync + 'static,
        backoff: BackoffParams,
    ) -> anyhow::Result<Self> {
        let channel = connect(&own)?;
        Ok(Self {
            own: Service { url: own, channel },
            peers: Box::new(peers),
            taken: Mutex::default(),
            http: reqwest::Client::builder()
                .connect_timeout(REQUEST_TIMEOUT)
                .read_timeout(REQUEST_TIMEOUT)
                .build()?,
            backoff,
        })
    }

    /// The node's own service, then the others in random order.
    async fn services(&self) -> Vec<Service> {
        let taken = self.taken.lock().expect("never poisoned").clone();
        let mut peers = match taken {
            Some(taken) if taken.at.elapsed() < PEERS_INTERVAL => taken.services,
            earlier => {
                let (services, bootstrap) = earlier
                    .map(|taken| (taken.services, taken.bootstrap))
                    .unwrap_or_default();
                let bootstrap = self.bootstrap_peers().await.unwrap_or(bootstrap);
                let mut urls = (self.peers)();
                urls.extend(bootstrap.iter().cloned());
                let peers = self.connect_peers(urls, services);
                *self.taken.lock().expect("never poisoned") = Some(Taken {
                    at: Instant::now(),
                    services: peers.clone(),
                    bootstrap,
                });
                peers
            },
        };
        peers.shuffle(&mut rand::thread_rng());
        let mut services = vec![self.own.clone()];
        services.extend(peers);
        services
    }

    /// The API services the node's own service starts from, or `None` if it does not answer.
    async fn bootstrap_peers(&self) -> Option<Vec<Url>> {
        let mut client = NodeServiceClient::new(self.own.channel.clone());
        let asked = timeout(
            BOOTSTRAP_TIMEOUT,
            client.get_bootstrap_peers(GetBootstrapPeersRequest {}),
        )
        .await;
        let urls = match asked {
            Ok(Ok(response)) => response.into_inner().urls,
            Ok(Err(status)) => {
                tracing::debug!(%status, "no bootstrap peers from the own API service");
                return None;
            },
            Err(_) => {
                tracing::debug!("the own API service did not name its bootstrap peers in time");
                return None;
            },
        };
        let urls = urls
            .iter()
            .filter_map(|url| {
                url.parse()
                    .inspect_err(|err| tracing::debug!(%url, "a bad bootstrap URL: {err}"))
                    .ok()
            })
            .collect();
        Some(urls)
    }

    /// The services at `urls`, each once and never the node's own, keeping the connections of
    /// those in `earlier`.
    fn connect_peers(&self, mut urls: Vec<Url>, earlier: Vec<Service>) -> Vec<Service> {
        urls.retain(|url| *url != self.own.url);
        urls.sort();
        urls.dedup();
        urls.into_iter()
            .filter_map(|url| match earlier.iter().find(|peer| peer.url == url) {
                Some(peer) => Some(peer.clone()),
                None => {
                    let channel = connect(&url)
                        .inspect_err(|err| tracing::debug!(%url, "a bad URL: {err:#}"))
                        .ok()?;
                    Some(Service { url, channel })
                },
            })
            .collect()
    }

    /// The first answer of a service that `ask` accepts, asking one service after another.
    async fn first<T, F, Fut>(&self, what: String, ask: F) -> anyhow::Result<T>
    where
        F: Fn(CatchupServiceClient<Channel>) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        for service in self.services().await {
            match ask(service.client()).await {
                Ok(answer) => return Ok(answer),
                Err(err) => tracing::debug!(url = %service.url, "{what}: {err:#}"),
            }
        }
        bail!("no API service gave {what}")
    }
}

impl Service {
    fn client(&self) -> CatchupServiceClient<Channel> {
        CatchupServiceClient::new(self.channel.clone()).max_decoding_message_size(MAX_ANSWER_SIZE)
    }
}

#[async_trait]
impl StateCatchup for ApiServices {
    async fn try_fetch_leaf(
        &self,
        _retry: usize,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        height: u64,
    ) -> anyhow::Result<Leaf2> {
        self.first(format!("the leaf at height {height}"), |client| {
            let coordinator = &coordinator;
            async move {
                let (leaves, certificate) = leaf_chain(client.clone(), height).await?;
                let first = leaves.first().context("an empty leaf chain")?;
                if first.block_header().version() < NEW_PROTOCOL_VERSION {
                    return verify_legacy_leaf_chain(leaves, coordinator, height).await;
                }
                let certificate = certificate.context("a leaf chain without its certificate")?;
                let upgrade_lock = UpgradeLock::new(Upgrade::trivial(NEW_PROTOCOL_VERSION));
                // A cut chain's missing parts come from the same service.
                verify_new_protocol_leaf_chain_parts(
                    leaves,
                    coordinator,
                    height,
                    &upgrade_lock,
                    certificate,
                    |from| {
                        let client = client.clone();
                        async move { Ok(leaf_chain(client, from).await?.0) }
                    },
                    |decided| {
                        let client = client.clone();
                        async move {
                            let (_, certificate) = leaf_chain(client, decided).await?;
                            certificate
                                .filter(|certificate| certificate.data.block_number == decided)
                                .with_context(|| format!("no Certificate2 of height {decided}"))
                        }
                    },
                )
                .await
            }
        })
        .await
    }

    async fn try_fetch_accounts(
        &self,
        _retry: usize,
        _instance: &NodeState,
        height: u64,
        _view: ViewNumber,
        fee_merkle_tree_root: FeeMerkleCommitment,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<Vec<FeeAccountProof>> {
        let addresses: Vec<String> = accounts.iter().map(ToString::to_string).collect();
        self.first(format!("fee accounts at height {height}"), |mut client| {
            let request = GetCatchupFeeAccountsRequest {
                height: Some(height),
                addresses: addresses.clone(),
            };
            async move {
                let response = client.get_catchup_fee_accounts(request).await?.into_inner();
                let tree: FeeMerkleTree = bincode::deserialize(&response.tree)?;
                FeeAccountProof::verify_snapshot(&tree, accounts, &fee_merkle_tree_root)
            }
        })
        .await
    }

    async fn try_remember_blocks_merkle_tree(
        &self,
        _retry: usize,
        _instance: &NodeState,
        height: u64,
        _view: ViewNumber,
        mt: &mut BlockMerkleTree,
    ) -> anyhow::Result<()> {
        let tree = &*mt;
        *mt = self
            .first(format!("the frontier at height {height}"), |mut client| {
                let mut tree = tree.clone();
                async move {
                    let request = GetCatchupBlocksFrontierRequest {
                        height: Some(height),
                    };
                    let response = client
                        .get_catchup_blocks_frontier(request)
                        .await?
                        .into_inner();
                    let frontier: BlocksFrontier = merkle_proof(&response.pos, &response.proof)?;
                    let elem = *frontier.elem().context("a frontier without its element")?;
                    tree.remember(tree.num_leaves() - 1, elem, &frontier)
                        .context("verifying the frontier")?;
                    anyhow::Ok(tree)
                }
            })
            .await?;
        Ok(())
    }

    async fn try_fetch_chain_config(
        &self,
        _retry: usize,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        self.first(
            format!("chain config {commitment}"),
            |mut client| async move {
                let request = GetCatchupChainConfigRequest {
                    commitment: Some(commitment.to_string()),
                };
                let response = client.get_catchup_chain_config(request).await?.into_inner();
                let config = chain_config(response.chain_config.context("no chain config")?)?;
                ensure!(
                    config.commit() == commitment,
                    "a chain config of commitment {}",
                    config.commit()
                );
                Ok(config)
            },
        )
        .await
    }

    async fn try_fetch_reward_merkle_tree_v2(
        &self,
        _retry: usize,
        height: u64,
        _view: ViewNumber,
        reward_merkle_tree_root: RewardMerkleCommitmentV2,
        accounts: Arc<Vec<RewardAccountV2>>,
    ) -> anyhow::Result<PermittedRewardMerkleTreeV2> {
        self.first(
            format!("the reward tree at height {height}"),
            |mut client| {
                let accounts = &accounts;
                async move {
                    let request = GetCatchupRewardMerkleTreeV2Request {
                        height: Some(height),
                    };
                    let response = client
                        .get_catchup_reward_merkle_tree_v2(request)
                        .await?
                        .into_inner();
                    let data: RewardMerkleTreeV2Data = bincode::deserialize(&response.tree)?;
                    let tree = PermittedRewardMerkleTreeV2::try_from_kv_set(data.balances).await?;
                    ensure!(
                        tree.tree.commitment() == reward_merkle_tree_root,
                        "a reward tree of another root"
                    );
                    ensure!(
                        !forgotten_accounts_include(&tree, accounts),
                        "a reward tree without some of the accounts"
                    );
                    Ok(tree)
                }
            },
        )
        .await
    }

    /// API services keep only the reward balances of the new protocol.
    async fn try_fetch_reward_accounts_v1(
        &self,
        _retry: usize,
        _instance: &NodeState,
        height: u64,
        _view: ViewNumber,
        _reward_merkle_tree_root: RewardMerkleCommitmentV1,
        _accounts: &[RewardAccountV1],
    ) -> anyhow::Result<Vec<RewardAccountProofV1>> {
        bail!("API services keep no v1 reward accounts, as of height {height}")
    }

    async fn try_fetch_state_cert(
        &self,
        _retry: usize,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        self.first(
            format!("the state cert of epoch {epoch}"),
            |mut client| async move {
                let request = GetCatchupStateCertRequest { epoch: Some(epoch) };
                let response = client.get_catchup_state_cert(request).await?.into_inner();
                Ok(bincode::deserialize(&response.certificate)?)
            },
        )
        .await
    }

    fn is_local(&self) -> bool {
        false
    }

    fn backoff(&self) -> &BackoffParams {
        &self.backoff
    }

    fn name(&self) -> String {
        format!("ApiServices({})", self.own.url)
    }
}

#[async_trait]
impl PayloadSource for ApiServices {
    /// The payload from the node's own service or a few others, whichever has it first.
    ///
    /// It is read from each service's payload route, which may redirect to an object store, so
    /// the bytes need not pass through the service.
    async fn payload(&self, commitment: VidCommitment2) -> anyhow::Result<Option<Bytes>> {
        let commitment = VidCommitment::V2(commitment).to_string();
        let mut asked: FuturesUnordered<_> = self
            .services()
            .await
            .into_iter()
            .take(1 + PAYLOAD_PEERS)
            .map(|service| async {
                let answer = read_payload(&self.http, &service.url, &commitment).await;
                (answer, service.url)
            })
            .collect();
        while let Some((answer, url)) = asked.next().await {
            match answer {
                Ok(Some(payload)) => return Ok(Some(payload)),
                Ok(None) => {},
                Err(err) => tracing::debug!(%url, %commitment, "no payload: {err:#}"),
            }
        }
        Ok(None)
    }
}

/// A chain config as the v2 API renders it.
pub fn chain_config(config: proto::ChainConfig) -> anyhow::Result<ChainConfig> {
    Ok(ChainConfig {
        chain_id: ChainId(config.chain_id.parse()?),
        max_block_size: config.max_block_size.into(),
        base_fee: config.base_fee.parse()?,
        fee_contract: config.fee_contract.map(|a| a.parse()).transpose()?,
        fee_recipient: config.fee_recipient.parse()?,
        stake_table_contract: config.stake_table_contract.map(|a| a.parse()).transpose()?,
    })
}

/// A Merkle proof as the v2 API renders it: its position and nodes as compressed
/// TaggedBase64 `FIELD` values.
pub fn merkle_proof<E, I, T, const ARITY: usize>(
    pos: &str,
    nodes: &[proto::AdvzMerkleNode],
) -> anyhow::Result<MerkleProof<E, I, T, ARITY>>
where
    E: CanonicalDeserialize + jf_merkle_tree_compat::Element,
    I: CanonicalDeserialize + jf_merkle_tree_compat::Index,
    T: CanonicalDeserialize + jf_merkle_tree_compat::NodeValue,
{
    Ok(MerkleProof {
        pos: field(pos)?,
        proof: nodes.iter().map(merkle_node).collect::<Result<_, _>>()?,
    })
}

/// The leaf chain from `height` that the service of `client` sends, with the Certificate2 deciding
/// its last leaf, if the leaves are of the new protocol.
async fn leaf_chain(
    mut client: CatchupServiceClient<Channel>,
    height: u64,
) -> anyhow::Result<(Vec<Leaf2>, Option<Certificate2<SeqTypes>>)> {
    let request = GetCatchupLeafChainRequest {
        height: Some(height),
    };
    let response = client.get_catchup_leaf_chain(request).await?.into_inner();
    let leaves = bincode::deserialize(&response.leaves)?;
    let certificate = response
        .certificate
        .map(|certificate| bincode::deserialize(&certificate))
        .transpose()?;
    Ok((leaves, certificate))
}

/// The payload `commitment` names, from the payload route of the API service at `url`, or `None`
/// if the service does not have it.
///
/// The route is taken from the root of `url`, as gRPC takes only its scheme and authority.
async fn read_payload(
    http: &reqwest::Client,
    url: &Url,
    commitment: &str,
) -> anyhow::Result<Option<Bytes>> {
    let route = url.join(&payload_data::path(commitment))?;
    let mut response = http.get(route).send().await?;
    match response.status() {
        StatusCode::OK => {},
        StatusCode::NOT_FOUND => return Ok(None),
        status => bail!("answered {status}"),
    }
    let length = response.content_length().unwrap_or(0);
    ensure!(
        length <= MAX_ANSWER_SIZE as u64,
        "a payload of {length} bytes, more than {MAX_ANSWER_SIZE}"
    );
    let mut payload = BytesMut::with_capacity(length as usize);
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            payload.len() + chunk.len() <= MAX_ANSWER_SIZE,
            "a payload larger than {MAX_ANSWER_SIZE} bytes"
        );
        payload.extend_from_slice(&chunk);
    }
    Ok(Some(payload.freeze()))
}

/// A connection to the service at `url`, made when first used.
fn connect(url: &Url) -> anyhow::Result<Channel> {
    let mut endpoint = Endpoint::from_shared(url.to_string())?
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .keep_alive_while_idle(true);
    if url.scheme() == "https" {
        endpoint = endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?;
    }
    Ok(endpoint.connect_lazy())
}

fn merkle_node<E, I, T>(node: &proto::AdvzMerkleNode) -> anyhow::Result<MerkleNode<E, I, T>>
where
    E: CanonicalDeserialize + jf_merkle_tree_compat::Element,
    I: CanonicalDeserialize + jf_merkle_tree_compat::Index,
    T: CanonicalDeserialize + jf_merkle_tree_compat::NodeValue,
{
    Ok(
        match node.node.as_ref().context("a node without its kind")? {
            Node::Empty(_) => MerkleNode::Empty,
            Node::Branch(branch) => MerkleNode::Branch {
                value: field(&branch.value)?,
                children: branch
                    .children
                    .iter()
                    .map(|child| merkle_node(child).map(Arc::new))
                    .collect::<Result<_, _>>()?,
            },
            Node::Leaf(leaf) => MerkleNode::Leaf {
                value: field(&leaf.value)?,
                pos: field(&leaf.pos)?,
                elem: field(&leaf.elem)?,
            },
            Node::ForgottenSubtree(subtree) => MerkleNode::ForgettenSubtree {
                value: field(&subtree.value)?,
            },
        },
    )
}

fn field<T: CanonicalDeserialize>(value: &str) -> anyhow::Result<T> {
    let value: TaggedBase64 = value.parse()?;
    ensure!(value.tag() == "FIELD", "a value tagged {}", value.tag());
    Ok(T::deserialize_compressed(&*value.value())?)
}

#[cfg(test)]
mod tests;
