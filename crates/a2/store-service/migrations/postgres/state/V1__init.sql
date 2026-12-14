-- The state after each of the newest heights, besides what its header commits to.
CREATE TABLE state_rows (
    height BIGINT PRIMARY KEY,
    -- The height of the reward balances of the state.
    rewards_at BIGINT NOT NULL,
    row BYTEA NOT NULL
);

-- Every reward balance of a state, at the heights where they changed.
CREATE TABLE state_rewards (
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
