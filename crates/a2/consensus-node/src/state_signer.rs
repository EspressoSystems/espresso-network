//! Signing the light client state of each decided block for the state relay server.
//!
//! The light client contract on L1 holds a recent finalized Espresso state, which a prover
//! updates with a proof that enough stake signed it. Every validator signs the state of each
//! decided block with its Schnorr key and sends the signature to the relay server, which collects
//! them for the prover. A lost signature is not sent again: the relay server takes the signatures
//! of a later block instead. The states of an epoch's last blocks, from its root on, are left out;
//! consensus signs those itself, in the state certificate of the epoch root.

use alloy::primitives::FixedBytes;
use espresso_types::{Header, SeqTypes};
use hotshot_contract_adapter::light_client::derive_signed_state_digest;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    light_client::{
        LCV3StateSignatureRequestBody, LightClientState, StakeTableState, StateKeyPair,
        StateSignKey, StateVerKey,
    },
    signature_key::SchnorrPubKey,
    stake_table::HSStakeTable,
    traits::{
        block_contents::BlockHeader,
        election::Membership as _,
        signature_key::{LCV2StateSignatureKey, LCV3StateSignatureKey, StakeTableEntryType},
    },
    utils::{is_ge_epoch_root, option_epoch_from_block_number},
};
use http_client::{Client, error::ClientErr};
use tokio::sync::broadcast;
use url::Url;
use vbs::version::StaticVersion;

/// The API version the relay server speaks.
type RelayApiVersion = StaticVersion<0, 1>;

/// The newest leaf of a decide, as far as signing goes.
#[derive(Clone, Debug)]
pub struct DecidedLeaf {
    pub header: Header,
    pub view: ViewNumber,
}

/// Signs the state of each decided block and sends the signature to the relay server.
pub struct StateSigner {
    sign_key: StateSignKey,
    ver_key: StateVerKey,
    relay: Client<ClientErr, RelayApiVersion>,
    membership: EpochMembershipCoordinator<SeqTypes>,
    epoch_height: u64,
    stake_table_capacity: usize,

    /// The stake table that signs the current states: its epoch, its commitment, and whether this
    /// node is in it.
    voting: Option<(Option<EpochNumber>, StakeTableState, bool)>,
}

impl StateSigner {
    pub fn new(
        sign_key: StateSignKey,
        relay: Url,
        membership: EpochMembershipCoordinator<SeqTypes>,
        epoch_height: u64,
        stake_table_capacity: usize,
    ) -> Self {
        let ver_key = StateKeyPair::from_sign_key(sign_key.clone()).ver_key();
        Self {
            sign_key,
            ver_key,
            relay: Client::new(relay),
            membership,
            epoch_height,
            stake_table_capacity,
            voting: None,
        }
    }

    /// Signs the decides received on `decided` until it closes. A signer that falls behind skips
    /// the oldest, since the relay server wants the newest.
    pub async fn run(mut self, mut decided: broadcast::Receiver<DecidedLeaf>) {
        loop {
            match decided.recv().await {
                Ok(leaf) => self.sign(&leaf).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "the state signer fell behind")
                },
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    async fn sign(&mut self, leaf: &DecidedLeaf) {
        match self.request(leaf) {
            Ok(Some(body)) => {
                let height = body.state.block_height;
                let sent = match self.relay.post::<()>("api/state").body_binary(&body) {
                    Ok(request) => request.send().await.map_err(|err| format!("{err:?}")),
                    Err(err) => Err(format!("{err:?}")),
                };
                if let Err(err) = sent {
                    tracing::warn!(height, "sending the state signature failed: {err}");
                }
            },
            Ok(None) => {},
            Err(err) => tracing::warn!(
                height = leaf.header.height(),
                "cannot sign the light client state: {err:#}"
            ),
        }
    }

    /// The signed state of `leaf`, or `None` if this node does not sign it.
    pub fn request(
        &mut self,
        leaf: &DecidedLeaf,
    ) -> anyhow::Result<Option<LCV3StateSignatureRequestBody>> {
        let state = leaf.header.get_light_client_state(leaf.view)?;
        let height = state.block_height;
        // Consensus signs these, in the state certificate of the epoch root.
        if is_ge_epoch_root(height, self.epoch_height) {
            return Ok(None);
        }
        let epoch = option_epoch_from_block_number(true, height, self.epoch_height);
        let (stake_table_state, in_stake_table) = self.voting_stake_table(epoch)?;
        if !in_stake_table {
            return Ok(None);
        }
        let auth_root = leaf.header.auth_root()?;
        Ok(Some(self.signed(state, stake_table_state, auth_root)?))
    }

    /// The commitment of the stake table that signs the states of `epoch`, and whether this node
    /// is in it.
    fn voting_stake_table(
        &mut self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<(StakeTableState, bool)> {
        if let Some((held, state, in_it)) = &self.voting
            && *held == epoch
        {
            return Ok((*state, *in_it));
        }
        let table = match epoch {
            // States from before epochs are signed by the genesis stake table.
            None => {
                let genesis = self.membership.membership().genesis_stake_tables();
                HSStakeTable::from_iter(genesis.stake_table())
            },
            Some(epoch) => {
                let membership = self
                    .membership
                    .stake_table_for_epoch(epoch)
                    .map_err(|err| anyhow::anyhow!("no stake table of epoch {epoch}: {err}"))?;
                HSStakeTable::from_iter(membership.stake_table())
            },
        };
        let state = table.commitment(self.stake_table_capacity)?;
        let in_it = table.0.iter().any(|peer| {
            peer.state_ver_key == self.ver_key && !peer.stake_table_entry.stake().is_zero()
        });
        self.voting = Some((epoch, state, in_it));
        Ok((state, in_it))
    }

    fn signed(
        &self,
        state: LightClientState,
        next_stake: StakeTableState,
        auth_root: FixedBytes<32>,
    ) -> anyhow::Result<LCV3StateSignatureRequestBody> {
        let digest = derive_signed_state_digest(&state, &next_stake, &auth_root);
        let signature =
            <SchnorrPubKey as LCV3StateSignatureKey>::sign_state(&self.sign_key, digest)?;
        let v2_signature = <SchnorrPubKey as LCV2StateSignatureKey>::sign_state(
            &self.sign_key,
            &state,
            &next_stake,
        )?;
        Ok(LCV3StateSignatureRequestBody {
            key: self.ver_key.clone(),
            state,
            next_stake,
            signature,
            v2_signature,
            auth_root,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
