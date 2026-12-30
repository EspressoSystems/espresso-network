### Query nodes can lack the signatures of old epochs

An operator can let a query node delete the SLH-DSA signatures of completed epochs. This is off by default and applies
to blocks of protocol version 0.8 and later. For such an epoch:

- `/v1/availability/leaf/{height}` returns the leaf with its certificates in digest form, as the leaf ranges always do.
  The leaf hash is the same.
- `/v1/availability/cert2/{height}` and `/v1/catchup/{height}/cert2` answer 410 at once, except for the last block of
  the epoch, whose certificate stays whole. In the v2 API the status is `NOT_FOUND`.

What to change: treat the 410 like a 404 from that node, and do not retry it there. Another node may still have the
certificate. To prove an old leaf without it, ask for a light client leaf proof with `?inclusion=true`, or follow the
parent commitments up to the last block of its epoch and verify the cert2 of that block. Rust light clients need this
release to take the 410 as an absent certificate.
