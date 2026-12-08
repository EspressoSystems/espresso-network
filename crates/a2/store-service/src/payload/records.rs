//! Where a [`PayloadStore`](super::PayloadStore) keeps what it knows of its payloads.

use async_trait::async_trait;
use futures::future::BoxFuture;
use hotshot_types::data::{BlockNumber, VidCommitment};
use store_api::{PayloadIndex, PayloadInfo};

/// What the store knows of a payload, by its VID commitment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PayloadRecord {
    /// Set once the payload is durable, staged or in the object store.
    pub(crate) info: Option<PayloadInfo>,

    pub(crate) index: Option<PayloadIndex>,

    /// Whether the payload is in the object store.
    pub(crate) stored: bool,
}

impl PayloadRecord {
    /// Whether nothing more comes for the payload.
    pub(crate) fn complete(&self) -> bool {
        self.info.is_some() && self.index.is_some() && self.stored
    }
}

/// Where a [`PayloadStore`](super::PayloadStore) keeps its records.
///
/// Times are seconds since the Unix epoch.
#[async_trait]
pub(crate) trait Records: Send + Sync + 'static {
    /// Adds what `update` has to the record of `commitment`, and records the payload in use now.
    ///
    /// This creates the record if there is none. What the record has is kept. It waits for an
    /// expiry of the payload under way, so a writer that touches a payload first never has it
    /// deleted under it.
    async fn touch(&self, commitment: &VidCommitment, update: &PayloadRecord)
    -> anyhow::Result<()>;

    async fn record(&self, commitment: &VidCommitment) -> anyhow::Result<Option<PayloadRecord>>;

    /// Notes that the block of `height` has the payload `commitment` and lacks parts of its
    /// record.
    async fn wait(&self, commitment: &VidCommitment, height: BlockNumber) -> anyhow::Result<()>;

    /// The heights [`Self::wait`] noted for `commitment`.
    async fn waiting(&self, commitment: &VidCommitment) -> anyhow::Result<Vec<BlockNumber>>;

    /// Forgets that `heights` wait for `commitment`.
    async fn unwait(
        &self,
        commitment: &VidCommitment,
        heights: &[BlockNumber],
    ) -> anyhow::Result<()>;

    /// Forgets the waiting heights before `height`.
    async fn unwait_below(&self, height: BlockNumber) -> anyhow::Result<()>;

    /// Up to `limit` payloads in the object store without an index that heights wait for, each
    /// with one of those heights.
    ///
    /// They come in an order of their commitments that this kind of records keeps, and only those
    /// after `after` in it.
    async fn unindexed(
        &self,
        after: Option<&VidCommitment>,
        limit: usize,
    ) -> anyhow::Result<Vec<(VidCommitment, BlockNumber)>>;

    /// Up to `limit` commitments of payloads last in use before `time`, least recently used first.
    async fn unused(&self, time: u64, limit: usize) -> anyhow::Result<Vec<VidCommitment>>;

    /// Forgets the payload `commitment` if it was last in use before `time`, and says whether it
    /// did.
    ///
    /// `delete` deletes the payload itself, or says it is still in use. A payload still in use is
    /// recorded in use now. [`Self::touch`] of the commitment waits until this returns.
    async fn expire(
        &self,
        commitment: &VidCommitment,
        time: u64,
        delete: BoxFuture<'_, anyhow::Result<bool>>,
    ) -> anyhow::Result<bool>;
}
