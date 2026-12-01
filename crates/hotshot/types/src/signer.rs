//! Signs consensus messages with this node's private key.

use std::fmt;

use crate::{
    epoch_membership::EpochMembership,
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
}

impl<T: NodeType> Signer<T> {
    pub fn new(private_key: <T::SignatureKey as SignatureKey>::PrivateKey) -> Self {
        Self { private_key }
    }

    /// Signs `data` for a message of the epoch that `membership` belongs to.
    ///
    /// # Errors
    /// If the key cannot sign `data`.
    pub fn sign(
        &self,
        membership: &EpochMembership<T>,
        data: &[u8],
    ) -> Result<Signature<T>, SignError<T>> {
        // Every epoch signs with the one scheme there is, so the membership
        // does not change the signature yet.
        let _ = membership;
        T::SignatureKey::sign(&self.private_key, data)
    }

    /// Signs `data` for a record or request that no epoch membership covers: a
    /// record made before the first epoch, or a request sent while the node has
    /// no stake table for its current epoch.
    ///
    /// # Errors
    /// If the key cannot sign `data`.
    pub fn sign_without_membership(&self, data: &[u8]) -> Result<Signature<T>, SignError<T>> {
        T::SignatureKey::sign(&self.private_key, data)
    }
}

impl<T: NodeType> fmt::Debug for Signer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").finish_non_exhaustive()
    }
}
