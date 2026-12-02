//! Pulling a certificate a node could not assemble from votes.
//!
//! The id that names a certificate, the fetcher that asks the nodes that
//! announced one, and the server that answers them. The fetcher's waits run on
//! tokio's paused clock, so each check of when a fetch is due is exact and the
//! tests take no wall-clock time.

use std::{collections::BTreeSet, time::Duration};

use committable::Commitment;
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
    vote::HasViewNumber,
};
use tokio::time::{Instant, sleep, timeout};

use crate::{
    cert_fetch::{
        ANSWER_TIMEOUT, CertificateFetcher, CertificateServer, NOTICE_GRACE, Solicitation,
    },
    message::{Certificate1, Certificate2, CertificateId, CertificateKind, RequestedCertificate},
    tests::common::utils::{ConsensusHarness, TestData},
};

/// Margin of the checks of when a fetch is due. The paused clock jumps to each
/// timer exactly, so it only absorbs the timer's rounding to milliseconds.
const TICK: Duration = Duration::from_millis(5);

#[tokio::test]
async fn id_of_a_certificate1_names_its_kind_view_epoch_and_leaf() {
    let test_data = TestData::new(2).await;
    let cert1 = test_data.views[1].cert1.clone();

    assert_eq!(
        CertificateId::of_cert1(&cert1),
        CertificateId {
            kind: CertificateKind::Certificate1,
            view: cert1.view_number(),
            epoch: cert1.data.epoch.expect("test certificates name an epoch"),
            leaf_commit: cert1.data.leaf_commit,
        }
    );

    let mut later_epoch = cert1.clone();
    later_epoch.data.epoch = Some(EpochNumber::new(3));
    assert_eq!(
        CertificateId::of_cert1(&later_epoch).epoch,
        EpochNumber::new(3),
        "the id names the certificate's own epoch"
    );

    let mut before_epochs = cert1;
    before_epochs.data.epoch = None;
    assert_eq!(
        CertificateId::of_cert1(&before_epochs).epoch,
        EpochNumber::genesis(),
        "a certificate from before epochs names the genesis epoch"
    );
}

#[tokio::test]
async fn id_of_a_certificate2_names_its_kind_view_epoch_and_leaf() {
    let test_data = TestData::new(2).await;
    let cert2 = test_data.views[1].cert2.clone();

    assert_eq!(
        CertificateId::of_cert2(&cert2),
        CertificateId {
            kind: CertificateKind::Certificate2,
            view: cert2.view_number(),
            epoch: cert2.data.epoch,
            leaf_commit: cert2.data.leaf_commit,
        }
    );

    let mut later_epoch = cert2;
    later_epoch.data.epoch = EpochNumber::new(3);
    assert_eq!(
        CertificateId::of_cert2(&later_epoch).epoch,
        EpochNumber::new(3),
        "the id names the certificate's own epoch"
    );
}

#[tokio::test]
async fn requested_certificate_names_the_certificate_it_holds() {
    let test_data = TestData::new(2).await;
    let cert1 = test_data.views[1].cert1.clone();
    let cert2 = test_data.views[1].cert2.clone();

    assert_eq!(
        RequestedCertificate::Certificate1(cert1.clone()).id(),
        CertificateId::of_cert1(&cert1)
    );
    assert_eq!(
        RequestedCertificate::Certificate2(cert2.clone()).id(),
        CertificateId::of_cert2(&cert2)
    );
    assert_ne!(
        CertificateId::of_cert1(&cert1),
        CertificateId::of_cert2(&cert2),
        "the two certificates of a view have different ids"
    );
}

#[tokio::test(start_paused = true)]
async fn a_noticed_certificate_is_asked_for_after_the_grace_delay() {
    let a = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    assert_eq!(fetcher.ask(&a), Some(key(1)));
}

#[tokio::test(start_paused = true)]
async fn announcers_are_asked_once_each() {
    let a = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));
    let mut asked_peers = Vec::new();

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let asked = Instant::now();
    asked_peers.push(fetcher.ask(&a).expect("an announcer is left"));

    // New announcers while the first answer is awaited, and repeated notices.
    fetcher.notice(a, key(2));
    fetcher.notice(a, key(1));
    fetcher.notice(a, key(3));
    fetcher.notice(a, key(2));

    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    let asked = Instant::now();
    asked_peers.push(fetcher.ask(&a).expect("an announcer is left"));

    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    let asked = Instant::now();
    asked_peers.push(fetcher.ask(&a).expect("an announcer is left"));

    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(fetcher.ask(&a), None, "every announcer was asked");

    asked_peers.sort();
    let mut announcers = vec![key(1), key(2), key(3)];
    announcers.sort();
    assert_eq!(asked_peers, announcers, "each announcer is asked once");
}

#[tokio::test(start_paused = true)]
async fn a_node_never_asks_itself() {
    let me = key(0);
    let a = id(CertificateKind::Certificate1, 5);
    let b = id(CertificateKind::Certificate2, 6);
    let mut fetcher = CertificateFetcher::new(me);

    let noticed = Instant::now();
    fetcher.notice(a, me);
    fetcher.notice(a, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&a), Some(key(1)));

    fetcher.notice(a, me);
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(
        fetcher.ask(&a),
        None,
        "the node's own notice is not an announcer"
    );

    fetcher.notice(b, me);
    sleep(never()).await;
    assert_eq!(
        fetcher.ask(&b),
        None,
        "the node's own notice is not an announcer"
    );
}

#[tokio::test(start_paused = true)]
async fn a_certificate_obtained_in_its_grace_delay_is_never_asked_for() {
    let a = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    fetcher.notice(a, key(1));
    fetcher.obtained(&a);
    assert_eq!(next_within(&mut fetcher, never()).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_certificate_obtained_while_an_answer_is_awaited_is_not_asked_for_again() {
    let a = id(CertificateKind::Certificate2, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(a, key(2));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let asked = fetcher.ask(&a);
    assert!(
        asked == Some(key(1)) || asked == Some(key(2)),
        "an announcer is asked: {asked:?}"
    );

    fetcher.obtained(&a);
    assert_eq!(next_within(&mut fetcher, never()).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_new_announcer_after_every_one_was_asked_is_due_at_once() {
    let a = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&a), Some(key(1)));
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(fetcher.ask(&a), None);

    fetcher.notice(a, key(1));
    assert_eq!(
        fetcher.ask(&a),
        None,
        "a repeated notice is not a new announcer"
    );

    fetcher.notice(a, key(4));
    assert_eq!(
        next_within(&mut fetcher, TICK).await,
        Some(a),
        "no new grace delay or answer wait"
    );
    assert_eq!(fetcher.ask(&a), Some(key(4)));
}

#[tokio::test(start_paused = true)]
async fn only_the_first_response_of_an_asked_announcer_is_solicited() {
    let a = id(CertificateKind::Certificate1, 5);
    let b = id(CertificateKind::Certificate1, 6);
    let never_noticed = id(CertificateKind::Certificate2, 7);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(a, key(2));
    fetcher.notice(b, key(1));
    assert_eq!(
        fetcher.response(&a, &key(1)),
        Solicitation::Unasked,
        "an announcer not asked yet"
    );

    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a, b]).await;
    let asked = fetcher.ask(&a).expect("an announcer is left");
    let not_asked = if asked == key(1) { key(2) } else { key(1) };

    assert_eq!(
        fetcher.response(&a, &not_asked),
        Solicitation::Unasked,
        "an announcer that was not asked"
    );
    assert_eq!(
        fetcher.response(&b, &asked),
        Solicitation::Unasked,
        "asked for another certificate"
    );
    assert_eq!(
        fetcher.response(&never_noticed, &asked),
        Solicitation::Unasked,
        "a certificate never noticed"
    );
    assert_eq!(fetcher.response(&a, &asked), Solicitation::Asked);
    assert_eq!(
        fetcher.response(&a, &asked),
        Solicitation::Unasked,
        "a second response"
    );
}

#[tokio::test(start_paused = true)]
async fn gc_drops_the_fetches_in_their_grace_delay_of_earlier_views() {
    let old1 = id(CertificateKind::Certificate1, 4);
    let old2 = id(CertificateKind::Certificate2, 4);
    let kept = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(old1, key(1));
    fetcher.notice(old2, key(1));
    fetcher.notice(kept, key(1));
    fetcher.gc(ViewNumber::new(5));

    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[kept]).await;
    assert_eq!(next_within(&mut fetcher, never()).await, None);
}

#[tokio::test(start_paused = true)]
async fn gc_drops_the_fetches_awaiting_an_answer_of_earlier_views() {
    let old = id(CertificateKind::Certificate2, 4);
    let kept = id(CertificateKind::Certificate2, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(old, key(1));
    fetcher.notice(kept, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[old, kept]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&old), Some(key(1)));
    assert_eq!(fetcher.ask(&kept), Some(key(1)));

    fetcher.gc(ViewNumber::new(5));
    assert_eq!(
        fetcher.response(&old, &key(1)),
        Solicitation::Unasked,
        "the request was dropped"
    );
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[kept]).await;
    assert_eq!(next_within(&mut fetcher, never()).await, None);
}

/// The fetches of a view's two certificates and of another view's have their
/// own grace delays, announcers and answer waits.
#[tokio::test(start_paused = true)]
async fn fetches_of_different_certificates_are_independent() {
    let cert1 = id(CertificateKind::Certificate1, 5);
    let cert2 = id(CertificateKind::Certificate2, 5);
    let later = id(CertificateKind::Certificate1, 6);
    let mut fetcher = CertificateFetcher::new(key(0));

    let first_noticed = Instant::now();
    fetcher.notice(cert1, key(1));
    sleep(NOTICE_GRACE / 2).await;
    let noticed = Instant::now();
    fetcher.notice(cert2, key(2));
    fetcher.notice(later, key(3));

    assert_due(&mut fetcher, first_noticed + NOTICE_GRACE, &[cert1]).await;
    assert_eq!(fetcher.ask(&cert1), Some(key(1)));

    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[cert2, later]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&cert2), Some(key(2)));
    assert_eq!(fetcher.ask(&later), Some(key(3)));
    assert_eq!(
        fetcher.response(&cert2, &key(1)),
        Solicitation::Unasked,
        "p1 was asked for the other certificate of the view"
    );

    fetcher.obtained(&cert1);
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[cert2, later]).await;
    assert_eq!(fetcher.ask(&cert2), None);
    assert_eq!(fetcher.ask(&later), None);
    assert_eq!(next_within(&mut fetcher, never()).await, None);
}

#[tokio::test]
async fn a_held_certificate1_is_served_once_to_each_requester() {
    let (mut server, mut harness, test_data) = server_and_consensus().await;
    let cert1 = test_data.views[1].cert1.clone();
    harness.apply(test_data.views[1].cert1_input()).await;
    let id = cert1_id(&cert1);

    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        Some(RequestedCertificate::Certificate1(cert1.clone()))
    );
    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        None,
        "the requester was served already"
    );
    assert_eq!(
        server.serve(id, key(2), &harness.consensus),
        Some(RequestedCertificate::Certificate1(cert1))
    );
}

#[tokio::test]
async fn a_held_certificate2_is_served_once_to_each_requester() {
    let (mut server, mut harness, test_data) = server_and_consensus().await;
    let cert1 = test_data.views[1].cert1.clone();
    let cert2 = test_data.views[1].cert2.clone();
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;

    assert_eq!(
        server.serve(cert1_id(&cert1), key(1), &harness.consensus),
        Some(RequestedCertificate::Certificate1(cert1)),
    );
    assert_eq!(
        server.serve(cert2_id(&cert2), key(1), &harness.consensus),
        Some(RequestedCertificate::Certificate2(cert2.clone())),
        "a requester is served each certificate once"
    );
    assert_eq!(
        server.serve(cert2_id(&cert2), key(1), &harness.consensus),
        None,
        "the requester was served already"
    );
    assert_eq!(
        server.serve(cert2_id(&cert2), key(2), &harness.consensus),
        Some(RequestedCertificate::Certificate2(cert2))
    );
}

#[tokio::test]
async fn a_certificate_consensus_does_not_hold_is_not_served() {
    let (mut server, mut harness, test_data) = server_and_consensus().await;
    let cert1 = test_data.views[1].cert1.clone();
    let id = cert1_id(&cert1);

    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        None,
        "not held yet"
    );

    harness.apply(test_data.views[1].cert1_input()).await;
    let other_leaf = test_data.views[2].cert1.data.leaf_commit;
    let wrong_ids = [
        CertificateId {
            kind: CertificateKind::Certificate2,
            ..id
        },
        CertificateId {
            view: id.view + 1,
            ..id
        },
        CertificateId {
            epoch: id.epoch + 1,
            ..id
        },
        CertificateId {
            leaf_commit: other_leaf,
            ..id
        },
    ];
    for wrong in wrong_ids {
        assert_eq!(
            server.serve(wrong, key(1), &harness.consensus),
            None,
            "{wrong:?} names no certificate consensus holds"
        );
    }

    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        Some(RequestedCertificate::Certificate1(cert1)),
        "a request answered with nothing leaves the requester its turn"
    );
}

#[tokio::test]
async fn a_node_does_not_serve_itself() {
    let (mut server, mut harness, test_data) = server_and_consensus().await;
    let me = *harness.consensus.public_key();
    harness.apply(test_data.views[1].cert1_input()).await;

    assert_eq!(
        server.serve(cert1_id(&test_data.views[1].cert1), me, &harness.consensus),
        None
    );
}

#[tokio::test]
async fn a_requester_is_served_again_after_gc_past_the_view() {
    let (mut server, mut harness, test_data) = server_and_consensus().await;
    let cert1 = test_data.views[1].cert1.clone();
    harness.apply(test_data.views[1].cert1_input()).await;
    let id = cert1_id(&cert1);

    assert!(server.serve(id, key(1), &harness.consensus).is_some());
    server.gc(id.view);
    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        None,
        "gc keeps the answers of its own view"
    );
    server.gc(id.view + 1);
    assert_eq!(
        server.serve(id, key(1), &harness.consensus),
        Some(RequestedCertificate::Certificate1(cert1)),
        "consensus still holds the certificate"
    );
}

/// An honest node never announces two leaves for one certificate slot, so the
/// fetcher ignores an announcer's second leaf for it: no fetch, no wait, no ask.
#[tokio::test(start_paused = true)]
async fn a_second_leaf_an_announcer_notices_for_a_slot_is_ignored() {
    let a = id(CertificateKind::Certificate1, 5);
    let forked = over_another_leaf(a);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(forked, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    assert_eq!(
        next_within(&mut fetcher, never()).await,
        None,
        "the second leaf opened no fetch"
    );
    assert_eq!(
        fetcher.ask(&forked),
        None,
        "p1 does not announce the second leaf"
    );
    assert_eq!(fetcher.ask(&a), Some(key(1)), "p1 announces the first leaf");
}

/// Another announcer's notice of the second leaf counts, and opens its fetch.
#[tokio::test(start_paused = true)]
async fn another_announcer_of_the_second_leaf_is_asked() {
    let a = id(CertificateKind::Certificate1, 5);
    let forked = over_another_leaf(a);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(forked, key(1));
    fetcher.notice(forked, key(2));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a, forked]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&forked), Some(key(2)));

    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[forked]).await;
    assert_eq!(
        fetcher.ask(&forked),
        None,
        "p1 does not announce the second leaf"
    );
}

/// An announcer's second leaf for a slot is ignored also where another
/// announcer opened its fetch: it does not make the fetch due again.
#[tokio::test(start_paused = true)]
async fn a_second_leaf_does_not_reopen_a_fetch_every_announcer_was_asked_for() {
    let a = id(CertificateKind::Certificate1, 5);
    let forked = over_another_leaf(a);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(forked, key(2));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a, forked]).await;
    let asked = Instant::now();
    assert_eq!(fetcher.ask(&forked), Some(key(2)));
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[forked]).await;
    assert_eq!(fetcher.ask(&forked), None);

    fetcher.notice(forked, key(1));
    assert_eq!(
        next_within(&mut fetcher, never()).await,
        None,
        "p1 noticed another leaf for the slot first"
    );
    assert_eq!(fetcher.ask(&forked), None, "p1 is not an announcer");
}

/// A slot is a kind, view and epoch: an announcer's notices of other slots
/// each count, whatever leaf they name.
#[tokio::test(start_paused = true)]
async fn one_leaf_per_announcer_holds_for_each_slot_apart() {
    let a = id(CertificateKind::Certificate1, 5);
    let forked = over_another_leaf(a);
    let other_kind = CertificateId {
        kind: CertificateKind::Certificate2,
        ..forked
    };
    let other_view = CertificateId {
        view: a.view + 1,
        ..forked
    };
    let other_epoch = CertificateId {
        epoch: a.epoch + 1,
        ..forked
    };
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(forked, key(1));
    fetcher.notice(other_kind, key(1));
    fetcher.notice(other_view, key(1));
    fetcher.notice(other_epoch, key(1));
    let others = [other_kind, other_view, other_epoch];
    let mut due = vec![a];
    due.extend(others);
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &due).await;
    assert_eq!(
        next_within(&mut fetcher, never()).await,
        None,
        "only the second leaf of the first slot is ignored"
    );
    for other in others {
        assert_eq!(fetcher.ask(&other), Some(key(1)), "{other:?}");
    }
}

/// The first announcer asked is chosen at random, not the first that noticed.
///
/// Uniformly among three, the chance that one of them is never the first of
/// 200 fetches is at most 3 * (2/3)^200, about 2e-35.
#[tokio::test(start_paused = true)]
async fn the_announcer_asked_first_is_chosen_at_random() {
    const FETCHES: u64 = 200;
    let ids: Vec<_> = (1..=FETCHES)
        .map(|view| id(CertificateKind::Certificate1, view))
        .collect();
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    for a in &ids {
        for announcer in 1..=3 {
            fetcher.notice(*a, key(announcer));
        }
    }
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &ids).await;
    let asked_first: BTreeSet<_> = ids
        .iter()
        .map(|a| fetcher.ask(a).expect("an announcer is left"))
        .collect();
    assert_eq!(
        asked_first,
        BTreeSet::from([key(1), key(2), key(3)]),
        "each announcer is asked first for some fetch"
    );
}

/// A copy from the asked announcer is being checked when the wait for its
/// answer runs out. Postponing the fetch waits another answer timeout, and
/// asks no one.
#[tokio::test(start_paused = true)]
async fn a_fetch_postponed_when_due_is_due_again_an_answer_timeout_later() {
    let a = id(CertificateKind::Certificate1, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(a, key(2));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let asked = Instant::now();
    let first = fetcher.ask(&a).expect("an announcer is left");
    let other = if first == key(1) { key(2) } else { key(1) };
    assert_eq!(fetcher.response(&a, &first), Solicitation::Asked);
    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;

    let postponed = Instant::now();
    fetcher.postpone(&a);
    assert_due(&mut fetcher, postponed + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(
        fetcher.response(&a, &other),
        Solicitation::Unasked,
        "postponing asked no one"
    );
    let asked = Instant::now();
    assert_eq!(
        fetcher.ask(&a),
        Some(other),
        "the announcer not asked yet is asked"
    );

    assert_due(&mut fetcher, asked + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(fetcher.ask(&a), None, "every announcer was asked");
}

/// Postponing while the answer is awaited replaces that wait: the fetch is due
/// an answer timeout after the postponing, not after the ask.
#[tokio::test(start_paused = true)]
async fn a_fetch_postponed_while_an_answer_is_awaited_is_due_an_answer_timeout_later() {
    let a = id(CertificateKind::Certificate2, 5);
    let mut fetcher = CertificateFetcher::new(key(0));

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    fetcher.notice(a, key(2));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    let first = fetcher.ask(&a).expect("an announcer is left");
    let other = if first == key(1) { key(2) } else { key(1) };

    sleep(ANSWER_TIMEOUT / 2).await;
    let postponed = Instant::now();
    fetcher.postpone(&a);
    assert_due(&mut fetcher, postponed + ANSWER_TIMEOUT, &[a]).await;
    assert_eq!(
        fetcher.ask(&a),
        Some(other),
        "the announcer not asked yet is asked"
    );
}

#[tokio::test(start_paused = true)]
async fn postponing_a_fetch_the_fetcher_does_not_have_does_nothing() {
    let unknown = id(CertificateKind::Certificate1, 5);
    let a = id(CertificateKind::Certificate2, 6);
    let mut fetcher = CertificateFetcher::new(key(0));

    fetcher.postpone(&unknown);
    assert_eq!(
        next_within(&mut fetcher, never()).await,
        None,
        "a certificate never noticed is not waited for"
    );
    assert_eq!(fetcher.ask(&unknown), None);

    let noticed = Instant::now();
    fetcher.notice(a, key(1));
    assert_due(&mut fetcher, noticed + NOTICE_GRACE, &[a]).await;
    assert_eq!(fetcher.ask(&a), Some(key(1)));
    fetcher.obtained(&a);
    fetcher.postpone(&a);
    assert_eq!(
        next_within(&mut fetcher, never()).await,
        None,
        "an obtained certificate is not waited for"
    );
}

/// The id that names `cert`, field by field.
pub(super) fn cert1_id(cert: &Certificate1<TestTypes>) -> CertificateId<TestTypes> {
    CertificateId {
        kind: CertificateKind::Certificate1,
        view: cert.view_number(),
        epoch: cert.data.epoch.unwrap_or_else(EpochNumber::genesis),
        leaf_commit: cert.data.leaf_commit,
    }
}

/// The id that names `cert`, field by field.
pub(super) fn cert2_id(cert: &Certificate2<TestTypes>) -> CertificateId<TestTypes> {
    CertificateId {
        kind: CertificateKind::Certificate2,
        view: cert.view_number(),
        epoch: cert.data.epoch,
        leaf_commit: cert.data.leaf_commit,
    }
}

fn key(index: u64) -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], index).0
}

/// Longer than any wait of a fetch, for checks that one is never due.
fn never() -> Duration {
    NOTICE_GRACE + 3 * ANSWER_TIMEOUT
}

/// An id of a certificate at `view`, over a leaf of that view. The two kinds
/// at one view name the same leaf, as a view's two certificates do.
fn id(kind: CertificateKind, view: u64) -> CertificateId<TestTypes> {
    CertificateId {
        kind,
        view: ViewNumber::new(view),
        epoch: EpochNumber::genesis(),
        leaf_commit: Commitment::from_raw([view as u8; 32]),
    }
}

/// `id` over another leaf: the same kind, view and epoch, so the same slot.
fn over_another_leaf(id: CertificateId<TestTypes>) -> CertificateId<TestTypes> {
    CertificateId {
        leaf_commit: Commitment::from_raw([0xff; 32]),
        ..id
    }
}

/// What `next` yields within `within`, if anything.
async fn next_within(
    fetcher: &mut CertificateFetcher<TestTypes>,
    within: Duration,
) -> Option<CertificateId<TestTypes>> {
    timeout(within, fetcher.next()).await.ok().flatten()
}

/// Asserts that `next` yields nothing before `due`, and then exactly
/// `expected`, in any order.
async fn assert_due(
    fetcher: &mut CertificateFetcher<TestTypes>,
    due: Instant,
    expected: &[CertificateId<TestTypes>],
) {
    let early = due
        .saturating_duration_since(Instant::now())
        .saturating_sub(TICK);
    let before = next_within(fetcher, early).await;
    assert_eq!(before, None, "a fetch was due before its wait ran out");

    let mut yielded = BTreeSet::new();
    for _ in expected {
        match next_within(fetcher, 2 * TICK).await {
            Some(id) => yielded.insert(id),
            None => break,
        };
    }
    assert_eq!(
        yielded,
        expected.iter().copied().collect(),
        "the fetches due once the wait ran out"
    );
}

/// A node, its server, and the certificates of view 2 it can be given.
async fn server_and_consensus() -> (CertificateServer<TestTypes>, ConsensusHarness, TestData) {
    let harness = ConsensusHarness::new(0).await;
    let server = CertificateServer::new(*harness.consensus.public_key());
    (server, harness, TestData::new(3).await)
}
