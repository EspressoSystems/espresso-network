-- The version of the set of events that the scan up to `last_l1_block` searched for
-- (`Fetcher::EVENT_SET_VERSION`). A row written before this column is of a release that knew
-- the first set.
ALTER TABLE stake_table_events_l1_block ADD COLUMN event_set_version INTEGER NOT NULL DEFAULT 1;
