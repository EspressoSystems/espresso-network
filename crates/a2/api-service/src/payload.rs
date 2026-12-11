//! Payload bytes as the store answers them: in chunks, or fetched over HTTP from where the store
//! says they are.

use std::{future::Future, ops::Range, time::Duration};

use bytes::{Bytes, BytesMut};
use espresso_api::error::to_status;
use futures::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::data::VidCommitment;
use reqwest::{StatusCode, header::RANGE};
use store_api::{PayloadSource, Store, wire::chunks};
use tokio::time::{Instant, sleep};
use tonic::Status;
use url::Url;

/// How long a payload fetch may wait for the next bytes. A whole fetch has no limit, as a client
/// streaming a large payload may take its time.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`until`] waits before asking again the first time; it doubles each time after.
const FIRST_DELAY: Duration = Duration::from_millis(20);

const MAX_DELAY: Duration = Duration::from_secs(1);

/// How many asks in a row may fail before [`until`] gives up.
const FAILED_ASKS: u32 = 5;

/// The client payloads are fetched with.
pub(crate) fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .expect("a client with timeouts only")
}

/// The value `ask` gives once it gives one, asking again, waiting longer each time, until
/// `deadline` if given; not found as `lacking` says if the deadline passes.
///
/// A failed ask is asked again, as a payload URL can expire, but [`FAILED_ASKS`] failures in a
/// row, or a failure the deadline cuts short, give up with the error.
pub(crate) async fn until<T, F, Fut>(
    deadline: Option<Instant>,
    lacking: impl Fn() -> String,
    mut ask: F,
) -> Result<T, Status>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Option<T>>>,
{
    let mut delay = FIRST_DELAY;
    let mut failed = 0;
    loop {
        let failure = match ask().await {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {
                failed = 0;
                None
            },
            Err(err) => {
                failed += 1;
                tracing::debug!("asking again after: {err:#}");
                Some(err)
            },
        };
        let give_up = || match failure {
            Some(err) => to_status(err),
            None => Status::not_found(lacking()),
        };
        if failed == FAILED_ASKS {
            return Err(give_up());
        }
        let pause = match deadline {
            Some(deadline) if Instant::now() >= deadline => return Err(give_up()),
            Some(deadline) => delay.min(deadline - Instant::now()),
            None => delay,
        };
        sleep(pause).await;
        delay = (delay * 2).min(MAX_DELAY);
    }
}

/// The payload `commitment` names, or `range` of it, once the store serves it.
pub(crate) async fn read(
    store: &dyn Store,
    http: &reqwest::Client,
    commitment: &VidCommitment,
    range: Option<Range<u64>>,
) -> anyhow::Result<Option<Bytes>> {
    match store.payload(commitment, range.clone()).await? {
        None => Ok(None),
        Some(PayloadSource::Chunks(chunks)) => {
            let bytes: BytesMut = chunks.try_collect().await?;
            Ok(Some(bytes.freeze()))
        },
        Some(PayloadSource::Url(url)) => fetch(http, &url, range).await,
    }
}

/// The object at `url`, or `range` of it; `None` while there is none.
pub(crate) async fn fetch(
    http: &reqwest::Client,
    url: &Url,
    range: Option<Range<u64>>,
) -> anyhow::Result<Option<Bytes>> {
    let mut request = http.get(url.clone());
    if let Some(range) = &range {
        if range.is_empty() {
            return Ok(Some(Bytes::new()));
        }
        request = request.header(RANGE, format!("bytes={}-{}", range.start, range.end - 1));
    }
    let response = request.send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    let partial = response.status() == StatusCode::PARTIAL_CONTENT;
    let bytes = response.bytes().await?;
    match range {
        // A server that does not take ranges sends the whole object.
        Some(range) if !partial => {
            let end = usize::try_from(range.end)?.min(bytes.len());
            let start = usize::try_from(range.start)?.min(end);
            Ok(Some(bytes.slice(start..end)))
        },
        _ => Ok(Some(bytes)),
    }
}

/// The whole object at `url`, read as it is sent, in chunks of at most
/// [`CHUNK_SIZE`](store_api::wire::CHUNK_SIZE); `None` while there is none.
pub(crate) async fn stream(
    http: &reqwest::Client,
    url: &Url,
) -> anyhow::Result<Option<BoxStream<'static, anyhow::Result<Bytes>>>> {
    let response = http.get(url.clone()).send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = response
        .error_for_status()?
        .bytes_stream()
        .map_ok(|bytes| stream::iter(chunks(bytes).map(Ok)))
        .map_err(anyhow::Error::from)
        .try_flatten();
    Ok(Some(body.boxed()))
}
