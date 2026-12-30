### Light-client leaf proofs can go through the 0.8 header

A 0.8 header commits to its parent leaf, so a leaf can be proven by the header after it and a Merkle path, without
checking a signature. The leaf-proof routes return this proof only to a client that asks for it: with `?inclusion=true`
on the v1 `light-client/leaf/...` routes, or the `inclusion` parameter of `GET /v2/light-client/leaf`. A client that
does not ask gets the same proofs as before.

An operator can let a query node delete the signatures of old SLH-DSA certificates, which is off by default. Such a node
has no signature proof for most old 0.8 leaves. If you verify leaf proofs yourself, support the new proof before the
network upgrades to 0.8:

- Rust: use the `light-client` crate from this release or later.
- Your own verifier: ask for the `Inclusion` proof (the `inclusion` arm on v2) and check that the header it holds is at
  the next height, that its `parent_leaf_commitment` is the commitment of the leaf you recomputed, and that its Merkle
  path is valid under the `block_merkle_tree_root` of the anchor. The anchor is at least 2 above the leaf. It is the
  leaf at the `finalized` height you sent. If you sent none, it comes with the proof. You must then check that it is in
  the same epoch as the leaf, and verify its `cert2` against the stake table of that epoch. Otherwise the keys of any
  later epoch are enough to forge an old leaf. Take the leaf from v1: its commitment covers the signatures of its
  certificates or their digest, and v2 does not report either for SLH-DSA yet.
