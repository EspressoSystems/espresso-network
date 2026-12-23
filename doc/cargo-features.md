# Cargo features for zkVM builds

Six crates gate node-side functionality behind an opt-in feature; their `default` feature lists are empty. Building
without the feature yields a build for constrained targets (SP1 zkVM, riscv32/riscv64). In-repo dependents enable the
features they need explicitly in their manifests.

| Crate                       | Feature       | Gates                                                                                                                                   |
| --------------------------- | ------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| espresso-types              | `node`        | L1 client, persistence traits, Fetcher L1 methods, block proposal, full alloy                                                           |
| hotshot-metrics             | `prometheus`  | the Prometheus backend (`PrometheusMetrics`); the `Metrics` traits and `NoMetrics` stay                                                 |
| hotshot-types               | `openssl`     | SLH-DSA and Ed448 key generation, signing and verification through OpenSSL; without it `fips205` and `crrl` verify; the types stay      |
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

Without the feature, `PublicKey::verify` in `hotshot_types::slh_dsa` verifies with the `fips205` crate, which is plain
Rust, so a zkVM build checks SLH-DSA signatures and certificates. `SecretKey::sign` keeps its signature and returns
`Error::Unsupported`. Key generation is compiled out, and a parsed secret key's public half is not checked against its
secret half.

Nodes verify with OpenSSL, so two implementations answer the same question. Whatever a zkVM light client derives from an
SLH-DSA signature, such as whether it accepts a certificate, matches the nodes only while `fips205` and OpenSSL agree on
every input. A disagreement would split guest light clients from nodes. The test
`backends_agree_on_valid_and_malformed_inputs` in `crates/hotshot/types/src/slh_dsa.rs` compares the two on a valid
signature and on malformed input for every parameter set, which is evidence and not a proof.

`fips205` is a dependency in every build, with its default features off: verification draws no random numbers, and
`default-rng` would add a use of `getrandom`, which has no zkVM backend. The workspace entry in the root `Cargo.toml`
sets `default-features = false`, since Cargo ignores it on the inheriting crate alone.

A node must not be built without the feature: it cannot sign, and it would verify with `fips205` where the rest of the
network uses OpenSSL. Tests do not catch a crate that forgot the feature: `hotshot-types` turns it on for its own tests
through a dev-dependency on itself, and Cargo unifies features across a workspace test build, while
`cargo build -p <binary>` does not. `hotshot_types::slh_dsa::SUPPORTED` is the feature as a constant. A host binary that
signs or verifies SLH-DSA asserts it at compile time:

```rust
const _: () = assert!(hotshot_types::slh_dsa::SUPPORTED);
```

## Footguns: Ed448 without `openssl`

The same feature gates Ed448 in `hotshot_types::ed448`. Without it, `Ed448PubKey::verify` verifies with the `crrl`
crate, which is plain Rust, so a zkVM build checks Ed448 signatures. `Ed448PrivKey::sign` returns `Error::Unsupported`,
and so does parsing a secret key, which derives its public key. Key generation is compiled out.

As for SLH-DSA, a zkVM light client matches the nodes only while `crrl` and OpenSSL agree on every input. Both check the
cofactored equation of RFC 8032, but crrl decodes the two points with x = 0 (the identity and the point of order 2),
which OpenSSL's decoder refuses: `ed448/pure.rs` refuses those two encodings, as a key and as R, before it calls crrl.
The tests in `crates/hotshot/types/src/ed448/tests.rs` run both backends on crafted inputs on which two RFC 8032
verifiers can disagree (torsion in R or in the key, small-order points, non-canonical encodings, S not below L), on
random corruptions, and against crrl's own signing. That is evidence, not a proof.

The tests run crrl's 64-bit backend, which the riscv64 SP1 target compiles too, apart from two carry helpers that x86_64
builds take from compiler intrinsics. A 32-bit target would select crrl's 32-bit backend (feature `w32_backend`), which
has its own field and scalar code. That backend passed the same tests
(`cargo test -p hotshot-types --lib --features crrl/w32_backend -- ed448::tests`) when this was written, but CI does not
run it.

`crrl` is a dependency in every build, pinned to one version, with only its `ed448` feature: an upgrade must pass those
tests again. It pulls `sha2` and `sha3` with their `std` feature, which the SP1 target provides. `SUPPORTED` above
covers Ed448 too: a node built without the feature would verify with `crrl` where the rest of the network uses OpenSSL.

The feature builds OpenSSL from source and links it statically: the workspace's `openssl` and `openssl-sys` dependencies
set `vendored`. A binary has one OpenSSL, so turning the feature on also moves everything else in that binary that uses
OpenSSL from the system library to the vendored one. In `espresso-node` that is `native-tls`, under `reqwest` and
`sqlx`.
