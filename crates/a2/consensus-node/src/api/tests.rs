use std::num::NonZeroUsize;

use consensus_api::{
    TransactionsClient,
    proto::{SubmitTransactionRequest, transactions_server::Transactions},
};
use hotshot_new_protocol::client::CoordinatorClient;
use tonic::{
    Code, Request,
    transport::{Server, server::TcpIncoming},
};

use super::TransactionService;

/// A transaction that does not decode is refused as invalid, without reaching consensus.
#[tokio::test]
async fn refuses_an_undecodable_transaction() {
    let client = CoordinatorClient::default();
    let service = TransactionService {
        client: client.handle().clone(),
    };
    let request = Request::new(SubmitTransactionRequest {
        transaction: vec![0xff].into(),
    });

    let status = service.submit_transaction(request).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status}");
}

/// A transaction submitted while consensus is not running is refused as unavailable, which a
/// client may retry.
#[tokio::test]
async fn refuses_transactions_while_consensus_is_down() {
    let client = CoordinatorClient::default();
    let service = TransactionService {
        client: client.handle().clone(),
    };
    drop(client);
    let transaction = espresso_types::Transaction::of_size(10);
    let request = Request::new(SubmitTransactionRequest {
        transaction: bincode::serialize(&transaction).unwrap().into(),
    });

    let status = service.submit_transaction(request).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status}");
}

/// A transaction larger than tonic's default message limit of 4 MiB reaches consensus, which
/// decides whether it fits a block.
#[tokio::test]
async fn takes_transactions_larger_than_the_default_message_limit() {
    let client = CoordinatorClient::default();
    let service = super::transactions(client.handle().clone(), NonZeroUsize::new(8 << 20).unwrap());
    drop(client);
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming),
    );
    let mut transactions = TransactionsClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let transaction = espresso_types::Transaction::of_size(5 << 20);
    let request = SubmitTransactionRequest {
        transaction: bincode::serialize(&transaction).unwrap().into(),
    };

    let status = transactions.submit_transaction(request).await.unwrap_err();
    assert_eq!(
        status.code(),
        Code::Unavailable,
        "refused before reaching consensus: {status}"
    );
}
