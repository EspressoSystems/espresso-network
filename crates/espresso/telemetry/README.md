# espresso-telemetry

In-process node-operator telemetry. Opt-in per signal via `ESPRESSO_NODE_TELEMETRY_LOGS_ENABLE` and
`ESPRESSO_NODE_TELEMETRY_METRICS_ENABLE` (both default off).

## What we send

- **Logs**: every `tracing` event passing the OTel layer's `EnvFilter` (default `warn`;
  `ESPRESSO_NODE_TELEMETRY_LOG=warn,hotshot=info` to widen). Bridged via `opentelemetry-appender-tracing`.
- **Metrics**: every series in the node's `prometheus::Registry` — counters, gauges, histograms (summary/untyped
  rejected at encode).
- **Identity per request**: a JWT signed by a consensus key of the node, with that key as `sub`. Its `alg` is
  `BLS-BN254` under the BLS staking key, and the FIPS 205 name of the consensus parameter set (`SLH-DSA-SHA2-128f`)
  under the SLH-DSA key. A token signed with both has `alg` `SLH-DSA-SHA2-128f+BLS-BN254`, the SLH-DSA key as `sub`, the
  BLS key as `bls_key`, and both signatures of the same input in its last segment, the SLH-DSA one first. A verifier
  that knows a node by either key can admit it, and reads from the verified token which keys signed. The node signs with
  both once it holds an SLH-DSA secret, and with its BLS key until then. Optional `node_name` / `company_name` claims.
- **Instance id**: `<company>-<node>-<key slug>`, where the slug is the key's tag and its first twelve characters. It is
  `service.instance.id` on log records and the `instance` label on metrics. It is built from the BLS key for as long as
  the token is signed with it, so loading an SLH-DSA secret changes no id.

## How we send it

| Signal  | Protocol          | Path            | Encoding                         | Cadence                         |
| ------- | ----------------- | --------------- | -------------------------------- | ------------------------------- |
| Logs    | OTLP/HTTP         | `/v1/logs`      | `application/x-protobuf`, gzip   | `BatchLogProcessor` (1s / ≤512) |
| Metrics | Prom remote-write | `/api/v1/write` | `application/x-protobuf`, snappy | `metrics_interval_secs` (60s)   |

- One base endpoint (`--telemetry-endpoint`), one JWT minted at startup, on `Authorization: Bearer <jwt>` for both
  signals.
- A JWT over 8 KB is sent in the body instead: the request has no `Authorization` header, the body starts with the JWT,
  and `X-Espresso-Token-Length` gives its length in bytes. `Content-Type` and `Content-Encoding` describe the payload
  after it. A token signed with SLH-DSA is about 23 KB, and the load balancer in front of the auth proxy refuses a
  header over 16 KB. `split_token_from_body` is the reader's side. A request with the JWT in its body does not follow
  redirects, which would send the JWT to the host they name.
- Logs: bounded mpsc inside the OTel layer (`try_send`; drop on full). Export retries 4× with exponential backoff (250ms
  / 1s / 4s) on transport errors and 5xx; 4xx and `AlreadyShutdown` are not retried. Survives ~1-5s proxy/aggregator
  restarts without loss.
- Metrics: dedicated `espresso-telemetry-metrics` thread with its own current-thread tokio runtime. Scrape → encode →
  snappy → POST. One final flush on shutdown.
- Neither path uses disk. Neither blocks consensus or the node's tokio runtime — log export runs on the OTel SDK's own
  thread; metrics on the dedicated thread above. Errors `warn!` only.

## Why

- **OTLP/HTTP for logs**: structured fields preserved end-to-end so the aggregator (Vector) can fan out to multiple
  sinks (S3, Datadog, …) without re-encoding. HTTPS-friendly through ALB.
- **Prom remote-write for metrics**: ships the existing `prometheus::Registry` unchanged. The alternative —
  re-instrumenting every call site against the OTel meter SDK — would be a much bigger diff for no functional gain.
- **Single auth proxy** in front of Vector verifies JWTs against the on-chain stake table. Vector stays unauthenticated;
  operators configure one URL plus a key they already have.
- **In-process push**: no operator-side agent (Vector / Otel Collector / node_exporter). Push works through
  NAT/firewalls; pull would need a scrape endpoint.
- **Opt-in, no PII**: identity is the staking key (already public); shipping is the operator's choice.

## Not in scope

- Token rotation. JWT TTL is 6 months and is **not refreshed mid-process** — restart-driven. Tighter window: lower the
  proxy's `--token-max-age` and accept the rotation cost.
- Disk buffering. Sustained outages drop events at the batch cadence.
- Tracing spans, profiling, events. Logs and metrics only.
- Non-Espresso sinks. The endpoint is the espresso auth proxy.
