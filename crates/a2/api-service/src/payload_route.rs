//! The payload route, `PAYLOAD_DATA_ROUTE`, which serves a payload's raw bytes under its VID
//! commitment.
//!
//! The store answers with the bytes, or with where they are in an object store, which the route
//! redirects a client to. A payload the store holds but cannot serve yet is waited for a moment,
//! as it may still be on its way to the object store.

use std::{ops::Range, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use bytes::{Bytes, BytesMut};
use espresso_api::{
    error::to_status,
    payload_data::{ByteRange, PAYLOAD_DATA_ROUTE, answer, partial},
};
use futures::TryStreamExt;
use hotshot_types::data::VidCommitment;
use store_api::PayloadSource;
use tokio::time::Instant;
use tonic::Status;
use tonic_rest::RestError;

use crate::{ApiService, request::parse};

/// How long the route waits for a payload the store cannot serve yet.
const WAIT: Duration = Duration::from_millis(500);

pub(crate) fn router(service: Arc<ApiService>) -> Router {
    Router::new()
        .route(PAYLOAD_DATA_ROUTE, get(payload))
        .with_state(service)
}

/// A redirect keeps the request's `Range` header, which the object store answers. A range with
/// both ends is read from the store alone; any other is cut from the whole payload.
async fn payload(
    State(service): State<Arc<ApiService>>,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Response {
    let commitment: VidCommitment = match parse(&hash, "hash") {
        Ok(commitment) => commitment,
        Err(status) => return RestError::from(status).into_response(),
    };
    let range = ByteRange::of(&headers);
    let bounded = match range {
        Some(ByteRange::From {
            first,
            last: Some(last),
        }) => last.checked_add(1).map(|end| first..end),
        _ => None,
    };
    let source = match served(&service, &commitment, bounded.clone()).await {
        Ok(source) => source,
        Err(status) => return RestError::from(status).into_response(),
    };
    let chunks = match source {
        PayloadSource::Url(url) => return Redirect::temporary(url.as_str()).into_response(),
        PayloadSource::Chunks(chunks) => chunks,
    };
    match (chunks.try_collect::<BytesMut>().await, bounded) {
        (Ok(bytes), Some(bounded)) => answer_range(bytes.freeze(), bounded),
        (Ok(bytes), None) => answer(bytes.freeze(), range),
        (Err(err), _) => RestError::from(to_status(err)).into_response(),
    }
}

/// The answer with `bytes`, which the store gave for `range`, cut to the payload. A range wholly
/// past the end is not satisfiable; the payload's length is not known here to say so.
fn answer_range(bytes: Bytes, range: Range<u64>) -> Response {
    if bytes.is_empty() && !range.is_empty() {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let end = range.start + bytes.len() as u64;
    partial(bytes, range.start..end, None)
}

/// Where the store serves the payload `commitment` from, or `range` of it.
///
/// A payload the store holds but has not put in its object store yet is waited for up to
/// [`WAIT`]; one it does not hold is not found at once.
async fn served(
    service: &ApiService,
    commitment: &VidCommitment,
    range: Option<Range<u64>>,
) -> Result<PayloadSource, Status> {
    let store = service.reader.store();
    let source = store.payload(commitment, range.clone()).await;
    if let Some(source) = source.map_err(to_status)? {
        return Ok(source);
    }
    let status = store.payload_status(commitment).await.map_err(to_status)?;
    if !status.held {
        return Err(Status::not_found(lacking(commitment)));
    }
    let deadline = Some(Instant::now() + WAIT);
    crate::payload::until(
        deadline,
        || lacking(commitment),
        || store.payload(commitment, range.clone()),
    )
    .await
}

fn lacking(commitment: &VidCommitment) -> String {
    format!("no payload {commitment}")
}
