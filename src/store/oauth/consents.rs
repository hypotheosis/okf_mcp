//! Remembered OAuth consent (issue #1521): what a signed-in user approved on
//! the consent page for one client, so a later authorization by the same
//! client can be answered without the page.
//!
//! A consent is one row per (user, client) in `oauth_consents`, with one
//! `oauth_consent_catalogs` row per approved catalog. It is *reused* only
//! while all of this holds:
//!
//! - the client's identity [`Fingerprint`] is the one stored (a changed CIMD
//!   document, name or redirect URI set shows the page again);
//! - it was used within `oauth.idle_grant_revoke_after`;
//! - every catalog it names still exists (its row count equals `catalogs`,
//!   counting live catalogs only);
//! - the user's ceiling still covers every level (checked by
//!   [`super::grants::create_self_issued_with`], under the user's lock).
//!
//! It is *forgotten* (the row deleted) when the user revokes a grant of that
//! client or edits one of its catalogs ([`forget_for_grant`]); a deleted user
//! or client takes its rows with it.
//!
//! **Lock order** (`store::email_tokens`' module docs): consent rows are
//! leaves. Every writer holds the user's row first, then the consent row.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

use crate::error::OkfError;
use crate::keys;
use crate::store::audit::{self, Action, AuditActor, Entry, Target};
use crate::store::decode_column;
use crate::store::keys::Access;
use crate::store::oauth::clients::ClientRecord;
use crate::store::oauth::codes::host_of;

/// A client's identity as a user saw it: a SHA-256 over its kind, id, name,
/// redirect URIs and whole metadata document.
///
/// Any change to any of them gives another fingerprint, so a remembered
/// consent never carries over to a client that now says something else
/// about itself (a renamed client is a phishing vector, because the page
/// shows the name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// The fingerprint of `client` as it is now.
    ///
    /// # Arguments
    /// * `client` - the resolved client (a CIMD client as just fetched or
    ///   cached, so a changed document is seen here).
    ///
    /// # Returns
    /// The fingerprint. The metadata is canonicalised first (object keys
    /// sorted), because `serde_json` keeps insertion order and the same
    /// document must give the same bytes however it was parsed.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn of(client: &ClientRecord) -> Self {
        let mut text = String::from("okf-consent-v1\n");
        // Length-prefixed fields cannot run into each other.
        let mut field = |value: &str| {
            text.push_str(&value.len().to_string());
            text.push(':');
            text.push_str(value);
            text.push('\n');
        };
        field(client.kind.as_str());
        field(&client.client_id);
        field(client.client_name.as_deref().unwrap_or_default());
        let mut uris: Vec<&str> = client.redirect_uris.iter().map(String::as_str).collect();
        uris.sort_unstable();
        field(&uris.len().to_string());
        for uri in uris {
            field(uri);
        }
        let mut metadata = String::new();
        canonical_json(&client.metadata, &mut metadata);
        field(&metadata);
        Self(keys::hash(&text))
    }

    /// The bytes stored in `oauth_consents.fingerprint`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns a field"
        )
    )]
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

/// Writes `value` as JSON with every object's keys sorted, recursively.
///
/// # Arguments
/// * `value` - the document.
/// * `out` - where the text is appended.
#[tracing::instrument(level = "trace", skip_all)]
fn canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_unstable_by_key(|(key, _)| *key);
            out.push('{');
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String(key.clone()).to_string());
                out.push(':');
                canonical_json(value, out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        // Strings, numbers, booleans and null print the same every time.
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// A consent that may be reused now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remembered {
    /// The consent's id (`oauth_consents.id`).
    pub id: String,
    /// Each approved catalog's level.
    pub levels: BTreeMap<String, Access>,
    /// The approved default catalog, if any.
    pub default_catalog: Option<String>,
}

/// What a consent approval does with the remembered consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentMode<'a> {
    /// Nothing: the sign-in code path, and clients that are never remembered.
    None,
    /// The page was approved: remember it, replacing any earlier consent of
    /// this user for this client.
    Remember(&'a Fingerprint),
    /// No page: the grant is the remembered consent, re-checked under the
    /// user's lock (it must still be there, fresh and equal to the grant).
    Reuse {
        /// The client's fingerprint now.
        fingerprint: &'a Fingerprint,
        /// The consent counts only if last used after this (now minus
        /// `oauth.idle_grant_revoke_after`).
        fresh_after: DateTime<Utc>,
    },
}

/// The consent of `user_id` for `client_id` that matches `fingerprint`, was
/// used after `fresh_after` and still names every catalog it recorded.
///
/// # Arguments
/// * `conn` - a connection; inside a transaction when `lock`.
/// * `user_id`, `client_id` - whose consent.
/// * `fingerprint` - the client's identity now.
/// * `fresh_after` - the consent must have been last used after this.
/// * `lock` - hold the consent row `FOR UPDATE` until the transaction ends.
///
/// # Returns
/// The consent, or `None` for no consent, another identity, an idle one or
/// one that lost a catalog.
///
/// # Errors
/// [`OkfError::Database`], also for an unreadable stored level.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.find_in"))]
pub async fn find_in(
    conn: &mut PgConnection,
    (user_id, client_id): (&str, &str),
    fingerprint: &Fingerprint,
    fresh_after: DateTime<Utc>,
    lock: bool,
) -> Result<Option<Remembered>, OkfError> {
    let row: Option<(String, i32, Option<String>)> = sqlx::query_as(if lock {
        "SELECT c.id, c.catalogs, d.name FROM oauth_consents c \
         LEFT JOIN catalogs d ON d.id = c.default_catalog_id AND d.deleted_at IS NULL \
         WHERE c.user_id = $1 AND c.client_id = $2 AND c.fingerprint = $3 \
           AND c.last_used_at > $4 FOR UPDATE OF c"
    } else {
        "SELECT c.id, c.catalogs, d.name FROM oauth_consents c \
         LEFT JOIN catalogs d ON d.id = c.default_catalog_id AND d.deleted_at IS NULL \
         WHERE c.user_id = $1 AND c.client_id = $2 AND c.fingerprint = $3 \
           AND c.last_used_at > $4"
    })
    .bind(user_id)
    .bind(client_id)
    .bind(fingerprint.as_slice())
    .bind(fresh_after)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, expected, default_catalog)) = row else {
        return Ok(None);
    };
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT k.name, g.access FROM oauth_consent_catalogs g \
         JOIN catalogs k ON k.id = g.catalog_id AND k.deleted_at IS NULL \
         WHERE g.consent_id = $1",
    )
    .bind(&id)
    .fetch_all(&mut *conn)
    .await?;
    // A catalog that was deleted since: the consent no longer says what it
    // said, so it is not reused.
    if i32::try_from(rows.len()).ok() != Some(expected) {
        return Ok(None);
    }
    let mut levels = BTreeMap::new();
    for (catalog, access) in rows {
        let access = decode_column(Access::parse(&access), "oauth_consent_catalogs.access")?;
        levels.insert(catalog, access);
    }
    Ok(Some(Remembered {
        id,
        levels,
        default_catalog,
    }))
}

/// [`find_in`] on the pool, without a lock (the decision to try a silent
/// issue; the issue itself re-reads under lock).
///
/// # Errors
/// As [`find_in`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.find"))]
pub async fn find(
    pool: &PgPool,
    who: (&str, &str),
    fingerprint: &Fingerprint,
    fresh_after: DateTime<Utc>,
) -> Result<Option<Remembered>, OkfError> {
    let mut conn = pool.acquire().await?;
    find_in(&mut conn, who, fingerprint, fresh_after, false).await
}

/// What [`save_in`] stores.
#[derive(Debug, Clone, Copy)]
pub struct NewConsent<'a> {
    /// Whose consent.
    pub user_id: &'a str,
    /// For which client.
    pub client_id: &'a str,
    /// The client's identity as the user saw it.
    pub fingerprint: &'a Fingerprint,
    /// The ids of the approved catalogs, in the same order as `access`.
    pub catalog_ids: &'a [i64],
    /// Their levels (`read` or `write`).
    pub access: &'a [&'static str],
    /// The approved default catalog's id, if any.
    pub default_catalog_id: Option<i64>,
}

/// Stores a consent, replacing the user's earlier one for the client.
///
/// # Arguments
/// * `conn` - the approval's transaction, the user's row already locked.
/// * `new` - what was approved.
/// * `now` - the approval time (server clock).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.save_in"))]
pub async fn save_in(
    conn: &mut PgConnection,
    new: &NewConsent<'_>,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let catalogs = i32::try_from(new.catalog_ids.len()).unwrap_or(i32::MAX);
    let id: String = sqlx::query_scalar(
        "INSERT INTO oauth_consents \
         (user_id, client_id, fingerprint, default_catalog_id, catalogs, created_at, last_used_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) \
         ON CONFLICT (user_id, client_id) DO UPDATE SET \
           fingerprint = EXCLUDED.fingerprint, \
           default_catalog_id = EXCLUDED.default_catalog_id, \
           catalogs = EXCLUDED.catalogs, created_at = EXCLUDED.created_at, \
           last_used_at = EXCLUDED.last_used_at \
         RETURNING id",
    )
    .bind(new.user_id)
    .bind(new.client_id)
    .bind(new.fingerprint.as_slice())
    .bind(new.default_catalog_id)
    .bind(catalogs)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM oauth_consent_catalogs WHERE consent_id = $1")
        .bind(&id)
        .execute(&mut *conn)
        .await?;
    // Two arrays unnested side by side give one row per catalog with its
    // level, like `zip` in Python.
    sqlx::query(
        "INSERT INTO oauth_consent_catalogs (consent_id, catalog_id, access) \
         SELECT $1, chosen.id, chosen.access \
         FROM unnest($2::bigint[], $3::text[]) AS chosen (id, access)",
    )
    .bind(&id)
    .bind(new.catalog_ids)
    .bind(new.access)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Marks a consent as used now, so its idle period restarts.
///
/// # Arguments
/// * `conn` - the issue's transaction.
/// * `id` - the consent's id.
/// * `now` - the time (server clock).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.touch"))]
pub async fn touch(conn: &mut PgConnection, id: &str, now: DateTime<Utc>) -> Result<(), OkfError> {
    sqlx::query("UPDATE oauth_consents SET last_used_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Why a consent was forgotten, as `oauth.consent_forgotten` records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forgotten {
    /// The user, or an operator, revoked a grant of the client.
    GrantRevoked,
    /// The user edited the catalogs or levels of a grant of the client.
    GrantEdited,
}

impl Forgotten {
    /// The `reason` the entry records.
    ///
    /// # Returns
    /// A closed set of spellings.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    fn as_str(self) -> &'static str {
        match self {
            Forgotten::GrantRevoked => "grant_revoked",
            Forgotten::GrantEdited => "grant_edited",
        }
    }
}

/// Forgets the consent of the user and client a grant belongs to, if there
/// is one, and records `oauth.consent_forgotten`. A user who revokes or
/// narrows a grant has said "not this, or not that much": the client must
/// ask again, not be let back in silently with what the page once said.
///
/// # Arguments
/// * `conn` - the change's transaction, the user's row and the grant's
///   locked already (so the order is users, grant, consent).
/// * `grant_id` - the grant that was revoked or edited.
/// * `reason` - which of the two.
/// * `audit` - who changed the grant.
/// * `now` - the time (server clock).
///
/// # Returns
/// Whether a consent was deleted (nothing is recorded otherwise).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.forget_for_grant"))]
pub async fn forget_for_grant(
    conn: &mut PgConnection,
    grant_id: &str,
    reason: Forgotten,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<bool, OkfError> {
    let forgotten: Option<(String, String)> = sqlx::query_as(
        "DELETE FROM oauth_consents c USING api_keys k \
         WHERE k.id = $1 AND k.kind = 'oauth' AND c.user_id = k.user_id \
           AND c.client_id = k.client_id \
         RETURNING c.user_id, (SELECT CASE WHEN o.kind = 'cimd' THEN o.client_id \
                                           ELSE COALESCE(o.redirect_uris[1], '') END \
                               FROM oauth_clients o WHERE o.client_id = c.client_id)",
    )
    .bind(grant_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((user_id, source)) = forgotten else {
        return Ok(false);
    };
    let teams = audit::key_teams(conn, grant_id).await?;
    audit::record(
        conn,
        audit,
        &Entry {
            action: Action::OauthConsentForgotten,
            target: Target::Grant(grant_id),
            person: Some(&user_id),
            teams: &teams,
            details: serde_json::json!({"client": host_of(&source), "reason": reason.as_str()}),
        },
        now,
    )
    .await?;
    Ok(true)
}

/// Deletes the consents last used at or before `before`: housekeeping's
/// clean-up of what [`find_in`] no longer reuses.
///
/// # Arguments
/// * `pool` - the database.
/// * `before` - the cut-off: now minus `oauth.idle_grant_revoke_after`.
///
/// # Returns
/// How many were deleted.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "consents.prune"))]
pub async fn prune(pool: &PgPool, before: DateTime<Utc>) -> Result<u64, OkfError> {
    let result = sqlx::query("DELETE FROM oauth_consents WHERE last_used_at <= $1")
        .bind(before)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
#[path = "consents_tests.rs"]
mod tests;
