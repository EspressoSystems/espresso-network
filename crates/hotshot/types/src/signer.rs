//! Signs consensus messages with this node's private key.

use std::fmt;

use crate::{
    data::EpochNumber,
    epoch_membership::{EpochMembershipCoordinator, stake_table_scheme},
    traits::{
        election::Membership,
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey},
    },
};

/// A signature made with `T`'s consensus key.
pub type Signature<T> = <<T as NodeType>::SignatureKey as SignatureKey>::PureAssembledSignatureType;

/// Why a [`Signer`] could not sign.
#[derive(Debug, thiserror::Error)]
pub enum SignError<T: NodeType> {
    /// The stake table of the message's epoch is not in memory, and the epoch
    /// is below the first SLH-DSA epoch the membership knows, or it knows none.
    #[error("no stake table in memory for epoch {0}")]
    NoStakeTable(EpochNumber),
    /// The key could not sign.
    #[error("the key could not sign: {0}")]
    Key(<T::SignatureKey as SignatureKey>::SignError),
}

/// Holds this node's consensus private key and signs consensus messages with it.
///
/// A message is signed with the scheme of the keys in its epoch's stake table,
/// and the node's key for the message is its key of that scheme.
#[derive(Clone)]
pub struct Signer<T: NodeType> {
    private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
    /// The BLS public key of `private_key`, which every private key gives.
    bls_key: T::SignatureKey,
    /// The SLH-DSA public key of `private_key`, if it holds an SLH-DSA secret.
    slh_dsa_key: Option<T::SignatureKey>,
    /// Where the stake table of a message's epoch is found.
    memberships: EpochMembershipCoordinator<T>,
}

impl<T: NodeType> Signer<T> {
    pub fn new(
        private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
        memberships: EpochMembershipCoordinator<T>,
    ) -> Self {
        Self {
            bls_key: T::SignatureKey::from_private(&private_key),
            slh_dsa_key: T::SignatureKey::from_private_for(&private_key, SchemeId::SlhDsa),
            private_key,
            memberships,
        }
    }

    /// Signs `data` for a message of `epoch`, or of no epoch (`None`) for a
    /// message from before epochs existed, with the scheme of that epoch's
    /// stake table.
    ///
    /// # Errors
    /// If the scheme of `epoch` is not known (see [`Signer::id`]), or the key
    /// cannot sign `data`.
    pub fn sign(
        &self,
        epoch: Option<EpochNumber>,
        data: &[u8],
    ) -> Result<Signature<T>, SignError<T>> {
        let scheme = self.scheme(epoch)?;
        T::SignatureKey::sign(&self.private_key, data, scheme).map_err(SignError::Key)
    }

    /// This node's public key for a message of `epoch`, or of no epoch (`None`):
    /// its key of the scheme of that epoch's stake table. That is the BLS key
    /// when the private key holds no secret of that scheme.
    ///
    /// For an epoch whose stake table is not in memory, the scheme is SLH-DSA
    /// from the membership's first SLH-DSA epoch on, as the switch has no way
    /// back. Below that epoch, or when the membership knows none, the scheme is
    /// not known and the key is the BLS key.
    ///
    /// It is the key that checks what [`Signer::sign`] signs for the same epoch.
    pub fn id(&self, epoch: Option<EpochNumber>) -> &T::SignatureKey {
        match self.scheme(epoch) {
            Ok(SchemeId::SlhDsa) => self.slh_dsa_key.as_ref().unwrap_or(&self.bls_key),
            Ok(SchemeId::Bls) | Err(_) => &self.bls_key,
        }
    }

    /// The scheme of the stake table of `epoch`, or of the genesis stake table
    /// for no epoch. It reads memory only, so it never starts a catchup.
    fn scheme(&self, epoch: Option<EpochNumber>) -> Result<SchemeId, SignError<T>> {
        let Some(epoch) = epoch else {
            let genesis = self.memberships.membership().genesis_stake_tables();
            return Ok(stake_table_scheme(genesis.stake_table()));
        };
        if let Some(membership) = self.memberships.epoch_membership(epoch) {
            return Ok(membership.signature_scheme());
        }
        match self.memberships.membership().first_slh_dsa_epoch() {
            Some(first) if first <= epoch => Ok(SchemeId::SlhDsa),
            _ => Err(SignError::NoStakeTable(epoch)),
        }
    }
}

impl<T: NodeType> fmt::Debug for Signer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").finish_non_exhaustive()
    }
}
