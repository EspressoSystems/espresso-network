# Light-client follower

A follower is an Espresso query node without stake. It does not run consensus; it follows the chain through the
[light client](../crates/light-client) and serves the same query API a staked query node serves: availability, node,
catchup, merklized fee/block/reward state, reward claims, stake tables, state certificates, config, explorer,
light-client proofs, submit.

## Running one

```sh
espresso-node \
  --l1-provider-url <L1 RPC URL> \
  --genesis-file data/genesis/decaf.toml \
  -- storage-sql --postgres-host ... \
  -- http --port 24000 \
  -- query --peers https://query.decaf.testnet.espresso.network \
  -- follower -- catchup -- config -- submit -- explorer
```

The `follower` module selects follower mode. Its upstreams are the query module's `--peers` (`ESPRESSO_NODE_API_PEERS`),
which must be set. The follower needs:

- the `storage-sql`, `http` and `query` modules: merklized state, rewards and the explorer need SQL storage;
- an L1 RPC, for fee deposits and the stake table, like any node;
- upstream query nodes with SQL storage that serve the `catchup`, `config` and (for `submit`) `submit` modules. Every
  such node serves the light client API, though upstreams on older releases also need the `light-client` module. The
  epoch catchup seed fetches through the catchup provider: `--state-peers`, or the upstreams when unset. Peers named in
  `--state-peers` must serve `/v1/light-client/header/{root}/{height}` (SQL query nodes); otherwise the seed fails and
  the follower walks every epoch.

It does not need staking keys, an orchestrator or cliquenet; those options are ignored. `--state-peers` and
`--config-peers` default to the upstreams. Telemetry is disabled with a warning: a follower has no staking key to
identify itself with.

Tuning, as options of the `follower` module (the first two) and top-level options:

- `--poll-interval` (`ESPRESSO_NODE_FOLLOWER_POLL_INTERVAL`, 1s): how often to poll the upstreams for new blocks.
- `--max-blocks-per-poll` (`ESPRESSO_NODE_FOLLOWER_MAX_BLOCKS_PER_POLL`, 10): how many blocks one poll ingests. Older
  heights are backfilled by the query service, so a fresh follower serves the tip promptly and fills history in the
  background. A fresh follower with `--prune` is the exception: it never fetches heights below its first block (see
  [Cold start](#cold-start)). Stake tables for epoch roots skipped this way, and at start, are caught up before
  following on: the LC contract supplies the commitment, and the stake tables come from L1 events at epoch roots proven
  against it. The tables of the epochs a seed skipped are stored afterwards by a background task, which runs at start
  and after each seed (see `doc/agents/architecture.md`).
- `--light-client-genesis <file>` (`ESPRESSO_NODE_LIGHT_CLIENT_GENESIS`): pin the light client's root of trust to a
  reviewed TOML file (see `crates/light-client-query-service/genesis/`) instead of deriving it from the network config
  fetched from the peers.
- `--bootstrap-epoch-catchup-timeout` (`ESPRESSO_NODE_BOOTSTRAP_EPOCH_CATCHUP_TIMEOUT`, 30s), top-level: bound of the
  wait for the stake table the follower needs, at startup and at each poll. Exceeding it or failing logs a warning and
  the next poll retries. With a stored network config, startup does not need the upstreams.

Against the native demo (`just demo-native`), node 0 on port 24000 serves everything a follower needs:
`-- query --peers http://localhost:24000 -- follower`.

## Metrics

The light client's metrics, and suggested alerts on them, are in the
[light client README](../crates/light-client/README.md).

## How it works

```
upstreams ──HTTP──▶ LightClient (verify) ──▶ follow loop ──▶ query database
                                                 │                │
                                                 │                └─▶ merklized state loop (fee, block, reward trees)
                                                 ├─▶ epoch root: stake table two epochs out, from L1
                                                 └─▶ transition block: DRB for the next epoch
```

Each poll fetches the verified chain height, then for every new block the leaf with its finality proof, the payload and
VID common, and the cert2 that finalizes it, and appends them to the query database. The merklized state loop that every
SQL query node runs recomputes the fee, block and reward trees from the stored chain and checks every root against the
header, so the state, reward and catchup endpoints need nothing from consensus.

At each epoch root the follower derives the stake table two epochs out from L1, exactly as a validator does, and at each
transition block it supplies the DRB the leaf carries. Stake tables, validators and block rewards come from that
coordinator; state certificates are fetched from an upstream on demand and validated against the L1-derived stake table.

`submit` forwards transactions to the first upstream that accepts them, after the usual block size check.

## Trust model

Verified from the upstreams: leaves (finality proof against the stake table of the block's epoch, rooted at the genesis
stake table and each epoch root's `next_stake_table_hash`), headers (Merkle inclusion against a verified leaf), payload
and VID common (against the header), cert2 (threshold signature), state certificates (`validate_state_cert`), merklized
state (recomputed locally).

Trusted like a validator: the L1 RPC, and the network config on first start (persisted, else fetched from
`--config-peers`). Pin `--light-client-genesis` to stop trusting the peers for the root of trust.

Not verified, liveness only: the upstreams' claimed block height and submit forwarding.

An answer that fails verification is asked for again at the next upstream, except for a cert2. The first upstream that
has a cert2 for a block decides, and the follower does not get past the block if that cert2 is bad.

Signatures count only above what the follower already trusts. To fetch a single leaf or header below a verified leaf, it
asks for hashes that lead to that leaf: a Merkle path for a header, and for a leaf the 0.8 header after it, which
commits to it. No header commits to a leaf from before that, so there the header is proven by hashes and the rest of the
leaf by signatures. A range of such leaves takes one more request, for the Merkle path to the header before the range:
with it, the headers in the range are checked against the block Merkle root in the header at its end. So until 0.8, a
poll that finds two or more new blocks needs an upstream that has the block Merkle state of the first one, and not only
the leaves. An upstream that refuses such a proof cannot get a signature proof accepted instead. At least one upstream
must therefore have every header and the full block Merkle tree, which a follower started with `--prune` lacks.

## What a follower cannot serve

| Endpoint               | Behaviour                                                         |
| ---------------------- | ----------------------------------------------------------------- |
| `state-signature/*`    | 404: only a validator signs light client states                   |
| `status/keys`          | 404: no validator keys                                            |
| `node/participation/*` | empty: participation is derived from votes                        |
| `node/vid/share/*`     | 404 when not stored: no request-response protocol to fetch shares |

Everything else is served from the same storage a staked query node fills from its decides.

## Cold start

A fresh follower starts serving from the tip. What follows depends on the `storage-sql` module's `--prune` option.
Without it, the follower backfills history like any fresh query node, and the merklized state loop replays from genesis,
so state, reward and catchup endpoints lag until the backfill completes; restore the database from a snapshot to skip
it. With it, the follower marks the heights below its first block as pruned and never fetches them, and the loop starts
from a snapshot at a recent epoch boundary, from peers, and skips the replay. Its trees then stay incomplete: lookups of
block proofs below that boundary, and of fee accounts that no block since then has touched, fail. `--prune` also drops
the totals that count from genesis: the transaction count, the payload size and the explorer summary are a 404. A
restart resumes from the height the database has reached.
