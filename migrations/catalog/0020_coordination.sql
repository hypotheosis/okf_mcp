-- Agent coordination (spec 2026-12-11): presence, rooms, messages,
-- mentions. Everything is keyed by catalog and cascades from
-- catalog_state. User ids are text with no foreign key: a store holds no
-- account table (see 0003).
CREATE TABLE catalog.coord_sessions (
    id                 bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    catalog_id         bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    user_id            text NOT NULL,
    session_key        text NOT NULL,
    transport          text,     -- digest of the MCP session that last used this row (P2)
    label              text NOT NULL,
    status             text NOT NULL DEFAULT '',
    last_seen          timestamptz NOT NULL,
    noticed_message_id bigint NOT NULL DEFAULT 0,
    noticed_mention_id bigint NOT NULL DEFAULT 0,
    UNIQUE (catalog_id, user_id, session_key)
);
CREATE INDEX coord_sessions_seen ON catalog.coord_sessions (catalog_id, last_seen);
-- One session per connection, per user and catalog (P2).
CREATE UNIQUE INDEX coord_sessions_transport
    ON catalog.coord_sessions (catalog_id, user_id, transport) WHERE transport IS NOT NULL;

CREATE TABLE catalog.coord_rooms (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    catalog_id      bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    name            text NOT NULL,
    topic           text NOT NULL DEFAULT '',
    concept_path    text,
    created_by      text NOT NULL,
    created_at      timestamptz NOT NULL,
    last_message_at timestamptz NOT NULL,
    archived_at     timestamptz
);
-- One live room per name in a catalog; archived rooms may repeat a name.
CREATE UNIQUE INDEX coord_rooms_live_name
    ON catalog.coord_rooms (catalog_id, name) WHERE archived_at IS NULL;
CREATE INDEX coord_rooms_catalog ON catalog.coord_rooms (catalog_id, archived_at);

CREATE TABLE catalog.coord_members (
    room_id     bigint NOT NULL REFERENCES catalog.coord_rooms (id) ON DELETE CASCADE,
    user_id     text NOT NULL,
    read_cursor bigint NOT NULL DEFAULT 0,
    joined_at   timestamptz NOT NULL,
    PRIMARY KEY (room_id, user_id)
);
CREATE INDEX coord_members_user ON catalog.coord_members (user_id);

CREATE TABLE catalog.coord_messages (
    id                 bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    room_id            bigint NOT NULL REFERENCES catalog.coord_rooms (id) ON DELETE CASCADE,
    author_user_id     text NOT NULL,
    author_session_id  bigint,   -- no FK: the session may expire first
    body               text NOT NULL,
    created_at         timestamptz NOT NULL
);
CREATE INDEX coord_messages_room ON catalog.coord_messages (room_id, id);

CREATE TABLE catalog.coord_mentions (
    id                bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    message_id        bigint NOT NULL REFERENCES catalog.coord_messages (id) ON DELETE CASCADE,
    target_user_id    text NOT NULL,
    target_session_id bigint REFERENCES catalog.coord_sessions (id) ON DELETE CASCADE,
    acknowledged_at   timestamptz
);
CREATE INDEX coord_mentions_open
    ON catalog.coord_mentions (target_user_id, id) WHERE acknowledged_at IS NULL;
CREATE INDEX coord_mentions_message ON catalog.coord_mentions (message_id);
-- Deleting a session cascades to the mentions aimed at it, by session id.
CREATE INDEX coord_mentions_session
    ON catalog.coord_mentions (target_session_id) WHERE target_session_id IS NOT NULL;
