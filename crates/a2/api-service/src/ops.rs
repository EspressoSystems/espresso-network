//! What operators and load balancers ask of an API service: whether it is up, its version, and
//! its metrics.
//!
//! Health and version are served on the API's own port, under the paths `main`'s API serves them
//! at. Metrics are served on a port of their own, as they are not for the public.

use std::{net::SocketAddr, time::Duration};

use anyhow::Context;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use hotshot_metrics::{Counter, Gauge, Histogram, Metrics, prometheus::PrometheusMetrics};
use tokio::{net::TcpListener, time::sleep};

use crate::reader::Reader;

/// The path the metrics are served at.
pub const METRICS_PATH: &str = "/metrics";

/// How often the gauges read from the store are read again.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// Serves `metrics` at [`METRICS_PATH`] on `address` until the server fails.
pub async fn serve_metrics(address: SocketAddr, metrics: PrometheusMetrics) -> anyhow::Result<()> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    serve_metrics_on(listener, metrics).await
}

/// Serves `metrics` at [`METRICS_PATH`] on `listener` until the server fails.
pub async fn serve_metrics_on(
    listener: TcpListener,
    metrics: PrometheusMetrics,
) -> anyhow::Result<()> {
    let app = Router::new().route(
        METRICS_PATH,
        get(move || async move {
            metrics
                .export()
                .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))
        }),
    );
    axum::serve(listener, app)
        .await
        .context("serving the metrics")
}

/// `/healthcheck`, also under the version and module prefixes clients may be given as their base
/// URL, and `/version`.
pub(crate) fn routes() -> Router {
    Router::new()
        .route("/healthcheck", get(healthcheck))
        .route("/v0/healthcheck", get(healthcheck))
        .route("/v1/healthcheck", get(healthcheck))
        .route("/v2/healthcheck", get(healthcheck))
        .route("/v1/{module}/healthcheck", get(module_healthcheck))
        .route("/version", get(version))
}

/// The metrics an API service keeps.
#[derive(Debug)]
pub(crate) struct ApiMetrics {
    /// The requests answered, HTTP and gRPC.
    pub(crate) requests: Box<dyn Counter>,

    /// The HTTP requests answered with a server error. A gRPC error travels in a trailer and is
    /// not counted here.
    pub(crate) server_errors: Box<dyn Counter>,

    /// How long requests took to answer, up to the start of the answer's body.
    pub(crate) request_seconds: Box<dyn Histogram>,

    /// The newest height the store has.
    newest_height: Box<dyn Gauge>,
}

impl ApiMetrics {
    /// The metrics, created in `metrics`.
    pub(crate) fn new(metrics: &dyn Metrics) -> Self {
        Self {
            requests: metrics.create_counter("requests".into(), None),
            server_errors: metrics.create_counter("server_errors".into(), None),
            request_seconds: metrics.create_histogram("request_seconds".into(), Some("s".into())),
            newest_height: metrics.create_gauge("newest_height".into(), None),
        }
    }

    /// Reads the gauges from `reader` again and again.
    pub(crate) async fn sample(&self, reader: &Reader) -> ! {
        loop {
            match reader.newest().await {
                Ok(Some(newest)) => self.newest_height.set(newest as usize),
                Ok(None) => {},
                Err(status) => tracing::debug!(%status, "reading the newest height failed"),
            }
            sleep(SAMPLE_INTERVAL).await;
        }
    }
}

async fn healthcheck(headers: HeaderMap) -> Response {
    http_wire::healthcheck_response(&headers)
}

/// A module's health, in the shape `main`'s node answers with for any module.
async fn module_healthcheck(headers: HeaderMap) -> Response {
    http_wire::module_healthcheck_response(&headers)
}

/// The version, in the shape `main`'s API answers with, which clients poll before they start.
async fn version() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A counter the service updates shows in the served text.
    #[tokio::test]
    async fn serves_the_metrics_in_prometheus_text() {
        let metrics = PrometheusMetrics::default();
        let api = ApiMetrics::new(&*metrics.subgroup("api".into()));
        api.requests.add(3);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{METRICS_PATH}", listener.local_addr().unwrap());
        tokio::spawn(serve_metrics_on(listener, metrics));

        let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
        assert!(body.lines().any(|line| line == "api_requests 3"), "{body}");
    }

    /// Health and version answer as `main`'s API does.
    #[tokio::test]
    async fn answers_health_and_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes()).await });

        for path in [
            "/healthcheck",
            "/v0/healthcheck",
            "/v1/healthcheck",
            "/v2/healthcheck",
            "/v1/status/healthcheck",
        ] {
            let response = reqwest::get(format!("{base}{path}")).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let version: serde_json::Value = reqwest::get(format!("{base}/version"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
    }
}
