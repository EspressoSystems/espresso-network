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

/// The error of signing with `T`'s consensus key.
pub type SignError<T> = <<T as NodeType>::SignatureKey as SignatureKey>::SignError;

/// Why this node cannot sign with both its keys in an epoch.
#[derive(Debug, thiserror::Error)]
pub enum DualSignError<T: NodeType> {
    #[error("the private key does not hold both an SLH-DSA and an Ed448 secret")]
    NoSlhDsaSecret,
    #[error("the stake table of epoch {0} is not in memory")]
    NoStakeTable(EpochNumber),
    #[error("no SLH-DSA and Ed448 key pair is registered for this node in epoch {0}")]
    NotRegistered(EpochNumber),
    #[error(
        "this node's SLH-DSA and Ed448 keys differ from the pair registered for it in epoch {0}"
    )]
    KeyMismatch(EpochNumber),
    #[error(transparent)]
    Key(SignError<T>),
}

/// Holds this node's consensus private key and signs consensus messages with it.
///
/// A message is signed with the scheme of the keys in its epoch's stake table,
/// and the node's key for the message is its key of that scheme. A message that
/// needs both takes them from one [`Signer::for_epoch`], so they cannot disagree.
#[derive(Clone)]
pub struct Signer<T: NodeType> {
    private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
    /// The BLS public key of `private_key`, which every private key gives.
    bls_key: T::SignatureKey,
    /// The post-quantum public key of `private_key`, if it holds an SLH-DSA and an Ed448 secret.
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

    /// This node's signer for a message of `epoch`, or of no epoch (`None`),
    /// bound to the scheme [`Signer::scheme`] gives for the epoch now.
    pub fn for_epoch(&self, epoch: Option<EpochNumber>) -> EpochSigner<'_, T> {
        EpochSigner {
            signer: self,
            scheme: self.scheme(epoch),
        }
    }

    /// Signs `data` for a message of `epoch`, or of no epoch (`None`) for a
    /// message from before epochs existed, with the scheme of that epoch's
    /// stake table.
    ///
    /// # Errors
    /// If the key cannot sign `data` with that scheme.
    pub fn sign(
        &self,
        epoch: Option<EpochNumber>,
        data: &[u8],
    ) -> Result<Signature<T>, SignError<T>> {
        self.for_epoch(epoch).sign(data)
    }

    /// Signs `data` as [`Signer::sign`] does in a BLS epoch, and gives the placeholder of
    /// [`SignatureKey::placeholder_signature`] in an SLH-DSA epoch, where stored records carry no
    /// signature. It needs no SLH-DSA secret.
    ///
    /// # Errors
    /// If the key cannot sign `data` in a BLS epoch.
    pub fn sign_or_placeholder(
        &self,
        epoch: Option<EpochNumber>,
        data: &[u8],
    ) -> Result<Signature<T>, SignError<T>> {
        self.for_epoch(epoch).sign_or_placeholder(data)
    }

    /// This node's public key for a message of `epoch`, or of no epoch (`None`):
    /// its key of the scheme of that epoch's stake table, or the BLS key when
    /// the private key holds no secret of that scheme.
    ///
    /// It is the key that checks what [`Signer::sign`] signs for the same epoch,
    /// unless the scheme changes between the two calls; see [`Signer::for_epoch`].
    pub fn id(&self, epoch: Option<EpochNumber>) -> &T::SignatureKey {
        self.for_epoch(epoch).id()
    }

    /// Signs `data` with both the BLS and the SLH-DSA secret, for a vote of
    /// `epoch` for an upgrade to the signing version.
    ///
    /// It first checks, as [`Signer::check_dual_key`] does, that the node's
    /// SLH-DSA key is the one registered for it in `epoch`.
    ///
    /// # Errors
    /// If that check fails, or the key cannot sign `data`.
    pub fn sign_dual(
        &self,
        epoch: EpochNumber,
        data: &[u8],
    ) -> Result<Signature<T>, DualSignError<T>> {
        self.check_dual_key(epoch)?;
        T::SignatureKey::sign_dual(&self.private_key, data).map_err(DualSignError::Key)
    }

    /// Checks that this node can sign with both its keys in `epoch`: its
    /// private key holds an SLH-DSA and an Ed448 secret, and their public keys are
    /// the pair registered for the node's BLS key in the epoch's stake table. The
    /// vote signs with the SLH-DSA secret alone, but a node without the registered
    /// Ed448 secret could not sign after the switch. It reads memory only.
    ///
    /// # Errors
    /// Names the check that failed.
    pub fn check_dual_key(&self, epoch: EpochNumber) -> Result<(), DualSignError<T>> {
        let slh_dsa_key = self
            .slh_dsa_key
            .as_ref()
            .ok_or(DualSignError::NoSlhDsaSecret)?;
        let membership = self
            .memberships
            .epoch_membership(epoch)
            .ok_or(DualSignError::NoStakeTable(epoch))?;
        match membership.registered_slh_dsa_key(&self.bls_key) {
            Some(registered) if registered == *slh_dsa_key => Ok(()),
            Some(_) => Err(DualSignError::KeyMismatch(epoch)),
            None => Err(DualSignError::NotRegistered(epoch)),
        }
    }

    /// The scheme [`Signer::sign`] signs a message of `epoch` with: that of the
    /// stake table of `epoch`, or of the genesis stake table for no epoch. It
    /// reads memory only, so it never starts a catchup.
    ///
    /// An epoch whose stake table is not in memory signs with SLH-DSA from the
    /// membership's first SLH-DSA epoch on, as the switch has no way back, and
    /// with BLS below it or when the membership knows no SLH-DSA epoch.
    pub fn scheme(&self, epoch: Option<EpochNumber>) -> SchemeId {
        let Some(epoch) = epoch else {
            let genesis = self.memberships.membership().genesis_stake_tables();
            return stake_table_scheme(genesis.stake_table());
        };
        if let Some(membership) = self.memberships.epoch_membership(epoch) {
            return membership.signature_scheme();
        }
        match self.memberships.membership().first_slh_dsa_epoch() {
            Some(first) if first <= epoch => SchemeId::SlhDsa,
            _ => SchemeId::Bls,
        }
    }
}

/// A [`Signer`] bound to one scheme, read once by [`Signer::for_epoch`].
pub struct EpochSigner<'a, T: NodeType> {
    signer: &'a Signer<T>,
    scheme: SchemeId,
}

impl<'a, T: NodeType> EpochSigner<'a, T> {
    /// The scheme this signer is bound to.
    pub fn scheme(&self) -> SchemeId {
        self.scheme
    }

    /// This node's public key of the bound scheme, or its BLS key when the
    /// private key holds no secret of that scheme.
    pub fn id(&self) -> &'a T::SignatureKey {
        match self.scheme {
            SchemeId::SlhDsa => self
                .signer
                .slh_dsa_key
                .as_ref()
                .unwrap_or(&self.signer.bls_key),
            SchemeId::Bls => &self.signer.bls_key,
        }
    }

    /// Signs `data` with the bound scheme.
    ///
    /// # Errors
    /// If the key cannot sign `data` with that scheme.
    pub fn sign(&self, data: &[u8]) -> Result<Signature<T>, SignError<T>> {
        T::SignatureKey::sign(&self.signer.private_key, data, self.scheme)
    }

    /// Signs `data` with BLS when that is the bound scheme, and gives the
    /// placeholder of [`SignatureKey::placeholder_signature`] for SLH-DSA.
    ///
    /// # Errors
    /// If the key cannot sign `data` with BLS.
    pub fn sign_or_placeholder(&self, data: &[u8]) -> Result<Signature<T>, SignError<T>> {
        match self.scheme {
            SchemeId::SlhDsa => Ok(T::SignatureKey::placeholder_signature()),
            SchemeId::Bls => self.sign(data),
        }
    }
}

impl<T: NodeType> fmt::Debug for Signer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").finish_non_exhaustive()
    }
}
