CREATE TABLE membership_epochs (
    part  INTEGER NOT NULL,
    epoch INTEGER NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY (part, epoch)
);
CREATE TABLE membership_events (
    l1_block  INTEGER NOT NULL,
    log_index INTEGER NOT NULL,
    event     BLOB NOT NULL,
    PRIMARY KEY (l1_block, log_index)
);
CREATE TABLE membership_meta (
    key   TEXT PRIMARY KEY,
    value BLOB NOT NULL
);
