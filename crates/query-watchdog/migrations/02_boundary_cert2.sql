-- SQLite cannot change a CHECK, so the table is rebuilt with 'boundary_cert2' added to the kinds.
CREATE TABLE new_missing_chunk (
    node TEXT NOT NULL,
    kind TEXT NOT NULL,
    range_start INTEGER NOT NULL,
    range_end INTEGER NOT NULL,
    first_missing_at INTEGER NOT NULL,
    retry_delay_secs INTEGER NOT NULL,
    next_retry_at INTEGER NOT NULL,
    failed_probes INTEGER NOT NULL,
    last_status TEXT NOT NULL,
    PRIMARY KEY (node, kind, range_start),
    CHECK (kind IN ('leaf', 'block', 'vid_common', 'lc_leaf_proof', 'boundary_cert2', 'stake_table', 'state_cert', 'lc_stake_table')),
    CHECK (range_start >= 0 AND range_end > range_start),
    -- point and epoch kinds hold one unit per row
    CHECK (kind IN ('leaf', 'block', 'vid_common') OR range_end = range_start + 1),
    CHECK (retry_delay_secs BETWEEN 5 AND 600),
    CHECK (failed_probes >= 1),
    CHECK (last_status <> '')
);

INSERT INTO new_missing_chunk SELECT * FROM missing_chunk;
DROP TABLE missing_chunk;
ALTER TABLE new_missing_chunk RENAME TO missing_chunk;
