//! The keyset paging of the credential listings (issue #1081): `GET /keys`,
//! `GET /me/keys`, `GET /me/grants` and the keys and codes of
//! `GET /users/{name}`. They answer as `GET /catalogs` does: `limit` is 100
//! when absent or 0 and at most 1000, `next` is set while more follow and is
//! sent back as `after` as it came, and a cursor this server did not give is
//! a 400 naming `after`.

use std::future::Future;

use serde::Deserialize;

use crate::cache::directory::page_size;
use crate::error::OkfError;

/// `?after=&limit=` of a credential listing, as the catalog listings take
/// them ([`super::PageQuery`] without its `readable`).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CredentialPageQuery {
    /// The `next` of the previous page; absent or empty for the first.
    pub after: Option<String>,
    /// The page size: default 100, at most 1000 (a larger one is cut).
    pub limit: Option<u32>,
}

impl CredentialPageQuery {
    /// The page size this query asks for.
    ///
    /// # Returns
    /// 100 for none or 0, else `limit` capped at 1000.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub(crate) fn size(&self) -> u32 {
        page_size(self.limit)
    }
}

/// One page of a credential listing and the cursor that continues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paged<T> {
    /// The page's rows, in the store's order.
    pub items: Vec<T>,
    /// What to send as `after` for the next page; `None` on the last page.
    pub next: Option<String>,
}

/// Reads one page of at most `size` rows that pass `keep`, a keyset page at
/// a time from the store.
///
/// The store narrows what it reads, and the caller's own check (`keep`) is
/// still applied to every row: a row it refuses is skipped, and the next
/// store page is read until `size + 1` rows pass or the store has no more,
/// so a page is full whenever more rows follow it, and `next` is set only
/// when a row follows. The cursor is the position of the last row shown.
///
/// # Arguments
/// * `size` - the page size, at least 1.
/// * `after` - the position to continue after; `None` for the first page.
/// * `read` - reads the store page after a position, at most `limit` rows.
/// * `keep` - the caller's check of one row.
/// * `position` - a row's position, to continue after it.
/// * `spell` - a position as the client's cursor.
///
/// # Returns
/// The page and, when a row follows it, the cursor to send back.
///
/// # Errors
/// What `read` returns.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn fill_page<R, C, Fut>(
    size: u32,
    mut after: Option<C>,
    mut read: impl FnMut(Option<C>, i64) -> Fut,
    keep: impl Fn(&R) -> bool,
    position: impl Fn(&R) -> C,
    spell: impl Fn(&C) -> String,
) -> Result<Paged<R>, OkfError>
where
    Fut: Future<Output = Result<Vec<R>, OkfError>>,
{
    // One row more than the page, to know whether one follows.
    let wanted = size.max(1) as usize + 1;
    let mut kept: Vec<R> = Vec::with_capacity(wanted);
    loop {
        let batch = read(after.take(), wanted as i64).await?;
        // A short store page was the last one.
        let last = batch.len() < wanted;
        after = batch.last().map(&position);
        kept.extend(batch.into_iter().filter(&keep));
        if last || kept.len() >= wanted {
            break;
        }
    }
    let more = kept.len() >= wanted;
    kept.truncate(wanted - 1);
    let next = more
        .then(|| kept.last().map(|row| spell(&position(row))))
        .flatten();
    Ok(Paged { items: kept, next })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store of the numbers `0..total`, read after a position, at most
    /// `limit` of them, with the number of reads it answered.
    fn store(
        total: i64,
        reads: &std::cell::Cell<u32>,
    ) -> impl FnMut(Option<i64>, i64) -> std::future::Ready<Result<Vec<i64>, OkfError>> + '_ {
        move |after, limit| {
            reads.set(reads.get() + 1);
            let start = after.map_or(0, |after| after + 1);
            std::future::ready(Ok((start..total).take(limit as usize).collect()))
        }
    }

    #[tokio::test]
    async fn pages_walk_every_row_once_and_the_last_has_no_cursor() {
        // Arrange: 7 rows, pages of 3.
        let reads = std::cell::Cell::new(0);
        let mut seen = Vec::new();
        let mut after = None;
        // Act
        loop {
            let page = fill_page(
                3,
                after.take(),
                store(7, &reads),
                |_| true,
                |row| *row,
                |position| position.to_string(),
            )
            .await
            .unwrap();
            seen.extend(page.items.clone());
            match page.next {
                Some(next) => after = Some(next.parse::<i64>().unwrap()),
                None => break,
            }
        }
        // Assert
        assert_eq!(seen, (0..7).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_full_last_page_has_no_cursor() {
        let reads = std::cell::Cell::new(0);
        let page = fill_page(
            3,
            None,
            store(3, &reads),
            |_| true,
            |row| *row,
            |position| position.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(page.items, [0, 1, 2]);
        assert_eq!(page.next, None);
    }

    #[tokio::test]
    async fn rows_the_check_refuses_are_skipped_and_the_page_still_fills() {
        // Arrange: only multiples of 5 pass, so a store page of 3 holds none.
        let reads = std::cell::Cell::new(0);
        // Act
        let page = fill_page(
            2,
            None,
            store(100, &reads),
            |row| row % 5 == 0,
            |row| *row,
            |position| position.to_string(),
        )
        .await
        .unwrap();
        // Assert: 0 and 5 shown, 10 follows; the cursor is the last shown.
        assert_eq!(page.items, [0, 5]);
        assert_eq!(page.next.as_deref(), Some("5"));
        assert!(reads.get() > 1, "read more than one store page");
    }

    #[tokio::test]
    async fn a_store_page_of_only_refused_rows_is_not_the_end() {
        let reads = std::cell::Cell::new(0);
        let page = fill_page(
            2,
            None,
            store(100, &reads),
            |row| *row >= 90,
            |row| *row,
            |position| position.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(page.items, [90, 91]);
        assert_eq!(page.next.as_deref(), Some("91"));
    }

    #[test]
    fn the_size_defaults_to_100_and_is_cut_at_1000() {
        let size = |limit| CredentialPageQuery { after: None, limit }.size();
        assert_eq!(size(None), 100);
        assert_eq!(size(Some(0)), 100);
        assert_eq!(size(Some(7)), 7);
        assert_eq!(size(Some(5000)), 1000);
    }
}
