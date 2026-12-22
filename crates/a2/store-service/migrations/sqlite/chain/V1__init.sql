CREATE TABLE chain_items (
    height     INTEGER PRIMARY KEY,
    block_hash BLOB NOT NULL,
    header     BLOB NOT NULL,
    payload    BLOB NOT NULL,
    time       INTEGER NOT NULL,
    item       BLOB NOT NULL
);
CREATE INDEX chain_items_time ON chain_items (time);
CREATE INDEX chain_items_block_hash ON chain_items (block_hash);
CREATE INDEX chain_items_header ON chain_items (header);
CREATE INDEX chain_items_payload ON chain_items (payload, height);
CREATE TABLE chain_parts (
    height INTEGER NOT NULL,
    part   INTEGER NOT NULL,
    data   BLOB NOT NULL,
    PRIMARY KEY (height, part)
);
CREATE INDEX chain_parts_part ON chain_parts (part, height);
CREATE TABLE chain_transactions (
    hash         BLOB NOT NULL,
    height       INTEGER NOT NULL,
    position     INTEGER NOT NULL,
    namespace    INTEGER NOT NULL,
    in_namespace INTEGER NOT NULL,
    start_byte   INTEGER NOT NULL,
    end_byte     INTEGER NOT NULL,
    PRIMARY KEY (hash, height, position)
);
CREATE INDEX chain_transactions_position ON chain_transactions (height, position);
CREATE INDEX chain_transactions_rank ON chain_transactions (height, namespace, in_namespace);
CREATE INDEX chain_transactions_namespace ON chain_transactions (namespace, height, in_namespace);
CREATE TABLE chain_totals (
    height       INTEGER NOT NULL,
    namespace    INTEGER NOT NULL,
    transactions INTEGER NOT NULL,
    bytes        INTEGER NOT NULL,
    refused      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (namespace, height)
);
CREATE INDEX chain_totals_height ON chain_totals (height);
CREATE TABLE chain_floor (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    height INTEGER NOT NULL
);
INSERT INTO chain_floor (id, height) VALUES (1, 0);
CREATE TABLE chain_complete (
    kind   INTEGER PRIMARY KEY,
    height INTEGER NOT NULL
);
