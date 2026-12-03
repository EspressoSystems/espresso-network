//! Signs consensus messages with this node's private key.

use std::fmt;

use crate::{
    data::EpochNumber,
    epoch_membership::EpochMembershipCoordinator,
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};

/// A signature made with `T`'s consensus key.
pub type Signature<T> = <<T as NodeType>::SignatureKey as SignatureKey>::PureAssembledSignatureType;

/// The error of signing with `T`'s consensus key.
pub type SignError<T> = <<T as NodeType>::SignatureKey as SignatureKey>::SignError;

/// Holds this node's consensus private key and signs consensus messages with it.
///
/// A message is signed for the epoch it belongs to. The signature scheme can then
/// follow the keys of that epoch's stake table once more than one scheme exists.
#[derive(Clone)]
pub struct Signer<T: NodeType> {
    private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
    /// The public key of `private_key`.
    public_key: T::SignatureKey,
    /// Where the stake table of a message's epoch is found. Nothing reads it
    /// until the scheme follows that stake table.
    #[allow(dead_code)]
    memberships: EpochMembershipCoordinator<T>,
}

impl<T: NodeType> Signer<T> {
    pub fn new(
        private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
        memberships: EpochMembershipCoordinator<T>,
    ) -> Self {
        Self {
            public_key: T::SignatureKey::from_private(&private_key),
            private_key,
            memberships,
        }
    }

    /// Signs `data` for a message of `epoch`, or of no epoch (`None`) for a
    /// message from before epochs existed.
    ///
    /// # Errors
    /// If the key cannot sign `data`.
    pub fn sign(
        &self,
        epoch: Option<EpochNumber>,
        data: &[u8],
    ) -> Result<Signature<T>, SignError<T>> {
        // Every epoch signs with the one scheme there is, so the epoch does not
        // change the signature yet.
        let _ = epoch;
        T::SignatureKey::sign(&self.private_key, data)
    }

    /// This node's public key for a message of `epoch`, or of no epoch (`None`).
    ///
    /// It is the key that checks what [`Signer::sign`] signs for the same epoch.
    pub fn id(&self, epoch: Option<EpochNumber>) -> &T::SignatureKey {
        // Every epoch uses the one scheme there is, so the epoch does not change
        // the key yet.
        let _ = epoch;
        &self.public_key
    }
}

impl<T: NodeType> fmt::Debug for Signer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").finish_non_exhaustive()
    }
}
