//! This file contains the [`Sender`] and [`Receiver`] traits. These traits are **used** by the
//! [`RequestResponseProtocol`] to send and receive messages from a network or other source.
//!
//! There is no blanket implementation of [`Receiver`] for a network, because both HS and the
//! confirmation layer will receive messages from a single point and _then_ decide what to do
//! with them (as opposed to having some sort of filtering mechanism). So for [`Receiver`] I've
//! done a blanket implementation for channels that send [`Vec<u8>`]s.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use hotshot_types::traits::signature_key::SignatureKey;
use tokio::sync::mpsc;

/// A type alias for a shareable byte array
pub type Bytes = Arc<Vec<u8>>;

/// The [`Sender`] trait is used to allow the [`RequestResponseProtocol`] to send messages to a specific recipient
#[async_trait]
pub trait Sender<K: SignatureKey + 'static>: Send + Sync + 'static + Clone {
    /// Send a message to a specific recipient
    async fn send_direct_message(&self, message: &Bytes, recipient: K) -> Result<()>;
}

/// A message as the network delivered it, with the keys that the receiver's peer map binds to
/// the message's transport source. The network authenticated that source, so these keys, and
/// not a key the message names, say who sent it.
#[derive(Clone, Debug)]
pub struct Received<K> {
    /// The keys the receiver's peer map holds for the transport source of the message
    pub source_keys: Vec<K>,
    /// The message
    pub bytes: Bytes,
}

/// The [`Receiver`] trait is used to allow the [`RequestResponseProtocol`] to receive messages from a network
/// or other source.
#[async_trait]
pub trait Receiver<K>: Send + Sync + 'static {
    /// Receive a message. Returning an error here means the receiver will _NEVER_ receive any more messages
    async fn receive_message(&mut self) -> Result<Received<K>>;
}

/// An implementation of the [`Receiver`] trait for the [`mpsc::Receiver`] type. Allows us to send messages
/// to a channel and have the protocol receive them.
#[async_trait]
impl<K: Send + 'static> Receiver<K> for mpsc::Receiver<Received<K>> {
    async fn receive_message(&mut self) -> Result<Received<K>> {
        //  Just receive a message from the channel
        self.recv().await.ok_or(anyhow::anyhow!("channel closed"))
    }
}
