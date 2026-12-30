### Storage limits in bytes

Urgency: Low

No action is needed with the default settings. Post-quantum certificates make a leaf about 3 MB instead of a few KB, so
limits that were counts are now also bounded in bytes:

- `ESPRESSO_NODE_PRUNER_BATCH_BYTES` (default 100 MB) ends a pruner batch before `ESPRESSO_NODE_PRUNER_BATCH_SIZE`
  blocks when their certificates and payloads are large. Raise it if you raised the batch size to prune faster.
- `LIGHT_CLIENT_DB_MAX_LEAF_BYTES` (default 100 MB) evicts cached light client leaves before
  `LIGHT_CLIENT_DB_NUM_LEAVES` is reached. Raise it if you raised the number of leaves.

`ESPRESSO_NODE_API_SMALL_OBJECT_RANGE_LIMIT` (default 500, a count) is new. It sets the largest leaf range and the
longest light client leaf proof that a query node serves. Keep the default on any node that other nodes list as a peer
or that light clients use: they ask for up to 500 leaves at once and do not read the limit that the node advertises. A
lower limit fails those requests, and a node that has no other peer to ask can get stuck repeating them. A leaf range
does not need a lower limit because of post-quantum certificates: it holds them in digest form, under 2 MB for 500
leaves.

Consensus storage on Postgres and SQLite no longer keeps the leaf and certificates of every decided view until
retention, only the newest. What earlier releases left goes as it passes
`ESPRESSO_NODE_CONSENSUS_STORAGE_TARGET_RETENTION`, about a week by default. On Postgres the table files do not shrink
without a `VACUUM FULL`.

This holds while the node can store decided blocks in its query database. If that keeps failing, nothing is lost at
first: the decided views wait in consensus storage and are stored when the database is back. Views older than the
retention window are then deleted, which bounds the disk space, but the bound is large. The window does not go below
`ESPRESSO_NODE_CONSENSUS_STORAGE_MINIMUM_RETENTION`, 130,000 views by default, and with post-quantum certificates a
waiting view takes about 4.5 MB, so that is about 600 GB. Alert on the counter of failed passes,
`consensus_decide_processor_failures`, or on disk usage. After an outage longer than the window the node gets the blocks
it missed from its peers.
