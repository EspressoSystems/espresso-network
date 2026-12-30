### Query nodes can delete the signatures of old certificates

Urgency: Low

No action is needed: this is off by default. After the upgrade to protocol version 0.8 the signatures of one certificate
take over a megabyte, and a query node stores about 3 MB of them for each block. A node with a SQL database, pruned or
not, and `light-client-query-service` can now delete them for old epochs:

- `ESPRESSO_NODE_STRIP_SIGNATURES` (default off) turns it on.
- `ESPRESSO_NODE_STRIP_SIGNATURES_RETAINED_EPOCHS` (default 1, minimum 0) is how many completed epochs before the
  current one keep their signatures. The current epoch always keeps them.

The signatures are deleted for good. Turning the option off stops further deletion and brings nothing back. For the
stripped epochs the node:

- keeps every header, payload and leaf, with the same hashes. Certificates in leaves are in digest form.
- keeps the finality certificate (`cert2`) of the last block of each epoch whole. A validator or query node of this
  release that catches up from this node needs no other signatures: it checks that cert2 and the hashes from there down
  to the leaf.
- answers 410 for the SLH-DSA cert2 of any other block.
- proves a leaf to a light client of this release through the header after the leaf. It cannot prove one to an older
  light client if the last block of the epoch is more than `ESPRESSO_NODE_API_SMALL_OBJECT_RANGE_LIMIT` (default 500)
  blocks above the leaf, unless that client trusts a nearer one.

Before you turn it on, upgrade the light client followers that read from the node to this release. An older follower
that is behind by more than the retained epochs takes the 410 as a failure and does not get past that block.

Postgres reuses the freed space for new blocks but does not return it to the disk. SQLite returns it bit by bit. The
filesystem storage is append-only and cannot delete signatures.

The cert2 of the last block of an epoch has to prove the epoch once it is stripped. If it does not, the node deletes
nothing from that epoch on, and looks again every five minutes. The log and one of these metrics give the height of that
block. The metrics are 0 otherwise.

- `signature_stripping_missing_leaf_height`, `signature_stripping_missing_cert2_height`: the leaf or the cert2 is not
  stored. The node asks its peers for it.
- `signature_stripping_mismatched_cert2_height`: the cert2 is stored, but it does not certify the stored leaf, or its
  signatures were changed. The stored data is corrupted or forged. The node logs an error that says what differs, asks
  its peers for the cert2, and replaces the stored one only with one that certifies the stored leaf.

The node goes on as soon as it has what was missing, so a node that lacks the last block of many epochs gets them one
after the other. Until it has them all, for each 0.8 epoch above its pruned height, it deletes nothing.

If a height stays in a metric, no peer sent a good answer:

- For a missing leaf or cert2, add a peer that has it. A node that stripped the epoch still has both.
- For a mismatch at height `H`, compare the leaf hashes in the log with `parent_leaf_commitment` in the header of block
  `H + 1` from a node that you trust (`/v1/availability/header/{H + 1}`). If it is the hash of the stored leaf, add a
  peer that has the cert2. If not, the leaf is wrong, and other data can be wrong too: restore the database from a
  backup, or sync a new one.

The node deletes the signatures of at most 40 blocks a second, so that it does not hold up consensus. If you turn this
on long after the upgrade, it can take days until the newest epochs are done.

`signature_stripping_height` is the height up to which signatures are deleted.
