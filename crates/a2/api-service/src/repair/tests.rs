use std::{collections::BTreeSet, sync::Arc, time::Duration};

use alloy::primitives::{FixedBytes, U256};
use bytes::Bytes;
use committable::Committable;
use consensus_api::discovery::{ServiceRecord, SignedServiceRecord, signing_bytes};
use espresso_types::{Leaf2, NamespaceId, PubKey, SeqTypes, Transaction};
use hotshot_contract_adapter::light_client::derive_signed_state_digest;
use hotshot_types::{
    PeerConfig,
    data::{
        EpochNumber, QuorumProposal2, QuorumProposalWrapper, VidCommitment, VidCommon, ViewNumber,
        ns_table::parse_ns_table,
    },
    light_client::{CircuitField, LightClientState, StakeTableState, StateKeyPair, StateVerKey},
    message::UpgradeLock,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2, SimpleCertificate},
    simple_vote::{VersionedVoteData, Vote2Data},
    traits::{
        EncodeBytes,
        block_contents::BlockHeader,
        signature_key::{LCV2StateSignatureKey, LCV3StateSignatureKey, SchemeId, SignatureKey},
    },
    utils::{epoch_from_block_number, root_block_in_epoch},
    vid::{
        advz::advz_scheme,
        avidm::{AvidMScheme, init_avidm_param},
    },
    vote::Certificate,
};
use jf_advz::VidScheme;
use store_api::{Item, Missing, Part, Parts, Store, wire::CHUNK_SIZE};
use store_service::LocalStore;
use tokio::time::{Instant, sleep, timeout};
use url::Url;
use versions::Upgrade;

use super::{
    certs::{Busy, Certs},
    gaps::{GapFiller, Retries, block, checked_parts, runs},
    peers::Peers,
};
use crate::tests::{Block, http_api, memory_store, reachable_store};

const EPOCH_HEIGHT: u64 = 10;
const SIGNERS: u64 = 4;
const PATIENCE: Duration = Duration::from_secs(20);

/// The heights before the store's newest, but for the genesis block's, the store's own: filled
/// from a peer, each with its payload and VID common data, and continuing the chain.
#[tokio::test]
async fn fills_heights_payloads_and_vid_common_from_a_peer() {
    let blocks = chain(3).await;
    let (peer_store, peer) = peer(&blocks).await;
    let store = memory_store();
    store
        .save_block(&blocks[2].item, &Parts::default())
        .await
        .unwrap();
    let mut filler = filler(&store, vec![peer]);

    passes_until(&mut filler, async || lacking(&store, 0..3).await == 0).await;
    for (height, block) in blocks.iter().enumerate() {
        let height = block_at(height);
        let expected = peer_store.item(height).await.unwrap();
        assert_eq!(store.item(height).await.unwrap(), expected);
        assert_eq!(
            store.vid_common(height).await.unwrap(),
            Some(block.common.clone())
        );
        let commitment = block.item.proposal.block_header().payload_commitment();
        assert!(store.payload_status(&commitment).await.unwrap().held);
    }
    let genesis = store.record(block(0)).await.unwrap().unwrap();
    assert!(
        genesis
            .parts
            .iter()
            .any(|(part, _)| *part == Part::CertsKnown),
        "the genesis block has no certificates to check"
    );
}

/// A payload the peer's payload route redirects to an object store for is fetched from there.
#[tokio::test]
async fn fills_a_payload_from_the_object_store_a_peer_redirects_to() {
    let large = Transaction::new(NamespaceId::from(1u32), vec![7; 2 * CHUNK_SIZE]);
    let blocks = chain_of(3, |height| match height {
        1 => large.clone(),
        _ => transaction(height),
    })
    .await;
    let (peer_store, _) = reachable_store().await;
    for block in &blocks {
        block.save(&peer_store).await;
    }
    let peer: Url = http_api(&peer_store).await.parse().unwrap();
    let store = memory_store();
    store
        .save_block(&blocks[2].item, &Parts::default())
        .await
        .unwrap();
    let mut filler = filler(&store, vec![peer]);

    passes_until(&mut filler, async || lacking(&store, 0..3).await == 0).await;
    let commitment = blocks[1].item.proposal.block_header().payload_commitment();
    let payload = crate::payload::read(&store, &crate::payload::client(), &commitment, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payload, blocks[1].bytes);
}

/// A block that is not the parent of the stored block after it is not taken.
#[tokio::test]
async fn refuses_a_block_that_is_not_the_parent() {
    let blocks = chain(3).await;
    let other = Block::new(1, 1, &[transaction(99)]).await;
    let (_, peer) = peer(&[&blocks[0], &other, &blocks[2]]).await;
    let store = memory_store();
    store
        .save_block(&blocks[2].item, &Parts::default())
        .await
        .unwrap();
    let mut filler = filler(&store, vec![peer]);

    filler.pass().await;
    assert_eq!(store.item(block(1)).await.unwrap(), None);
    assert_eq!(store.item(block(0)).await.unwrap(), None);
    assert!(filler.item_retries.waiting_at(0).is_some(), "the gap waits");
}

/// A payload that does not recompute the payload commitment of its header is not taken.
#[tokio::test]
async fn refuses_a_payload_that_does_not_match() {
    let blocks = chain(2).await;
    let peer_store = memory_store();
    let wrong = Block::new(1, 1, &[transaction(99)]).await;
    for block in &blocks {
        let parts = Parts {
            vid_common: Some(block.common.clone()),
            ..Default::default()
        };
        peer_store.save_block(&block.item, &parts).await.unwrap();
    }
    let header = blocks[1].item.proposal.block_header();
    peer_store
        .save_payload(&header.payload_commitment(), header.ns_table(), wrong.bytes)
        .await
        .unwrap();
    let peer = http_api(&peer_store).await.parse().unwrap();
    let store = memory_store();
    for block in &blocks {
        store
            .save_block(&block.item, &Parts::default())
            .await
            .unwrap();
    }
    let mut filler = filler(&store, vec![peer]);

    filler.pass().await;
    let status = store.payload_status(&header.payload_commitment()).await;
    assert!(!status.unwrap().held);
    assert_eq!(store.vid_common(block(1)).await.unwrap(), None);
}

/// A gap whose stored height after it is not final yet is left to consensus.
#[tokio::test]
async fn leaves_heights_that_are_not_final() {
    let blocks = chain(3).await;
    let (_, peer) = peer(&blocks).await;
    let store = memory_store();
    store
        .save_block(&blocks[2].item, &Parts::default())
        .await
        .unwrap();
    let mut filler = filler(&store, vec![peer]);
    // Heights 0 and 1 are final, but 2, which the gap is filled down from, is not.
    filler.finality = 1;

    filler.pass().await;
    assert_eq!(store.item(block(1)).await.unwrap(), None);
    assert_eq!(store.item(block(0)).await.unwrap(), None);
}

/// The VID common data stored with a payload is the one the payload gives, not the one a peer
/// sends.
#[tokio::test]
async fn computes_the_vid_common_data_from_the_payload() {
    let blocks = chain(2).await;
    let peer_store = memory_store();
    for block in &blocks {
        let VidCommon::V2(mut common) = block.common.clone() else {
            panic!("the blocks disperse with AvidmGf2");
        };
        common.ns_commits.push(common.ns_commits[0]);
        let parts = Parts {
            vid_common: Some(VidCommon::V2(common)),
            ..Default::default()
        };
        peer_store.save_block(&block.item, &parts).await.unwrap();
        let header = block.item.proposal.block_header();
        peer_store
            .save_payload(
                &header.payload_commitment(),
                header.ns_table(),
                block.bytes.clone(),
            )
            .await
            .unwrap();
    }
    let peer = http_api(&peer_store).await.parse().unwrap();
    let store = memory_store();
    for block in &blocks {
        store
            .save_block(&block.item, &Parts::default())
            .await
            .unwrap();
    }
    let mut filler = filler(&store, vec![peer]);

    passes_until(&mut filler, async || lacking(&store, 0..2).await == 0).await;
    for (height, block) in blocks.iter().enumerate() {
        let stored = store.vid_common(block_at(height)).await.unwrap();
        assert_eq!(stored, Some(block.common.clone()));
    }
}

/// A gap another API service holds the lease on is left to it, and filled once that lease runs
/// out with the gap still there.
#[tokio::test]
async fn leaves_a_gap_another_service_holds() {
    let blocks = chain(3).await;
    let (_, peer) = peer(&blocks).await;
    let store = memory_store();
    store
        .save_block(&blocks[2].item, &Parts::default())
        .await
        .unwrap();
    let held = Duration::from_secs(1);
    assert!(store.lease("repair/items/0", "other", held).await.unwrap());
    let peers = Arc::new(Peers::new(Arc::new(store.clone()), vec![peer], None));
    let mut filler =
        GapFiller::new(Arc::new(store.clone()), peers, EPOCH_HEIGHT).with_leases("this".into());
    filler.finality = 0;

    filler.pass().await;
    assert_eq!(store.item(block(0)).await.unwrap(), None, "the other's gap");
    sleep(held).await;
    filler.item_retries = Retries::default();
    filler.pass().await;
    assert!(store.item(block(0)).await.unwrap().is_some());
}

/// The certificates a peer sends with the heights it fills are checked against the stored stake
/// table and taken, but a height's lack of a certificate is not, so no height has its
/// certificates known.
#[tokio::test]
async fn takes_the_certificates_sent_with_the_heights() {
    let (store, blocks) = gap_store(true).await;
    let root = root_block_in_epoch(1, EPOCH_HEIGHT);
    let (_, peer) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;
    let mut filler = filler(&store, vec![peer]);

    passes_until(&mut filler, async || {
        store.item(block(0)).await.unwrap().is_some()
    })
    .await;
    assert!(store.cert2(block(4)).await.unwrap().is_some());
    assert!(store.cert2(block(3)).await.unwrap().is_none());
    assert!(store.state_cert(block(root)).await.unwrap().is_some());
    assert_eq!(certs_unknown(&store).await, EPOCH_HEIGHT);
}

/// Without a stake table of their epoch, the heights are taken without their certificates.
#[tokio::test]
async fn takes_no_certificate_without_a_stake_table() {
    let (store, blocks) = gap_store(false).await;
    let (_, peer) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;
    let mut filler = filler(&store, vec![peer]);

    passes_until(&mut filler, async || {
        store.item(block(0)).await.unwrap().is_some()
    })
    .await;
    assert!(store.cert2(block(4)).await.unwrap().is_none());
}

/// A certificate that fails its check stops the fill at its height, since it shows the peer
/// faulty.
#[tokio::test]
async fn refuses_a_faulty_certificate() {
    let root = root_block_in_epoch(1, EPOCH_HEIGHT);
    let faulty = [
        (
            "a Certificate2 without a quorum",
            4,
            &[0, 1][..],
            RootCert::Valid,
        ),
        (
            "a Certificate2 of another epoch",
            4,
            &[][..],
            RootCert::Valid,
        ),
        (
            "a state certificate of another block",
            root,
            &[0, 1, 2][..],
            RootCert::OtherRoot,
        ),
        (
            "a state certificate without a quorum",
            root,
            &[0, 1, 2][..],
            RootCert::OneSigner,
        ),
    ];
    for (what, height, signers, root_cert) in faulty {
        let (store, blocks) = gap_store(true).await;
        let cert2 = match signers.is_empty() {
            true => cert2_in(&blocks[4].item.proposal, &[0, 1, 2], 2),
            false => cert2(&blocks[4].item.proposal, signers),
        };
        let (_, peer) = cert_peer_with(&blocks, Some(cert2), root_cert).await;
        let mut filler = filler(&store, vec![peer]);

        filler.pass().await;
        assert!(
            store.item(block(height + 1)).await.unwrap().is_some(),
            "{what}"
        );
        assert!(store.item(block(height)).await.unwrap().is_none(), "{what}");
    }
}

/// A read of a certificate the store lacks takes it from a peer, checked, and stores it.
#[tokio::test]
async fn reads_a_missing_certificate_from_a_peer() {
    let (store, blocks) = epoch_store(true).await;
    let root = root_block_in_epoch(1, EPOCH_HEIGHT);
    let (_, peer) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;
    let certs = certs(&store, vec![peer]);

    assert!(certs.cert2(4).await.unwrap().is_some());
    assert!(store.cert2(block(4)).await.unwrap().is_some());
    assert!(certs.state_cert(root).await.unwrap().is_some());
    assert!(store.state_cert(block(root)).await.unwrap().is_some());
    assert!(certs.cert2(3).await.unwrap().is_none());
    assert_eq!(
        certs_unknown(&store).await,
        EPOCH_HEIGHT,
        "a read marks nothing known"
    );
}

/// A read takes a certificate one peer withholds from another, and does not ask again for a
/// while about a height no peer had one of.
#[tokio::test]
async fn reads_what_one_peer_withholds_from_another() {
    let (store, blocks) = epoch_store(true).await;
    let (_, withholding) = cert_peer_with(&blocks, None, RootCert::Withheld).await;
    let (_, honest) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;

    let alone = certs(&store, vec![withholding.clone()]);
    assert!(alone.cert2(4).await.unwrap().is_none());
    assert!(alone.absent.lock().unwrap().contains_key(&4));

    // The peers are asked in random order; one of the reads very likely asks the withholding
    // peer first.
    for _ in 0..10 {
        let both = certs(&store, vec![withholding.clone(), honest.clone()]);
        assert!(both.cert2(4).await.unwrap().is_some());
    }
}

/// A read of one certificate goes on past a peer that sends only the other.
#[tokio::test]
async fn reads_past_a_peer_with_only_the_other_certificate() {
    let (store, blocks) = epoch_store(true).await;
    let root = root_block_in_epoch(1, EPOCH_HEIGHT);
    let (_, state_only) = cert_peer_with(&blocks, None, RootCert::Valid).await;
    let (_, cert2_only) = cert_peer(&blocks, root, &[0, 1, 2], RootCert::Withheld).await;
    for _ in 0..10 {
        let certs = certs(&store, vec![state_only.clone(), cert2_only.clone()]);
        assert!(certs.cert2(root).await.unwrap().is_some());
    }
}

/// A read refuses a Certificate2 of another block at the height, and a state certificate at a
/// height that is no epoch root.
#[tokio::test]
async fn reads_no_certificate_of_another_block() {
    let (store, blocks) = epoch_store(true).await;
    let mut other = blocks[4].item.proposal.clone();
    other.block_header_mut().set_timestamp(99, 99_000);
    let (_, peer) = parts_peer(&blocks, |block| match block.item.proposal.height() {
        4 => Parts {
            cert2: Some(cert2(&other, &[0, 1, 2])),
            state_cert: Some(state_cert(&block.item, 4, &[0, 1, 2])),
            ..Default::default()
        },
        _ => Parts::default(),
    })
    .await;
    let certs = certs(&store, vec![peer]);

    assert!(certs.cert2(4).await.unwrap().is_none());
    assert!(certs.absent.lock().unwrap().contains_key(&4));
    certs.absent.lock().unwrap().clear();
    assert!(certs.state_cert(4).await.unwrap().is_none());
    assert!(store.cert2(block(4)).await.unwrap().is_none());
    assert!(store.state_cert(block(4)).await.unwrap().is_none());
}

/// A read that would ask peers while too many reads do already fails as busy, rather than
/// answering that there is no certificate.
#[tokio::test]
async fn reads_are_busy_while_too_many_ask() {
    let (store, blocks) = epoch_store(true).await;
    let (_, peer) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;
    let certs = certs(&store, vec![peer]);
    let _all = certs
        .asking
        .try_acquire_many(certs.asking.available_permits() as u32);

    let err = certs.cert2(4).await.unwrap_err();
    assert!(err.downcast_ref::<Busy>().is_some());
}

/// A read neither takes a certificate that fails its check nor asks about a height whose
/// certificates the store knows.
#[tokio::test]
async fn reads_only_certificates_that_check_of_unknown_heights() {
    let (store, blocks) = epoch_store(true).await;
    let (_, faulty) = cert_peer(&blocks, 4, &[0, 1], RootCert::Valid).await;
    assert!(
        certs(&store, vec![faulty])
            .cert2(4)
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.cert2(block(4)).await.unwrap().is_none());

    let known = Parts {
        certs_known: true,
        ..Default::default()
    };
    store.save_parts(block(4), &known).await.unwrap();
    let (_, peer) = cert_peer(&blocks, 4, &[0, 1, 2], RootCert::Valid).await;
    assert!(certs(&store, vec![peer]).cert2(4).await.unwrap().is_none());
}

/// A block from before epochs may not carry fields its commitment does not cover.
#[tokio::test]
async fn refuses_a_block_with_fields_its_commitment_does_not_cover() {
    let mut blocks = chain(3).await;
    assert!(!blocks[1].item.proposal.with_epoch);
    blocks[1].item.proposal.next_drb_result = Some([7; 32]);
    let (_, peer) = peer(&blocks).await;
    let store = memory_store();
    blocks[2].save(&store).await;
    let mut filler = filler(&store, vec![peer]);

    filler.pass().await;
    assert_eq!(store.item(block(1)).await.unwrap(), None);
}

/// VID common data of each version is computed from the payload, with the weight the offered
/// one names, and one naming a weight beyond any stake table's is refused.
#[tokio::test]
async fn computes_vid_common_data_of_each_version() {
    let block = Block::new(1, 1, &[transaction(1)]).await;
    let header = block.item.proposal.block_header().clone();
    let ranges = || parse_ns_table(block.bytes.len(), &header.ns_table().encode());

    let mut v0 = header.clone();
    let disperse = advz_scheme(10).disperse(&block.bytes).unwrap();
    *v0.payload_commitment_mut() = VidCommitment::V0(disperse.commit);
    let (_, common) = checked_parts(
        v0,
        block.bytes.clone(),
        VidCommon::V0(disperse.common.clone()),
    )
    .await
    .unwrap();
    assert_eq!(common, VidCommon::V0(disperse.common));

    let mut v1 = header.clone();
    let param = init_avidm_param(10).unwrap();
    let commit = AvidMScheme::commit(&param, &block.bytes, ranges()).unwrap();
    *v1.payload_commitment_mut() = VidCommitment::V1(commit);
    let (_, common) = checked_parts(
        v1.clone(),
        block.bytes.clone(),
        VidCommon::V1(param.clone()),
    )
    .await
    .unwrap();
    assert_eq!(common, VidCommon::V1(param.clone()));

    let mut heavy = param;
    heavy.total_weights = 1 << 40;
    let refused = checked_parts(v1, block.bytes.clone(), VidCommon::V1(heavy)).await;
    assert!(refused.is_err());
}

/// Without records, the bootstrap services are the peers, but never the deployment's own.
#[tokio::test]
async fn uses_the_bootstrap_services_but_not_its_own() {
    let peers = Peers::new(
        Arc::new(memory_store()),
        vec![url(1), url(2), url(3)],
        Some(url(3)),
    );
    let urls: BTreeSet<_> = peers.shuffled().into_iter().map(|peer| peer.url).collect();
    assert_eq!(urls, BTreeSet::from([url(1), url(2)]));
}

/// Only records of the epoch, signed by a validator of its stored stake table, name peers, each
/// once, and never the deployment's own.
#[tokio::test]
async fn takes_only_valid_records_of_the_epoch() {
    let store = memory_store();
    let epoch = 3;
    store
        .save_stake_table(EpochNumber::new(epoch), &committee())
        .await
        .unwrap();
    let mut forged = SignedServiceRecord::<SeqTypes>::decode(&record(1, epoch, &url(11))).unwrap();
    forged.record = record_bytes(epoch, &url(12));
    let records = vec![
        record(0, epoch, &url(10)),
        record(1, epoch, &url(10)),
        forged.encode(),
        record(2, epoch + 1, &url(13)),
        record(SIGNERS + 1, epoch, &url(14)),
        record(3, epoch, &url(15)),
        Bytes::from_static(b"garbage"),
    ];
    let peers = Peers::new(Arc::new(store.clone()), Vec::new(), Some(url(15)));
    assert_eq!(peers.urls(epoch, records.clone()).await, vec![url(10)]);

    let without_table = Peers::new(Arc::new(memory_store()), Vec::new(), None);
    assert!(without_table.urls(epoch, records).await.is_empty());
}

/// Stored records replace the bootstrap services as peers, and are taken again when more come.
#[tokio::test]
async fn takes_the_peers_of_stored_records() {
    let store = memory_store();
    let epoch = EpochNumber::new(3);
    store.save_stake_table(epoch, &committee()).await.unwrap();
    let peers = Peers::new(Arc::new(store.clone()), vec![url(1)], None);
    let urls = |peers: &Peers| -> BTreeSet<_> {
        peers.shuffled().into_iter().map(|peer| peer.url).collect()
    };

    let first = vec![record(0, *epoch, &url(10))];
    store
        .save_service_records(epoch, first.clone())
        .await
        .unwrap();
    peers.refresh(*epoch).await;
    assert_eq!(urls(&peers), BTreeSet::from([url(10)]));
    let more = vec![record(0, *epoch, &url(10)), record(1, *epoch, &url(11))];
    store.save_service_records(epoch, more).await.unwrap();
    peers.refresh(*epoch).await;
    assert_eq!(urls(&peers), BTreeSet::from([url(10), url(11)]));
}

/// A run that failed waits before it is tried again, twice as long after each failure, and a
/// run that overlaps it replaces it.
#[tokio::test(start_paused = true)]
async fn backs_off_what_fails() {
    let mut retries = Retries::default();
    retries.failed(3..7);
    assert_eq!(retries.waiting_at(5), Some(3));
    assert_eq!(retries.waiting_at(7), None);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(retries.waiting_at(5), None);

    retries.failed(5..9);
    assert_eq!(
        retries.waiting_at(3),
        None,
        "replaced by the run that overlaps it"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(retries.waiting_at(8), Some(5), "the second wait is longer");
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(retries.waiting_at(8), None);

    retries.succeeded(6..7);
    retries.failed(5..9);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(retries.waiting_at(8), None, "success resets the wait");
}

/// A run that overlaps several replaces them all, and what was due when a pass started is
/// forgotten after it, while the next due time is never in the past.
#[tokio::test(start_paused = true)]
async fn forgets_what_is_done() {
    let mut retries = Retries::default();
    retries.failed(1..3);
    retries.failed(4..6);
    retries.failed(8..9);
    retries.failed(2..5);
    assert_eq!(retries.waiting_at(1), None);
    assert_eq!(retries.waiting_at(5), None);
    assert_eq!(retries.waiting_at(4), Some(2));
    assert_eq!(retries.waiting_at(8), Some(8));

    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(retries.next(), Some(Instant::now()), "due already");
    let started = Instant::now();
    retries.failed(8..9);
    retries.forget_due(started);
    assert_eq!(retries.waiting_at(2), None);
    assert_eq!(retries.waiting_at(8), Some(8), "failed again in the pass");
}

#[test]
fn splits_heights_into_runs() {
    let heights: BTreeSet<u64> = [1, 2, 3, 7, 8].into_iter().chain(10..2015).collect();
    assert_eq!(
        runs(&heights),
        vec![1..4, 7..9, 10..1010, 1010..2010, 2010..2015]
    );
}

/// The first `n` blocks of a chain from genesis, each with its own payload, each certified by
/// the parent certificate of the next.
async fn chain(n: u64) -> Vec<Block> {
    chain_of(n, transaction).await
}

/// The first `n` blocks of a chain from genesis, the block at each height holding the transaction
/// `transaction` gives for it, each certified by the parent certificate of the next.
pub(crate) async fn chain_of(n: u64, transaction: impl Fn(u64) -> Transaction) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for height in 0..n {
        let mut block = Block::new(height, height, &[transaction(height)]).await;
        if let Some(parent) = blocks.last() {
            let header = block.item.proposal.block_header().clone();
            let proposal = Leaf2::from_quorum_proposal(&QuorumProposalWrapper {
                proposal: QuorumProposal2 {
                    block_header: header,
                    view_number: ViewNumber::new(height),
                    epoch: None,
                    justify_qc: parent.item.cert1.clone(),
                    next_epoch_justify_qc: None,
                    upgrade_certificate: None,
                    view_change_evidence: None,
                    next_drb_result: None,
                    state_cert: None,
                },
            });
            let mut cert1 = parent.item.cert1.clone();
            cert1.data.leaf_commit = proposal.commit();
            cert1.data.block_number = Some(height);
            cert1.view_number = ViewNumber::new(height);
            block.item = Item { proposal, cert1 };
        }
        blocks.push(block);
    }
    blocks
}

fn transaction(seed: u64) -> Transaction {
    Transaction::new(NamespaceId::from(1u32), vec![seed as u8; 10])
}

/// A store with `blocks` and their payloads, served by an API service at the URL returned.
async fn peer(blocks: &[impl std::borrow::Borrow<Block>]) -> (LocalStore, Url) {
    let store = memory_store();
    for block in blocks {
        block.borrow().save(&store).await;
    }
    let url = http_api(&store).await.parse().unwrap();
    (store, url)
}

/// A filler of `store` from `peers`, with every height final and without leases.
fn filler(store: &LocalStore, peers: Vec<Url>) -> GapFiller {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let peers = Arc::new(Peers::new(store.clone(), peers, None));
    let mut filler = GapFiller::new(store, peers, EPOCH_HEIGHT);
    filler.finality = 0;
    filler
}

/// The certificates of `store` and of `peers`.
fn certs(store: &LocalStore, peers: Vec<Url>) -> Certs {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let peers = Arc::new(Peers::new(store.clone(), peers, None));
    Certs::new(store, peers, EPOCH_HEIGHT)
}

/// Makes passes of `filler`, forgetting failures, until `done`.
async fn passes_until(filler: &mut GapFiller, done: impl AsyncFn() -> bool) {
    timeout(PATIENCE, async {
        while !done().await {
            filler.pass().await;
            filler.item_retries = Retries::default();
            filler.part_retries = Retries::default();
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the passes get there");
}

/// How many of `heights` lack an item, a payload or VID common data.
async fn lacking(store: &LocalStore, heights: std::ops::Range<u64>) -> u64 {
    let mut lacking = 0;
    for what in [
        Missing::Item,
        Missing::Part(Part::VidCommon),
        Missing::Part(Part::PayloadStored),
    ] {
        let within = block(heights.start)..block(heights.end);
        let ranges = store
            .missing(what, within, usize::MAX, store_api::Order::OldestFirst)
            .await
            .unwrap();
        lacking += ranges
            .iter()
            .map(|range| *range.end - *range.start)
            .sum::<u64>();
    }
    lacking
}

/// How many heights of epoch 1 have their certificates unknown.
async fn certs_unknown(store: &LocalStore) -> u64 {
    let within = block(1)..block(EPOCH_HEIGHT + 1);
    let ranges = store
        .missing(
            Missing::Part(Part::CertsKnown),
            within,
            usize::MAX,
            store_api::Order::OldestFirst,
        )
        .await
        .unwrap();
    ranges.iter().map(|range| *range.end - *range.start).sum()
}

/// A store with only the first block of epoch 2, and the stake table of epoch 1 if `staked`, with
/// the blocks to fill it from.
async fn gap_store(staked: bool) -> (LocalStore, Vec<Block>) {
    let blocks = chain(EPOCH_HEIGHT + 2).await;
    let store = memory_store();
    blocks[EPOCH_HEIGHT as usize + 1].save(&store).await;
    if staked {
        store
            .save_stake_table(EpochNumber::new(1), &committee())
            .await
            .unwrap();
    }
    (store, blocks)
}

/// A store with the blocks of epoch 1 and the first of epoch 2, without their certificates, and
/// the stake table of epoch 1 if `staked`.
async fn epoch_store(staked: bool) -> (LocalStore, Vec<Block>) {
    let blocks = chain(EPOCH_HEIGHT + 2).await;
    let store = memory_store();
    for block in &blocks {
        let parts = Parts {
            vid_common: Some(block.common.clone()),
            ..Default::default()
        };
        store.save_block(&block.item, &parts).await.unwrap();
    }
    if staked {
        store
            .save_stake_table(EpochNumber::new(1), &committee())
            .await
            .unwrap();
    }
    (store, blocks)
}

/// The state certificate a peer has for the root of epoch 1.
#[derive(Clone, Copy)]
enum RootCert {
    Valid,
    /// One signing another block commitment root.
    OtherRoot,
    /// One signed by too little stake.
    OneSigner,
    Withheld,
}

/// A peer with `blocks`, a Certificate2 for the block at `decided` signed by `signers`, and
/// `root_cert` for the root of epoch 1.
async fn cert_peer(
    blocks: &[Block],
    decided: u64,
    signers: &[u64],
    root_cert: RootCert,
) -> (LocalStore, Url) {
    let cert2 = cert2(&blocks[decided as usize].item.proposal, signers);
    cert_peer_with(blocks, Some(cert2), root_cert).await
}

/// A peer with `blocks`, `cert2` for the block it decides, if any, and `root_cert` for the root
/// of epoch 1. The peer claims to know every height's certificates.
async fn cert_peer_with(
    blocks: &[Block],
    cert2: Option<Certificate2<SeqTypes>>,
    root_cert: RootCert,
) -> (LocalStore, Url) {
    let root = root_block_in_epoch(1, EPOCH_HEIGHT);
    parts_peer(blocks, |block| {
        let height = block.item.proposal.height();
        let mut parts = Parts::default();
        if let Some(cert2) = cert2
            .as_ref()
            .filter(|cert2| cert2.data.block_number == height)
        {
            parts.cert2 = Some(cert2.clone());
        }
        if height == root {
            let cert = state_cert(&block.item, root, &[0, 1]);
            parts.state_cert = match root_cert {
                RootCert::Valid => Some(cert),
                RootCert::OtherRoot => Some(resigned(cert, CircuitField::from(7u64), &[0, 1])),
                RootCert::OneSigner => Some(state_cert(&block.item, root, &[0])),
                RootCert::Withheld => None,
            };
        }
        parts
    })
    .await
}

/// A peer with `blocks`, their payloads and VID common data, and the certificates `certs` gives
/// each. The peer claims to know every height's certificates.
async fn parts_peer(blocks: &[Block], certs: impl Fn(&Block) -> Parts) -> (LocalStore, Url) {
    let store = memory_store();
    for block in blocks {
        let parts = Parts {
            vid_common: Some(block.common.clone()),
            certs_known: true,
            ..certs(block)
        };
        store.save_block(&block.item, &parts).await.unwrap();
        let header = block.item.proposal.block_header();
        store
            .save_payload(
                &header.payload_commitment(),
                header.ns_table(),
                block.bytes.clone(),
            )
            .await
            .unwrap();
    }
    let url = http_api(&store).await.parse().unwrap();
    (store, url)
}

fn bls_key(i: u64) -> (PubKey, <PubKey as SignatureKey>::PrivateKey) {
    PubKey::generated_from_seed_indexed([0; 32], i)
}

fn state_key(i: u64) -> StateKeyPair {
    StateKeyPair::generate_from_seed_indexed([0; 32], i)
}

fn committee() -> Vec<PeerConfig<SeqTypes>> {
    (0..SIGNERS)
        .map(|i| PeerConfig {
            stake_table_entry: bls_key(i).0.stake_table_entry(U256::from(100)),
            state_ver_key: state_key(i).ver_key(),
            connect_info: None,
        })
        .collect()
}

/// A Certificate2 deciding `leaf` in epoch 1, signed by the keys `signers`.
pub(crate) fn cert2(leaf: &Leaf2, signers: &[u64]) -> Certificate2<SeqTypes> {
    cert2_in(leaf, signers, 1)
}

/// A Certificate2 deciding `leaf` in `epoch`, signed by the keys `signers`.
fn cert2_in(leaf: &Leaf2, signers: &[u64], epoch: u64) -> Certificate2<SeqTypes> {
    let data = Vote2Data {
        leaf_commit: leaf.commit(),
        epoch: EpochNumber::new(epoch),
        block_number: leaf.height(),
    };
    let view = leaf.view_number();
    let lock = UpgradeLock::<SeqTypes>::new(Upgrade::trivial(leaf.block_header().version()));
    let commitment = VersionedVoteData::new_infallible(data.clone(), view, &lock).commit();
    let entries: Vec<_> = committee()
        .iter()
        .map(|peer| peer.stake_table_entry.clone())
        .collect();
    // Assembling checks only that the signers reach this threshold; the check under test
    // applies the stake table's own.
    let params = PubKey::public_parameter(&entries, U256::ONE);
    let signatures = signers
        .iter()
        .map(|&i| {
            let signature = PubKey::sign(&bls_key(i).1, commitment.as_ref(), SchemeId::Bls);
            (i as usize, signature.unwrap())
        })
        .collect();
    let signature = PubKey::assemble(&params, &signatures).unwrap();
    SimpleCertificate::create_signed_certificate(commitment, data, signature, view)
}

/// A state certificate for height `height` with the block commitment root of `item`, signed by
/// the state keys `signers`.
fn state_cert(
    item: &Item,
    height: u64,
    signers: &[u64],
) -> LightClientStateUpdateCertificateV2<SeqTypes> {
    let header = item.proposal.block_header();
    let mut light_client_state = header.get_light_client_state(ViewNumber::new(7)).unwrap();
    light_client_state.block_height = height;
    signed(light_client_state, signers)
}

/// `cert` signed again by the state keys `signers` over the block commitment root `root`.
fn resigned(
    cert: LightClientStateUpdateCertificateV2<SeqTypes>,
    root: CircuitField,
    signers: &[u64],
) -> LightClientStateUpdateCertificateV2<SeqTypes> {
    let mut light_client_state = cert.light_client_state;
    light_client_state.block_comm_root = root;
    signed(light_client_state, signers)
}

/// A state certificate for `light_client_state`, signed by the state keys `signers`.
fn signed(
    light_client_state: LightClientState,
    signers: &[u64],
) -> LightClientStateUpdateCertificateV2<SeqTypes> {
    let height = light_client_state.block_height;
    let next_stake_table_state = StakeTableState {
        bls_key_comm: CircuitField::from(1u64),
        schnorr_key_comm: CircuitField::from(2u64),
        amount_comm: CircuitField::from(3u64),
        threshold: CircuitField::from(1u64),
    };
    let auth_root = FixedBytes::<32>::from([9u8; 32]);
    let digest =
        derive_signed_state_digest(&light_client_state, &next_stake_table_state, &auth_root);
    let signatures = signers
        .iter()
        .map(|&i| {
            let keys = state_key(i);
            let lcv2 = <StateVerKey as LCV2StateSignatureKey>::sign_state(
                keys.sign_key_ref(),
                &light_client_state,
                &next_stake_table_state,
            )
            .unwrap();
            let lcv3 =
                <StateVerKey as LCV3StateSignatureKey>::sign_state(keys.sign_key_ref(), digest)
                    .unwrap();
            (keys.ver_key(), lcv3, lcv2)
        })
        .collect();
    LightClientStateUpdateCertificateV2 {
        epoch: EpochNumber::new(epoch_from_block_number(height, EPOCH_HEIGHT)),
        light_client_state,
        next_stake_table_state,
        signatures,
        auth_root,
    }
}

fn url(port: u16) -> Url {
    format!("http://127.0.0.1:{port}").parse().unwrap()
}

/// A service record of `epoch` naming `api_url`.
fn record_bytes(epoch: u64, api_url: &Url) -> Bytes {
    ServiceRecord {
        epoch: EpochNumber::new(epoch),
        api_url: api_url.clone(),
        sequence: 1,
        api_key: None,
    }
    .encode()
}

/// An encoded record of `epoch` naming `api_url`, signed by the key `signer`.
fn record(signer: u64, epoch: u64, api_url: &Url) -> Bytes {
    let (public, private) = bls_key(signer);
    let record = record_bytes(epoch, api_url);
    let signature = PubKey::sign(&private, &signing_bytes(&record), public.scheme()).unwrap();
    SignedServiceRecord::<SeqTypes> {
        record,
        signer: public,
        signature,
    }
    .encode()
}

fn block_at(height: usize) -> hotshot_types::data::BlockNumber {
    block(height as u64)
}
