use std::sync::Arc;

use consensus_store::mem::MemStore;
use espresso_types::{Leaf2, NodeState, SeqTypes, ValidatedState};
use hotshot_types::{
    data::ViewNumber, simple_certificate::QuorumCertificate2, traits::states::ValidatedState as _,
};
use membership::MembershipStore;
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use super::{initializer, restored};
use crate::store::{Anchor, Loaded};

/// A store that held nothing starts from genesis, with nothing restored.
#[tokio::test]
async fn starts_from_genesis_with_an_empty_store() {
    let (initializer, restored) = initialize(loaded(None)).await.unwrap();

    assert_eq!(initializer.anchor_leaf().height(), 0);
    assert_eq!(initializer.high_qc().view_number, ViewNumber::genesis());
    assert_eq!(restored.start_view, ViewNumber::genesis());
    assert_eq!(restored.acted_view, ViewNumber::genesis());
    assert!(restored.locked_qc.is_none());
    assert!(restored.anchor_cert2.is_none());
}

/// A node resumes from its stored anchor in the view it stopped in. Its lock goes to `Restored`,
/// which may give it up, and not to the initializer's high QC, which the coordinator locks.
#[tokio::test]
async fn resumes_from_the_stored_anchor_with_its_certificate_as_high_qc() {
    let (leaf, cert1) = genesis().await;
    let mut lock = cert1.clone();
    lock.view_number = ViewNumber::new(3);
    let mut loaded = loaded(Some(Anchor {
        leaf: leaf.clone(),
        cert1: cert1.clone(),
        cert2: None,
    }));
    loaded.locked_qc = Some(lock.clone());
    loaded.restart_view = Some(ViewNumber::new(7));
    loaded.acted_view = Some(ViewNumber::new(6));

    let (initializer, restored) = initialize(loaded).await.unwrap();

    assert_eq!(*initializer.anchor_leaf(), leaf);
    assert_eq!(*initializer.high_qc(), cert1);
    assert_eq!(restored.locked_qc, Some(lock));
    assert_eq!(initializer.start_view(), ViewNumber::new(7));
    assert_eq!(restored.start_view, ViewNumber::new(7));
    assert_eq!(restored.acted_view, ViewNumber::new(6));
}

/// An anchor whose certificate is of another view is not resumed from.
#[tokio::test]
async fn refuses_an_anchor_certified_in_another_view() {
    let (leaf, mut cert1) = genesis().await;
    cert1.view_number = ViewNumber::new(5);
    let loaded = loaded(Some(Anchor {
        leaf,
        cert1,
        cert2: None,
    }));

    let Err(err) = initialize(loaded).await else {
        panic!("resumed from an anchor certified in another view");
    };
    assert!(err.to_string().contains("certificate of view 5"), "{err:#}");
}

async fn initialize(
    loaded: Loaded<SeqTypes>,
) -> anyhow::Result<(
    hotshot_types::initializer::HotShotInitializer<SeqTypes>,
    hotshot_new_protocol::coordinator::restored::Restored<SeqTypes>,
)> {
    let state = NodeState::mock();
    let coordinator = state.coordinator.clone();
    let membership = MembershipStore::kv(Arc::new(MemStore::new()));
    let initializer = initializer(state, upgrade(), &loaded, &membership).await?;
    let restored = restored(loaded, &initializer, &coordinator);
    Ok((initializer, restored))
}

/// The genesis leaf and certificate of the mock node state.
async fn genesis() -> (Leaf2, QuorumCertificate2<SeqTypes>) {
    let state = NodeState::mock();
    let genesis_state = ValidatedState::genesis(&state).0;
    let leaf = Leaf2::genesis(&genesis_state, &state, upgrade().base).await;
    let cert1 = QuorumCertificate2::genesis(&genesis_state, &state, upgrade()).await;
    (leaf, cert1)
}

fn upgrade() -> Upgrade {
    Upgrade::trivial(NEW_PROTOCOL_VERSION)
}

fn loaded(anchor: Option<Anchor<SeqTypes>>) -> Loaded<SeqTypes> {
    Loaded {
        proposals: Vec::new(),
        locked_qc: None,
        earlier_locks: Vec::new(),
        boundary_qc: None,
        acted_view: None,
        restart_view: None,
        upgrade_cert: None,
        state_cert: None,
        anchor,
        service_records: Vec::new(),
        stored_payloads: Vec::new(),
    }
}
