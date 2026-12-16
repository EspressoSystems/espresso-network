-- Who does a piece of work among the processes sharing the store, until when, in milliseconds
-- since the Unix epoch.
CREATE TABLE chain_leases (
    name TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires INTEGER NOT NULL
);
