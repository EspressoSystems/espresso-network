use std::{num::NonZeroUsize, sync::Arc};

use alloy::primitives::U256;
use consensus_api::{
    TransactionsClient,
    proto::{
        SubmitTransactionRequest, submit_transaction_request::Transaction::EspressoTransaction,
        transactions_server::Transactions,
    },
};
use consensus_store::mem::MemStore;
use espresso_types::{
    StakeTableHash,
    v0_3::{AuthenticatedValidator, RegisteredValidator, RewardAmount},
};
use hotshot_new_protocol::client::CoordinatorClient;
use hotshot_types::{data::EpochNumber, signature_key::BLSPubKey, traits::signature_key::SchemeId};
use membership::{EpochMembership, MembershipStore};
use tonic::{
    Code, Request,
    transport::{Server, server::TcpIncoming},
};

use super::{MembershipStakeTables, StakeTables, TransactionService};
use crate::state_signer::tests::membership_in;

/// A stake table comes with the stake and validators the node stores of its epoch, which decode as
/// stored, without the rest of the epoch's membership, and with nothing for an epoch the node
/// stores nothing of.
#[tokio::test]
async fn stake_tables_carry_the_stored_membership() {
    let store = MembershipStore::kv(Arc::new(MemStore::new()));
    let tables = MembershipStakeTables {
        membership: membership_in(store.clone()),
        store: store.clone(),
    };
    let registered = RegisteredValidator::<BLSPubKey>::mock();
    let account = registered.account;
    let mut stored = EpochMembership::default();
    stored.stake = Some((
        [(account, AuthenticatedValidator::mock())]
            .into_iter()
            .collect(),
        Some(RewardAmount(U256::from(5))),
        Some(StakeTableHash::from_raw([3; 32])),
        SchemeId::Bls,
    ));
    stored.validators = Some([(account, registered)].into_iter().collect());
    stored.drb_result = Some([7; 32]);
    store
        .save(EpochNumber::new(1), stored.clone())
        .await
        .unwrap();

    let table = tables
        .stake_table(EpochNumber::new(1))
        .await
        .unwrap()
        .unwrap();
    assert!(table.table.is_some());
    let sent: EpochMembership = serde_json::from_slice(&table.membership).unwrap();
    stored.drb_result = None;
    assert_eq!(sent, stored);
    let table = tables
        .stake_table(EpochNumber::new(2))
        .await
        .unwrap()
        .unwrap();
    assert!(table.membership.is_empty());
    let unknown = tables.stake_table(EpochNumber::new(9)).await.unwrap();
    assert!(unknown.is_none());
}

/// A transaction of a type the node does not know is refused as invalid, without reaching
/// consensus.
#[tokio::test]
async fn refuses_a_transaction_of_an_unknown_type() {
    let client = CoordinatorClient::default();
    let service = TransactionService {
        client: client.handle().clone(),
    };
    let request = Request::new(SubmitTransactionRequest { transaction: None });

    let status = service.submit_transaction(request).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status}");
}

/// A transaction that does not decode is refused as invalid, without reaching consensus.
#[tokio::test]
async fn refuses_an_undecodable_transaction() {
    let client = CoordinatorClient::default();
    let service = TransactionService {
        client: client.handle().clone(),
    };
    let request = Request::new(SubmitTransactionRequest {
        transaction: Some(EspressoTransaction(vec![0xff].into())),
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
        transaction: Some(EspressoTransaction(
            bincode::serialize(&transaction).unwrap().into(),
        )),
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
        transaction: Some(EspressoTransaction(
            bincode::serialize(&transaction).unwrap().into(),
        )),
    };

    let status = transactions.submit_transaction(request).await.unwrap_err();
    assert_eq!(
        status.code(),
        Code::Unavailable,
        "refused before reaching consensus: {status}"
    );
}
