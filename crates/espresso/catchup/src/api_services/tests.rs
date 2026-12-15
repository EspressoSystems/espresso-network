use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
    routing::get,
};
use bytes::Bytes;
use committable::Committable;
use espresso_api::{
    payload_data::PAYLOAD_DATA_ROUTE,
    proto::{
        self,
        catchup_service_server::{CatchupService, CatchupServiceServer},
        node_service_server::{NodeService, NodeServiceServer},
    },
};
use espresso_types::{BackoffParams, traits::StateCatchup, v0_3::ChainConfig};
use hotshot_new_protocol::fetch::source::PayloadSource;
use hotshot_types::data::{VidCommitment, VidCommitment2};
use tokio::{net::TcpListener, time::timeout};
use tonic::{Request, Response, Status, service::Routes};
use url::Url;

use super::{ApiServices, PAYLOAD_PEERS};

/// An API service that answers with what it is given, whether right or not.
#[derive(Clone, Default)]
struct Mock {
    chain_config: Option<ChainConfig>,
    payload: Option<Bytes>,

    /// Whether its payload route never answers.
    hangs: bool,

    /// Where its payload route redirects to, as to an object store.
    moved_to: Option<Url>,

    /// Whether its payload route answers with a status other than success or not found, which a
    /// client does not follow.
    odd_status: bool,

    /// How many requests it answered.
    asked: Arc<AtomicUsize>,
}

impl Mock {
    fn with_chain_config(config: ChainConfig) -> Self {
        Self {
            chain_config: Some(config),
            ..Self::default()
        }
    }

    fn with_payload(payload: &'static [u8]) -> Self {
        Self {
            payload: Some(Bytes::from_static(payload)),
            ..Self::default()
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn ask<T>(&self, answer: Option<T>) -> Result<Response<T>, Status> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        answer
            .map(Response::new)
            .ok_or_else(|| Status::not_found("not here"))
    }
}

#[tonic::async_trait]
impl CatchupService for Mock {
    async fn get_catchup_leaf_chain(
        &self,
        _: Request<proto::GetCatchupLeafChainRequest>,
    ) -> Result<Response<proto::CatchupLeafChainResponse>, Status> {
        self.ask(None)
    }

    async fn get_catchup_fee_accounts(
        &self,
        _: Request<proto::GetCatchupFeeAccountsRequest>,
    ) -> Result<Response<proto::FeeMerkleTreeResponse>, Status> {
        self.ask(None)
    }

    async fn get_catchup_fee_balances(
        &self,
        _: Request<proto::GetCatchupFeeBalancesRequest>,
    ) -> Result<Response<proto::FeeMerkleTreeResponse>, Status> {
        self.ask(None)
    }

    async fn get_catchup_blocks_frontier(
        &self,
        _: Request<proto::GetCatchupBlocksFrontierRequest>,
    ) -> Result<Response<proto::MerklePathResponse>, Status> {
        self.ask(None)
    }

    async fn get_catchup_chain_config(
        &self,
        _: Request<proto::GetCatchupChainConfigRequest>,
    ) -> Result<Response<proto::CatchupChainConfigResponse>, Status> {
        self.ask(
            self.chain_config
                .map(|config| proto::CatchupChainConfigResponse {
                    chain_config: Some((&config).into()),
                }),
        )
    }

    async fn get_catchup_reward_merkle_tree_v2(
        &self,
        _: Request<proto::GetCatchupRewardMerkleTreeV2Request>,
    ) -> Result<Response<proto::RewardMerkleTreeV2Response>, Status> {
        self.ask(None)
    }

    async fn get_catchup_state_cert(
        &self,
        _: Request<proto::GetCatchupStateCertRequest>,
    ) -> Result<Response<proto::CatchupStateCertResponse>, Status> {
        self.ask(None)
    }

    async fn has_catchup_payload(
        &self,
        _: Request<proto::HasCatchupPayloadRequest>,
    ) -> Result<Response<proto::HasCatchupPayloadResponse>, Status> {
        self.ask(None)
    }
}

/// The node service of an API service that names `0` as the services it starts from, and answers
/// nothing else.
struct Bootstrap(Vec<Url>);

/// Implements [`NodeService`] for [`Bootstrap`], with every method but `get_bootstrap_peers`
/// unanswered.
macro_rules! bootstrap_node_service {
    ($($name:ident($request:ident) -> $response:ident;)*) => {
        #[tonic::async_trait]
        impl NodeService for Bootstrap {
            async fn get_bootstrap_peers(
                &self,
                _: Request<proto::GetBootstrapPeersRequest>,
            ) -> Result<Response<proto::BootstrapPeersResponse>, Status> {
                Ok(Response::new(proto::BootstrapPeersResponse {
                    urls: self.0.iter().map(Url::to_string).collect(),
                }))
            }

            $(
                async fn $name(
                    &self,
                    _: Request<proto::$request>,
                ) -> Result<Response<proto::$response>, Status> {
                    Err(Status::unimplemented("not in the mock"))
                }
            )*
        }
    };
}

bootstrap_node_service! {
    get_transaction_count(GetTransactionCountRequest) -> TransactionCountResponse;
    get_payload_size(GetPayloadSizeRequest) -> PayloadSizeResponse;
    get_sync_status(GetSyncStatusRequest) -> SyncStatusResponse;
    get_block_reward(GetBlockRewardRequest) -> BlockRewardResponse;
    get_node_block_height(GetNodeBlockHeightRequest) -> NodeBlockHeightResponse;
    get_header_window(GetHeaderWindowRequest) -> HeaderWindowResponse;
    get_vid_share(GetVidShareRequest) -> VidShareResponse;
    get_node_limits(GetNodeLimitsRequest) -> NodeLimitsResponse;
    get_stake_table(GetStakeTableRequest) -> StakeTableResponse;
    get_validators(GetValidatorsRequest) -> ValidatorsResponse;
    get_all_validators(GetAllValidatorsRequest) -> ValidatorsResponse;
    get_proposal_participation(GetProposalParticipationRequest) -> ParticipationResponse;
    get_vote_participation(GetVoteParticipationRequest) -> ParticipationResponse;
    get_service_records(GetServiceRecordsRequest) -> ServiceRecordsResponse;
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn asks_its_own_service_first() {
    let config = ChainConfig::default();
    let own = Mock::with_chain_config(config);
    let peer = Mock::with_chain_config(config);
    let services = services(&own, &[&peer]).await;

    let fetched = services
        .try_fetch_chain_config(0, config.commit())
        .await
        .unwrap();

    assert_eq!(fetched, config);
    assert_eq!((own.asked(), peer.asked()), (1, 0));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn takes_the_first_answer_that_checks_out() {
    let config = ChainConfig::default();
    let wrong = ChainConfig {
        max_block_size: (u64::from(config.max_block_size) + 1).into(),
        ..config
    };
    let own = Mock::with_chain_config(wrong);
    let liar = Mock::with_chain_config(wrong);
    let peer = Mock::with_chain_config(config);
    let services = services(&own, &[&liar, &peer]).await;

    let fetched = services
        .try_fetch_chain_config(0, config.commit())
        .await
        .unwrap();

    assert_eq!(fetched, config);
    assert_eq!((own.asked(), peer.asked()), (1, 1));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn fails_when_no_answer_checks_out() {
    let config = ChainConfig::default();
    let wrong = ChainConfig {
        max_block_size: (u64::from(config.max_block_size) + 1).into(),
        ..config
    };
    let own = Mock::with_chain_config(wrong);
    let peer = Mock::default();
    let services = services(&own, &[&peer]).await;

    let fetched = services.try_fetch_chain_config(0, config.commit()).await;

    assert!(fetched.is_err());
    assert_eq!((own.asked(), peer.asked()), (1, 1));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn finds_a_payload_its_own_service_lacks() {
    let own = Mock::default();
    let peer = Mock::with_payload(b"payload");
    let services = services(&own, &[&peer]).await;

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn a_service_that_never_answers_does_not_delay_a_payload() {
    let own = Mock {
        hangs: true,
        ..Mock::default()
    };
    let peer = Mock::with_payload(b"payload");
    let services = services(&own, &[&peer]).await;

    let payload = timeout(
        Duration::from_secs(5),
        services.payload(VidCommitment2::default()),
    )
    .await
    .expect("the payload without waiting for the service that never answers")
    .unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn asks_few_services_for_a_payload_no_one_has() {
    let own = Mock::default();
    let peers: Vec<Mock> = (0..PAYLOAD_PEERS + 3).map(|_| Mock::default()).collect();
    let services = services(&own, &peers.iter().collect::<Vec<_>>()).await;

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload, None);
    assert_eq!(own.asked(), 1);
    let asked: usize = peers.iter().map(Mock::asked).sum();
    assert_eq!(asked, PAYLOAD_PEERS);
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn asks_the_services_its_own_starts_from() {
    let own = Mock::default();
    let peer = Mock::with_payload(b"payload");
    let peer = serve(peer, None).await;
    let own = serve(own, Some(Bootstrap(vec![peer]))).await;
    let services = ApiServices::new(own, Vec::new, BackoffParams::disabled()).unwrap();

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn an_odd_answer_of_a_payload_route_is_not_a_payload() {
    let own = Mock {
        odd_status: true,
        ..Mock::default()
    };
    let peer = Mock::with_payload(b"payload");
    let services = services(&own, &[&peer]).await;

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn reads_the_payload_route_at_the_root_of_a_service_url() {
    let own = serve(Mock::with_payload(b"payload"), None).await;
    let own = own.join("some/prefix/").unwrap();
    let services = ApiServices::new(own, Vec::new, BackoffParams::disabled()).unwrap();

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn follows_a_payload_route_to_where_the_payload_is() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let object: Url = format!("http://{}/bucket/payload", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let bucket = axum::Router::new().route("/bucket/payload", get(|| async { "payload" }));
    tokio::spawn(async move { axum::serve(listener, bucket).await });
    let own = Mock {
        moved_to: Some(object),
        ..Mock::default()
    };
    let services = services(&own, &[]).await;

    let payload = services.payload(VidCommitment2::default()).await.unwrap();

    assert_eq!(payload.as_deref(), Some(&b"payload"[..]));
}

/// Catchup from `own`, then `peers`, each served on its own port.
async fn services(own: &Mock, peers: &[&Mock]) -> ApiServices {
    let own = serve(own.clone(), None).await;
    let mut urls = Vec::new();
    for peer in peers {
        urls.push(serve((*peer).clone(), None).await);
    }
    ApiServices::new(own, move || urls.clone(), BackoffParams::disabled()).unwrap()
}

/// Serves `service` over gRPC and its payload route, and `bootstrap` as its node service if
/// given, on a port of its own, as an API service serves both.
async fn serve(service: Mock, bootstrap: Option<Bootstrap>) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut grpc = Routes::new(CatchupServiceServer::new(service.clone()));
    if let Some(bootstrap) = bootstrap {
        grpc = grpc.add_service(NodeServiceServer::new(bootstrap));
    }
    let app = grpc.into_axum_router().merge(
        axum::Router::new()
            .route(PAYLOAD_DATA_ROUTE, get(payload))
            .with_state(service),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    url.parse().unwrap()
}

/// The payload route of `service`, which knows only the payload the tests ask for.
async fn payload(
    State(service): State<Mock>,
    Path(hash): Path<String>,
) -> axum::response::Response {
    if service.hangs {
        std::future::pending::<()>().await;
    }
    service.asked.fetch_add(1, Ordering::SeqCst);
    if service.odd_status {
        return (StatusCode::MULTIPLE_CHOICES, "not this").into_response();
    }
    if hash != VidCommitment::V2(VidCommitment2::default()).to_string() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(url) = service.moved_to {
        return Redirect::temporary(url.as_str()).into_response();
    }
    match service.payload {
        Some(payload) => payload.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
