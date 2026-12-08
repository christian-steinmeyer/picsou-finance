CREATE TABLE comdirect_connection (
    member_id         BIGINT PRIMARY KEY REFERENCES family_member(id) ON DELETE CASCADE,
    version           BIGINT NOT NULL DEFAULT 0,
    encrypted_access  TEXT,
    expires_at        TIMESTAMPTZ,
    selected_depots   TEXT NOT NULL DEFAULT '[]',
    last_synced_at    TIMESTAMPTZ,
    last_error        TEXT,
    CHECK ((encrypted_access IS NULL) = (expires_at IS NULL))
);

CREATE TABLE comdirect_depot (
    account_id         BIGINT PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
    position_metadata  TEXT NOT NULL
);
