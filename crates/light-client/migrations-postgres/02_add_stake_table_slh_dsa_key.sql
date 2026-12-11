-- The SLH-DSA keys used by validators, cumulative like the other used-key tables: each key once,
-- with the epoch where it was first used. StakeTableV4 events fill it.
CREATE TABLE stake_table_slh_dsa_key (
    key   TEXT   PRIMARY KEY,
    epoch BIGINT NOT NULL
);
CREATE INDEX stake_table_slh_dsa_key_epoch ON stake_table_slh_dsa_key (epoch);
