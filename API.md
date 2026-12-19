Espresso nodes provide both a HTTP/JSON and gRPC API, served by the `espresso-api` crate at `crates/espresso/api`.

The v1 API is a set of hand-written Axum routes over traits defined in `crates/espresso/api/src/v1/`.

The node implements the API traits in `crates/espresso/node/src/api/state.rs`.

v1's `node/stake-table/{epoch}` and `node/stake-table/current` give each peer of a stake table selected from L1 an
`account`, the validator's L1 address as `0x`-prefixed lowercase hex. As on v2, follow a validator by it, since the
consensus key can change. The field sits beside those of `PeerConfig`, so a client that parses a peer as `PeerConfig`
reads the response as before, which `crates/espresso/api/tests/v1_stake_table.rs` pins. The DA stake tables, the config
responses and the participation routes carry no account: match a participation key against the same epoch's stake table.

## The v2 API

The v2 API is defined entirely in protobuf. Each rpc in `crates/espresso/api/proto/v2/*.proto` is the single definition
site for an endpoint: the rpc signature gives the request and response types, the `google.api.http` option gives the
HTTP route, and the comments become the generated documentation.

From those files, `crates/espresso/api/build.rs` generates everything else into the build's `OUT_DIR` on every build.
None of it is committed:

- `espresso.api.v2.rs`: message types and the tonic server traits (clients are not generated)
- `espresso.api.v2.serde.rs`: canonical protoJSON Serialize/Deserialize impls for the message types (pbjson)
- `espresso.api.v2.rest.rs`: Axum handlers that transcode HTTP/JSON onto the tonic service traits
- `espresso.api.v2.openapi.json`: OpenAPI 3.0 document for the REST routes, served at `/v2/docs/openapi.json` with
  Swagger UI at `/v2` and Scalar at `/v2/scalar` (produced by the hand-written build-script module
  `crates/espresso/api/build/openapi.rs`)

One implementation of a tonic service trait therefore serves both transports: `serve_axum` mounts the generated
`*_rest_router` functions under `/v2/...`, and `serve_tonic` registers the tonic servers plus gRPC reflection (the
descriptor set is exported as `espresso_api::FILE_DESCRIPTOR_SET`).

### What is served today

`StatusService`, `TokenService`, `NodeService`, `ConfigService`, `DatabaseService`, `AvailabilityService`,
`MerklizedStateService`, `RewardStateService`, `StateSignatureService`, `SubmitService`, `ExplorerService`,
`CatchupService` and `LightClientService`, served under `/v2/status/...`, `/v2/token/...`, `/v2/node/...`,
`/v2/config/...`, `/v2/database/...`, `/v2/availability/...`, `/v2/merklized-state/...`, `/v2/state-signature/...`,
`/v2/submit/...`, `/v2/explorer/...`, `/v2/catchup/...` and `/v2/light-client/...`.

- `NodeService` carries over every v1 `node` endpoint except `oldest-block` and `oldest-leaf`. Where v1 has a route per
  epoch and a `current` route, v2 has one route with an optional `epoch` parameter, as it does for the block reward;
  where v1 has a route per way of naming a block, v2 has one route with an optional parameter per naming, of which
  exactly one must be given. `/v2/node/block-height` duplicates `/v2/status/block-height` because v1 has both. The
  transaction count and the payload size count from genesis, so only nodes that keep every block have them. A node
  started with `--prune` or `--lightweight` has none: these routes are a 404 on v1 and v2, and so is the explorer
  summary, which counts transactions from genesis. A stake table entry and a participation entry name their validator by
  `consensus_key`, the key the epoch's stake table holds, of either signature scheme, and by `account`, its L1 address.
  The key changes when a validator rotates it or the network changes scheme and the account does not, so follow a
  validator by account. A stake table that was configured rather than selected from L1 has no accounts. `stake_key` and
  `key`, the BLS-typed fields that named the key before, are deprecated in favor of `consensus_key`. They hold the same
  key when it is a BLS key and are unset when it is not, which is every entry from the first SLH-DSA epoch on: epoch
  R+2, where R is the epoch of the first 0.8 epoch root, announced once the upgrade is decided. protoJSON omits an unset
  field, and a gRPC client reading through the unset message gets its default, an empty key string, not an error.
  Clients must read `consensus_key` before then. `Validator.slh_dsa_key` and `Validator.ed448_key`, the SLH-DSA and
  Ed448 keys a validator registered, are TaggedBase64, where v1 writes the same 32 and 57 bytes as `0x` hex. The stake
  table of a post-quantum epoch names the validator by the pair: its `consensus_key` is TaggedBase64 under a tag of its
  own, `SLH_DSA_SHA2_128F_ED448_VER_KEY`, whose bytes are the SLH-DSA key's, then the Ed448 key's.
  `NodeKeysResponse.consensus_key`, which `StatusService` serves, shares the name but is BLS-typed and stays the node's
  own BLS key, whatever scheme the epoch signs with; its `slh_dsa_key` and `ed448_key` are the node's post-quantum pair.
- `ConfigService` serves v1's config module as typed messages. `hotshot` carries every consensus parameter, including
  the genesis membership and the DA committee overrides. The comment on `HotshotConfigResponse` in `config.proto` says
  what it drops from v1's orchestrator wrapper. `runtime` carries the identity, endpoints, storage settings and enabled
  modules. The genesis and the catchup, proposal-fetcher and L1 tuning stay on v1, and the L1 URLs are reported as a
  count because they can carry credentials. Nodes joining through `--config-peers` still fetch the full config from v1.
  The peers in `hotshot` are stake table entries and name the key they were configured with, whatever the current epoch
  signs with: the genesis membership and the DA committee of mainnet and decaf are configured by BLS key, so they keep
  the deprecated `stake_key` after the switch to SLH-DSA, and a peer configured by SLH-DSA key has only `consensus_key`.
  Like the v1 `config` module it is only mounted when the node enables that module, and a disabled node answers its
  routes with a 404 in the v2 error envelope.
- `DatabaseService` mirrors v1's table sizes and migration status.
- `AvailabilityService` carries over every v1 `availability` endpoint. A single lookup takes exactly one selector as a
  query parameter, such as `?height=`, `?hash=` or `?payloadHash=` for a block. The `stream/*` subscriptions are
  server-sent events under `/v2/availability/stream/...`, one JSON `data:` frame per item. An error arrives as an
  `event: error` frame holding the error envelope and ends the stream. The `*-ranges` batch endpoints are POSTs.
  `HeaderResponse` is a `oneof` whose arm names the protocol version, and the header messages live in `common.proto`
  because `NodeService` serves them too. Byte fields v1 writes as JSON integer arrays, such as the DRB result and the
  ADVZ proof indices, are protobuf `bytes`, base64 in JSON, and certificates list who signed as booleans by stake table
  position rather than v1's bitvec layout. A block range is one response message, so a large one can exceed a gRPC
  client's default 4 MB decode limit, which clients reading block ranges over gRPC should raise.
- `MerklizedStateService` serves the block and fee merkle trees: a path lookup per tree and the newest persisted state
  height. A path reuses the `AdvzMerkleNode` messages a VID share carries, a oneof over jellyfish's four node variants,
  and every hash, index and element keeps the `FIELD~` TaggedBase64 encoding jellyfish gives it. The proof is the same
  bytes v1 serves, in a shape a client can walk node by node, though recomputing a leaf hash still needs ark-serialize.
  An account with no fee entry has a balance of zero. Two v1 shapes collapse: the height and commitment snapshot
  selectors become query parameters on one route per tree, exactly one required, and v1's two block-height routes both
  read the same `get_last_state_height`, so v2 serves that number once. A pruned snapshot is a 410 on v1 and a 404 on
  v2, which has no gone code. Reward balances, proofs and claim inputs stay a 404.
- `RewardStateService` serves the reward tree (`RewardMerkleTreeV2`) under `/v2/merklized-state/reward/...`: an
  account's balance and its proof, the L1 claim input, paged reward amounts, and the serialized tree. A balance or proof
  takes an optional `height`, absent meaning the newest height the light client contract finalized, where v1 has a route
  for each. The account balance and the claim input's lifetime rewards are decimal strings, where v1 serves them as `0x`
  hex, and a page of reward amounts comes in the tree's own order, where v1 reverses it. The serialized tree is one
  message, so a large one can exceed a gRPC client's default 4 MB decode limit. The routes over the older
  `RewardMerkleTreeV1`, its account proof and its path lookup, stay on v1. v2 has no path lookup for
  `RewardMerkleTreeV2`: v1's reads merklized-state tables no reward tree populates, so it cannot succeed, and the proof
  route already serves an account's path.
- `StateSignatureService` serves this node's light client state signature for a block. A node keeps signatures only for
  recent blocks, so an older height is a 404 on both versions. Its fields take the names `StateCertV2Response` uses for
  the same values, where v1 writes `state`, `next_stake`, `signature` and `v2_signature`. A validator without SQL query
  storage serves it on v1 only, as it does every v2 service.
- `SubmitService` hands a transaction sent as a JSON body to the node for sequencing. v1 decodes that body as either VBS
  or JSON by `Content-Type`, while v2 REST is protoJSON only and gRPC carries binary protobuf, so a client submitting
  VBS stays on v1. The route is `/v2/submit/transaction` rather than mirroring v1's `submit/submit`. Like the v1 module
  it is mounted only when the node enables `submit`, and a disabled node answers its path with a 404 in the v2 error
  envelope.
- `ExplorerService` serves v1's explorer module. v1 spells each way of naming a block or transaction as its own route,
  and v2 collapses them into one route per operation with the identifier as parameters: a block is `?height=` or
  `?hash=`, a transaction `?height=&offset=` or `?hash=`, and neither given means the latest, as v1's `latest` list
  routes do, which v2 extends to the single block and transaction lookups. The `block` and `namespace` transaction
  filters become mutually exclusive parameters on the same route. The histograms are the one reshaped response: v1
  serves four parallel arrays it documents as equal length and indexed by `block_heights`, and two of them hold nulls a
  proto `repeated` field cannot carry, so v2 serves one point per block instead. Amounts keep the rendered form v1
  writes, currency code and all. Like the v1 module it is mounted only when the node enables `explorer`, and a disabled
  node answers its routes with a 404 in the v2 error envelope.
- `CatchupService` serves the module peers fetch state from when they fall behind, and like the v1 module it is always
  mounted on a SQL node. The routes over the fee, block and reward trees name the state they want by the
  `(height, view)` the asking node is replaying, which is why these are not the snapshot selectors `merklized-state`
  takes. The routes that name a set of accounts are POSTs with the set in the body. A tree built for a set of accounts
  is served as opaque bincode bytes, a `FeeMerkleTree` or a `RewardMerkleTreeV1`, since a peer feeds it straight back
  into the tree type and `merklized-state` already gives a caller a typed way to read one node. The whole v2 reward tree
  is the same bincode bytes the `merklized-state` reward tree route serves, so every tree in the module decodes the same
  way. v1's `reward-accounts-v2` and `reward-amounts` are not carried over, since both answer every request with a
  deprecation 404. Like the reward balances, the fee balance is a decimal string, where v1 serves it as `0x`-prefixed
  hex. Accounts in proofs are lowercase `0x`-prefixed hex.
- `LightClientService` serves the proofs a light client checks against state it already trusts. Where v1 has a route per
  way of naming a leaf or header, v2 has one request with alternative fields, and a known-finalized height is an
  optional field rather than a second route. Every proof is typed, built from the messages `availability` and
  `merklized-state` already publish, so a leaf proof is its leaf chain plus a `FinalityProof` whose arm names the commit
  rule. Stake table events carry the contract's fields under their proto names (`bls_vk`, so `blsVk` in JSON, where the
  contract writes `blsVK`), with curve coordinates as `0x`-prefixed hex, amounts and timestamps as decimal strings, and
  signature and key bytes as `bytes`, base64 in JSON, where v1 writes `0x` hex. `undelegation_id` is a `uint64`, which
  JSON also writes as a decimal string. The multi-namespace route takes its namespace list in a body rather than v1's
  TaggedBase64 path segment, so it caps the list at 100 distinct namespaces where v1 is capped by the URL length. v1's
  batch `payload/ranges` is `POST /v2/light-client/payload-ranges`. A range of payloads or namespace proofs is one
  response message, so a large one can exceed a gRPC client's default 4 MB decode limit. Like the v1 module it is served
  on every SQL query node.

Everything else a client needs is still on v1. Every route in the OpenAPI document is a route `serve_axum` mounts: the
tests in `crates/espresso/api/src/axum.rs` pin the documented set to a reviewed route list and probe each documented
path against the mounted v2 router.

### Adding an endpoint to an existing service

1. Define the rpc in the service's proto file, for example `crates/espresso/api/proto/v2/status.proto`:

   ```proto
   message GetUptimeRequest {}

   message UptimeResponse {
     // Seconds since the process started, not since it last decided a block
     uint64 seconds = 1;
   }

   service StatusService {
     // ...existing rpcs...

     // Get the seconds since the node started
     rpc GetUptime(GetUptimeRequest) returns (UptimeResponse) {
       option (google.api.http) = {get: "/v2/status/uptime"};
     }
   }
   ```

   Request message fields become HTTP query parameters, or the JSON body for a POST (see the rules below).

   Proto comments are published API surface: an rpc comment becomes the operation summary, and a field comment becomes
   the parameter or property description. So comment an rpc, and comment a field whose units, encoding, or zero value a
   caller cannot guess (`in ESP (decimal string)`, `TaggedBase64`, `zero before the node has seen a view`). Do not
   comment a message to restate its own name: `// Latest block height response` above `message BlockHeightResponse` only
   adds a line to keep in sync.

2. Regenerate:

   ```sh
   nix develop --command cargo check -p espresso-api
   ```

   The generated code is not committed, so the proto change is the whole diff.

3. Implement the new trait method in `crates/espresso/node/src/api/state.rs`. The build fails there until you do, which
   is the complete to-do list. Follow the local pattern: a thin tonic method that delegates to the v1 trait method where
   one exists (otherwise fetches from the data source), converts to the proto type through a `From` impl in
   `crates/espresso/api/src/render.rs` where espresso-api can name the source type (inline otherwise), and maps errors
   with `to_status` so `AvailabilityError::NotFound` becomes gRPC `not_found` / HTTP 404.

4. Verify:

   ```sh
   nix develop --command cargo test -p espresso-api
   ```

   For a request against a running node, start one with SQL storage (v2 is only mounted by `serve_axum`) and curl the
   route. gRPC can be exercised with `grpcurl` against the tonic port; reflection is enabled.

### Adding a new service

1. Create `crates/espresso/api/proto/v2/<name>.proto` (the build globs the directory, so no build script change) with
   the service, its rpcs, and their `google.api.http` options.
2. Regenerate as above.
3. Implement the generated `<name>_service_server::<Name>Service` trait on `NodeApiStateImpl`.
4. Wire the transports in `crates/espresso/api/src/lib.rs`: add the trait bound to `serve_axum`, `router_v2` and
   `serve_tonic`, merge `rest::<name>_service_rest_router(...)` in `router_v2`, and `add_service` the tonic server in
   `serve_tonic`.
5. Update the tests in `crates/espresso/api/src/axum.rs`: implement the new trait on `MockV2State`, and add the new
   routes to the expected set in `v2_openapi_spec_documents_the_proto_routes`. That test is the tripwire keeping the
   OpenAPI document and the mounted routes in step, so it fails on purpose until the list is updated.

A service gated on an `OptionalModules` flag, as `ConfigService` is on `config`: mount it behind that flag in
`router_v2` and `serve_tonic` (`add_optional_service`), register its paths when the flag is off as
`router_config_disabled` does so they still answer in the error envelope, and enable the flag in
`v2_documented_routes_are_mounted`.

### Rules and caveats

- Field and rpc numbers are frozen once released. Only make additive changes: new fields, new rpcs, new messages. Never
  renumber, reuse, or change the type of an existing field. `just proto-check` enforces this on every PR: it checks the
  protos' formatting with `buf format`, and when a proto changed it runs `buf breaking` with the `PACKAGE` rules
  (`crates/espresso/api/proto/buf.yaml`) against the merge base with the PR's base branch, so deleting an rpc or a
  service fails it as well as changing a field. Run it locally as `just proto-check`, and fix formatting with
  `buf format -w crates/espresso/api/proto`. The rules compare a field's message type by name, so renaming a message a
  field refers to counts as a break even though the wire bytes are unchanged. buf does not read the `google.api.http`
  annotation, so a changed route is not caught by it.
- A rename is therefore an addition. Add the new name as a new field, or a new rpc, and mark the old one
  `[deprecated = true]` (`option deprecated = true` on an rpc), which the OpenAPI document flags. Serve both until
  clients have moved: fill in both in responses and accept either in requests. The exception is a value the old field's
  type cannot hold, for which the old field is left unset, as the BLS-typed `stake_key` and `key` are for an SLH-DSA
  key. prost marks the old Rust field `#[deprecated]`, so each handler that still touches it needs
  `#[expect(deprecated, reason = "...")]` to pass `just lint`. Then delete the old field and `reserved` its number and
  name, so neither is ever reused.
- An rpc is a GET, or a POST when it changes state or its input cannot be flat. A POST binds the whole request message
  as its protoJSON body (`body: "*"`) and refuses a query string with a 400.
- v2 addresses resources with flat query parameters, not v1-style path parameters: one static route per rpc, with every
  field of the request message as a query parameter, so a future block-height lookup is `/v2/...?height=5` rather than
  `/v2/.../5`. This is deliberate. The route lives in the proto annotation and stays a constant, so adding a parameter
  is an additive proto change rather than a new URL shape, and a single binding serves both gRPC and REST.
  `/v2/node/transaction-count?from=100&to=200&namespace=1` is the rule in practice, with every parameter optional.
- Consequently request messages must stay flat: scalars and `optional` scalars only. The generated handlers extract with
  `axum::extract::Query`, and `serde_urlencoded` cannot decode repeated or nested message fields, so a request message
  with a `repeated` or message-typed field would fail every request; `build/openapi.rs` refuses to build one. It also
  refuses an enum field, which would decode by value name but not by the number protoJSON also allows. Structured input
  goes in a POST body, not a nested request message on a GET. Responses have no such limit: a `map` is allowed there and
  renders as a JSON object whose keys are the stringified map keys, which is how `/v2/availability/block-summary`
  carries its per-namespace totals.
- Every rpc gets its own request message, even when two are field-for-field identical, so either can take a parameter
  later without touching the other's generated type. Responses are shared where two rpcs genuinely return the same
  thing, as the validator routes do. A GET's request message never reaches the OpenAPI document, since its fields are
  inlined as query parameters, so only response messages and POST bodies become schemas.
- `build/openapi.rs` refuses any other verb, a GET with a body, a POST without one, a partial body and a path template
  before any code is generated. `crates/espresso/api/tests/openapi_guards.rs` covers the refusals, and every build
  covers the passing direction.
- Unknown fields are rejected rather than ignored, in both JSON bodies and query strings: any query parameter on a
  parameterless endpoint is a 400. This is pbjson's default and is worth keeping, since a typo'd parameter would
  otherwise return a confidently wrong response. Those rejections come from `axum::extract::Query` or `Json`, not from
  the handler, so they arrive as plain text, and `axum::v2_error_envelope` rewrites them into the envelope below, which
  is why the v2 routers are layered with it in `serve_axum`. The layer covers the mounted routes only: a request to an
  unknown path under `/v2/`, or a known path with the wrong method, is answered by the router before the layer runs and
  keeps axum's plain-text body.
- Build inside the nix shell. `prost-build` shells out to `protoc`, and the shell pins its version.
- `tonic-rest` is pinned with `=` because its runtime half is on the public HTTP path: it renders every v2 error body
  and copies request headers into tonic metadata. Read the diff before bumping it.
- JSON is canonical protoJSON (generated by pbjson): lowerCamelCase field names, 64-bit integers as decimal strings,
  bytes as base64, enums as their value names (`SYNC_STATUS_PRESENT`), oneofs flattened into the parent object, defaults
  omitted (so a zero-valued field is absent, not `0`, and an empty list is absent, not `[]`). That last rule reaches
  further than it looks: the genesis header is served with no `height` key at all, and an L1 block finalized at zero
  with no `number`, where v1 writes both. A generated client reads the field's default and is unaffected; a hand-written
  one must treat absent as zero. Marking a response field `optional` would emit it at zero, which is deliberately not
  done unless absent and zero mean different things. Certificate vote data keeps its epoch and block number `optional`
  because the vote commitment hashes an absent value differently from zero, and the explorer histograms keep a block's
  time and size `optional` because v1 serves a null for a value it does not have. Standard protobuf tooling can generate
  compatible clients. Deserialization accepts both camelCase and the original proto field names, so query parameters
  keep their snake_case proto names. Every request field is `optional`, which the build enforces, so a handler can tell
  an omitted parameter from a zero one: the ones an endpoint cannot do without are refused with a 400, and the rest
  carry their meaning when absent in the field's own documentation. The shape is pinned by
  `crates/espresso/api/tests/proto_json.rs`.
- Only `serve_axum` (the SQL storage mode) mounts the v2 routes and their docs. `serve_axum_fs`, `serve_axum_status`,
  and `serve_axum_bare` serve v1 only, so v2 requests 404 there. `TestNetwork` defaults to filesystem storage when a
  test does not configure storage, which is why v2 endpoints need a SQL-backed network to exercise.
- HTTP errors follow the Google API error model:
  `{"error": {"code": 400, "message": "...", "status": "INVALID_ARGUMENT"}}`, derived from the tonic `Status` returned
  by the trait implementation.
- The vendored `crates/espresso/api/proto/google/api/` protos exist only so protoc can resolve the `google.api.http`
  annotation; they are build-time inputs, trimmed to the definitions.
