### Leaf and cert2 responses can hold SLH-DSA certificates without their signatures

After the upgrade to protocol version 0.8, SLH-DSA signatures replace the BLS signature of a certificate, and take over
a megabyte in each. The API serves many certificates in digest form: the signer bits and a SHA-256 digest of the
signatures. In the v1 API the `signatures` field of a certificate stays a pair of a tagged value and the signer bits,
and the tag tells the form:

- `SLH_DSA_SHA2_128F_QC`: the certificate with its signatures.
- `SLH_DSA_SHA2_128F_QC_DIGEST`: the digest form, whose value is the 32-byte digest.

BLS certificates (`BLS_SIG`) do not change. Nor does the certificate of the upgrade to 0.8, which is signed with both
schemes (`BLS_SLH_DSA_SHA2_128F_QC`): it has no digest form. The few leaves that carry it, at most ten for each proposed
upgrade, take over a megabyte each on every endpoint, also in a range or a stream.

Where to expect the digest form:

- Always in the leaves of `/v1/availability/leaf/{from}/{until}`, `/v1/availability/leaf/ranges` and
  `/v1/availability/stream/leaves/{height}`, and of the catchup leaf chain `/v1/catchup/{height}/leafchain`.
- In the leaves after the first one of a `/v1/light-client/leaf/...` proof, and in the anchor leaf of an `Inclusion`
  proof.
- In the `qc` beside a leaf that a node reads from its SQL database, which does not store its signatures. The `qc` can
  have them in a single leaf that the node serves as it is decided or fetched, or from the filesystem storage. So accept
  both forms.
- In `/v1/availability/leaf/{height}` and `/v1/availability/leaf/hash/{hash}`, when the node does not have the
  signatures.

What to change before the network upgrades to 0.8:

- Accept every tag above where you decode certificates. Rust clients need the `hotshot-types` of this release.
- Do not verify the signatures of a leaf from a range or a stream, or of a `qc`. The signer bits and the leaf hash are
  the same in both forms. To check the certificate of the leaf at `height`, use the `justify_qc` of
  `/v1/availability/leaf/{height + 1}`, or a light client proof.
- In the v2 API the `signature` of an SLH-DSA certificate is empty in both forms. `signers` is always there.
