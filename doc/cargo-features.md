# Cargo features for zkVM builds

Six crates gate node-side functionality behind an opt-in feature; their `default` feature lists are empty. Building
without the feature yields a build for constrained targets (SP1 zkVM, riscv32/riscv64). In-repo dependents enable the
features they need explicitly in their manifests.

| Crate                       | Feature       | Gates                                                                                                                                   |
| --------------------------- | ------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| espresso-types              | `node`        | L1 client, persistence traits, Fetcher L1 methods, block proposal, full alloy; turns on `hotshot-types/openssl`                         |
| hotshot-metrics             | `prometheus`  | the Prometheus backend (`PrometheusMetrics`); the `Metrics` traits and `NoMetrics` stay                                                 |
| hotshot-types               | `openssl`     | SLH-DSA key generation, signing and verification through OpenSSL; the key, signature and certificate types in `slh_dsa` stay            |
| hotshot-query-service-types | `sqlx`, `web` | sql storage types; events-service error conversion and `http_client::ClientError` impl (error types stay unconditional via disco-types) |
| espresso-utils              | `full`        | node and tooling helpers (clap, tokio, reqwest, ...); the pure `ser` module stays                                                       |
| light-client                | `client`      | host query client, sqlite storage, query-service provider; `state.rs` and `consensus/` stay                                             |

- `espresso-types/testing` implies `node`. `light-client/testing` implies `client` but not `rlp`.
  `espresso-utils/testing` implies nothing; request `full` alongside it where needed.
- Types, serde, `Committable` impls, the `SeqTypes: NodeType` impl and pure validation compile without `node`.
- Cargo silently ignores `default-features = false` on workspace-inherited deps; alloy (external, default-on features)
  is declared directly (non-inherited) in the affected crates for this reason. The six in-repo crates need no such
  workaround since their defaults are empty.
- CI coverage: `just check-features-ci` (host feature powerset) and `just check-sp1-target` (SP1 target build of the
  `sp1/target-check` probe crate, which also carries the getrandom zkVM workarounds).

## Footguns: panics without `node`

`SeqTypes: NodeType` must stay implemented, so proposer and L1 code paths keep their signatures and panic with
`unimplemented!` when called without the feature:

- `ValidatedState::validate_and_apply_header` (`crates/espresso/types/src/v0/impls/state.rs`): always panics.
- `BlockHeader::new` for `Header` (`crates/espresso/types/src/v0/impls/header.rs`): always panics.
- `EpochCommittees::add_epoch_root` (`crates/espresso/types/src/v0/impls/committee.rs`): always panics.
- `get_l1_deposits` (`crates/espresso/types/src/v0/impls/state.rs`): panics only if the chain has a fee contract and the
  header references a finalized L1 block; otherwise returns `[]` like the node build.
- `Fetcher::initial_supply_or_fetch` (`crates/espresso/types/src/v0/impls/stake_table.rs`): returns the hardcoded supply
  for a known stake table contract; for any other contract, panics unless `initial_supply` was pre-populated. Reachable
  through `fetch_and_calculate_block_reward`.

Functions with no non-node callers are compiled out instead (e.g. `EpochCommittees::reload_stake`, the `L1Client`
cluster): calling them without `node` is a compile error, not a panic.

## Footguns: SLH-DSA without `openssl`

`PublicKey::verify` and `SecretKey::sign` in `hotshot_types::slh_dsa` keep their signatures without the feature and
return `Error::Unsupported`, so every SLH-DSA signature and certificate fails to verify in a zkVM build. Key generation
is compiled out, and a parsed secret key's public half is not checked against its secret half.

A caller that reduces verification to yes or no reads `Unsupported` as an invalid signature, so a node built without the
feature rejects every SLH-DSA message and reports nothing else. Tests do not catch a crate that forgot the feature:
`hotshot-types` turns it on for its own tests through a dev-dependency on itself, and Cargo unifies features across a
workspace test build, while `cargo build -p <binary>` does not. `hotshot_types::slh_dsa::SUPPORTED` is the feature as a
constant. A binary that verifies SLH-DSA asserts it at compile time:

```rust
const _: () = assert!(hotshot_types::slh_dsa::SUPPORTED);
```

Applying a stake table event that carries an SLH-DSA key (`StakeTableV4`) verifies its proof of possession. Without the
feature, or when OpenSSL fails, that is a fatal `StakeTableError::SlhDsaUnavailable`, never a rejected key, so a node
that cannot verify stops instead of deriving another stake table hash. `espresso-types`' `node` feature turns the
feature on for every native build; a zkVM light client stops at the first such event.

The feature builds OpenSSL from source and links it statically: the workspace's `openssl` and `openssl-sys` dependencies
set `vendored`. A binary has one OpenSSL, so turning the feature on also moves everything else in that binary that uses
OpenSSL from the system library to the vendored one. In `espresso-node` that is `native-tls`, under `reqwest` and
`sqlx`.
