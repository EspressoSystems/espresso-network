-- The state after each height the store follows, besides what its header commits to.
CREATE TABLE state_rows (
    height INTEGER PRIMARY KEY,
    row BLOB NOT NULL
);

-- The reward balances a height changed.
CREATE TABLE state_reward_changes (
    height INTEGER PRIMARY KEY,
    changes BLOB NOT NULL
);

-- Every reward balance after a height, at the heights a writer stored them all.
CREATE TABLE state_reward_balances (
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
