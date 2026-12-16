CREATE TABLE epoch_stake_tables (
    epoch      BIGINT PRIMARY KEY,
    stake_table BYTEA NOT NULL
);
CREATE TABLE epoch_service_records (
    epoch   BIGINT PRIMARY KEY,
    records BYTEA[] NOT NULL
);
