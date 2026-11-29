//! The opaque `after`/`next` cursors of the keyset-paged credential
//! listings (issue #1081), spelled as the catalog listings spell theirs:
//! unpadded base64url, refused with the same 400 when it is not one this
//! server gave ([`bad_cursor`]).
//!
//! A catalog's cursor is its name, which is unique. A key's or code's order
//! is a tuple of columns ending in its unique id, so its cursor carries that
//! whole tuple: a page continues from the *position* the last row had, even
//! if that row was renamed or removed since, so a walk never skips or repeats
//! a row that stayed put.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Datelike, Utc};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::OkfError;

/// The longest cursor accepted, in bytes; a longer one is no cursor this
/// server gave (a key's name, actor and id are short).
const MAX_CURSOR_LEN: usize = 2048;

/// The refusal for a cursor this server did not give: a 400 naming `after`,
/// the same one the catalog listings answer.
///
/// # Returns
/// [`OkfError::InvalidPath`] naming `after`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: builds a value, no I/O"
    )
)]
pub(crate) fn bad_cursor() -> OkfError {
    OkfError::InvalidPath {
        path: "after".to_string(),
        reason: "not a cursor this server gave: pass a listing's `next` as it came".to_string(),
    }
}

/// A position as the client's cursor: unpadded base64url of its JSON.
///
/// # Arguments
/// * `position` - what a page ends at.
///
/// # Returns
/// The text to send back as `after`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
pub(crate) fn encode<T: Serialize>(position: &T) -> String {
    // A tuple of strings and integers always serializes; the empty string is
    // the cursor of nothing, which `decode` reads as "the first page".
    serde_json::to_vec(position)
        .map(|json| URL_SAFE_NO_PAD.encode(json))
        .unwrap_or_default()
}

/// Reads a client's `after` back into the position it continues from.
/// Surrounding whitespace is dropped and an empty value is no cursor. A value
/// this server could not have given (not canonical unpadded base64url of the
/// canonical JSON, or too long) is refused the same way, before any query.
///
/// # Arguments
/// * `cursor` - the client's value, if any.
///
/// # Returns
/// The position, or `None` for the first page.
///
/// # Errors
/// [`bad_cursor`] for a malformed cursor.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) fn decode<T: Serialize + DeserializeOwned>(
    cursor: Option<&str>,
) -> Result<Option<T>, OkfError> {
    let Some(cursor) = cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) else {
        return Ok(None);
    };
    if cursor.len() > MAX_CURSOR_LEN {
        return Err(bad_cursor());
    }
    let position: T = URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(bad_cursor)?;
    // Canonical only: the one spelling `encode` gives, so a hand-made or
    // altered value is refused rather than guessed at.
    if encode(&position) != cursor {
        return Err(bad_cursor());
    }
    Ok(Some(position))
}

/// A cursor's time, as the microseconds Postgres stores, back to a time
/// Postgres can bind (years 1 to 9999).
///
/// # Arguments
/// * `micros` - microseconds since the Unix epoch.
///
/// # Returns
/// The time.
///
/// # Errors
/// [`bad_cursor`] for one outside that range.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
pub(crate) fn time_of(micros: i64) -> Result<DateTime<Utc>, OkfError> {
    DateTime::from_timestamp_micros(micros)
        .filter(|time| (1..=9999).contains(&time.year()))
        .ok_or_else(bad_cursor)
}

/// Whether text can be bound to Postgres: it refuses a NUL.
///
/// # Arguments
/// * `parts` - the cursor's text fields.
///
/// # Errors
/// [`bad_cursor`] when one holds a NUL.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: checks a value, no I/O"
    )
)]
pub(crate) fn bindable(parts: &[&str]) -> Result<(), OkfError> {
    if parts.iter().any(|part| part.contains('\0')) {
        return Err(bad_cursor());
    }
    Ok(())
}
