CREATE TABLE chain_items (
    height  BIGINT PRIMARY KEY,
    block_hash BYTEA NOT NULL,
    header     BYTEA NOT NULL,
    payload    BYTEA NOT NULL,
    time    BIGINT NOT NULL,
    item    BYTEA NOT NULL
);
CREATE INDEX chain_items_time ON chain_items (time);
CREATE INDEX chain_items_block_hash ON chain_items (block_hash);
CREATE INDEX chain_items_header ON chain_items (header);
CREATE INDEX chain_items_payload ON chain_items (payload, height);
CREATE TABLE chain_parts (
    height BIGINT NOT NULL,
    part   SMALLINT NOT NULL,
    data   BYTEA NOT NULL,
    PRIMARY KEY (height, part)
);
CREATE INDEX chain_parts_part ON chain_parts (part, height);
CREATE TABLE chain_transactions (
    hash         BYTEA NOT NULL,
    height       BIGINT NOT NULL,
    position     BIGINT NOT NULL,
    namespace    BIGINT NOT NULL,
    in_namespace BIGINT NOT NULL,
    start_byte   BIGINT NOT NULL,
    end_byte     BIGINT NOT NULL,
    PRIMARY KEY (hash, height, position)
);
CREATE INDEX chain_transactions_position ON chain_transactions (height, position);
CREATE INDEX chain_transactions_rank ON chain_transactions (height, namespace, in_namespace);
CREATE INDEX chain_transactions_namespace ON chain_transactions (namespace, height, in_namespace);
CREATE TABLE chain_totals (
    height       BIGINT NOT NULL,
    namespace    BIGINT NOT NULL,
    transactions BIGINT NOT NULL,
    bytes        BIGINT NOT NULL,
    refused      BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (namespace, height)
);
CREATE INDEX chain_totals_height ON chain_totals (height);
CREATE TABLE chain_floor (
    id     BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    height BIGINT NOT NULL
);
INSERT INTO chain_floor (height) VALUES (0);
CREATE TABLE chain_complete (
    kind   SMALLINT PRIMARY KEY,
    height BIGINT NOT NULL
);
