//! The object store payloads live in.

use std::{num::NonZeroU32, ops::Range, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream::BoxStream};
use hotshot_types::data::VidCommitment;
use object_store::{
    GetOptions, GetRange, MultipartUpload, ObjectStore, ObjectStoreExt, PutPayload,
    local::LocalFileSystem, path::Path,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::Instant,
};
use url::Url;

use crate::with_causes;

/// The size of each part of a payload uploaded in parts, but the last.
///
/// Object stores need parts of 5 MiB at least, and some need them all the same size.
const PART_SIZE: usize = 8 * 1024 * 1024;

/// How many parts upload at once, of all the payloads a store writes, unless set otherwise.
///
/// A payload reserves turns for its parts, up to this many, once its first part is ready, so that
/// once started it never waits for another; payloads go up side by side only while their parts
/// fit. A small payload uploaded whole takes one turn. Each turn holds a part of [`PART_SIZE`] in
/// memory while it uploads.
pub const DEFAULT_UPLOAD_STREAMS: NonZeroU32 = NonZeroU32::new(8).unwrap();

/// The object store payloads live in, one object per payload under its VID commitment.
#[derive(Clone, Debug)]
pub struct Objects {
    store: Arc<dyn ObjectStore>,

    /// What every payload's key starts with.
    prefix: Path,

    /// The URL readers fetch the objects from, if they can reach the object store, ending in `/`.
    public_url: Option<Url>,

    /// The turns of the parts being uploaded, `upload_streams` of them, which writers reserve in
    /// the order they start.
    turns: Arc<Semaphore>,

    /// How many parts upload at once; see [`DEFAULT_UPLOAD_STREAMS`].
    upload_streams: NonZeroU32,
}

impl Objects {
    /// Payloads in `store` under `prefix`, which readers reach at `public_url`, if at all.
    ///
    /// `public_url` must be `http` or `https`.
    pub fn new(
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        public_url: Option<Url>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            store,
            prefix: Path::from(prefix),
            public_url: public_url.map(base).transpose()?,
            turns: Arc::new(Semaphore::new(DEFAULT_UPLOAD_STREAMS.get() as usize)),
            upload_streams: DEFAULT_UPLOAD_STREAMS,
        })
    }

    /// The object store the URL `url` names, such as `file:///var/payloads` or
    /// `s3://bucket/prefix`.
    ///
    /// Credentials come from the environment, as `object_store` reads them.
    /// `public_url` must be `http` or `https`.
    ///
    /// A payload written to a `file` store is on disk, file and directory entry, once the write
    /// returns, as one written to a remote object store is stored, since the write may report
    /// the payload durable to consensus.
    pub fn from_url(url: &Url, public_url: Option<Url>) -> anyhow::Result<Self> {
        let (store, prefix) = match url.scheme() {
            // `parse_url_opts` would not sync the files it writes.
            "file" => {
                let prefix = Path::from_url_path(url.path())
                    .with_context(|| format!("opening the object store {url}"))?;
                let store: Box<dyn ObjectStore> = Box::new(LocalFileSystem::new().with_fsync(true));
                (store, prefix)
            },
            _ => object_store::parse_url_opts(url, std::env::vars())
                .with_context(|| format!("opening the object store {url}"))?,
        };
        Ok(Self {
            store: Arc::from(store),
            prefix,
            public_url: public_url.map(base).transpose()?,
            turns: Arc::new(Semaphore::new(DEFAULT_UPLOAD_STREAMS.get() as usize)),
            upload_streams: DEFAULT_UPLOAD_STREAMS,
        })
    }

    /// These payloads, with `parts` parts uploading at once; see [`DEFAULT_UPLOAD_STREAMS`].
    pub fn with_upload_streams(self, parts: NonZeroU32) -> Self {
        Self {
            turns: Arc::new(Semaphore::new(parts.get() as usize)),
            upload_streams: parts,
            ..self
        }
    }

    /// Where readers fetch the payload `commitment`, if they can reach the object store.
    pub(crate) fn url(&self, commitment: &VidCommitment) -> Option<Url> {
        let base = self.public_url.as_ref()?;
        // The key is a relative path whose parts are escaped already; `./` keeps a first part with
        // a `:` from reading as a scheme.
        let url = base
            .join(&format!("./{}", self.key(commitment)))
            .expect("a key is a valid relative path");
        Some(url)
    }

    /// The bytes in `range` of the payload `commitment`, if it is there.
    ///
    /// `range` is not empty and lies within the payload.
    pub(crate) async fn get(
        &self,
        commitment: &VidCommitment,
        range: Range<u64>,
    ) -> anyhow::Result<Option<BoxStream<'static, anyhow::Result<Bytes>>>> {
        let options = GetOptions {
            range: Some(GetRange::Bounded(range)),
            ..Default::default()
        };
        match self.store.get_opts(&self.key(commitment), options).await {
            Ok(object) => Ok(Some(object.into_stream().err_into().boxed())),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// A writer of the payload `commitment`, of `size` bytes, for its bytes in order.
    ///
    /// The payload appears once the writer finishes. Writing it again does no harm.
    pub(crate) async fn writer(
        &self,
        commitment: &VidCommitment,
        size: u64,
    ) -> anyhow::Result<ObjectWriter> {
        let wanted = size
            .div_ceil(PART_SIZE as u64)
            .clamp(1, self.upload_streams.get().into()) as u32;
        let key = self.key(commitment);
        let parts = if size > PART_SIZE as u64 {
            Some(Parts {
                upload: self.store.put_multipart(&key).await?,
                uploading: JoinSet::new(),
            })
        } else {
            None
        };
        Ok(ObjectWriter {
            store: self.store.clone(),
            key,
            commitment: *commitment,
            turns: Turns {
                all: self.turns.clone(),
                wanted,
                held: None,
            },
            part: Vec::new(),
            part_len: 0,
            parts,
        })
    }

    /// Stores `payload` under `commitment`; storing it again does no harm.
    #[cfg(test)]
    pub(crate) async fn put(
        &self,
        commitment: &VidCommitment,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        let mut writer = self.writer(commitment, payload.len() as u64).await?;
        writer.write(payload).await?;
        writer.finish().await?;
        Ok(())
    }

    /// Deletes the payload `commitment`, if it is there.
    pub(crate) async fn delete(&self, commitment: &VidCommitment) -> anyhow::Result<()> {
        match self.store.delete(&self.key(commitment)).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// The key of the payload `commitment`.
    ///
    /// A commitment is a tag, `~` and base64url. The key has a `.` for the `~`, which object
    /// stores would escape, so that URLs with the key would not match it.
    fn key(&self, commitment: &VidCommitment) -> Path {
        self.prefix
            .clone()
            .join(commitment.to_string().replace('~', "."))
    }
}

/// Writes a payload to the object store as its bytes come.
///
/// A payload of more than one [`PART_SIZE`] goes up in parts, each as soon as it is full and as
/// many at a time as it has turns; a smaller one goes up whole at the end.
pub(crate) struct ObjectWriter {
    store: Arc<dyn ObjectStore>,
    key: Path,
    commitment: VidCommitment,
    turns: Turns,

    /// The bytes of the part not uploaded yet, as they came.
    part: Vec<Bytes>,
    part_len: usize,

    /// The upload in parts, of a payload of more than one part.
    parts: Option<Parts>,
}

/// The turns of one writer, which it reserves once its first part is ready, rather than while it
/// waits for its bytes, and gives back as it stops needing them.
struct Turns {
    /// The turns every writer shares.
    all: Arc<Semaphore>,

    /// How many this writer reserves.
    wanted: u32,

    /// The turns it has, and since when, once reserved.
    held: Option<(OwnedSemaphorePermit, Instant)>,
}

impl Turns {
    /// The turns reserved, once they are free and every writer that asked before has its own.
    async fn reserved(&mut self) -> &mut OwnedSemaphorePermit {
        if self.held.is_none() {
            let reserved = self
                .all
                .clone()
                .acquire_many_owned(self.wanted)
                .await
                .expect("the turns are never closed");
            self.held = Some((reserved, Instant::now()));
        }
        &mut self.held.as_mut().expect("the turns are reserved").0
    }
}

/// An upload in parts under way.
struct Parts {
    upload: Box<dyn MultipartUpload>,
    uploading: JoinSet<object_store::Result<()>>,
}

impl ObjectWriter {
    /// Writes the next `bytes` of the payload.
    pub(crate) async fn write(&mut self, mut bytes: Bytes) -> anyhow::Result<()> {
        let Some(parts) = &mut self.parts else {
            self.part_len += bytes.len();
            self.part.push(bytes);
            return Ok(());
        };
        while !bytes.is_empty() {
            let take = bytes.len().min(PART_SIZE - self.part_len);
            self.part_len += take;
            self.part.push(bytes.split_to(take));
            if self.part_len < PART_SIZE {
                continue;
            }
            let reserved = self.turns.reserved().await;
            while parts.uploading.len() >= reserved.num_permits() {
                joined(parts.uploading.join_next().await)?;
            }
            let part = PutPayload::from_iter(std::mem::take(&mut self.part));
            self.part_len = 0;
            parts.uploading.spawn(parts.upload.put_part(part));
        }
        Ok(())
    }

    /// Makes the written payload appear in the object store; how long it took once it had its
    /// turns.
    ///
    /// A writer that fails aborts its upload, as [`Self::abort`] does.
    pub(crate) async fn finish(mut self) -> anyhow::Result<Duration> {
        let part = PutPayload::from_iter(std::mem::take(&mut self.part));
        let Some(parts) = &mut self.parts else {
            self.turns.reserved().await;
            self.store.put(&self.key, part).await?;
            return Ok(self.uploading_for());
        };
        let uploaded = async {
            let reserved = self.turns.reserved().await;
            if self.part_len > 0 {
                while parts.uploading.len() >= reserved.num_permits() {
                    joined(parts.uploading.join_next().await)?;
                }
                parts.uploading.spawn(parts.upload.put_part(part));
            }
            // No part is left to start, so each that ends gives its turn to the next writer.
            while let Some(done) = parts.uploading.join_next().await {
                joined(Some(done))?;
                let unused = reserved.num_permits() - parts.uploading.len();
                drop(reserved.split(unused));
            }
            parts.upload.complete().await?;
            anyhow::Ok(())
        };
        if let Err(err) = uploaded.await {
            self.abort().await;
            return Err(err);
        }
        Ok(self.uploading_for())
    }

    /// How long since the writer had its turns.
    fn uploading_for(&self) -> Duration {
        self.turns
            .held
            .as_ref()
            .map_or(Duration::ZERO, |(_, since)| since.elapsed())
    }

    /// Gives up the payload, and the parts uploaded of it.
    ///
    /// Parts not aborted would be kept, and paid for, until the object store expires them; a
    /// writer dropped without finishing or aborting leaves them.
    pub(crate) async fn abort(mut self) {
        let Some(mut parts) = self.parts.take() else {
            return;
        };
        parts.uploading.abort_all();
        // A part still being sent could otherwise land after the abort, and be kept.
        while parts.uploading.join_next().await.is_some() {}
        if let Err(err) = parts.upload.abort().await {
            let commitment = self.commitment;
            tracing::warn!(
                %commitment,
                err = %with_causes(&err),
                "aborting a failed upload failed",
            );
        }
    }
}

/// The result of an uploaded part that [`JoinSet::join_next`] gave.
fn joined(
    done: Option<Result<object_store::Result<()>, tokio::task::JoinError>>,
) -> anyhow::Result<()> {
    match done {
        Some(done) => Ok(done??),
        None => Ok(()),
    }
}

/// `url` as the base of the objects' URLs, with a `/` after its path so that keys join after it.
fn base(mut url: Url) -> anyhow::Result<Url> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "the payload URL {url} is not http or https"
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use object_store::memory::InMemory;

    use super::*;

    /// A payload larger than a part, written in pieces that straddle the parts, reads back whole,
    /// and in ranges across parts; also one that ends with a whole part.
    #[tokio::test]
    async fn a_large_payload_goes_up_in_parts() {
        let objects = Objects::new(Arc::new(InMemory::new()), "p", None).unwrap();
        for (n, len) in [5 * PART_SIZE / 2, 2 * PART_SIZE].into_iter().enumerate() {
            let commitment = crate::chain::conformance::payload_commitment(n as u64);
            let payload = Bytes::from((0..len).map(|n| n as u8).collect::<Vec<_>>());
            let mut writer = objects.writer(&commitment, len as u64).await.unwrap();
            let piece = 3 * PART_SIZE / 4 + 1;
            for start in (0..len).step_by(piece) {
                let end = (start + piece).min(len);
                writer.write(payload.slice(start..end)).await.unwrap();
            }
            writer.finish().await.unwrap();
            for range in [0..len as u64, PART_SIZE as u64 - 3..PART_SIZE as u64 + 3] {
                let chunks = objects
                    .get(&commitment, range.clone())
                    .await
                    .unwrap()
                    .unwrap();
                let read: Vec<Bytes> = chunks.try_collect().await.unwrap();
                let expected = payload.slice(range.start as usize..range.end as usize);
                assert_eq!(Bytes::from(read.concat()), expected);
            }
        }
    }

    /// A payload starts only once the turns for its parts are free, and a later one does not
    /// overtake it even if its own turns are; once done, every turn is free again.
    #[tokio::test]
    async fn payloads_start_in_order_once_their_turns_are_free() {
        let objects = Objects::new(Arc::new(InMemory::new()), "p", None).unwrap();
        let taken = objects
            .turns
            .clone()
            .acquire_many_owned(DEFAULT_UPLOAD_STREAMS.get() - 2)
            .await
            .unwrap();
        let (large, small) = (
            crate::chain::conformance::payload_commitment(1),
            crate::chain::conformance::payload_commitment(2),
        );
        let (large_payload, small_payload) = (
            Bytes::from(vec![1; 2 * PART_SIZE + 1]),
            Bytes::from_static(b"small"),
        );
        let wait = Duration::from_millis(100);
        let large_put = objects.put(&large, large_payload.clone());
        tokio::pin!(large_put);
        let waited = tokio::time::timeout(wait, &mut large_put).await;
        assert!(waited.is_err(), "a payload started without its turns");
        let small_put = objects.put(&small, small_payload.clone());
        tokio::pin!(small_put);
        let waited = tokio::time::timeout(wait, &mut small_put).await;
        assert!(waited.is_err(), "a later payload overtook an earlier one");
        drop(taken);
        futures::future::try_join(large_put, small_put)
            .await
            .unwrap();
        assert_eq!(
            objects.turns.available_permits(),
            DEFAULT_UPLOAD_STREAMS.get() as usize
        );
        for (commitment, payload) in [(large, large_payload), (small, small_payload)] {
            let chunks = objects.get(&commitment, 0..payload.len() as u64).await;
            let read: Vec<Bytes> = chunks.unwrap().unwrap().try_collect().await.unwrap();
            assert_eq!(Bytes::from(read.concat()), payload);
        }
    }

    /// A store with fewer turns than a payload has parts uploads it a turn at a time, and has all
    /// its turns free again afterwards.
    #[tokio::test]
    async fn a_payload_of_more_parts_than_turns_goes_up() {
        let objects = Objects::new(Arc::new(InMemory::new()), "p", None)
            .unwrap()
            .with_upload_streams(NonZeroU32::MIN);
        let commitment = crate::chain::conformance::payload_commitment(1);
        let payload = Bytes::from((0..3 * PART_SIZE + 1).map(|n| n as u8).collect::<Vec<_>>());
        objects.put(&commitment, payload.clone()).await.unwrap();
        assert_eq!(objects.turns.available_permits(), 1);
        let chunks = objects.get(&commitment, 0..payload.len() as u64).await;
        let read: Vec<Bytes> = chunks.unwrap().unwrap().try_collect().await.unwrap();
        assert_eq!(Bytes::from(read.concat()), payload);
    }

    /// A payload given up leaves nothing behind.
    #[tokio::test]
    async fn an_aborted_payload_is_not_there() {
        let objects = Objects::new(Arc::new(InMemory::new()), "p", None).unwrap();
        let commitment = crate::chain::conformance::payload_commitment(1);
        let mut writer = objects
            .writer(&commitment, 3 * PART_SIZE as u64)
            .await
            .unwrap();
        writer
            .write(Bytes::from(vec![1; PART_SIZE + 1]))
            .await
            .unwrap();
        writer.abort().await;
        assert!(objects.get(&commitment, 0..1).await.unwrap().is_none());
    }

    /// A `file` store keeps each payload, small or uploaded in parts, as a file under the URL's
    /// directory, named by its key.
    #[tokio::test]
    async fn a_file_store_writes_under_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("payloads");
        let url = Url::from_directory_path(&root).unwrap();
        let objects = Objects::from_url(&url, None).unwrap();
        for (n, len) in [10, 2 * PART_SIZE + 1].into_iter().enumerate() {
            let commitment = crate::chain::conformance::payload_commitment(n as u64);
            let payload = Bytes::from(vec![n as u8; len]);
            objects.put(&commitment, payload.clone()).await.unwrap();
            let name = commitment.to_string().replace('~', ".");
            assert_eq!(std::fs::read(root.join(name)).unwrap(), payload);
            let chunks = objects.get(&commitment, 0..len as u64).await.unwrap();
            let read: Vec<Bytes> = chunks.unwrap().try_collect().await.unwrap();
            assert_eq!(Bytes::from(read.concat()), payload);
        }
    }

    /// Readers fetch payloads over HTTP, so a public URL of any other scheme is refused.
    #[test]
    fn a_public_url_must_be_http() {
        let objects =
            |url: &str| Objects::new(Arc::new(InMemory::new()), "p", Some(url.parse().unwrap()));
        assert!(objects("https://objects.test").is_ok());
        assert!(objects("s3://bucket/prefix").is_err());
        assert!(objects("mailto:someone@objects.test").is_err());
    }
}
