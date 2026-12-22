//! The API service answers from its store: at once with what the store has, a moment later with
//! what is still arriving of a stored height, and a stream with every height as it arrives.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy::primitives::U256;
use axum::{
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use bytes::Bytes;
use chain_api::{proto::chain_server::Chain, records::RECORD_RANGE_LIMIT};
use committable::Committable;
use consensus_api::discovery::{ServiceRecord, SignedServiceRecord, signing_bytes};
use consensus_store::mem::MemStore;
use espresso_api::{
    NS_PAYLOAD_INLINE_LIMIT, NsPlace, payload_data,
    payload_data::ByteRange,
    proto::{
        self, availability_service_server::AvailabilityService, node_service_server::NodeService,
        submit_service_server::SubmitService,
    },
};
use espresso_types::{
    Leaf2, NamespaceId, NamespaceProofQueryData, NodeState, NsProof, NsTable, Payload, PubKey,
    SeqTypes, Transaction, ValidatedState,
    v0_3::{AuthenticatedValidator, RegisteredValidator, RewardAmount},
};
use futures::{StreamExt, TryStreamExt, stream};
use hotshot_query_service_types::{
    HeightIndexed,
    availability::{
        BlockQueryData, BlockSummaryQueryData, TransactionQueryData, TransactionWithProofQueryData,
    },
};
use hotshot_types::{
    PeerConfig,
    consensus_pub_key::ConsensusPubKey,
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon, ns_table::parse_ns_table},
    light_client::{StateKeyPair, StateVerKey},
    signature_key::BLSPubKey,
    simple_certificate::{LightClientStateUpdateCertificateV2, QuorumCertificate2},
    traits::{
        EncodeBytes,
        block_contents::BlockPayload,
        signature_key::{SchemeId, SignatureKey},
    },
    utils::root_block_in_epoch,
    vid::avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
};
use membership::MembershipStore;
use object_store::{GetOptions, ObjectStore, memory::InMemory, path::Path as ObjectPath};
use serde_json::Value;
use store_api::{EpochMembership, Item, Parts, Store, TRANSACTION_PLACES_LIMIT, wire::CHUNK_SIZE};
use store_service::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    payload::{Objects, PayloadStore},
    state::StateStore,
};
use tokio::{
    net::TcpListener,
    time::{Instant, sleep, timeout},
};
use tonic::{Code, Request};
use versions::{NEW_PROTOCOL_VERSION, Upgrade, Version};

use crate::{ApiService, reader::Wait, request::TransactionKey};

/// How long a test waits for what should come.
const PATIENCE: Duration = Duration::from_secs(10);

/// A height the store lacks is not found at once, not after the brief wait.
#[tokio::test]
async fn a_missing_height_is_not_found_at_once() {
    let (_, api) = service();
    let start = Instant::now();
    let leaf = api.get_leaf(Request::new(proto::GetLeafRequest {
        height: Some(0),
        hash: None,
    }));
    assert_eq!(leaf.await.unwrap_err().code(), Code::NotFound);
    let block = api.get_block(Request::new(proto::GetBlockRequest {
        height: Some(0),
        ..Default::default()
    }));
    assert_eq!(block.await.unwrap_err().code(), Code::NotFound);
    assert!(start.elapsed() < Duration::from_millis(100));
}

/// A stored leaf reads back by height and by hash; an unknown hash is not found.
#[tokio::test]
async fn a_leaf_reads_back_by_height_and_hash() {
    let (store, api) = service();
    let item = item_at(0).await;
    store.save_block(&item, &Parts::default()).await.unwrap();
    let stored = store.item(BlockNumber::new(0)).await.unwrap().unwrap();
    let hash = item.proposal.commit().to_string();
    for request in [
        proto::GetLeafRequest {
            height: Some(0),
            hash: None,
        },
        proto::GetLeafRequest {
            height: None,
            hash: Some(hash),
        },
    ] {
        let leaf = api.get_leaf(Request::new(request)).await.unwrap();
        let leaf = leaf.into_inner().leaf.unwrap();
        assert_eq!(leaf, proto::Leaf2::from(&stored.proposal));
    }
    let unknown = item_at(1).await.proposal.commit().to_string();
    let request = proto::GetLeafRequest {
        height: None,
        hash: Some(unknown),
    };
    let missing = api.get_leaf(Request::new(request)).await.unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
}

/// A block whose payload arrives within the brief wait is served; one whose payload does not is
/// not found once the wait is over.
#[tokio::test]
async fn a_block_waits_briefly_for_its_payload() {
    let (store, api) = service();
    let item = item_at(0).await;
    store.save_block(&item, &Parts::default()).await.unwrap();
    let request = || {
        Request::new(proto::GetBlockRequest {
            height: Some(0),
            ..Default::default()
        })
    };
    let start = Instant::now();
    let missing = api.get_block(request()).await.unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
    assert!(start.elapsed() >= Duration::from_millis(400));

    let header = item.proposal.block_header().clone();
    let saver = store.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(100)).await;
        let commitment = header.payload_commitment();
        let saved = saver.save_payload(&commitment, header.ns_table(), Bytes::new());
        saved.await.unwrap();
    });
    let block = api.get_block(request()).await.unwrap().into_inner();
    assert_eq!(block.size, 0);
}

/// A stream waits at each height the store lacks, and sends the heights in order once stored.
#[tokio::test]
async fn a_stream_waits_for_each_height() {
    let (store, api) = service();
    let request = Request::new(proto::StreamLeavesRequest { from: Some(0) });
    let mut leaves = api.stream_leaves(request).await.unwrap().into_inner();
    let saver = store.clone();
    tokio::spawn(async move {
        for height in 0..3 {
            sleep(Duration::from_millis(50)).await;
            let item = item_at(height).await;
            saver.save_block(&item, &Parts::default()).await.unwrap();
        }
    });
    for height in 0..3 {
        let leaf = timeout(PATIENCE, leaves.next()).await.unwrap();
        let leaf = leaf.unwrap().unwrap().leaf.unwrap();
        let stored = store.item(BlockNumber::new(height)).await.unwrap().unwrap();
        assert_eq!(leaf, proto::Leaf2::from(&stored.proposal));
    }
}

/// The proof built from the stored namespace bytes is the one the generic `NsProof` gives, for
/// each namespace of a block with several, and empty for a namespace the block lacks.
#[tokio::test]
async fn namespace_proofs_match_the_generic_proof() {
    let (store, api) = service();
    let block = Block::new(0, 0, &several_namespaces()).await;
    block.save(&store).await;
    let header = block.item.proposal.block_header();
    let ns_table = header.ns_table();
    for namespace in [7u32, 9, 11, 13, 15].map(NamespaceId::from) {
        let expected = match ns_table.find_ns_id(&namespace) {
            Some(index) => {
                let proof = NsProof::new(&block.payload, &index, &block.common).unwrap();
                let range = ns_table
                    .ns_range(&index, &block.payload.byte_len())
                    .as_block_range();
                let place = NsPlace {
                    payload_commitment: header.payload_commitment().to_string(),
                    range: range.start as u64..range.end as u64,
                };
                let data = NamespaceProofQueryData {
                    transactions: Vec::new(),
                    proof: Some(proof),
                };
                proto::NamespaceProofResponse::of(&data, Some(&place)).unwrap()
            },
            None => proto::NamespaceProofResponse::default(),
        };
        let referenced = match &expected.proof {
            Some(proto::NsProof {
                proof: Some(proto::ns_proof::Proof::V2(proof)),
            }) => proof.ns_payload_ref.is_some(),
            _ => false,
        };
        assert_eq!(referenced, namespace == NamespaceId::from(15u32));
        let proof = api.reader.namespace_proof(0, namespace, Wait::Briefly);
        assert_eq!(proof.await.unwrap(), expected, "namespace {namespace:?}");
    }
}

/// A transaction read through its location in the store, with or without its proof, a block
/// summary from the store's totals, and a namespace's transactions read alone match what the whole
/// block gives; a proof of a transaction in a namespace too large to carry inline references the
/// namespace's bytes.
#[tokio::test]
async fn reads_of_parts_of_a_payload_match_the_whole_block() {
    let (store, api) = service();
    let block = Block::new(0, 0, &several_namespaces()).await;
    block.save(&store).await;
    let whole = api.reader.block(0, Wait::Briefly).await.unwrap();
    let common = api.reader.vid_common(0, Wait::Briefly).await.unwrap();
    let header = whole.header();
    for (index, (position, transaction)) in whole.enumerate().enumerate() {
        let index = index as u64;
        let by_position = TransactionKey::Position(0, index);
        let place = api.reader.place(&by_position, Wait::Briefly).await.unwrap();
        let by_hash = TransactionKey::Hash(transaction.commit());
        let found = api.reader.place(&by_hash, Wait::Briefly).await.unwrap();
        assert_eq!(found, place);
        let location = &place.location;
        let data = TransactionQueryData::new(transaction, &whole, &position, index).unwrap();
        let read = api.reader.transaction(&place, Wait::Briefly);
        assert_eq!(read.await.unwrap(), proto::TransactionResponse::from(&data));

        let proof = whole.transaction_proof(&common, &position).unwrap();
        let generic = TransactionWithProofQueryData::new(data, proof);
        let mut expected = proto::TransactionWithProofResponse::try_from(&generic).unwrap();
        if let Some(proto::TxProof {
            proof: Some(proto::tx_proof::Proof::V2(proof)),
        }) = &mut expected.proof
        {
            let ns_table = header.ns_table();
            let ns_index = ns_table.find_ns_id(&location.namespace).unwrap();
            let range = ns_table
                .ns_range(&ns_index, &block.payload.byte_len())
                .as_block_range();
            let place = NsPlace {
                payload_commitment: header.payload_commitment().to_string(),
                range: range.start as u64..range.end as u64,
            };
            let ns_proof = proof.ns_proof.as_mut().unwrap();
            ns_proof.reference_if_large(&place);
            let large = location.namespace == NamespaceId::from(15u32);
            assert_eq!(ns_proof.ns_payload_ref.is_some(), large);
        }
        let read = api.reader.transaction_proof(&place, Wait::Briefly);
        assert_eq!(read.await.unwrap(), expected, "transaction {index}");
    }
    let beyond = TransactionKey::Position(0, 7);
    let status = api.reader.place(&beyond, Wait::Briefly).await.unwrap_err();
    assert_eq!(status.code(), Code::NotFound);

    let summary = api.reader.block_summary(0, Wait::Briefly).await.unwrap();
    assert_eq!(summary, Some(BlockSummaryQueryData::from(whole.clone())));

    assert_streamed_as_whole(&api, &whole).await;
}

/// Transactions are streamed as the whole block has them, for each namespace and for all, also
/// across the chunks of a payload over [`CHUNK_SIZE`], read from the store or from its object
/// store, also from an object store that ignores ranges or breaks off an answer.
#[tokio::test]
async fn transaction_streams_match_the_whole_block() {
    let large = CHUNK_SIZE / 2 + 1;
    let transactions: Vec<_> = [(7u32, 3, large), (9, 2, 10), (11, 1, large)]
        .into_iter()
        .flat_map(|(namespace, count, size)| {
            (0..count).map(move |i| Transaction::new(NamespaceId::from(namespace), vec![i; size]))
        })
        .collect();
    let block = Block::new(0, 0, &transactions).await;
    assert!(block.bytes.len() > CHUNK_SIZE);
    // Built rather than read, so that the first read of the object store is a stream's.
    let header = block.item.proposal.block_header().clone();
    let whole = BlockQueryData::new(header, block.payload.clone());
    let mut stores = vec![memory_store()];
    for serving in [Serving::Ranges, Serving::Whole, Serving::BreakingOnce] {
        stores.push(reachable_store_serving(serving).await.0);
    }
    for store in stores {
        block.save(&store).await;
        assert_streamed_as_whole(&api(&store), &whole).await;
    }
}

/// A block, and a namespace, with more transactions than one page of places are streamed whole.
#[tokio::test]
async fn transaction_streams_read_every_page_of_places() {
    let count = TRANSACTION_PLACES_LIMIT as u32 + 1;
    let transactions: Vec<_> = (0..count + 3)
        .map(|i| Transaction::new(NamespaceId::from(7 + 2 * (i / count)), vec![i as u8]))
        .collect();
    let (store, api) = service();
    Block::new(0, 0, &transactions).await.save(&store).await;
    let whole = api.reader.block(0, Wait::Briefly).await.unwrap();
    assert_streamed_as_whole(&api, &whole).await;
}

/// A transaction that overlaps one before it, which only a payload a leader built to that end
/// holds, is streamed as the whole block has it.
#[tokio::test]
async fn transaction_streams_read_overlapping_transactions() {
    // One namespace of three transactions whose table ends them at 10, 4 and 6 of 14 bytes: the
    // first spans 0..10, the second is empty, and the third spans 4..6, within the first.
    let namespace: Vec<u8> = [3u32, 10, 4, 6]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .chain(0..14)
        .collect();
    let ns_table: Vec<u8> = [1u32, 7, namespace.len() as u32]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect();
    let ns_table = NsTable::from_bytes_unchecked(&ns_table);
    let payload = Payload::from_bytes(&namespace, &ns_table);
    let (store, api) = service();
    Block::of_payload(0, 0, payload, ns_table)
        .await
        .save(&store)
        .await;
    let totals = store.height_totals(BlockNumber::genesis()).await.unwrap();
    assert!(!totals.unwrap().refused);
    let whole = api.reader.block(0, Wait::Briefly).await.unwrap();
    assert_eq!(whole.enumerate().count(), 3);
    assert_streamed_as_whole(&api, &whole).await;
}

/// Asserts that the transactions `api` streams of `whole`, of each namespace and of all, are those
/// the whole block has.
async fn assert_streamed_as_whole(api: &ApiService, whole: &BlockQueryData<SeqTypes>) {
    let height = whole.height();
    let ns_table = whole.header().ns_table();
    let namespaces = ns_table
        .iter()
        .map(|index| ns_table.read_ns_id_unchecked(&index));
    let absent = NamespaceId::from(u32::MAX);
    for namespace in namespaces.map(Some).chain([Some(absent), None]) {
        let expected: Vec<_> = whole
            .enumerate()
            .enumerate()
            .filter(|(_, (_, transaction))| {
                namespace.is_none_or(|ns| transaction.namespace() == ns)
            })
            .map(|(index, (position, transaction))| {
                let data = TransactionQueryData::new(transaction, whole, &position, index as u64);
                proto::TransactionResponse::from(&data.unwrap())
            })
            .collect();
        let read = api.reader.transactions(height, namespace, Wait::Briefly);
        let streamed: Vec<_> = read.await.unwrap().unwrap().try_collect().await.unwrap();
        assert_eq!(streamed, expected, "{namespace:?}");
    }
}

/// The payload route serves a payload whole and by range, and an unknown payload is not found.
#[tokio::test]
async fn the_payload_route_serves_ranges() {
    let store = memory_store();
    let api = api(&store);
    let block = Block::new(0, 0, &several_namespaces()).await;
    block.save(&store).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(api.serve(listener));
    let http = reqwest::Client::new();
    let url = |commitment: VidCommitment| {
        format!("{base}{}", payload_data::path(&commitment.to_string()))
    };
    let commitment = block.item.proposal.block_header().payload_commitment();

    let whole = http.get(url(commitment)).send().await.unwrap();
    assert_eq!(whole.status(), reqwest::StatusCode::OK);
    assert_eq!(whole.bytes().await.unwrap(), block.bytes);
    let range = http
        .get(url(commitment))
        .header(reqwest::header::RANGE, "bytes=2-4")
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.bytes().await.unwrap(), block.bytes.slice(2..5));
    let past = http
        .get(url(commitment))
        .header(
            reqwest::header::RANGE,
            format!("bytes={}-", block.bytes.len() + 1),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(past.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
    let len = block.bytes.len();
    let past_bounded = http
        .get(url(commitment))
        .header(
            reqwest::header::RANGE,
            format!("bytes={}-{}", len + 1, len + 5),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        past_bounded.status(),
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE
    );
    let unknown = item_at(0)
        .await
        .proposal
        .block_header()
        .payload_commitment();
    let start = Instant::now();
    let missing = http.get(url(unknown)).send().await.unwrap();
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
}

/// The chain service sends the stored records of a range, leaving out heights it lacks.
#[tokio::test]
async fn the_chain_service_sends_records() {
    let (store, api) = service();
    for height in [0, 2] {
        store
            .save_block(&item_at(height).await, &Parts::default())
            .await
            .unwrap();
    }
    caught_up(&api, 2).await;
    let request = Request::new(chain_api::proto::GetRecordsRequest {
        from: 0,
        until: u64::MAX,
        skip_vid_common: false,
    });
    let records: Vec<_> = Chain::get_records(&*api, request)
        .await
        .unwrap()
        .into_inner()
        .try_collect()
        .await
        .unwrap();
    let heights: Vec<_> = records.iter().map(|record| record.height).collect();
    assert_eq!(heights, [0, 2]);
}

/// The service records of an epoch, or of the latest epoch with records, come with what each
/// says; an epoch without records is not found.
#[tokio::test]
async fn service_records_read_back_with_what_they_say() {
    let (store, api) = service();
    let (signer, private) = ConsensusPubKey::generated_from_seed_indexed([0; 32], 0);
    let record = ServiceRecord {
        epoch: EpochNumber::new(3),
        api_url: "http://api.example:8080".parse().unwrap(),
        sequence: 5,
        api_key: None,
    }
    .encode();
    let signature =
        ConsensusPubKey::sign(&private, &signing_bytes(&record), signer.scheme()).unwrap();
    let signed = SignedServiceRecord::<SeqTypes> {
        record,
        signer,
        signature,
    }
    .encode();
    store
        .save_service_records(EpochNumber::new(3), vec![signed.clone()])
        .await
        .unwrap();
    let expected = proto::ServiceRecordsResponse {
        epoch: 3,
        records: vec![proto::ServiceRecord {
            validator: signer.to_string(),
            api_url: "http://api.example:8080/".into(),
            sequence: 5,
            signed,
        }],
    };
    for epoch in [Some(3), None] {
        let request = Request::new(proto::GetServiceRecordsRequest { epoch });
        let records = api.get_service_records(request).await.unwrap();
        assert_eq!(records.into_inner(), expected);
    }
    let request = Request::new(proto::GetServiceRecordsRequest { epoch: Some(2) });
    let missing = api.get_service_records(request).await.unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
}

/// The sync status counts the heights without an item, payload or VID common data as missing.
#[tokio::test]
async fn the_sync_status_finds_the_gaps() {
    let (store, api) = service();
    for height in [0, 2] {
        store
            .save_block(&item_at(height).await, &Parts::default())
            .await
            .unwrap();
    }
    caught_up(&api, 2).await;
    let status = api
        .get_sync_status(Request::new(proto::GetSyncStatusRequest {}))
        .await
        .unwrap()
        .into_inner();
    let missing = |status: Option<proto::ResourceSyncStatus>| status.unwrap().missing;
    assert_eq!(missing(status.leaves), 1);
    assert_eq!(missing(status.blocks), 3);
    assert_eq!(missing(status.vid_common), 3);
    assert_eq!(status.pruned_height, None);
}

/// A submission the consensus node cannot be reached for is unavailable, so the client retries.
#[tokio::test]
async fn a_submission_without_consensus_is_unavailable() {
    let (_, api) = service();
    let request = Request::new(proto::SubmitTransactionRequest {
        namespace: Some(1),
        payload: Some(vec![1, 2, 3].into()),
    });
    let refused = api.submit_transaction(request).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
}

/// A streamed block comes without its payload, which the payload route serves under the payload
/// commitment, for good, matching the block's BLAKE3 hash and size.
#[tokio::test]
async fn streams_blocks_without_their_payloads() {
    let store = memory_store();
    let url = http_api(&store).await;
    let block = Block::new(0, 0, &several_namespaces()).await;
    block.save(&store).await;

    let streamed = events(&format!("{url}/v2/availability/stream/blocks?from=0"), 1).await;
    let streamed = &streamed[0];
    assert!(streamed.get("payload").is_none(), "{streamed}");
    let commitment = block.item.proposal.block_header().payload_commitment();
    let fetched = reqwest::get(format!(
        "{url}{}",
        payload_data::path(&commitment.to_string())
    ))
    .await
    .unwrap();
    assert_eq!(fetched.status(), 200);
    let cache = fetched.headers()["cache-control"].to_str().unwrap();
    assert!(cache.contains("immutable"), "{cache}");
    let bytes = fetched.bytes().await.unwrap();
    assert_eq!(bytes, block.bytes);
    assert_eq!(
        streamed["payloadBlake3"].as_str().unwrap(),
        blake3::hash(&bytes).to_hex().as_str()
    );
    assert_eq!(streamed["size"], Value::from(bytes.len().to_string()));
}

/// A stream at a stored height waits for the part it sends, and goes on once it arrives.
#[tokio::test]
async fn a_stream_waits_for_a_part() {
    let (store, api) = service();
    let block = Block::new(0, 0, &several_namespaces()).await;
    store
        .save_block(&block.item, &Parts::default())
        .await
        .unwrap();
    let request = Request::new(proto::StreamVidCommonRequest { from: Some(0) });
    let mut commons = api.stream_vid_common(request).await.unwrap().into_inner();
    let waiting = timeout(Duration::from_millis(200), commons.next()).await;
    assert!(waiting.is_err(), "no VID common data yet");
    let parts = Parts {
        vid_common: Some(block.common.clone()),
        ..Default::default()
    };
    store.save_parts(BlockNumber::new(0), &parts).await.unwrap();
    let common = timeout(PATIENCE, commons.next()).await.unwrap();
    assert!(common.unwrap().is_ok());
}

/// A range reads as its heights do one at a time: a height the store lacks is not found at once,
/// and one that lacks the part the range sends is waited for briefly.
#[tokio::test]
async fn a_range_reads_as_its_heights_do() {
    let (store, api) = service();
    for height in [0, 1, 2, 4] {
        let block = Block::new(height, 0, &[]).await;
        let parts = Parts {
            vid_common: (height < 2).then_some(block.common),
            ..Default::default()
        };
        store.save_block(&block.item, &parts).await.unwrap();
    }
    caught_up(&api, 4).await;
    let leaves = |ranges: Vec<(u64, u64)>| {
        let ranges = ranges.into_iter().map(|(from, until)| proto::HeightRange {
            from: Some(from),
            until: Some(until),
        });
        let ranges = ranges.collect();
        api.get_leaf_ranges(Request::new(proto::GetLeafRangesRequest { ranges }))
    };
    let read = leaves(vec![(0, 3), (4, 5)])
        .await
        .unwrap()
        .into_inner()
        .leaves;
    assert_eq!(read.len(), 4);
    for (leaf, height) in read.into_iter().zip([0, 1, 2, 4]) {
        let request = proto::GetLeafRequest {
            height: Some(height),
            hash: None,
        };
        let single = api.get_leaf(Request::new(request)).await.unwrap();
        assert_eq!(leaf, single.into_inner());
    }
    let start = Instant::now();
    let missing = leaves(vec![(0, 5)]).await.unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
    assert!(start.elapsed() < Duration::from_millis(100));

    let commons = |until| {
        let request = proto::GetVidCommonRangeRequest {
            from: Some(0),
            until: Some(until),
        };
        api.get_vid_common_range(Request::new(request))
    };
    let read = commons(2).await.unwrap().into_inner();
    assert_eq!(read.vid_common.len(), 2);
    let start = Instant::now();
    let incomplete = commons(3).await.unwrap_err();
    assert_eq!(incomplete.code(), Code::NotFound);
    assert!(start.elapsed() >= Duration::from_millis(400));
}

/// A stream behind the newest height waits at a height the store lacks, and goes on past it once
/// it is stored.
#[tokio::test]
async fn a_stream_waits_at_a_gap() {
    let (store, api) = service();
    for height in [0, 1, 3] {
        let item = item_at(height).await;
        store.save_block(&item, &Parts::default()).await.unwrap();
    }
    caught_up(&api, 3).await;
    let request = Request::new(proto::StreamLeavesRequest { from: Some(0) });
    let mut leaves = api.stream_leaves(request).await.unwrap().into_inner();
    for height in 0..4 {
        if height == 2 {
            let waiting = timeout(Duration::from_millis(200), leaves.next()).await;
            assert!(waiting.is_err(), "height 2 is not stored yet");
            let item = item_at(2).await;
            store.save_block(&item, &Parts::default()).await.unwrap();
        }
        let leaf = timeout(PATIENCE, leaves.next()).await.unwrap();
        let leaf = leaf.unwrap().unwrap().leaf.unwrap();
        let stored = store.item(BlockNumber::new(height)).await.unwrap().unwrap();
        assert_eq!(leaf, proto::Leaf2::from(&stored.proposal));
    }
}

/// With payloads in an object store that clients reach, the payload route redirects to a large
/// payload's object, and the API service fetches it itself, whole or by range, for blocks.
#[tokio::test]
async fn payloads_in_a_reachable_object_store_are_fetched() {
    let (store, objects_url) = reachable_store().await;
    let mut transactions = several_namespaces();
    transactions.push(Transaction::new(
        NamespaceId::from(21u32),
        vec![1; 3 * CHUNK_SIZE],
    ));
    let block = Block::new(0, 0, &transactions).await;
    block.save(&store).await;
    let commitment = block.item.proposal.block_header().payload_commitment();
    let url = http_api(&store).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let route = format!("{url}{}", payload_data::path(&commitment.to_string()));
    let response = client.get(&route).send().await.unwrap();
    assert_eq!(response.status(), 307);
    let location = response.headers()["location"].to_str().unwrap();
    assert!(location.starts_with(&objects_url), "{location}");

    let mut api = api(&store);
    tokio::spawn(api.follower.take().unwrap().run());
    let request = Request::new(proto::GetBlockRequest {
        height: Some(0),
        ..Default::default()
    });
    let served = api.get_block(request).await.unwrap().into_inner();
    assert_eq!(served.size, block.bytes.len() as u64);
    let object = location.parse().unwrap();
    let ranged = crate::payload::fetch(&crate::payload::client(), &object, Some(2..5)).await;
    let ranged: Vec<Bytes> = ranged.unwrap().unwrap().try_collect().await.unwrap();
    assert_eq!(ranged.concat(), block.bytes.slice(2..5));
}

/// Ranges that together cover more heights than the limit are refused, also when their sizes
/// overflow a `u64` together.
#[tokio::test]
async fn ranges_over_the_limit_are_refused() {
    let (store, api) = service();
    store
        .save_block(&item_at(0).await, &Parts::default())
        .await
        .unwrap();
    let range = |from, until| proto::HeightRange {
        from: Some(from),
        until: Some(until),
    };
    for ranges in [
        vec![range(0, 1000)],
        vec![range(0, 400), range(400, 1000)],
        vec![range(1, u64::MAX), range(0, 2)],
    ] {
        let request = Request::new(proto::GetLeafRangesRequest { ranges });
        let refused = api.get_leaf_ranges(request).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
    let url = http_api(&store).await;
    let (status, _) = get(&format!(
        "{url}/v2/availability/block-range?from=0&until=1000"
    ))
    .await;
    assert_eq!(status, 400);
}

/// Transactions are served from the stored payload by their position or hash, with their proofs,
/// in block summaries and in the transaction stream, and counted, with their bytes, from the
/// payload index the store keeps: per namespace as the block summary counts them.
#[tokio::test]
async fn serves_transactions_from_stored_blocks() {
    let store = memory_store();
    let url = http_api(&store).await;
    let transactions = several_namespaces();
    Block::new(0, 100, &transactions).await.save(&store).await;
    let availability = format!("{url}/v2/availability");

    let (status, body) = get(&format!("{availability}/transaction?height=0&index=3")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["namespace"], Value::from("9"));
    assert_eq!(body["index"], Value::from("3"));
    let (status, _) = get(&format!("{availability}/transaction?height=0&index=7")).await;
    assert_eq!(status, 404);
    let hash = transactions[3].commit().to_string();
    let (status, body) = get(&format!("{availability}/transaction?hash={hash}")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["index"], Value::from("3"));
    let elsewhere = Transaction::new(7u32.into(), vec![1, 2, 3]);
    let (status, _) = get(&format!(
        "{availability}/transaction?hash={}",
        elsewhere.commit()
    ))
    .await;
    assert_eq!(status, 404);
    let (status, body) = get(&format!("{availability}/transaction-proof?hash={hash}")).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = get(&format!(
        "{availability}/transaction-proof?height=0&index=1"
    ))
    .await;
    assert_eq!(status, 200, "{body}");

    let (status, summary) = get(&format!("{availability}/block-summary?height=0")).await;
    assert_eq!(status, 200, "{summary}");
    assert_eq!(summary["numTransactions"], Value::from("7"));
    let node = format!("{url}/v2/node");
    let (_, count) = get(&format!("{node}/transaction-count")).await;
    assert_eq!(count["count"], Value::from("7"));
    let (_, size) = get(&format!("{node}/payload-size?from=0&to=0")).await;
    assert_eq!(size["size"], summary["size"]);
    for namespace in ["7", "9", "11", "15"] {
        let info = &summary["namespaces"][namespace];
        let query = format!("namespace={namespace}");
        let (_, count) = get(&format!("{node}/transaction-count?{query}")).await;
        assert_eq!(count["count"], info["numTransactions"], "{namespace}");
        let (_, size) = get(&format!("{node}/payload-size?{query}")).await;
        assert_eq!(size["size"], info["size"], "{namespace}");
    }
    // protoJSON leaves out a count of zero.
    let (status, count) = get(&format!("{node}/transaction-count?from=1")).await;
    assert_eq!(status, 200);
    assert!(count.get("count").is_none(), "{count}");
    let (status, body) = get(&format!(
        "{availability}/block-summary-range?from=0&until=1"
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["summaries"].as_array().unwrap().len(), 1);

    let streamed = events(
        &format!("{availability}/stream/transactions?from=0&namespace=11"),
        2,
    )
    .await;
    let indexes: Vec<_> = streamed.iter().map(|tx| tx["index"].clone()).collect();
    assert_eq!(indexes, [Value::from("4"), Value::from("5")]);
}

/// The node service answers from the store: header windows, stake tables, validators and block
/// rewards.
#[tokio::test]
async fn serves_the_node_service_from_the_store() {
    let store = memory_store();
    let url = http_api(&store).await;
    for (height, timestamp) in [(0, 100), (1, 110), (2, 120)] {
        let block = Block::new(height, timestamp, &several_namespaces()).await;
        block.save(&store).await;
    }
    http_caught_up(&url, 2).await;
    let node = format!("{url}/v2/node");

    let (status, body) = get(&format!("{node}/header-window?start_height=0&end=115")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["window"].as_array().unwrap().len(), 2);
    assert!(body.get("prev").is_none(), "{body}");
    assert!(body.get("next").is_some(), "{body}");
    let (status, body) = get(&format!("{node}/header-window?start_time=105&end=118")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["window"].as_array().unwrap().len(), 1);
    assert!(body.get("prev").is_some(), "{body}");
    assert!(body.get("next").is_some(), "{body}");
    let (status, body) = get(&format!("{node}/limits")).await;
    assert_eq!((status, &body["windowLimit"]), (200, &Value::from("500")));

    let committee: Vec<PeerConfig<SeqTypes>> = (0..4)
        .map(|i| PeerConfig {
            stake_table_entry: PubKey::generated_from_seed_indexed([0; 32], i)
                .0
                .stake_table_entry(U256::from(100)),
            state_ver_key: StateKeyPair::generate_from_seed_indexed([0; 32], i).ver_key(),
            connect_info: None,
        })
        .collect();
    let epoch = EpochNumber::new(1);
    store.save_stake_table(epoch, &committee).await.unwrap();
    let (status, body) = get(&format!("{node}/stake-table?epoch=1")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stakeTable"].as_array().unwrap().len(), 4);
    let (status, _) = get(&format!("{node}/stake-table?epoch=2")).await;
    assert_eq!(status, 404);

    let validator = RegisteredValidator::<BLSPubKey>::mock();
    let account = validator.account;
    let mut update = EpochMembership::default();
    update.stake = Some((
        [(account, AuthenticatedValidator::mock())]
            .into_iter()
            .collect(),
        Some(RewardAmount(U256::from(5))),
        None,
        SchemeId::Bls,
    ));
    update.validators = Some([(account, validator)].into_iter().collect());
    store.save_membership(epoch, update).await.unwrap();
    let (status, body) = get(&format!("{node}/validators?epoch=1")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["validators"].as_array().unwrap().len(), 1);
    let (status, _) = get(&format!("{node}/validators?epoch=2")).await;
    assert_eq!(status, 404);
    let (status, body) = get(&format!("{node}/all-validators?epoch=1&offset=0&limit=10")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["validators"].as_array().unwrap().len(), 1);
    let (status, _) = get(&format!(
        "{node}/all-validators?epoch=1&offset=0&limit=1001"
    ))
    .await;
    assert_eq!(status, 400);
    let (status, body) = get(&format!("{node}/block-reward?epoch=1")).await;
    assert_eq!((status, &body["amount"]), (200, &Value::from("5")));
    let (status, body) = get(&format!("{node}/block-reward?epoch=2")).await;
    assert_eq!(status, 200);
    assert!(body.get("amount").is_none(), "{body}");
}

/// The state certificate of an epoch is served from the part of the epoch's root, in both
/// versions; an epoch whose root has none is not found.
#[tokio::test]
async fn serves_state_certificates_by_epoch() {
    let store = memory_store();
    let url = http_api(&store).await;
    let epoch = 2;
    // The service has 10 blocks an epoch.
    let root = root_block_in_epoch(epoch, 10);
    store
        .save_block(&item_at(root).await, &Parts::default())
        .await
        .unwrap();
    let cert = LightClientStateUpdateCertificateV2::<SeqTypes> {
        epoch: EpochNumber::new(epoch),
        light_client_state: Default::default(),
        next_stake_table_state: Default::default(),
        signatures: Vec::<(StateVerKey, _, _)>::new(),
        auth_root: Default::default(),
    };
    let parts = Parts {
        state_cert: Some(cert),
        ..Default::default()
    };
    store
        .save_parts(BlockNumber::new(root), &parts)
        .await
        .unwrap();
    for path in ["state-cert", "state-cert-v2"] {
        let (status, body) = get(&format!("{url}/v2/availability/{path}?epoch={epoch}")).await;
        assert_eq!(status, 200, "{path}: {body}");
        let (status, _) = get(&format!("{url}/v2/availability/{path}?epoch=3")).await;
        assert_eq!(status, 404, "{path}");
    }
    let (status, _) = get(&format!("{url}/v2/availability/cert2?height={root}")).await;
    assert_eq!(status, 404);
}

/// The chain service covers at most `RECORD_RANGE_LIMIT` heights of a request.
#[tokio::test]
async fn the_chain_service_covers_at_most_the_limit() {
    let (store, api) = service();
    for height in 0..=RECORD_RANGE_LIMIT {
        store
            .save_block(&item_at(height).await, &Parts::default())
            .await
            .unwrap();
    }
    caught_up(&api, RECORD_RANGE_LIMIT).await;
    let request = Request::new(chain_api::proto::GetRecordsRequest {
        from: 0,
        until: u64::MAX,
        skip_vid_common: true,
    });
    let records: Vec<_> = Chain::get_records(&*api, request)
        .await
        .unwrap()
        .into_inner()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(records.len() as u64, RECORD_RANGE_LIMIT);
    assert_eq!(records.last().unwrap().height, RECORD_RANGE_LIMIT - 1);
}

/// A store in memory and the API over it, with its follower running.
fn service() -> (LocalStore, Arc<ApiService>) {
    let store = memory_store();
    let mut api = api(&store);
    tokio::spawn(api.follower.take().unwrap().run());
    (store, Arc::new(api))
}

pub(crate) fn memory_store() -> LocalStore {
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap();
    let payloads = PayloadStore::memory(ChainStore::memory(), objects);
    let membership = MembershipStore::kv(Arc::new(MemStore::new()));
    LocalStore::new(
        payloads,
        EpochStore::memory(),
        membership,
        StateStore::memory(),
    )
}

/// The API over `store`, whose consensus node cannot be reached: nothing listens on port 1.
fn api(store: &LocalStore) -> ApiService {
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    ApiService::new(Arc::new(store.clone()), &consensus, 10).unwrap()
}

/// The genesis item at `height`, its certificate certifying it.
pub(crate) async fn item_at(height: u64) -> Item {
    item_on(NodeState::mock(), height).await
}

/// The genesis item of `instance` at `height`, its certificate certifying it.
pub(crate) async fn item_on(instance: NodeState, height: u64) -> Item {
    item_of_version(instance, height, NEW_PROTOCOL_VERSION).await
}

/// The genesis item of `instance` at `height` with a header of `version`, its certificate
/// certifying it.
pub(crate) async fn item_of_version(instance: NodeState, height: u64, version: Version) -> Item {
    let mut instance = instance.with_current_version(version);
    instance.genesis_version = version;
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let mut proposal = Leaf2::genesis(&state, &instance, version).await;
    *proposal.block_header_mut().height_mut() = height;
    certified(proposal, &state, &instance).await
}

/// An item of `proposal`, with a genesis certificate changed to certify it.
async fn certified(proposal: Leaf2, state: &ValidatedState, instance: &NodeState) -> Item {
    let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
    let mut cert1 = QuorumCertificate2::genesis(state, instance, upgrade).await;
    cert1.data.leaf_commit = proposal.commit();
    Item { proposal, cert1 }
}

/// Transactions of namespaces 7 (three), 9 (one), 11 (two) and 15 (one too large to carry inline),
/// in that order.
fn several_namespaces() -> Vec<Transaction> {
    let large = NS_PAYLOAD_INLINE_LIMIT as usize + 1;
    [(7u32, 3, 10), (9, 1, 10), (11, 2, 10), (15, 1, large)]
        .into_iter()
        .flat_map(|(namespace, count, size)| {
            (0..count).map(move |i| {
                Transaction::new(NamespaceId::from(namespace), vec![i as u8; size + i])
            })
        })
        .collect()
}

/// A block, its payload, and its VID common data.
pub(crate) struct Block {
    pub(crate) item: Item,
    pub(crate) payload: Payload,
    pub(crate) bytes: Bytes,
    pub(crate) common: VidCommon,
}

impl Block {
    /// The block at `height` with timestamp `timestamp` in seconds, holding `transactions`.
    pub(crate) async fn new(height: u64, timestamp: u64, transactions: &[Transaction]) -> Self {
        let instance = NodeState::mock();
        let chain_config = espresso_types::v0_3::ChainConfig {
            max_block_size: (8u64 << 20).into(),
            ..instance.chain_config
        };
        let (payload, ns_table) =
            Payload::from_transactions_sync(transactions, chain_config).unwrap();
        Self::of_payload(height, timestamp, payload, ns_table).await
    }

    /// The block at `height` with timestamp `timestamp` in seconds, whose payload is `payload`
    /// with the namespace table `ns_table`.
    pub(crate) async fn of_payload(
        height: u64,
        timestamp: u64,
        payload: Payload,
        ns_table: NsTable,
    ) -> Self {
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let state = ValidatedState {
            chain_config: instance.chain_config.into(),
            ..Default::default()
        };
        let bytes = Bytes::from(payload.encode().to_vec());
        let ranges = parse_ns_table(bytes.len(), &ns_table.encode());
        let param = init_avidm_gf2_param(10).unwrap();
        let (commit, common) = AvidmGf2Scheme::commit(&param, &bytes, ranges).unwrap();
        let mut proposal = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
        let header = proposal.block_header_mut();
        *header.ns_table_mut() = ns_table;
        *header.payload_commitment_mut() = VidCommitment::V2(commit);
        *header.height_mut() = height;
        header.set_timestamp(timestamp, timestamp * 1000);
        Self {
            item: certified(proposal, &state, &instance).await,
            payload,
            bytes,
            common: VidCommon::V2(common),
        }
    }

    /// Saves the block, its VID common data and its payload.
    pub(crate) async fn save(&self, store: &LocalStore) {
        let parts = Parts {
            vid_common: Some(self.common.clone()),
            ..Default::default()
        };
        store.save_block(&self.item, &parts).await.unwrap();
        let header = self.item.proposal.block_header();
        store
            .save_payload(
                &header.payload_commitment(),
                header.ns_table(),
                self.bytes.clone(),
            )
            .await
            .unwrap();
    }
}

/// A store whose payloads are in an object store served over HTTP, so that a payload over
/// [`CHUNK_SIZE`] is answered with its object's URL, and the object store's base URL.
pub(crate) async fn reachable_store() -> (LocalStore, String) {
    reachable_store_serving(Serving::Ranges).await
}

/// How the object store of [`reachable_store_serving`] answers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Serving {
    /// The range asked for, if any, as an object store does.
    Ranges,

    /// The whole object in small chunks, whatever range was asked for.
    Whole,

    /// As [`Serving::Ranges`], but the first answer breaks off halfway.
    BreakingOnce,
}

/// As [`reachable_store`], with an object store that answers as `serving` says.
pub(crate) async fn reachable_store_serving(serving: Serving) -> (LocalStore, String) {
    let objects = Arc::new(InMemory::new());
    let objects_url = serve_objects(objects.clone(), serving).await;
    let reachable = Objects::new(objects, "payloads", Some(objects_url.parse().unwrap()));
    let payloads = PayloadStore::memory(ChainStore::memory(), reachable.unwrap());
    let membership = MembershipStore::kv(Arc::new(MemStore::new()));
    let store = LocalStore::new(
        payloads,
        EpochStore::memory(),
        membership,
        StateStore::memory(),
    );
    (store, objects_url)
}

/// Serves the API over `store` over HTTP, returning its base URL.
pub(crate) async fn http_api(store: &LocalStore) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(api(store).serve(listener));
    url
}

/// Serves the objects of `objects` over HTTP, with ranges, returning the base URL.
async fn serve_objects(objects: Arc<InMemory>, serving: Serving) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let broken = Arc::new(AtomicBool::new(false));
    let router = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let (objects, broken) = (objects.clone(), broken.clone());
        async move {
            let path = ObjectPath::from_url_path(uri.path()).unwrap();
            let Ok(object) = objects.get_opts(&path, GetOptions::default()).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let bytes = object.bytes().await.unwrap();
            let answer = payload_data::answer(bytes.clone(), ByteRange::of(&headers));
            match serving {
                Serving::Ranges => answer,
                Serving::Whole => {
                    let chunks: Vec<Result<Bytes, std::io::Error>> = bytes
                        .chunks(1000)
                        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                        .collect();
                    axum::body::Body::from_stream(stream::iter(chunks)).into_response()
                },
                Serving::BreakingOnce if broken.swap(true, Ordering::SeqCst) => answer,
                Serving::BreakingOnce => {
                    let (mut parts, body) = answer.into_parts();
                    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                    let sent = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    let half = sent.slice(..sent.len() / 2);
                    let breaking = stream::iter([Ok(half), Err(std::io::Error::other("broken"))]);
                    let body = axum::body::Body::from_stream(breaking);
                    axum::response::Response::from_parts(parts, body)
                },
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// Waits until the API at `url` serves height `newest`.
async fn http_caught_up(url: &str, newest: u64) {
    let height = Value::from((newest + 1).to_string());
    timeout(PATIENCE, async {
        while get(&format!("{url}/v2/status/block-height")).await.1["height"] != height {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// Waits until the follower of `api` has seen height `newest`.
async fn caught_up(api: &ApiService, newest: u64) {
    timeout(PATIENCE, async {
        while api.reader.newest().await.unwrap() != Some(newest) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn get(url: &str) -> (u16, Value) {
    let response = reqwest::get(url).await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Reads `count` events of the server-sent event stream at `url`.
async fn events(url: &str, count: usize) -> Vec<Value> {
    let mut response = reqwest::Client::new()
        .get(url)
        .header("Accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    let mut text = String::new();
    loop {
        let events: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| serde_json::from_str(data.trim()).unwrap())
            .collect();
        if events.len() >= count {
            return events;
        }
        let chunk = timeout(PATIENCE, response.chunk()).await.unwrap();
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap().unwrap()));
    }
}
