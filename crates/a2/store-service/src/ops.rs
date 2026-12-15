//! What operators ask of a store service: whether it is up, its version, and its metrics, over
//! HTTP on a port of their own, as the store itself is served over gRPC.

use std::{net::SocketAddr, time::Duration};

use anyhow::Context;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use hotshot_metrics::{Gauge, Metrics, prometheus::PrometheusMetrics};
use store_api::Store;
use tokio::{net::TcpListener, time::sleep};

use crate::payload::StagedBytes;

/// How often the gauges are read again.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// Serves `/healthcheck`, `/version` and `metrics` at `/metrics` on `address` until the server
/// fails.
pub async fn serve(address: SocketAddr, metrics: PrometheusMetrics) -> anyhow::Result<()> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    serve_on(listener, metrics).await
}

/// Serves `/healthcheck`, `/version` and `metrics` at `/metrics` on `listener` until the server
/// fails.
pub async fn serve_on(listener: TcpListener, metrics: PrometheusMetrics) -> anyhow::Result<()> {
    let app = Router::new()
        .route(
            "/healthcheck",
            get(|headers: HeaderMap| async move { http_wire::healthcheck_response(&headers) }),
        )
        .route(
            "/version",
            get(|| async { Json(serde_json::json!({ "version": env!("CARGO_PKG_VERSION") })) }),
        )
        .route(
            "/metrics",
            get(move || async move {
                metrics
                    .export()
                    .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))
            }),
        );
    axum::serve(listener, app)
        .await
        .context("serving operations")
}

/// The gauges of a store service, read from the store.
#[derive(Debug)]
pub struct StoreMetrics {
    /// The newest height the store has.
    newest_height: Box<dyn Gauge>,

    /// The bytes in the staging directory, waiting for the object store.
    staged_bytes: Option<(StagedBytes, Box<dyn Gauge>)>,
}

impl StoreMetrics {
    /// Gauges in `metrics`, with the staged bytes if the payloads are staged.
    pub fn new(metrics: &dyn Metrics, staged: Option<StagedBytes>) -> Self {
        Self {
            newest_height: metrics.create_gauge("newest_height".into(), None),
            staged_bytes: staged.map(|staged| {
                let gauge = metrics.create_gauge("staged_bytes".into(), Some("bytes".into()));
                (staged, gauge)
            }),
        }
    }

    /// Reads the gauges from `store` again and again.
    pub async fn sample(&self, store: &dyn Store) -> ! {
        loop {
            match store.bounds().await {
                Ok(bounds) => {
                    if let Some(newest) = bounds.newest {
                        self.newest_height.set(newest.u64() as usize);
                    }
                },
                Err(err) => tracing::debug!(%err, "reading the store's bounds failed"),
            }
            if let Some((staged, gauge)) = &self.staged_bytes {
                gauge.set(staged.now() as usize);
            }
            sleep(SAMPLE_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Health, version and a gauge set show on the operations port.
    #[tokio::test]
    async fn serves_health_version_and_metrics() {
        let metrics = PrometheusMetrics::default();
        let store = StoreMetrics::new(&*metrics.subgroup("store".into()), None);
        store.newest_height.set(7);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, metrics));

        let health = reqwest::get(format!("{base}/healthcheck")).await.unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        let version: serde_json::Value = reqwest::get(format!("{base}/version"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
        let body = reqwest::get(format!("{base}/metrics"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            body.lines().any(|line| line == "store_newest_height 7"),
            "{body}"
        );
    }
}
