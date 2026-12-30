-- The height to which this node has deleted the signatures of SLH-DSA certificates.
--
-- At or below `last_height` a leaf is in digest form and has no signatures. The cert2s from
-- `first_height` to `last_height` are deleted, except the cert2 of the last block of each epoch. So
-- a cert2 that is missing there is not fetched from peers again.
--
-- Node migrations share one refinery sequence with these, and refinery aborts startup on a new
-- migration numbered below the newest applied one. So node migrations must be V1801 or higher from
-- now on.
CREATE TABLE stripped_height
(
    -- Always 1, as there is one height.
    id           INTEGER PRIMARY KEY,
    -- The first block of the first epoch that was stripped. Older cert2s have BLS signatures and are
    -- never deleted.
    first_height INTEGER NOT NULL,
    last_height  INTEGER NOT NULL,
    -- Blocks in an epoch, which tells the heights whose cert2 is kept.
    epoch_height INTEGER NOT NULL
);
