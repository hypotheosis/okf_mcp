//! [`StoreTx`]: a store transaction whose driver errors are already
//! classified, so a statement, a commit or a rollback on a lost store cannot
//! report [`OkfError::Database`] (issue #1200).
//!
//! [`StoreExecutor`](super::StoreExecutor) does this for a query run on the
//! pool; this is the same mapping for a transaction taken from
//! [`CatalogDb::begin`](super::CatalogDb::begin). The wrapper has no `Deref`
//! to the raw transaction, so the only ways to run a statement are the
//! [`Executor`] impl on `&mut StoreTx` (pass `&mut tx`), which marks every
//! driver error that means "the store cannot be reached", and the methods
//! here. (A Python reader: this is a proxy object around the real
//! transaction that rewrites the exception on the way out.)

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgQueryResult, PgRow, PgStatement, PgTypeInfo};
use sqlx::{Either, Execute, Executor, Postgres, Transaction};

use super::executor::mark_unavailable;
use super::{classify_store_error, StoreName};
use crate::error::OkfError;

/// A transaction on one store.
#[derive(Debug)]
pub struct StoreTx {
    tx: Transaction<'static, Postgres>,
    store: StoreName,
}

impl StoreTx {
    /// Wraps a transaction begun on `store`'s pool.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub(super) fn new(tx: Transaction<'static, Postgres>, store: StoreName) -> Self {
        Self { tx, store }
    }

    /// Commits the transaction.
    ///
    /// # Errors
    /// [`OkfError::StoreUnavailable`] when the connection to the store is
    /// lost before the commit is acknowledged; [`OkfError::Database`] or
    /// `Busy` otherwise.
    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn commit(self) -> Result<(), OkfError> {
        let store = self.store;
        self.tx
            .commit()
            .await
            .map_err(|error| classify_store_error(&store, error))
    }

    /// Rolls the transaction back.
    ///
    /// # Errors
    /// As [`StoreTx::commit`].
    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn rollback(self) -> Result<(), OkfError> {
        let store = self.store;
        self.tx
            .rollback()
            .await
            .map_err(|error| classify_store_error(&store, error))
    }
}

/// Implements [`Executor`] for `&mut $wrapper`: each call is forwarded to the
/// wrapped driver value (`self.$field`, reached through `&mut`), and a driver
/// error that means "the store cannot be reached" is marked with
/// [`mark_unavailable`] on the way out.
macro_rules! forward_executor {
    ($wrapper:ty, $field:ident) => {
        impl<'c> Executor<'c> for &'c mut $wrapper {
            type Database = Postgres;

            #[cfg_attr(
                dylint_lib = "hyp_tracing",
                allow(
                    uninstrumented_fn,
                    reason = "a forwarding shim on every store statement: a span per statement would be noise, and the caller's span records the error"
                )
            )]
            fn fetch_many<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxStream<'e, Result<Either<PgQueryResult, PgRow>, sqlx::Error>>
            where
                'c: 'e,
                E: 'q + Execute<'q, Postgres>,
            {
                let store = &self.store;
                let rows = (&mut *self.$field).fetch_many(query);
                Box::pin(futures_util::TryStreamExt::map_err(rows, move |error| {
                    mark_unavailable(store, error)
                }))
            }

            #[cfg_attr(
                dylint_lib = "hyp_tracing",
                allow(
                    uninstrumented_fn,
                    reason = "a forwarding shim on every store statement: a span per statement would be noise, and the caller's span records the error"
                )
            )]
            fn fetch_optional<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxFuture<'e, Result<Option<PgRow>, sqlx::Error>>
            where
                'c: 'e,
                E: 'q + Execute<'q, Postgres>,
            {
                let store = &self.store;
                let row = (&mut *self.$field).fetch_optional(query);
                Box::pin(async move { row.await.map_err(|error| mark_unavailable(store, error)) })
            }

            #[cfg_attr(
                dylint_lib = "hyp_tracing",
                allow(
                    uninstrumented_fn,
                    reason = "a forwarding shim on every store statement: a span per statement would be noise, and the caller's span records the error"
                )
            )]
            fn prepare_with<'e>(
                self,
                sql: sqlx::SqlStr,
                parameters: &'e [PgTypeInfo],
            ) -> BoxFuture<'e, Result<PgStatement, sqlx::Error>>
            where
                'c: 'e,
            {
                let store = &self.store;
                let statement = (&mut *self.$field).prepare_with(sql, parameters);
                Box::pin(async move {
                    statement
                        .await
                        .map_err(|error| mark_unavailable(store, error))
                })
            }

            #[doc(hidden)]
            #[cfg_attr(
                dylint_lib = "hyp_tracing",
                allow(
                    uninstrumented_fn,
                    reason = "a forwarding shim on every store statement: a span per statement would be noise, and the caller's span records the error"
                )
            )]
            fn describe<'e>(
                self,
                sql: sqlx::SqlStr,
            ) -> BoxFuture<'e, Result<sqlx::Describe<Postgres>, sqlx::Error>>
            where
                'c: 'e,
            {
                let store = &self.store;
                let described = (&mut *self.$field).describe(sql);
                Box::pin(async move {
                    described
                        .await
                        .map_err(|error| mark_unavailable(store, error))
                })
            }
        }
    };
}

forward_executor!(StoreTx, tx);
forward_executor!(StoreConn, conn);

/// A connection taken from a store's pool by
/// [`CatalogDb::acquire`](super::CatalogDb::acquire), with the same
/// classification as [`StoreTx`]. It goes back to the pool when dropped.
#[derive(Debug)]
pub struct StoreConn {
    conn: PoolConnection<Postgres>,
    store: StoreName,
}

impl StoreConn {
    /// Wraps a connection taken from `store`'s pool.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub(super) fn new(conn: PoolConnection<Postgres>, store: StoreName) -> Self {
        Self { conn, store }
    }
}

#[cfg(test)]
mod tests {
    use crate::error::OkfError;
    use crate::stores::CatalogDb;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_statement_on_a_live_store_stays_a_database_error_in_a_transaction() {
        let db = crate::db::test_db().await;
        let store = CatalogDb::main_in(&db.pool);
        let mut tx = store.begin().await.unwrap();

        let bad_sql = sqlx::query("SELECT FROM no_such_table_1200")
            .execute(&mut tx)
            .await
            .map_err(OkfError::from)
            .unwrap_err();

        assert!(matches!(bad_sql, OkfError::Database { .. }), "{bad_sql:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_statement_on_a_live_store_stays_a_database_error_on_a_connection() {
        let db = crate::db::test_db().await;
        let store = CatalogDb::main_in(&db.pool);
        let mut conn = store.acquire().await.unwrap();

        let bad_sql = sqlx::query("SELECT FROM no_such_table_1200")
            .execute(&mut conn)
            .await
            .map_err(OkfError::from)
            .unwrap_err();

        assert!(matches!(bad_sql, OkfError::Database { .. }), "{bad_sql:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transaction_commits_and_rolls_back_on_a_live_store() {
        let db = crate::db::test_db().await;
        let store = CatalogDb::main_in(&db.pool);

        let mut committing = store.begin().await.unwrap();
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&mut committing)
            .await
            .unwrap();
        committing.commit().await.unwrap();
        store.begin().await.unwrap().rollback().await.unwrap();

        assert_eq!(one, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transaction_on_a_closed_store_pool_is_unavailable() {
        let db = crate::db::test_db().await;
        let store = CatalogDb::main_in(&db.pool);
        store.pool().close().await;

        let begun = store.begin().await.unwrap_err();

        assert!(
            matches!(begun, OkfError::StoreUnavailable { .. }),
            "{begun:?}"
        );
    }
}
