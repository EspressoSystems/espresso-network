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
- keeps the finality certificate (`cert2`) of the last block of each epoch whole, and serves the leaves below it to
  nodes that catch up.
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
  signatures were changed. The stored data is corrupted or forged. The node logs an error that says what differs, and
  changes nothing.

A node that still fetches old blocks deletes nothing until it has the last block of each older 0.8 epoch, or of each one
above its pruned height. Until then it shows one of the missing heights.

To repair a mismatch at height `H`, compare the leaf hashes in the log with `parent_leaf_commitment` in the header of
block `H + 1` from a node that you trust (`/v1/availability/header/{H + 1}`):

- If that is the hash of the stored leaf, or the log only reports the signatures, the cert2 is wrong. Stop the node,
  delete the rows below, and start it again. It then asks its peers for the cert2. On Postgres the tables are in the
  schema `hotshot`.

  ```sql
  DELETE FROM certificate_signatures WHERE height = H AND source = 'cert2';
  DELETE FROM cert2 WHERE height = H;
  ```

- If not, the leaf is wrong, and other data can be wrong too. Restore the database from a backup, or sync a new one.

`signature_stripping_height` is the height up to which signatures are deleted.
