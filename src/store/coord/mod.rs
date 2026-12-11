//! The SQL of agent coordination (milestone 24, plan Task 3): sessions,
//! rooms, messages and mentions, in the catalog's own store.
//!
//! The tables are `coord_*` in schema `catalog` (migration 0020). The domain
//! rules live in [`crate::coord`] and the tools in `src/mcp/coord.rs`; this
//! module is only statements. Each function is one SQL operation the tools
//! need, written as a runtime `sqlx::query` string like the rest of
//! `src/store/`.
//!
//! # Rules every function here follows
//! * **Every write takes [`changesets::lock_catalog`] first** (`FOR KEY
//!   SHARE` on the catalog's row), so a catalog being deleted is never
//!   written to, and a write that finds it gone is refused
//!   ([`changesets::CATALOG_GONE`]). Housekeeping's [`sessions::prune`],
//!   [`rooms::auto_archive`] and [`rooms::purge_archived`] only delete or
//!   archive rows that already exist, across every catalog of the store, so
//!   they take no catalog lock: a row of a catalog being deleted is removed
//!   by the cascade either way.
//! * **Locks are taken in one order:** the catalog row, then (for one
//!   user's session touches) a per-user advisory lock, or (for room
//!   creation) a per-catalog advisory lock, then rows. No function takes
//!   both advisory locks.
//! * **Membership and read cursors are per user, not per session** (plan
//!   decision P3). Only the notice watermarks are per session (P6).
//! * **Text is content.** Nothing here logs or traces a body, status, label,
//!   topic or room name.
//!
//! [`changesets::lock_catalog`]: crate::store::changesets::lock_catalog
//! [`changesets::CATALOG_GONE`]: crate::store::changesets::CATALOG_GONE

pub mod mentions;
pub mod messages;
pub mod rooms;
pub mod sessions;

#[cfg(test)]
mod tests;
