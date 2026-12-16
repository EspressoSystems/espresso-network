//! The consensus node's API for its deployment: the decide log for the stores, and transaction
//! submission for the API services. It listens only on the deployment's private network.

use std::{net::SocketAddr, num::NonZeroUsize, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use consensus_api::{
    TransactionsServer,
    proto::{
        StakeTable, SubmitTransactionRequest, SubmitTransactionResponse, stake_table,
        submit_transaction_request, transactions_server::Transactions,
    },
};
use consensus_store::Store;
use espresso_types::{SeqTypes, v0_3::EventKey};
use hotshot_new_protocol::{
    block::SubmitError,
    client::{ClientApi, QueryError},
};
use hotshot_types::{
    data::EpochNumber,
    epoch_membership::EpochMembershipCoordinator,
    traits::election::{Membership as _, MembershipSnapshot as _},
};
use membership::{EpochMembership, MembershipStore, StakeEvents};
use tonic::{Request, Response, Status};

use crate::{
    decide_log::{self, StakeTables},
    payloads::PayloadQueue,
    store::ConsensusStore,
};

/// Binds the API to `addr`: the decide log over `store`, with `stake_tables` and the payloads of
/// `payloads`, and transaction submission to the coordinator behind
/// `client`, of transactions in requests of up to `max_message` bytes.
///
/// Returns the address it is bound to, which differs from `addr` for port 0, and the server,
/// which runs until it fails.
pub fn bind<S: Store>(
    store: ConsensusStore<SeqTypes, S>,
    epoch_height: u64,
    stake_tables: MembershipStakeTables,
    payloads: PayloadQueue,
    client: ClientApi<SeqTypes>,
    max_message: NonZeroUsize,
    addr: SocketAddr,
) -> std::io::Result<(
    SocketAddr,
    impl Future<Output = Result<(), tonic::transport::Error>> + Send,
)> {
    // Without TCP_NODELAY a small answer waits for the client's delayed acknowledgement.
    let incoming = tonic::transport::server::TcpIncoming::bind(addr)?.with_nodelay(Some(true));
    let bound = incoming.local_addr()?;
    let (decide_log, dispatcher) =
        decide_log::server(store, epoch_height, Arc::new(stake_tables), payloads);
    let server = tonic::transport::Server::builder()
        .add_service(decide_log)
        .add_service(transactions(client, max_message))
        .serve_with_incoming(incoming);
    // The dispatcher serves the decide log's subscriptions, so it runs as long as the server.
    let server = async move {
        tokio::select! {
            served = server => served,
            () = dispatcher => Ok(()),
        }
    };
    Ok((bound, server))
}

/// The transaction service over the coordinator behind `client`, which takes requests of up to
/// `max_message` bytes rather than tonic's default of 4 MiB, as a transaction may fill a block.
fn transactions(
    client: ClientApi<SeqTypes>,
    max_message: NonZeroUsize,
) -> TransactionsServer<TransactionService> {
    TransactionsServer::new(TransactionService { client })
        .max_decoding_message_size(max_message.get())
}

/// The stake tables of the node's membership, each as the list of its validators, with what the
/// node stores of the epoch.
pub struct MembershipStakeTables {
    pub membership: EpochMembershipCoordinator<SeqTypes>,
    pub store: MembershipStore,
}

#[async_trait]
impl StakeTables for MembershipStakeTables {
    /// Membership stores an epoch's stake and validators only once it installs the next epoch, so
    /// they can be missing here at first; the decide log sends the table again once they change.
    async fn stake_table(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTable>> {
        let Some(snapshot) = self.membership.membership().snapshot(epoch) else {
            return Ok(None);
        };
        let table: Vec<_> = snapshot.stake_table().cloned().collect();
        let mut stored = self.store.membership(epoch).await?;
        stored.drb_result = None;
        stored.root = None;
        let membership = match stored == EpochMembership::default() {
            true => Bytes::new(),
            false => serde_json::to_vec(&stored)?.into(),
        };
        Ok(Some(StakeTable {
            epoch: *epoch,
            table: Some(stake_table::Table::PeerConfigs(
                bincode::serialize(&table)?.into(),
            )),
            membership,
        }))
    }

    async fn events(&self, from: EventKey, limit: usize) -> anyhow::Result<StakeEvents> {
        self.store.events(from, u64::MAX, limit).await
    }
}

/// Hands submitted transactions to consensus.
struct TransactionService {
    client: ClientApi<SeqTypes>,
}

#[tonic::async_trait]
impl Transactions for TransactionService {
    async fn submit_transaction(
        &self,
        request: Request<SubmitTransactionRequest>,
    ) -> Result<Response<SubmitTransactionResponse>, Status> {
        let transaction = match request.into_inner().transaction {
            Some(submit_transaction_request::Transaction::EspressoTransaction(bytes)) => {
                bincode::deserialize(&bytes).map_err(|err| {
                    Status::invalid_argument(format!("undecodable transaction: {err}"))
                })?
            },
            None => {
                return Err(Status::invalid_argument(
                    "a transaction of no type this node knows",
                ));
            },
        };
        match self.client.submit_transaction(transaction).await {
            Ok(()) => Ok(Response::new(SubmitTransactionResponse {})),
            Err(QueryError::Rejected(rejection @ SubmitError::TooLarge { .. })) => {
                Err(Status::invalid_argument(rejection.to_string()))
            },
            Err(QueryError::Rejected(rejection @ SubmitError::RetryBufferFull)) => {
                Err(Status::resource_exhausted(rejection.to_string()))
            },
            Err(err) => Err(Status::unavailable(err.to_string())),
        }
    }
}

#[cfg(test)]
mod tests;
