use std::future::Future;

use data_source::DataSource;
use derive_more::derive::Deref;
use espresso_types::{PubKey, traits::SequencerPersistence};
use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    traits::signature_key::{SchemeId, SignatureKey},
};
use network::Sender;
use recipient_source::RecipientSource;
use request::{Request, Response};
use request_response::{RequestError, RequestResponse, RequestResponseConfig, network::Received};
use tokio::sync::mpsc::Receiver;

pub mod catchup;
pub mod data_source;
pub mod network;
pub mod recipient_source;
pub mod request;

/// A concrete type wrapper around `RequestResponse`. We need this so that we can implement
/// local traits like `StateCatchup`. It also helps with readability.
#[derive(Clone, Deref)]
pub struct RequestResponseProtocol<P: SequencerPersistence> {
    #[deref]
    #[allow(clippy::type_complexity)]
    /// The actual inner request response protocol
    inner: RequestResponse<
        Sender,
        Receiver<Received<PubKey>>,
        Request,
        RecipientSource<P>,
        DataSource<P>,
        PubKey,
    >,

    /// The configuration we used for the above inner protocol. This is nice to have for
    /// estimating when we should make another request
    config: RequestResponseConfig,

    /// The public key of this node
    public_key: PubKey,
    /// The private key of this node
    private_key: ConsensusPrivKey,
    /// Tells which of this node's keys its requests are named by
    recipient_source: RecipientSource<P>,
}

impl<P: SequencerPersistence> RequestResponseProtocol<P> {
    /// Create a new RequestResponseProtocol from the inner
    pub fn new(
        // The configuration for the protocol
        config: RequestResponseConfig,
        // The network sender that [`RequestResponseProtocol`] will use to send messages
        sender: Sender,
        // The network receiver that [`RequestResponseProtocol`] will use to receive messages
        receiver: Receiver<Received<PubKey>>,
        // The recipient source that [`RequestResponseProtocol`] will use to get the recipients
        // that a specific message should expect responses from
        recipient_source: RecipientSource<P>,
        // The [response] data source that [`RequestResponseProtocol`] will use to derive the
        // response data for a specific request
        data_source: DataSource<P>,
        // The public key of this node
        public_key: PubKey,
        // The private key of this node
        private_key: ConsensusPrivKey,
    ) -> Self {
        Self {
            inner: RequestResponse::new(
                config.clone(),
                sender,
                receiver,
                recipient_source.clone(),
                data_source,
            ),
            config,
            public_key,
            private_key,
            recipient_source,
        }
    }
}

impl<P: SequencerPersistence> RequestResponseProtocol<P> {
    pub async fn request_indefinitely<F, Fut, O>(
        &self,
        // The request to make
        request: Request,
        // The response validation function
        response_validation_fn: F,
    ) -> std::result::Result<O, RequestError>
    where
        F: Fn(&Request, Response) -> Fut + Send + Sync + 'static + Clone,
        Fut: Future<Output = anyhow::Result<O>> + Send + Sync + 'static,
        O: Send + Sync + 'static + Clone,
    {
        // Name each attempt by this node's key of the scheme its responders' stake table uses
        // now, which is the key their peer maps hold for this node; a request that outlives the
        // key switch then changes its name with it
        self.inner
            .request_indefinitely(
                || async {
                    request_key(
                        &self.public_key,
                        &self.private_key,
                        self.recipient_source.request_scheme().await,
                    )
                },
                &self.private_key,
                self.config.incoming_request_ttl,
                request,
                response_validation_fn,
            )
            .await
    }
}

/// This node's key for a request of `scheme`: its post-quantum key (SLH-DSA and Ed448) when the
/// scheme is the post-quantum one and `private_key` holds both secrets, and its BLS key
/// `public_key` otherwise.
pub(crate) fn request_key(
    public_key: &PubKey,
    private_key: &ConsensusPrivKey,
    scheme: SchemeId,
) -> PubKey {
    PubKey::from_private_for(private_key, scheme).unwrap_or(*public_key)
}

#[cfg(test)]
mod tests {
    use hotshot_types::{
        ed448::Ed448PrivKey, slh_dsa::SlhDsaPrivKey, traits::signature_key::SignatureKey,
    };

    use super::*;

    /// This node's BLS key, and a private key that holds an SLH-DSA and an Ed448 secret beside the
    /// BLS one.
    fn dual_keys() -> (PubKey, ConsensusPrivKey) {
        let (public_key, bls_only) = PubKey::generated_from_seed_indexed([0; 32], 1);
        let slh_dsa = SlhDsaPrivKey::from_seed(&[5; 48]).expect("a seed of the right length");
        let ed448 = Ed448PrivKey::try_from(&[5; Ed448PrivKey::LEN][..])
            .expect("a secret of the right length");
        (
            public_key,
            ConsensusPrivKey::new(bls_only.bls().clone(), Some(slh_dsa)).with_ed448(Some(ed448)),
        )
    }

    /// This node's BLS key, and a private key that holds no SLH-DSA secret.
    fn bls_only_keys() -> (PubKey, ConsensusPrivKey) {
        PubKey::generated_from_seed_indexed([0; 32], 1)
    }

    #[test]
    fn request_key_for_slh_dsa_is_the_slh_dsa_key_of_the_private_key() {
        let (public_key, private_key) = dual_keys();
        let slh_dsa_key = PubKey::from_private_for(&private_key, SchemeId::SlhDsa).unwrap();
        assert_ne!(slh_dsa_key, public_key, "setup: the node has two keys");

        assert_eq!(
            request_key(&public_key, &private_key, SchemeId::SlhDsa),
            slh_dsa_key
        );
    }

    /// A node without an SLH-DSA secret names its requests by its BLS key.
    #[test]
    fn request_key_for_slh_dsa_without_an_slh_dsa_secret_is_the_bls_key() {
        let (public_key, private_key) = bls_only_keys();

        assert_eq!(
            request_key(&public_key, &private_key, SchemeId::SlhDsa),
            public_key
        );
    }

    #[test]
    fn request_key_for_bls_is_the_bls_key() {
        for (public_key, private_key) in [dual_keys(), bls_only_keys()] {
            assert_eq!(
                request_key(&public_key, &private_key, SchemeId::Bls),
                public_key
            );
        }
    }
}
