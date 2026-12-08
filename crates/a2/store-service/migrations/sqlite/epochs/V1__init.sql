CREATE TABLE epoch_stake_tables (
    epoch       INTEGER PRIMARY KEY,
    stake_table BLOB NOT NULL
);
CREATE TABLE epoch_service_records (
    epoch   INTEGER PRIMARY KEY,
    records BLOB NOT NULL
);
