//! The node's metrics, served in the Prometheus text format.

use std::net::SocketAddr;

use anyhow::Context;
use axum::{Router, http::StatusCode, routing::get};
use hotshot_metrics::prometheus::PrometheusMetrics;
use tokio::net::TcpListener;

/// The path the metrics are served at.
pub const METRICS_PATH: &str = "/metrics";

/// Serves `metrics` at [`METRICS_PATH`] on `address` until the server fails.
pub async fn serve(address: SocketAddr, metrics: PrometheusMetrics) -> anyhow::Result<()> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    serve_on(listener, metrics).await
}

/// Serves `metrics` at [`METRICS_PATH`] on `listener` until the server fails.
pub async fn serve_on(listener: TcpListener, metrics: PrometheusMetrics) -> anyhow::Result<()> {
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

#[cfg(test)]
mod tests {
    use hotshot_types::traits::metrics::Metrics;

    use super::*;

    /// A counter the node updates shows in the served text under its group's name.
    #[tokio::test]
    async fn serves_the_metrics_in_prometheus_text() {
        let metrics = PrometheusMetrics::default();
        let counter = metrics
            .subgroup("consensus".into())
            .create_counter("finalized_bytes".into(), None);
        counter.add(42);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{METRICS_PATH}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, metrics));

        let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
        assert!(
            body.lines()
                .any(|line| line == "consensus_finalized_bytes 42"),
            "{body}"
        );
    }
}
