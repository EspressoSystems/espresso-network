//! The submit service: hands transactions to the consensus node.

use std::time::Duration;

use committable::{Commitment, Committable};
use consensus_api::{
    TransactionsClient,
    proto::{
        SubmitTransactionRequest as ConsensusRequest,
        submit_transaction_request::Transaction as Sent,
    },
};
use espresso_api::proto::{self, submit_service_server::SubmitService};
use espresso_types::Transaction;
use tonic::{
    Code, Request, Response, Status,
    transport::{Channel, Endpoint},
};
use url::Url;

use crate::{
    ApiService,
    request::{namespace, required},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// A client of the consensus node's API at `url`.
///
/// It connects on the first submission, and again after the connection is lost, so the consensus
/// node need not be up yet.
pub(crate) fn client(url: &Url) -> anyhow::Result<TransactionsClient<Channel>> {
    let channel = Endpoint::from_shared(url.to_string())?
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
        .connect_lazy();
    Ok(TransactionsClient::new(channel))
}

#[tonic::async_trait]
impl SubmitService for ApiService {
    async fn submit_transaction(
        &self,
        request: Request<proto::SubmitTransactionRequest>,
    ) -> Result<Response<proto::SubmitTransactionResponse>, Status> {
        let r = request.into_inner();
        let transaction = Transaction::new(
            namespace(r.namespace)?,
            required(r.payload, "payload")?.into(),
        );
        let hash = self.submit(&transaction).await?;
        Ok(Response::new(proto::SubmitTransactionResponse {
            hash: hash.to_string(),
        }))
    }
}

impl ApiService {
    /// Hands `transaction` to the consensus node, returning its hash.
    ///
    /// Fails with `InvalidArgument` if consensus refused it, `ResourceExhausted` if consensus has
    /// no room for it, and `Unavailable` if consensus could not be asked.
    pub(crate) async fn submit(
        &self,
        transaction: &Transaction,
    ) -> Result<Commitment<Transaction>, Status> {
        let mut client = self.consensus.clone();
        let encoded = bincode::serialize(transaction)
            .map_err(|err| Status::internal(format!("encoding the transaction: {err}")))?;
        client
            .submit_transaction(ConsensusRequest {
                transaction: Some(Sent::EspressoTransaction(encoded.into())),
            })
            .await
            .map_err(|status| match status.code() {
                // Consensus refused it or has no room: the client may act on either.
                Code::InvalidArgument | Code::ResourceExhausted => status,
                _ => Status::unavailable(format!("submitting to consensus: {status}")),
            })?;
        Ok(transaction.commit())
    }
}
