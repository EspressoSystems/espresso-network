-- The state after each of the newest heights, besides what its header commits to.
CREATE TABLE state_rows (
    height INTEGER PRIMARY KEY,
    -- The height of the reward balances of the state.
    rewards_at INTEGER NOT NULL,
    row BLOB NOT NULL
);

-- Every reward balance of a state, at the heights where they changed.
CREATE TABLE state_rewards (
    height INTEGER PRIMARY KEY,
    balances BLOB NOT NULL
);

CREATE TABLE state_chain_configs (
    commitment BLOB PRIMARY KEY,
    config BLOB NOT NULL
);

-- The fee balances, in the one row there is.
CREATE TABLE state_fee_balances (
    id INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    balances BLOB NOT NULL
);
