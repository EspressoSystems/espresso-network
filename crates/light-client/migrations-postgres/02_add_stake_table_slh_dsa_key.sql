-- This table tracks used SLH-DSA keys for each stake table.
--
-- It is cumulative, meaning each key is only added once, with the epoch number where it is first
-- used, but it belongs to the `used_slh_dsa_keys` set in each stake table after that epoch as well.
--
-- A key is the 32 bytes the stake table contract stores, as a 0x-prefixed lowercase hex string.
CREATE TABLE stake_table_slh_dsa_key (
    key   TEXT   PRIMARY KEY,
    epoch BIGINT NOT NULL
);
CREATE INDEX stake_table_slh_dsa_key_epoch ON stake_table_slh_dsa_key (epoch);
