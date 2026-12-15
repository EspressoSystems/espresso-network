//! Payload bytes as the store answers them: in chunks, or fetched over HTTP from where the store
//! says they are.

use std::{future::Future, ops::Range, time::Duration};

use bytes::{Bytes, BytesMut};
use espresso_api::error::to_status;
use futures::{
    StreamExt, TryStreamExt, future,
    stream::{self, BoxStream},
};
use hotshot_types::data::VidCommitment;
use reqwest::{StatusCode, header::RANGE};
use store_api::{PayloadSource, Store};
use tokio::time::{Instant, sleep};
use tonic::Status;
use url::Url;

/// How long a payload fetch may wait for the next bytes. A whole fetch has no limit here, as a
/// large payload takes its time to download.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`until`] waits before asking again the first time; it doubles each time after.
const FIRST_DELAY: Duration = Duration::from_millis(20);

const MAX_DELAY: Duration = Duration::from_secs(1);

/// How many asks in a row may fail before [`until`] gives up.
const FAILED_ASKS: u32 = 5;

/// Payload bytes as they arrive.
pub(crate) type ByteStream = BoxStream<'static, anyhow::Result<Bytes>>;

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
    let Some(bytes) = open(store, http, commitment, range).await? else {
        return Ok(None);
    };
    let bytes: BytesMut = bytes.try_collect().await?;
    Ok(Some(bytes.freeze()))
}

/// The bytes of the payload `commitment` names, or of `range` of it, as they arrive; `None` while
/// the store serves none.
pub(crate) async fn open(
    store: &dyn Store,
    http: &reqwest::Client,
    commitment: &VidCommitment,
    range: Option<Range<u64>>,
) -> anyhow::Result<Option<ByteStream>> {
    match store.payload(commitment, range.clone()).await? {
        None => Ok(None),
        Some(PayloadSource::Chunks(chunks)) => Ok(Some(chunks)),
        Some(PayloadSource::Url(url)) => fetch(http, &url, range).await,
    }
}

/// The bytes of the object at `url`, or of `range` of it, as they arrive; `None` while there is no
/// such object.
pub(crate) async fn fetch(
    http: &reqwest::Client,
    url: &Url,
    range: Option<Range<u64>>,
) -> anyhow::Result<Option<ByteStream>> {
    let mut request = http.get(url.clone());
    if let Some(range) = &range {
        if range.is_empty() {
            return Ok(Some(stream::empty().boxed()));
        }
        request = request.header(RANGE, format!("bytes={}-{}", range.start, range.end - 1));
    }
    let response = request.send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    let partial = response.status() == StatusCode::PARTIAL_CONTENT;
    let body = response.bytes_stream().map_err(anyhow::Error::from);
    let Some(range) = range.filter(|_| !partial) else {
        return Ok(Some(body.boxed()));
    };
    // A server that does not take ranges sends the whole object, of which only the range is kept.
    let within = body.scan(0u64, move |offset, chunk| {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => return future::ready(Some(Err(err))),
        };
        let from = *offset;
        *offset += chunk.len() as u64;
        if from >= range.end {
            return future::ready(None);
        }
        let start = range.start.clamp(from, *offset) - from;
        let end = range.end.clamp(from, *offset) - from;
        future::ready(Some(Ok(chunk.slice(start as usize..end as usize))))
    });
    let within = within.try_filter(|chunk| future::ready(!chunk.is_empty()));
    Ok(Some(within.boxed()))
}
