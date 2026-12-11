//! Concept attachments: files kept beside a concept, versioned with the catalog.
//!
//! An attachment is a document of kind `attachment` at
//! `<concept stem>.files/<filename>` whose content is a JSON manifest
//! ([`manifest`]); its bytes live in a bucket ([`buckets`]). This module tree
//! grows one task at a time (plan `docs/superpowers/plans/2026-12-01-okf-mcp-attachments.md`);
//! Task 1 holds the types every later task shares; Task 4 adds the
//! [`store::AttachmentStore`] trait, its in-memory and filesystem backends.
//! Task 7 adds [`readiness`], the transition to "ready for attachments".
//! Task 8 adds [`ingest`] (bytes in, one transaction) and the digest locks
//! below.

pub mod admin_purge;
pub mod buckets;
pub mod credentials;
pub mod download;
pub mod import;
pub mod ingest;
pub mod manifest;
pub mod publish;
pub mod purge;
pub mod purge_hold;
pub mod readiness;
pub mod store;
pub mod sweep;
pub mod token;

#[cfg(test)]
pub(crate) mod admin_purge_tests;
#[cfg(test)]
mod download_tests;
#[cfg(test)]
mod import_tests;
#[cfg(test)]
mod ingest_tests;
#[cfg(test)]
pub(crate) mod publish_tests;
#[cfg(test)]
mod purge_hold_tests;
#[cfg(test)]
mod purge_tests;
#[cfg(test)]
mod restructure_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
pub(crate) mod testing;

use self::manifest::Digest;
use crate::error::OkfError;

/// The first key of every attachment digest lock, so the locks cannot collide
/// with the catalog locks ([`crate::store::catalogs::CATALOG_LOCK_NAMESPACE`])
/// or another application's advisory locks on a shared database.
pub(crate) const ATTACHMENT_LOCK_NAMESPACE: i32 = 0x006f_6b67;

/// The advisory-lock key of one digest in one catalog (plan decision P6): the
/// digest's first four bytes xor the catalog id's low 32 bits.
///
/// Two unrelated digests may share a key; that only serialises them.
///
/// # Arguments
/// * `catalog_id` - the catalog.
/// * `digest` - the content's SHA-256.
///
/// # Returns
/// The second key of the two-key advisory lock.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn digest_lock_key(catalog_id: i64, digest: &Digest) -> i32 {
    let bytes = digest.as_bytes();
    let from_digest = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    // `& 0xFFFF_FFFF` keeps 32 bits, so the conversion cannot fail.
    let from_catalog = u32::try_from(catalog_id & 0xFFFF_FFFF).unwrap_or(0);
    // Reinterpret the 32 bits as the signed `int4` Postgres takes.
    i32::from_be_bytes((from_digest ^ from_catalog).to_be_bytes())
}

/// Takes the digest locks for `digests` until the transaction ends (plan
/// decision P6), in the order of their lock keys.
///
/// Sorting by key, not by digest, matters: the key mixes in the catalog id, so
/// two catalogs on one store could otherwise take the same digests in opposite
/// key orders and deadlock. Duplicate keys are taken once. This is the only
/// way to take more than one digest lock.
///
/// # Arguments
/// * `conn` - the store transaction's connection (pass `&mut tx`).
/// * `catalog_id` - the catalog.
/// * `digests` - every digest the caller will touch.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "attachments.lock_digests", catalog_id = catalog_id))]
pub async fn lock_digests<C>(
    conn: &mut C,
    catalog_id: i64,
    digests: &[Digest],
) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    let mut keys: Vec<i32> = digests
        .iter()
        .map(|digest| digest_lock_key(catalog_id, digest))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    for key in keys {
        // `pg_advisory_xact_lock` returns `void`, so run it with `execute`.
        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(ATTACHMENT_LOCK_NAMESPACE)
            .bind(key)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Takes one digest's lock ([`lock_digests`] with one digest).
///
/// # Arguments
/// * `conn` - the store transaction's connection (pass `&mut tx`).
/// * `catalog_id` - the catalog.
/// * `digest` - the content's SHA-256.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn lock_digest<C>(conn: &mut C, catalog_id: i64, digest: &Digest) -> Result<(), OkfError>
where
    C: Send,
    for<'c> &'c mut C: sqlx::PgExecutor<'c>,
{
    lock_digests(conn, catalog_id, std::slice::from_ref(digest)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_keys_mix_in_the_catalog_and_are_stable() {
        let digest = Digest::from_bytes([1; 32]);
        let same = digest_lock_key(7, &digest);
        assert_eq!(same, digest_lock_key(7, &digest));
        assert_ne!(same, digest_lock_key(8, &digest));
        // A catalog id past 32 bits keeps its low bits and does not panic.
        assert_eq!(
            digest_lock_key(i64::from(u32::MAX) + 8, &digest),
            digest_lock_key(7, &digest)
        );
    }
}
