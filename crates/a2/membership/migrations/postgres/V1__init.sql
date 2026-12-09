CREATE TABLE membership_epochs (
    part  SMALLINT NOT NULL,
    epoch BIGINT NOT NULL,
    value BYTEA NOT NULL,
    PRIMARY KEY (part, epoch)
);
CREATE TABLE membership_events (
    l1_block  BIGINT NOT NULL,
    log_index BIGINT NOT NULL,
    event     BYTEA NOT NULL,
    PRIMARY KEY (l1_block, log_index)
);
CREATE TABLE membership_meta (
    key   TEXT PRIMARY KEY,
    value BYTEA NOT NULL
);
