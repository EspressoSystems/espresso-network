CREATE TABLE payload_records (
    commitment    TEXT PRIMARY KEY,
    used          INTEGER NOT NULL,
    info          BLOB,
    payload_index BLOB,
    stored        INTEGER NOT NULL
);
CREATE INDEX payload_records_used ON payload_records (used);
CREATE INDEX payload_records_unindexed ON payload_records (commitment)
    WHERE stored AND payload_index IS NULL;
CREATE TABLE payload_waiting (
    commitment TEXT NOT NULL,
    height     INTEGER NOT NULL,
    PRIMARY KEY (commitment, height)
);
CREATE INDEX payload_waiting_height ON payload_waiting (height);
