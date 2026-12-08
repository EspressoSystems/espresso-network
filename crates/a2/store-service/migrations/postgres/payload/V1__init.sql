CREATE TABLE payload_records (
    commitment    TEXT PRIMARY KEY,
    used          BIGINT NOT NULL,
    info          BYTEA,
    payload_index BYTEA,
    stored        BOOLEAN NOT NULL
);
CREATE INDEX payload_records_used ON payload_records (used);
CREATE INDEX payload_records_unindexed ON payload_records (commitment)
    WHERE stored AND payload_index IS NULL;
CREATE TABLE payload_waiting (
    commitment TEXT NOT NULL,
    height     BIGINT NOT NULL,
    PRIMARY KEY (commitment, height)
);
CREATE INDEX payload_waiting_height ON payload_waiting (height);
