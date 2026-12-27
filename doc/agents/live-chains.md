# Inspecting live chains

Query-service base URLs:

- Mainnet: `https://query.main.net.espresso.network`
- Decaf testnet: `https://query.decaf.testnet.espresso.network`

v1 routes are declared in `crates/espresso/api/src/axum/routes.rs`; v2 endpoint paths live in the `google.api.http`
annotations in `crates/espresso/api/proto/v2/*.proto`. Unversioned and `/v0/` paths are rewritten to `/v1/` before
routing (`rewrite_legacy_uri` in `crates/espresso/api/src/axum.rs`).

- `/v1/status/block-height`
- `/v1/status/metrics` - Prometheus text. `consensus_genesis{base_version,upgrade_version,genesis_version}` is the
  node's genesis file, not the version in force: after an upgrade `base_version` stays at the old version until the
  file changes. `consensus_version{rev,desc,timestamp}` is the build. Registered in `init_node`
  (`crates/espresso/node/src/lib.rs`). `consensus_disk_info{backend,fs,class,journal_mode,synchronous,auto_vacuum}` and
  `consensus_disk_fsync_micros{stat}` come from the startup storage probe
  (`crates/espresso/node/src/persistence/storage_probe.rs`); `consensus_disk_*` is absent only for nodes running the
  Postgres backend, which has no local storage to probe.
- `/v1/config/runtime` - node runtime config, including the parsed `genesis`
- `/v1/config/hotshot` - HotShot config, including the stake table it started from
- `/v1/availability/header/{height}` - block header (`version` is the protocol version in force, `l1_finalized`,
  `timestamp_millis`)
- `/v1/availability/leaf/{height}`
- `/v1/node/transactions/count`
- `/v1/catchup/{height}/{view}/...` - state proofs
- `/v1/docs/openapi.json` - full route list; `/v1` serves Swagger UI

`/version` is unversioned and returns the crate version, not the protocol version. There is no `/status/version` route.

`scripts/fetch-network-facts <dir>` snapshots the above for both networks.
