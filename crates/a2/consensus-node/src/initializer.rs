//! Where consensus begins: from what the consensus store holds, or from genesis.

use std::{cmp::max, collections::BTreeMap, sync::Arc};

use anyhow::{Context, ensure};
use espresso_types::{Leaf2, NodeState, SeqTypes, ValidatedState};
use hotshot_new_protocol::coordinator::restored::Restored;
use hotshot_types::{
    data::ViewNumber, epoch_membership::EpochMembershipCoordinator,
    initializer::HotShotInitializer, simple_certificate::QuorumCertificate2,
    traits::states::ValidatedState as _,
};
use membership::MembershipStore;
use versions::Upgrade;

use crate::store::Loaded;

/// The initializer of a node with node state `state`, resuming from `loaded`, what its consensus
/// store held when it was opened, or starting from genesis if the store held no decided leaf.
///
/// The anchor's state is the genesis state at genesis, and otherwise only what the anchor's
/// header commits to: catchup fetches the rest when it is needed.
///
/// The initializer's high QC is the anchor's certificate, not the latest lock: the coordinator
/// locks it, and takes the locks from [`restored`], of which it gives up those whose payloads no
/// store acknowledged.
pub async fn initializer(
    state: NodeState,
    upgrade: Upgrade,
    loaded: &Loaded<SeqTypes>,
    membership: &MembershipStore,
) -> anyhow::Result<HotShotInitializer<SeqTypes>> {
    let epoch_height = state.epoch_height.unwrap_or_default();
    let genesis_state = ValidatedState::genesis(&state).0;
    let (leaf, cert1) = match &loaded.anchor {
        Some(anchor) => {
            ensure!(
                anchor.leaf.view_number() == anchor.cert1.view_number,
                "the stored anchor is of view {}, but its certificate of view {}",
                anchor.leaf.view_number(),
                anchor.cert1.view_number
            );
            tracing::info!(
                height = anchor.leaf.height(),
                view = %anchor.leaf.view_number(),
                "resuming from the stored anchor"
            );
            (anchor.leaf.clone(), anchor.cert1.clone())
        },
        None => {
            tracing::info!("starting from genesis");
            let leaf = Leaf2::genesis(&genesis_state, &state, upgrade.base).await;
            let cert1 = QuorumCertificate2::genesis(&genesis_state, &state, upgrade).await;
            (leaf, cert1)
        },
    };
    let validated_state = if leaf.height() == 0 {
        genesis_state
    } else {
        ValidatedState::from_header(leaf.block_header())
    };
    // Never earlier than the anchor, so that catchup does not start before it.
    let start_view = max(
        loaded.restart_view.unwrap_or_else(ViewNumber::genesis),
        leaf.view_number(),
    );
    let start_epoch_info = membership
        .start_epoch_info()
        .await
        .context("reading the stored DRB results")?;
    // The coordinator takes the proposals from `restored`, so the initializer holds none.
    Ok(HotShotInitializer::load(
        state,
        epoch_height,
        start_epoch_info,
        (leaf, Some(Arc::new(validated_state))),
        start_view,
        cert1,
        loaded.acted_view.unwrap_or_else(ViewNumber::genesis),
        BTreeMap::new(),
        loaded.upgrade_cert.clone(),
        loaded.state_cert.clone(),
    ))
}

/// The restart input of a node resuming from `loaded` with `initializer`.
///
/// Whether a peer accepts a stored proposal depends on the leader of its view, which needs the
/// epoch's DRB result, so `membership` must hold the stored DRB results already.
pub fn restored(
    loaded: Loaded<SeqTypes>,
    initializer: &HotShotInitializer<SeqTypes>,
    membership: &EpochMembershipCoordinator<SeqTypes>,
) -> Restored<SeqTypes> {
    let (proposals, unservable) = Restored::split_servable(membership, loaded.proposals);
    Restored {
        proposals,
        unservable,
        locked_qc: loaded.locked_qc,
        earlier_locks: loaded.earlier_locks,
        boundary_qc: loaded.boundary_qc,
        anchor_cert2: loaded.anchor.and_then(|anchor| anchor.cert2),
        start_view: initializer.start_view(),
        acted_view: initializer.last_actioned_view(),
        state_cert: loaded.state_cert,
        stored_payloads: loaded.stored_payloads,
        service_records: loaded.service_records,
    }
}

#[cfg(test)]
mod tests;
