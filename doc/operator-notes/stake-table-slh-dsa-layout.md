### Stake tables stored by this release cannot be read after a rollback

Urgency: Low

No action is needed to upgrade. This release adds a field to the validator records in the stake tables it stores (file
and SQL storage), and it still reads the tables that earlier releases stored.

If you roll back to an earlier release, that release cannot read the stake tables stored by this one. It logs
`Failed to load stake table history from persistence` and fetches those epochs again through catchup, so the restart
takes longer and needs peers and L1. One exception: with file storage, a stake table with a single validator, no block
reward and a stake table hash loads without its hash.

The v1 API responses of `node/validators/{epoch}` and `node/all-validators` gain a `slh_dsa_key` field. JSON clients are
not affected. Clients that read the binary (bincode) form must use the types of this release.
