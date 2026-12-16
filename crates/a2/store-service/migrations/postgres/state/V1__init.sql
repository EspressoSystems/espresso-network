-- The state after each height the store follows, besides what its header commits to.
CREATE TABLE state_rows (
    height BIGINT PRIMARY KEY,
    row BYTEA NOT NULL
);

-- The reward balances a height changed.
CREATE TABLE state_reward_changes (
    height BIGINT PRIMARY KEY,
    changes BYTEA NOT NULL
);

-- Every reward balance after a height, at the heights a writer stored them all.
CREATE TABLE state_reward_balances (
    height BIGINT PRIMARY KEY,
    balances BYTEA NOT NULL
);

CREATE TABLE state_chain_configs (
    commitment BYTEA PRIMARY KEY,
    config BYTEA NOT NULL
);

-- The fee balances, in the one row there is.
CREATE TABLE state_fee_balances (
    id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    balances BYTEA NOT NULL
);
