-- This table tracks used Ed448 keys for each stake table.
--
-- It is cumulative, meaning each key is only added once, with the epoch number where it is first
-- used, but it belongs to the `used_ed448_keys` set in each stake table after that epoch as well.
--
-- A key is the 57 bytes of an Ed448 public key, as a 0x-prefixed lowercase hex string.
CREATE TABLE stake_table_ed448_key (
    key   TEXT   PRIMARY KEY,
    epoch BIGINT NOT NULL
);
CREATE INDEX stake_table_ed448_key_epoch ON stake_table_ed448_key (epoch);
