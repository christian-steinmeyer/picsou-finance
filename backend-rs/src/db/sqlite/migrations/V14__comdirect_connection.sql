CREATE TABLE comdirect_connection (
    member_id         INTEGER PRIMARY KEY REFERENCES family_member(id) ON DELETE CASCADE,
    version           INTEGER NOT NULL DEFAULT 0,
    encrypted_access  TEXT,
    expires_at        TEXT,
    selected_depots   TEXT NOT NULL DEFAULT '[]',
    last_synced_at    TEXT,
    last_error        TEXT,
    CHECK ((encrypted_access IS NULL) = (expires_at IS NULL))
);

CREATE TABLE comdirect_depot (
    account_id         INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    position_metadata  TEXT NOT NULL
);
