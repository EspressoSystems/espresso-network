//! The object store payloads live in.

use std::{ops::Range, sync::Arc};

use anyhow::{Context, ensure};
use bytes::Bytes;
use futures::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::data::VidCommitment;
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutPayload, path::Path};
use url::Url;

/// The size of each part of a payload uploaded in parts, but the last.
///
/// Object stores need parts of 5 MiB at least, and some need them all the same size.
const PART_SIZE: usize = 8 * 1024 * 1024;

/// How many parts of one payload upload at once.
const PARALLEL_PARTS: usize = 8;

/// The object store payloads live in, one object per payload under its VID commitment.
#[derive(Clone, Debug)]
pub struct Objects {
    store: Arc<dyn ObjectStore>,

    /// What every payload's key starts with.
    prefix: Path,

    /// The URL readers fetch the objects from, if they can reach the object store, ending in `/`.
    public_url: Option<Url>,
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
        })
    }

    /// The object store the URL `url` names, such as `file:///var/payloads` or
    /// `s3://bucket/prefix`.
    ///
    /// Credentials come from the environment, as `object_store` reads them.
    /// `public_url` must be `http` or `https`.
    pub fn from_url(url: &Url, public_url: Option<Url>) -> anyhow::Result<Self> {
        let (store, prefix) = object_store::parse_url_opts(url, std::env::vars())
            .with_context(|| format!("opening the object store {url}"))?;
        Ok(Self {
            store: Arc::from(store),
            prefix,
            public_url: public_url.map(base).transpose()?,
        })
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

    /// Stores `payload` under `commitment`; storing it again does no harm.
    ///
    /// A payload of more than one [`PART_SIZE`] goes up in parts, [`PARALLEL_PARTS`] at a time,
    /// and appears once all are up.
    pub(crate) async fn put(
        &self,
        commitment: &VidCommitment,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        let key = self.key(commitment);
        if payload.len() <= PART_SIZE {
            self.store
                .put(&key, PutPayload::from_bytes(payload))
                .await?;
            return Ok(());
        }
        let mut upload = self.store.put_multipart(&key).await?;
        // Each part starts uploading when it is polled, not when it is made.
        let parts: Vec<_> = (0..payload.len())
            .step_by(PART_SIZE)
            .map(|start| {
                let part = payload.slice(start..(start + PART_SIZE).min(payload.len()));
                upload.put_part(PutPayload::from_bytes(part))
            })
            .collect();
        let uploaded = stream::iter(parts)
            .buffer_unordered(PARALLEL_PARTS)
            .try_collect::<()>()
            .await;
        if let Err(err) = uploaded {
            // The parts would otherwise be kept, and paid for, until the store expires them.
            if let Err(err) = upload.abort().await {
                tracing::warn!(%commitment, "aborting a failed upload failed: {err:#}");
            }
            return Err(err.into());
        }
        upload.complete().await?;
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

    /// A payload larger than a part reads back whole, and in ranges across parts.
    #[tokio::test]
    async fn a_large_payload_goes_up_in_parts() {
        let objects = Objects::new(Arc::new(InMemory::new()), "p", None).unwrap();
        let commitment = crate::chain::conformance::payload_commitment(1);
        let len = 5 * PART_SIZE / 2;
        let payload = Bytes::from((0..len).map(|n| n as u8).collect::<Vec<_>>());
        objects.put(&commitment, payload.clone()).await.unwrap();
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
