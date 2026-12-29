-- The signatures of the SLH-DSA certificates in `leaf2` and `cert2`.
--
-- Those rows hold each certificate in digest form: its signer bits and the SHA-256 digest of its
-- signatures. While the signatures are here a reader puts them back, and once they are deleted it
-- returns the digest form. BLS certificates stay whole in their rows, so no old row moves.
--
-- Node migrations share one refinery sequence with these, and refinery aborts startup on a new
-- migration numbered below the newest applied one. So node migrations must be V1701 or higher from
-- now on.
CREATE TABLE certificate_signatures
(
    -- The height of the row that holds the certificate. It is no foreign key to `header`, because a
    -- row in `cert2` does not need a header.
    height     BIGINT  NOT NULL,
    -- The table of that row, 'leaf2' or 'cert2', so each can lose its signatures on its own.
    source     VARCHAR NOT NULL,
    -- The digest that the certificate in the row has. A leaf holds more than one certificate.
    digest     BYTEA   NOT NULL,
    -- The signatures joined end to end, in the order of the signer bits.
    signatures BYTEA   NOT NULL,
    PRIMARY KEY (height, source, digest)
);
