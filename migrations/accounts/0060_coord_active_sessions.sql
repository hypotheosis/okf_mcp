-- Active coordination sessions, for `okf.coord.sessions.active` (milestone 24,
-- spec Decision 12). The `cluster_stats` housekeeping task counts one store
-- per job, as it counts open changesets (`cluster_store_stats`, migration
-- 0043), and the cluster's job sums the rows into `cluster_stats`; every
-- replica's gauge reads that one row. A session is active when last seen
-- within `coord::ACTIVE_WINDOW` (2 minutes) of the count. A store whose count
-- failed keeps its last row. Existing rows count 0 until the next job.
ALTER TABLE cluster_store_stats
    ADD COLUMN active_coord_sessions bigint NOT NULL DEFAULT 0
        CHECK (active_coord_sessions >= 0);
ALTER TABLE cluster_stats
    ADD COLUMN active_coord_sessions bigint NOT NULL DEFAULT 0
        CHECK (active_coord_sessions >= 0);
