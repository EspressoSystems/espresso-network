-- Who does a piece of work among the processes sharing the store, until when.
CREATE TABLE chain_leases (
    name TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires TIMESTAMPTZ NOT NULL
);
