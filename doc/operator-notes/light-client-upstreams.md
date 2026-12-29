### Followers and light clients need an upstream with the full block Merkle tree

Urgency: Low

This affects you if you run a follower (`-- follower`) or `light-client-query-service`. The light client no longer
accepts signatures for a leaf or header below one it has already verified when a hash proof exists. An upstream must
prove that header with a Merkle path instead. Each range of leaves from before 0.8, as in backfill, takes one more
request for such a path.

Include an upstream with all headers and the full block Merkle tree, such as an archive query node. A follower started
with `--prune` lacks the part below its first block, so it is not enough as the only upstream.

The block Merkle state of the upstream must also keep up with the chain. A leaf or header is proven under a newer one
that the light client has verified, so the request fails until the state of an upstream reaches that newer height. The
light client then tries again. From 0.8 on, an upstream can serve the leaves in between instead, if they are few.

The light client asks the next upstream when one serves something that fails verification. To give
`light-client-query-service` more than one, set `LIGHT_CLIENT_ESPRESSO_URL` to a comma-separated list. A single URL
works as before.
