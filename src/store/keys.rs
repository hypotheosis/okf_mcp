//! API key rows and their catalog grants. Only a key's SHA-256 is stored;
//! the key itself is returned once, by [`create`].

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

use crate::error::OkfError;
use crate::invalidate::{invalidate, Invalidation};
use crate::store::audit::{self, Action, AuditActor, Entry, Target};
use crate::store::catalogs::{self, is_unique_violation};
use crate::store::cursor;
use crate::store::decode_column;
use crate::store::oauth::grant_edit;
use crate::store::users;

/// What a key may do. Each level includes the ones before it, so the
/// derived `Ord` (`Read < Write < Admin`, the declaration order) answers
/// "at least write?".
// `clap::ValueEnum` lets the command line parse `--access read|write|admin`
// straight into this enum. `Serialize, Deserialize` (serde) store it in
// Redis inside a pending authorization's offered ceiling (M16 Task 8);
// `rename_all = "lowercase"` gives the spellings of [`Access::as_str`].
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// The read tools and export.
    Read,
    /// Read, plus the write tools, publish and import into granted catalogs.
    Write,
    /// Write, plus using any key's changeset.
    Admin,
}

impl Access {
    /// The spelling stored in `api_keys.access`.
    ///
    /// # Returns
    /// `"read"`, `"write"` or `"admin"`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
            Access::Admin => "admin",
        }
    }

    /// Parses the stored spelling.
    ///
    /// # Arguments
    /// * `text` - an `api_keys.access` value.
    ///
    /// # Returns
    /// The level, or `None` for anything other than [`Access::as_str`]'s spellings.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "read" => Some(Access::Read),
            "write" => Some(Access::Write),
            "admin" => Some(Access::Admin),
            _ => None,
        }
    }
}

/// What a key row is: an API key, or an OAuth grant (a key row with no
/// hash, reached through its tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// An `okf_` API key.
    Key,
    /// A grant made by redeeming a sign-in code.
    OAuth,
}

impl KeyKind {
    /// The spelling stored in `api_keys.kind`.
    ///
    /// # Returns
    /// `"key"` or `"oauth"`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn as_str(self) -> &'static str {
        match self {
            KeyKind::Key => "key",
            KeyKind::OAuth => "oauth",
        }
    }

    /// Parses the stored spelling.
    ///
    /// # Arguments
    /// * `text` - an `api_keys.kind` value.
    ///
    /// # Returns
    /// The kind, or `None` for anything else.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "key" => Some(KeyKind::Key),
            "oauth" => Some(KeyKind::OAuth),
            _ => None,
        }
    }
}

/// Which catalogs a new key reaches.
// `'a` ties the borrowed slice to the caller's names: the enum holds a view of
// them, not a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grants<'a> {
    /// Every catalog, present and future.
    All,
    /// These catalogs, by name.
    Catalogs(&'a [String]),
}

/// One granted catalog of a new key with a level of its own (Decision 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogGrant {
    /// The catalog's name; it must be among the key's [`Grants::Catalogs`].
    pub catalog: String,
    /// Its level, `Read` or `Write` and at most the key's own; `None` is
    /// the key's own level (stored as NULL).
    pub access: Option<Access>,
}

/// A key to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewKey<'a> {
    /// Grouping name, `[A-Za-z0-9._-]+`.
    pub name: &'a str,
    /// Its access level.
    pub access: Access,
    /// Whether this key may submit maintenance reports.
    pub maintenance_report: bool,
    /// Its catalogs.
    pub grants: Grants<'a>,
    /// Its default catalog; must be granted.
    pub default_catalog: Option<&'a str>,
    /// The actor its writes are recorded as (`claude-code/claude-opus-5-5`).
    pub actor: &'a str,
    /// The user it belongs to (must exist).
    pub user: &'a str,
    /// Made by its user (console self-service), so capped by the user's
    /// ceiling; `false` for every admin-issued key.
    pub self_issued: bool,
    /// When it stops working; `None` never. Must be after `now`.
    pub expires_at: Option<DateTime<Utc>>,
    /// Levels for some of its catalogs; empty gives every catalog the key's
    /// own `access`. Only with [`Grants::Catalogs`], never on an admin key.
    pub levels: &'a [CatalogGrant],
}

/// A newly issued credential. Its bearer secret is returned only once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedKey {
    pub id: String,
    pub key: String,
}

/// A stored key (never the key itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRecord {
    /// Its id.
    pub id: String,
    /// Its grouping name.
    pub name: String,
    /// The key's SHA-256; `None` for an OAuth grant, which has no secret of its own.
    pub sha256: Option<Vec<u8>>,
    /// Its access level.
    pub access: Access,
    /// Whether this key may submit maintenance reports.
    pub maintenance_report: bool,
    /// A provisioner reaches no catalog; only the API allow-list is available.
    pub provisioner: bool,
    /// Granted every catalog.
    pub all_catalogs: bool,
    /// Granted catalogs by name, sorted (empty with `all_catalogs`).
    pub catalogs: Vec<String>,
    /// Each granted catalog's level: its row's own, else the key's
    /// `access` (empty with `all_catalogs`).
    pub catalog_access: BTreeMap<String, Access>,
    /// Its default catalog.
    pub default_catalog: Option<String>,
    /// The actor its writes are recorded as.
    pub actor: String,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it was revoked; a revoked key authenticates nothing.
    pub revoked_at: Option<DateTime<Utc>>,
    /// When it stops working; `None` never.
    pub expires_at: Option<DateTime<Utc>>,
    /// An API key or an OAuth grant.
    pub kind: KeyKind,
    /// A grant's OAuth client (`None` for a key, or once the client is gone).
    pub client_id: Option<String>,
    /// That client's display name, if it gave one.
    pub client_name: Option<String>,
    /// The user it belongs to; `None` for a row from before migration 0009
    /// that no admin has assigned yet.
    pub user: Option<String>,
    /// That user's id (`users.id`), for the ceiling; never shown by the API.
    pub user_id: Option<String>,
    /// Made by its user, so capped by the user's ceiling.
    pub self_issued: bool,
    /// A grant's last token activity: when its newest token still on record
    /// was issued (each authorization-code exchange and each refresh issues
    /// one). `None` for a key, and for a grant with no token on record (none
    /// issued yet, or all pruned a week after they expired).
    pub last_activity: Option<DateTime<Utc>>,
}

/// The row as selected, before `access` is parsed.
#[derive(sqlx::FromRow)]
struct KeyRow {
    id: String,
    name: String,
    sha256: Option<Vec<u8>>,
    access: String,
    maintenance_report: bool,
    provisioner: bool,
    all_catalogs: bool,
    catalogs: Vec<String>,
    default_catalog: Option<String>,
    actor: String,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    kind: String,
    client_id: Option<String>,
    client_name: Option<String>,
    user: Option<String>,
    levels: Vec<String>,
    expires_at: Option<DateTime<Utc>>,
    user_id: Option<String>,
    self_issued: bool,
    last_activity: Option<DateTime<Utc>>,
}

/// How many characters of a key's name, actor and id the listing's order and
/// cursor use (issue #1081): the keyset pages order by `left(name, 128)`,
/// `left(actor, 128)`, the creation time, `left(id, 128)` and `md5(id)`, and
/// the indexes `api_keys_page` and `api_keys_user_page` hold those, so every
/// column of an index entry is bounded and so is a cursor. The three columns
/// are unbounded text, and an older server stored what it was given: a name
/// or actor of any length, and before migration 0005 an id that was the
/// key's name. For a name, actor and id of 128 characters or fewer, which is
/// every one in use (new ids are UUIDs), it is the whole text, so the order
/// is the one [`list`] gives. The id's MD5 (32 hex digits) keeps two long
/// legacy ids that share their first 128 characters apart. Postgres's `left`
/// counts characters, as `chars` does. The SQL below spells the number out;
/// a test keeps the two equal.
pub const PAGE_PREFIX_CHARS: usize = 128;

/// Is `name` valid under the schema's `api_keys_name_check` constraint? Sign-in
/// codes use the same rule for their names (`store::oauth::codes`).
///
/// # Arguments
/// * `name` - a key or sign-in code name.
///
/// # Returns
/// `true` for a non-empty name of letters, digits, `.`, `_` and `-`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Refuses a self-issued key that breaks Decision 3's rules, as a 422
/// naming the rule (the schema's `api_keys_self_issued_caps` would only
/// fail as a 500).
///
/// # Arguments
/// * `new` - the key to create.
///
/// # Errors
/// [`OkfError::LimitExceeded`] for a self-issued key granted every catalog,
/// with `admin` access, or reporting maintenance.
#[tracing::instrument(level = "trace", skip_all)]
fn check_self_issued(new: &NewKey<'_>) -> Result<(), OkfError> {
    if !new.self_issued {
        return Ok(());
    }
    let refusal = if matches!(new.grants, Grants::All) {
        Some((
            "all_catalogs",
            "a self-issued key names its catalogs; it cannot reach every catalog",
        ))
    } else if new.access == Access::Admin {
        Some(("access", "a self-issued key is read or write, never admin"))
    } else if new.maintenance_report {
        Some((
            "maintenance_report",
            "a self-issued key cannot submit maintenance reports",
        ))
    } else {
        None
    };
    match refusal {
        Some((limit, reason)) => Err(OkfError::LimitExceeded {
            limit,
            reason: reason.to_string(),
        }),
        None => Ok(()),
    }
}

/// The `key_catalogs.access` value of each name in the key's grants, in
/// the grants' order: a [`CatalogGrant`]'s level, else NULL (the key's own).
///
/// # Arguments
/// * `new` - the key to create.
///
/// # Returns
/// One entry per granted name (empty for [`Grants::All`]).
///
/// # Errors
/// [`OkfError::Refused`] for levels with [`Grants::All`], levels on an admin
/// key, a level for a catalog not granted, or a level that is `admin` or
/// above the key's own.
#[tracing::instrument(level = "trace", skip_all)]
fn catalog_levels(new: &NewKey<'_>) -> Result<Vec<Option<&'static str>>, OkfError> {
    let refused = |reason: String| Err(OkfError::Refused { reason });
    let names = match new.grants {
        Grants::Catalogs(names) => names,
        Grants::All if new.levels.is_empty() => return Ok(Vec::new()),
        Grants::All => {
            return refused(format!(
                "key {:?} is granted every catalog; per-catalog levels need named catalogs",
                new.name
            ))
        }
    };
    if new.access == Access::Admin && !new.levels.is_empty() {
        return refused(format!(
            "admin key {:?} has admin on every catalog it reaches; give it no per-catalog levels",
            new.name
        ));
    }
    for level in new.levels {
        if !names.contains(&level.catalog) {
            return refused(format!(
                "a level is given for {:?}, which is not granted to key {:?}",
                level.catalog, new.name
            ));
        }
        // `is_some_and`: true only for `Some(access)` that passes the test.
        if level
            .access
            .is_some_and(|access| access == Access::Admin || access > new.access)
        {
            return refused(format!(
                "key {:?} has {} access; {:?} can be read or write up to that",
                new.name,
                new.access.as_str(),
                level.catalog
            ));
        }
    }
    // A handful of catalogs each, so a scan per name is cheaper than a map.
    Ok(names
        .iter()
        .map(|name| {
            new.levels
                .iter()
                .find(|level| &level.catalog == name)
                .and_then(|level| level.access)
                .map(Access::as_str)
        })
        .collect())
}

/// A provisioner key to create (spec Part 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewProvisioner<'a> {
    /// Grouping name, `[A-Za-z0-9._-]+`.
    pub name: &'a str,
    /// The actor its changes are recorded as.
    pub actor: &'a str,
    /// The user it belongs to (must exist).
    pub user: &'a str,
}

/// Creates a provisioner key: no catalogs, no default, `read` (never used:
/// it reaches nothing), not a reporter, not self-issued. Bumps the
/// administrative generation and records `key.created`, in one transaction.
///
/// # Arguments
/// * `pool` - the database.
/// * `new` - its name, actor and user.
/// * `audit` - who creates it.
/// * `now` - the server clock.
///
/// # Returns
/// Its id and the key itself (shown once).
///
/// # Errors
/// [`OkfError::Refused`] for an invalid name or a live name and actor
/// already taken; [`OkfError::UnknownName`] for an unknown user;
/// [`OkfError::Io`] if the OS random source fails; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create_provisioner"))]
pub async fn create_provisioner(
    pool: &PgPool,
    new: &NewProvisioner<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    if !is_valid_name(new.name) {
        return Err(OkfError::Refused {
            reason: format!(
                "key name {:?} must be letters, digits, '.', '_' and '-'",
                new.name
            ),
        });
    }
    let mut tx = pool.begin().await?;
    let user_id = audit::lock_people(
        &mut tx,
        audit,
        &audit::People {
            target: Some((new.user, audit::RowLock::KeyShare)),
            ..Default::default()
        },
    )
    .await?
    .expect("a named target is returned")
    .0;
    let key = crate::keys::generate()?;
    let inserted = sqlx::query_scalar::<_, String>(
        "INSERT INTO api_keys (name, sha256, access, maintenance_report, all_catalogs, actor, \
                               created_at, user_id, provisioner) \
         VALUES ($1, $2, 'read', false, false, $3, $4, $5, true) RETURNING id",
    )
    .bind(new.name)
    .bind(crate::keys::hash(&key).as_slice())
    .bind(new.actor)
    .bind(now)
    .bind(&user_id)
    .fetch_one(&mut *tx)
    .await;
    let id = live_name_or(inserted, new.name, new.actor)?;
    audit::credential_created(&mut tx, &id, new.actor).await?;
    audit::record(
        &mut tx,
        audit,
        &Entry {
            action: Action::KeyCreated,
            target: Target::Key(&id),
            person: Some(&user_id),
            teams: &[],
            details: serde_json::json!({"provisioner": true}),
        },
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::credential(&id)]).await?;
    tx.commit().await?;
    Ok(CreatedKey { id, key })
}

/// Creates a key and its grants, and bumps the administrative generation, in
/// one transaction.
///
/// # Arguments
/// * `pool` - the database.
/// * `new` - the key's name, access, grants (with any per-catalog levels),
///   default catalog, actor, user, expiry and whether it is self-issued.
/// * `audit` - the caller recorded with this change.
/// * `now` - the creation time (server clock).
///
/// # Returns
/// The key itself: print it once; it is not stored and cannot be shown again.
///
/// # Errors
/// [`OkfError::Refused`] for an invalid or taken id, no catalogs, a default
/// catalog that is not granted, an expiry not after `now`, or per-catalog
/// levels with every catalog, on an admin key, for a catalog not granted, or
/// above the key's own level; [`OkfError::LimitExceeded`]
/// for a self-issued key granted every catalog, admin or reporting
/// maintenance; [`OkfError::CatalogNotSelected`] for an unknown catalog
/// (granted or default); [`OkfError::UnknownName`] for an unknown user;
/// [`OkfError::Io`] if the OS random source fails; [`OkfError::Database`]
/// otherwise.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create"))]
pub async fn create(
    pool: &PgPool,
    new: &NewKey<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    Ok(create_with_id(pool, new, audit, now).await?.key)
}

/// Creates a key and also returns its immutable generated id.
///
/// # Arguments
/// As [`create`], including the caller and server clock.
///
/// # Returns
/// The key's id and the key itself (shown once).
///
/// # Errors
/// As [`create`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create_with_id"))]
pub async fn create_with_id(
    pool: &PgPool,
    new: &NewKey<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    audit::restart_on_owner_move(|| create_with_id_once(pool, new, audit, now)).await
}

/// One attempt of [`create_with_id`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create_with_id_once"))]
async fn create_with_id_once(
    pool: &PgPool,
    new: &NewKey<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    let mut tx = pool.begin().await?;
    lock_new_key(&mut tx, new, audit, audit::RowLock::KeyShare).await?;
    let created = insert_key(&mut tx, new, now).await?;
    record_created(&mut tx, &created.id, new, audit, now).await?;
    invalidate(&mut *tx, &[Invalidation::credential(&created.id)]).await?;
    tx.commit().await?;
    Ok(created)
}

/// Locks a new key's user and all people its audit entry will resolve.
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.lock_new_key"))]
async fn lock_new_key(
    conn: &mut PgConnection,
    new: &NewKey<'_>,
    actor: &AuditActor,
    mode: audit::RowLock,
) -> Result<String, OkfError> {
    let catalogs: Vec<&str> = match new.grants {
        Grants::All => Vec::new(),
        Grants::Catalogs(names) => names.iter().map(String::as_str).collect(),
    };
    Ok(audit::lock_people(
        conn,
        actor,
        &audit::People {
            target: Some((new.user, mode)),
            catalogs: &catalogs,
            ..Default::default()
        },
    )
    .await?
    .expect("a named target is returned")
    .0)
}

/// Creates the key's audit row ([`audit::credential_created`]), then records
/// its creation, after inserting the key and its grants, before commit.
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.record_created"))]
async fn record_created(
    conn: &mut PgConnection,
    id: &str,
    new: &NewKey<'_>,
    actor: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    audit::credential_created(conn, id, new.actor).await?;
    let teams = audit::key_teams(conn, id).await?;
    let (user_id, count): (Option<String>, i64) = sqlx::query_as(
        "SELECT user_id, (SELECT count(*) FROM key_catalogs WHERE key_id = $1) FROM api_keys WHERE id = $1"
    ).bind(id).fetch_one(&mut *conn).await?;
    audit::record(conn, actor, &Entry {
        action: Action::KeyCreated, target: Target::Key(id), person: user_id.as_deref(), teams: &teams,
        details: serde_json::json!({"access": new.access.as_str(), "all_catalogs": matches!(new.grants, Grants::All),
            "catalogs": count, "maintenance_report": new.maintenance_report,
            "self_issued": new.self_issued, "expires": new.expires_at.is_some()}),
    }, now).await?;
    Ok(())
}

/// Checks a key and inserts it with its grants inside the caller's
/// transaction, without bumping the administrative generation:
/// [`create_with_id`] and [`create_self_issued`] share it and bump once each.
///
/// # Arguments
/// * `conn` - the creating transaction (pass `&mut tx`: a `Transaction`
///   dereferences to the `PgConnection` it runs on).
/// * `new` - the key.
/// * `now` - the creation time (server clock).
///
/// # Returns
/// The key's id and the key itself (shown once).
///
/// # Errors
/// As [`create`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.insert_key"))]
async fn insert_key(
    conn: &mut PgConnection,
    new: &NewKey<'_>,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    if !is_valid_name(new.name) {
        return Err(OkfError::Refused {
            reason: format!(
                "key name {:?} must be letters, digits, '.', '_' and '-'",
                new.name
            ),
        });
    }
    check_self_issued(new)?;
    let levels = catalog_levels(new)?;
    if new.expires_at.is_some_and(|expires_at| expires_at <= now) {
        return Err(OkfError::Refused {
            reason: format!("key {:?} would expire before it is created", new.name),
        });
    }
    let (granted, default_catalog_id) =
        resolve_grants(&mut *conn, "key", new.name, new.grants, new.default_catalog).await?;
    // Held `FOR KEY SHARE` until commit, so a concurrent `users::delete`
    // either waits and then counts this key, or wins and leaves an unknown name.
    let user_id = users::id_of(&mut *conn, new.user).await?;
    let key = crate::keys::generate()?;
    let inserted = sqlx::query_scalar::<_, String>(
        "INSERT INTO api_keys \
         (name, sha256, access, maintenance_report, all_catalogs, default_catalog_id, actor, \
          created_at, user_id, self_issued, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING id",
    )
    .bind(new.name)
    .bind(crate::keys::hash(&key).as_slice())
    .bind(new.access.as_str())
    .bind(new.maintenance_report)
    .bind(matches!(new.grants, Grants::All))
    .bind(default_catalog_id)
    .bind(new.actor)
    .bind(now)
    .bind(&user_id)
    .bind(new.self_issued)
    .bind(new.expires_at)
    .fetch_one(&mut *conn)
    .await;
    // Only the live name/actor constraint is a user-facing duplicate. A
    // `sha256` UNIQUE violation (a credential-hash collision) remains a
    // database error rather than being mislabeled as a taken name.
    let id = live_name_or(inserted, new.name, new.actor)?;
    // One statement for every grant: `unnest` of two arrays of equal length
    // gives one row per (catalog id, level) pair. A name given twice is one
    // grant (`ON CONFLICT DO NOTHING`); a NULL level is the key's own.
    sqlx::query(
        "INSERT INTO key_catalogs (key_id, catalog_id, access) \
         SELECT $1, g.id, g.access FROM unnest($2::bigint[], $3::text[]) AS g (id, access) \
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(&granted)
    .bind(&levels)
    .execute(&mut *conn)
    .await?;
    Ok(CreatedKey { id, key })
}

/// Creates a self-issued key (spec "Self-service") unless its user already
/// has `max_live` live ones, and bumps the administrative generation, in
/// one transaction. "Live" is a self-issued API key (not a grant) that is
/// neither revoked nor past its expiry.
///
/// The user row is locked `FOR UPDATE` before counting, so two concurrent
/// creates for one user run one after the other: the second counts the
/// first. `insert_key`'s own `FOR KEY SHARE` on that row is then a no-op,
/// since this transaction already holds a stronger lock.
///
/// # Arguments
/// * `pool` - the database.
/// * `new` - the key; the caller sets `self_issued: true` and has checked
///   its levels against the ceiling.
/// * `max_live` - the `max_keys_per_user` setting.
/// * `audit` - the caller recorded with this change.
/// * `now` - the creation time, also the expiry cut-off for the count.
///
/// # Returns
/// The key's id and the key itself (shown once).
///
/// # Errors
/// [`OkfError::Refused`] for a key that is not marked self-issued;
/// [`OkfError::LimitExceeded`] with `limit: "max_keys_per_user"` at the
/// limit; [`OkfError::UnknownName`] for an unknown user; otherwise as
/// [`create`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create_self_issued"))]
pub async fn create_self_issued(
    pool: &PgPool,
    new: &NewKey<'_>,
    max_live: u32,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    audit::restart_on_owner_move(|| create_self_issued_once(pool, new, max_live, audit, now)).await
}

/// One attempt of [`create_self_issued`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.create_self_issued_once"))]
async fn create_self_issued_once(
    pool: &PgPool,
    new: &NewKey<'_>,
    max_live: u32,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<CreatedKey, OkfError> {
    // The count below only covers self-issued keys, so an unmarked key
    // would slip past it.
    if !new.self_issued {
        return Err(OkfError::Refused {
            reason: format!("key {:?} is not marked self-issued", new.name),
        });
    }
    let mut tx = pool.begin().await?;
    let user_id = lock_new_key(&mut tx, new, audit, audit::RowLock::Update).await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM api_keys \
         WHERE user_id = $1 AND kind = 'key' AND self_issued AND revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(&user_id)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    // `i64::from` widens the setting without a lossy `as` cast.
    if live >= i64::from(max_live) {
        return Err(OkfError::LimitExceeded {
            limit: "max_keys_per_user",
            reason: format!(
                "{} already has {live} live keys; the limit is {max_live}",
                new.user
            ),
        });
    }
    let created = insert_key(&mut tx, new, now).await?;
    record_created(&mut tx, &created.id, new, audit, now).await?;
    invalidate(&mut *tx, &[Invalidation::credential(&created.id)]).await?;
    tx.commit().await?;
    Ok(created)
}

/// Renames a live API key. The name is not part of the cached principal
/// (`whoami` reads it from the row), so nothing reloads and the
/// administrative generation is left alone.
///
/// # Arguments
/// * `pool` - the database.
/// * `id` - the key's immutable id.
/// * `name` - the new name, `[A-Za-z0-9._-]+`.
///
/// # Returns
/// `Ok(())` once the row is renamed.
///
/// # Errors
/// [`OkfError::Refused`] for an invalid name, a name and actor another live
/// key already has, or no live API key with this id; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.rename_by_id"))]
pub async fn rename_by_id(pool: &PgPool, id: &str, name: &str) -> Result<(), OkfError> {
    if !is_valid_name(name) {
        return Err(OkfError::Refused {
            reason: format!("key name {name:?} must be letters, digits, '.', '_' and '-'"),
        });
    }
    let renamed = sqlx::query(
        "UPDATE api_keys SET name = $2 WHERE id = $1 AND kind = 'key' AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await;
    let renamed = match renamed {
        Ok(done) => done,
        Err(error)
            if is_unique_violation(&error)
                && error
                    .as_database_error()
                    .and_then(|db_error| db_error.constraint())
                    == Some("api_keys_live_name_actor") =>
        {
            return Err(OkfError::Refused {
                reason: format!("another active key with this actor is named {name:?}"),
            })
        }
        Err(error) => return Err(error.into()),
    };
    if renamed.rows_affected() == 0 {
        return Err(OkfError::Refused {
            reason: format!("no active key {id:?}"),
        });
    }
    Ok(())
}

/// Inserts a test-only legacy row whose immutable id is also its name.
#[cfg(test)]
pub(crate) async fn insert_legacy_test_key(
    pool: &PgPool,
    id: &str,
    access: Access,
    actor: &str,
    now: DateTime<Utc>,
) -> String {
    let key = crate::keys::generate().expect("generate test key");
    sqlx::query(
        "INSERT INTO api_keys \
         (id, name, sha256, access, all_catalogs, actor, created_at) \
         VALUES ($1, $1, $2, $3, true, $4, $5)",
    )
    .bind(id)
    .bind(crate::keys::hash(&key).as_slice())
    .bind(access.as_str())
    .bind(actor)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert legacy test key");
    key
}

/// The ids of the catalogs called `names`, in the same order, in one query.
/// Shared with the sign-in codes (`store::oauth::codes`).
///
/// # Arguments
/// * `conn` - a connection or open transaction.
/// * `names` - catalog names.
///
/// # Returns
/// Their ids, in `names`' order.
///
/// # Errors
/// [`OkfError::CatalogNotSelected`] for the first name with no catalog (a
/// name that cannot be one, a NUL included, counts as one with none:
/// Postgres refuses a NUL, issue #339); [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.catalog_ids"))]
pub(crate) async fn catalog_ids(
    conn: &mut PgConnection,
    names: &[String],
) -> Result<Vec<i64>, OkfError> {
    if let Some(name) = names.iter().find(|name| !catalogs::is_valid_name(name)) {
        return Err(OkfError::CatalogNotSelected {
            catalog: name.clone(),
        });
    }
    // `WITH ORDINALITY` numbers the array's elements, so the rows come back in
    // the caller's order with a NULL id for each unknown name.
    let rows: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT n.name, c.id FROM unnest($1::text[]) WITH ORDINALITY AS n (name, ord) \
         LEFT JOIN catalogs c ON c.name = n.name AND c.provisioned_at IS NOT NULL AND c.deleted_at IS NULL \
         ORDER BY n.ord",
    )
    .bind(names)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|(name, id)| id.ok_or(OkfError::CatalogNotSelected { catalog: name }))
        // Collecting an iterator of `Result`s into one `Result<Vec<_>, _>`
        // stops at the first error, as a loop with `raise` would.
        .collect()
}

/// Checks a new credential's grants and default catalog, then looks up their
/// ids: the rules `okf-mcp key create` and `okf-mcp oauth code create` share.
///
/// # Arguments
/// * `conn` - the creating transaction's connection.
/// * `noun` - `"key"` or `"sign-in code"`, for the messages.
/// * `name` - the credential's name, for the messages.
/// * `grants` - the catalogs it reaches.
/// * `default_catalog` - its default catalog, if any.
///
/// # Returns
/// The granted catalog ids, in the caller's order (empty for [`Grants::All`]),
/// and the default catalog's id.
///
/// # Errors
/// [`OkfError::Refused`] for no catalogs or an ungranted default (checked
/// before any query); [`OkfError::CatalogNotSelected`] for an unknown catalog;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.resolve_grants"))]
pub(crate) async fn resolve_grants(
    conn: &mut PgConnection,
    noun: &str,
    name: &str,
    grants: Grants<'_>,
    default_catalog: Option<&str>,
) -> Result<(Vec<i64>, Option<i64>), OkfError> {
    if matches!(grants, Grants::Catalogs([])) {
        // A slice pattern: `[]` matches an empty slice.
        return Err(OkfError::Refused {
            reason: format!("{noun} {name:?} must be granted a catalog, or every catalog"),
        });
    }
    // Where the default sits among the granted names, checked before any query.
    let default_position = match (default_catalog, grants) {
        (Some(default), Grants::Catalogs(names)) => Some(
            names
                .iter()
                .position(|granted| granted == default)
                .ok_or_else(|| OkfError::Refused {
                    reason: format!("default catalog {default:?} is not granted to the {noun}"),
                })?,
        ),
        (Some(_), Grants::All) | (None, _) => None,
    };
    let granted = match grants {
        Grants::All => Vec::new(),
        Grants::Catalogs(names) => catalog_ids(conn, names).await?,
    };
    let default_id = match (default_catalog, default_position) {
        // `catalog_ids` returns one id per name, so `position` is in range.
        (_, Some(position)) => Some(granted[position]),
        // An unknown catalog is `CatalogNotSelected`; any other error propagates.
        (Some(default), None) => Some(catalogs::find(&mut *conn, default).await?.id),
        (None, None) => None,
    };
    Ok((granted, default_id))
}

// The key-record SELECT, shared by `list`, `record_by_hash` and
// `record_by_id` (a macro so `concat!` can add each query's extra columns
// and put its `WHERE` before the shared `GROUP BY` at compile time). `levels`
// is aggregated in the same order as `catalogs`, so the two arrays pair up;
// `COALESCE(g.access, k.access)` resolves a NULL level to the key's own.
// `$source` is the table (`api_keys k`) or a subquery of it named `k`.
macro_rules! select_key_records_from {
    ($extra:literal, $source:expr, $filter:expr) => {
        concat!(
            "SELECT ",
            $extra,
            "k.id, k.name, k.sha256, k.access, k.maintenance_report, k.provisioner, \
                    k.all_catalogs, d.name AS default_catalog, k.actor, k.created_at, \
                    k.revoked_at, k.expires_at, k.kind, k.client_id, oc.client_name, \
                    u.name AS user, k.user_id, k.self_issued, \
                    (SELECT max(t.created_at) FROM oauth_tokens t WHERE t.grant_id = k.id) \
                        AS last_activity, \
                    COALESCE(array_agg(c.name ORDER BY c.name) FILTER (WHERE c.name IS NOT NULL), \
                             '{}'::text[]) AS catalogs, \
                    COALESCE(array_agg(COALESCE(g.access, k.access) ORDER BY c.name) \
                                 FILTER (WHERE c.name IS NOT NULL), \
                             '{}'::text[]) AS levels \
             FROM ",
            $source,
            " \
             LEFT JOIN catalogs d ON d.id = k.default_catalog_id \
             LEFT JOIN oauth_clients oc ON oc.client_id = k.client_id \
             LEFT JOIN users u ON u.id = k.user_id \
             LEFT JOIN key_catalogs g ON g.key_id = k.id \
             LEFT JOIN catalogs c ON c.id = g.catalog_id ",
            $filter,
            " GROUP BY k.id, d.name, oc.client_name, u.name"
        )
    };
}

// [`select_key_records_from`] over the whole `api_keys` table.
macro_rules! select_key_records {
    ($extra:literal, $filter:expr) => {
        select_key_records_from!($extra, "api_keys k", $filter)
    };
}

/// `TryFrom`, not `From`: a stored access or kind that is not a known
/// spelling (a hand-edited row) is an error, not a panic (issue #642).
impl TryFrom<KeyRow> for KeyRecord {
    type Error = OkfError;

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    fn try_from(row: KeyRow) -> Result<Self, OkfError> {
        let catalog_access = row
            .catalogs
            .iter()
            .cloned()
            .zip(row.levels.iter())
            .map(|(catalog, level)| {
                Ok((
                    catalog,
                    decode_column(Access::parse(level), "key_catalogs.access")?,
                ))
            })
            .collect::<Result<_, OkfError>>()?;
        Ok(KeyRecord {
            id: row.id,
            name: row.name,
            sha256: row.sha256,
            access: decode_column(Access::parse(&row.access), "api_keys.access")?,
            provisioner: row.provisioner,
            maintenance_report: row.maintenance_report,
            all_catalogs: row.all_catalogs,
            catalogs: row.catalogs,
            catalog_access,
            default_catalog: row.default_catalog,
            actor: row.actor,
            created_at: row.created_at,
            revoked_at: row.revoked_at,
            expires_at: row.expires_at,
            kind: decode_column(KeyKind::parse(&row.kind), "api_keys.kind")?,
            client_id: row.client_id,
            client_name: row.client_name,
            user: row.user,
            user_id: row.user_id,
            self_issued: row.self_issued,
            last_activity: row.last_activity,
        })
    }
}

/// Every key, by id, with its granted catalogs.
///
/// # Arguments
/// * `pool` - the database.
///
/// # Returns
/// The records, ordered by id, revoked keys included.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.list"))]
pub async fn list(pool: &PgPool) -> Result<Vec<KeyRecord>, OkfError> {
    let rows = sqlx::query_as::<_, KeyRow>(concat!(
        select_key_records!("", ""),
        " ORDER BY k.name, k.actor, k.created_at, k.id"
    ))
    .fetch_all(pool)
    .await?;
    // `KeyRecord::try_from` is the `TryFrom<KeyRow>` above; collecting
    // `Result`s stops at the first error.
    rows.into_iter().map(KeyRecord::try_from).collect()
}

/// Every key and grant with no user (rows from before migration 0009), in
/// [`list`]'s order, with its granted catalogs. The `WHERE` is what lets the
/// partial index `api_keys_unassigned` answer it, so the read costs the
/// unassigned rows, not every key (issue #1249).
///
/// # Arguments
/// * `pool` - the database.
///
/// # Returns
/// The records, ordered as [`list`] orders them, revoked ones included.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.list_unassigned"))]
pub async fn list_unassigned(pool: &PgPool) -> Result<Vec<KeyRecord>, OkfError> {
    let rows = sqlx::query_as::<_, KeyRow>(UNASSIGNED_SQL)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(KeyRecord::try_from).collect()
}

/// [`list_unassigned`]'s statement: [`list`]'s with `k.user_id IS NULL`.
pub(crate) const UNASSIGNED_SQL: &str = concat!(
    select_key_records!("", "WHERE k.user_id IS NULL"),
    " ORDER BY k.name, k.actor, k.created_at, k.id"
);

/// The first [`PAGE_PREFIX_CHARS`] characters of `text`: what a key's name,
/// actor and id count for in a page's order and cursor.
///
/// # Arguments
/// * `text` - a key's name, actor or id.
///
/// # Returns
/// The prefix (all of `text` when it is not longer).
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
fn prefix(text: &str) -> String {
    text.chars().take(PAGE_PREFIX_CHARS).collect()
}

/// The MD5 of a key's id as Postgres's `md5(text)` spells it (32 lowercase
/// hex digits of the UTF-8 bytes): the last column of a page's order, so a
/// position stays unique when two ids share their first
/// [`PAGE_PREFIX_CHARS`] characters. An order tie-breaker only, not a
/// security measure.
///
/// # Arguments
/// * `id` - a key's id.
///
/// # Returns
/// The digest in hex.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
fn id_digest(id: &str) -> String {
    use md5::{Digest, Md5};
    use std::fmt::Write;
    // `Md5::digest` returns a fixed 16-byte array; each byte is two digits.
    Md5::digest(id.as_bytes())
        .iter()
        .fold(String::with_capacity(32), |mut hex, byte| {
            // Writing to a `String` cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Is `digest` spelt as [`id_digest`] spells one: 32 lowercase hex digits?
///
/// # Arguments
/// * `digest` - a cursor's last part.
///
/// # Returns
/// `true` when it is.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: checks a value, no I/O"
    )
)]
fn is_id_digest(digest: &str) -> bool {
    digest.len() == 32
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where a keyset page of keys or grants starts: after the row it names, in
/// the order of [`list`] (name, actor, creation time, id), with the name,
/// actor and id cut to [`PAGE_PREFIX_CHARS`] and the id's MD5 last, so the
/// position is unique and every part of it is bounded. Its text
/// ([`KeyCursor::encode`]) is the listing's `next`, spelled as the catalog
/// listings spell theirs (issue #1081).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeyCursor(String, String, i64, String, String);

impl KeyCursor {
    /// The position of `record`: the next page starts after it.
    ///
    /// # Arguments
    /// * `record` - the last row of a page.
    ///
    /// # Returns
    /// Its position.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    pub fn of(record: &KeyRecord) -> Self {
        Self::at(
            &record.name,
            &record.actor,
            record.created_at.timestamp_micros(),
            &record.id,
        )
    }

    /// The position of a row with this name, actor, creation time (in
    /// microseconds) and id.
    ///
    /// # Arguments
    /// * `name`, `actor`, `id` - the row's, whole.
    /// * `micros` - its creation time, in microseconds since the epoch.
    ///
    /// # Returns
    /// Its position.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    fn at(name: &str, actor: &str, micros: i64, id: &str) -> Self {
        Self(
            prefix(name),
            prefix(actor),
            micros,
            prefix(id),
            id_digest(id),
        )
    }

    /// The cursor as the client sees it: opaque unpadded base64url.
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
    pub fn encode(&self) -> String {
        cursor::encode(self)
    }

    /// Reads a client's `after`.
    ///
    /// # Arguments
    /// * `after` - the client's value, if any.
    ///
    /// # Returns
    /// The position, or `None` for the first page.
    ///
    /// # Errors
    /// [`OkfError::InvalidPath`] (400, naming `after`) for a value this
    /// server did not give, before any query runs.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn parse(after: Option<&str>) -> Result<Option<Self>, OkfError> {
        let Some(position) = cursor::decode::<Self>(after)? else {
            return Ok(None);
        };
        cursor::bindable(&[&position.0, &position.1, &position.3])?;
        // No cursor of this server's holds more of a name, actor or id than
        // that, or a digest spelt otherwise.
        if position.0.chars().count() > PAGE_PREFIX_CHARS
            || position.1.chars().count() > PAGE_PREFIX_CHARS
            || position.3.chars().count() > PAGE_PREFIX_CHARS
            || !is_id_digest(&position.4)
        {
            return Err(cursor::bad_cursor());
        }
        cursor::time_of(position.2)?;
        Ok(Some(position))
    }
}

/// One keyset page of [`list_filtered`].
#[derive(Debug, Clone, Copy)]
pub struct KeyPage<'a> {
    /// The last row of the previous page; `None` for the first.
    pub after: Option<&'a KeyCursor>,
    /// The most rows to read (a caller that wants to know whether more
    /// follow asks for one more than it shows).
    pub limit: i64,
}

/// Which keys and grants [`list_filtered`] reads: each field set narrows the
/// answer, and the default (every field `None`) is [`list`].
///
/// The database only narrows what is read (issue #741); the caller still
/// applies its own authorization check to every record it gets back.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyFilter<'a> {
    /// Only credentials of this user, by `users.id`.
    pub user_id: Option<&'a str>,
    /// Only credentials of this user, by `users.name`; ignored when
    /// `user_id` is set.
    pub user_name: Option<&'a str>,
    /// Only keys or only grants.
    pub kind: Option<KeyKind>,
    /// Only credentials a caller that reaches exactly these catalogs
    /// manages: not a provisioner, not all-catalogs, and every named catalog
    /// among these. `None` leaves the reach out (a caller reaching every
    /// catalog).
    pub reaching: Option<&'a [String]>,
    /// One keyset page of the answer (issue #1081); `None` reads it all.
    pub page: Option<KeyPage<'a>>,
}

// The filtered statements pick one keyset page of key ids first (`i`), from
// the table through an index in [`list`]'s order (`api_keys_page`,
// `api_keys_user_page`), and join and aggregate only those rows (`k`): the
// aggregate's `GROUP BY` would otherwise hide the index order from the
// planner and every page would read the whole table. `$4`..`$8` are the
// position to continue after (the empty name sorts before every name, as the
// schema allows none: see `first_position`), `$9` the page size (NULL for no
// limit).
//
// The user condition is a separate statement per case, not `$1 IS NULL
// OR ...`: a generic plan cannot use an index through the OR. The other
// conditions only narrow rows already found, so a NULL bind leaves them out.
// `<> ALL` over the reached names finds a granted catalog outside them; an
// empty array rejects nothing, so a key with no catalogs passes, as
// `Iterator::all` over none does in `manages`.
//
// The order and the position use `left(name, 128)`, `left(actor, 128)`,
// `left(id, 128)` ([`PAGE_PREFIX_CHARS`] characters) and `md5(id)`, as the
// indexes do: see there. The order of the unpaged [`list`] is by the whole
// text; the two differ only for a name, actor or id over 128 characters: by
// byte order only among rows sharing their first 128 characters, and under a
// locale collation possibly also between two such long values whose prefixes
// compare differently from the whole text.
macro_rules! filtered {
    ($user:literal) => {
        concat!(
            select_key_records_from!(
                "",
                concat!(
                    "api_keys k JOIN (SELECT i.id FROM api_keys i WHERE ",
                    $user,
                    " AND ($2::text IS NULL OR i.kind = $2) \
                     AND ($3::text[] IS NULL OR (NOT i.provisioner AND NOT i.all_catalogs \
                         AND NOT EXISTS (SELECT 1 FROM key_catalogs x \
                             JOIN catalogs xc ON xc.id = x.catalog_id \
                             WHERE x.key_id = i.id AND xc.name <> ALL($3)))) \
                     AND (left(i.name, 128), left(i.actor, 128), i.created_at, \
                          left(i.id, 128), md5(i.id)) \
                         > ($4::text, $5::text, $6::timestamptz, $7::text, $8::text) \
                     ORDER BY left(i.name, 128), left(i.actor, 128), i.created_at, \
                              left(i.id, 128), md5(i.id) \
                     LIMIT $9::bigint) p ON p.id = k.id"
                ),
                ""
            ),
            " ORDER BY left(k.name, 128), left(k.actor, 128), k.created_at, \
              left(k.id, 128), md5(k.id)"
        )
    };
}

/// [`list_filtered`]'s statement for one user by id (`$1`).
const FILTERED_BY_USER_ID_SQL: &str = filtered!("i.user_id = $1");

/// [`list_filtered`]'s statement for one user by name (`$1`); an unknown name
/// matches nothing.
const FILTERED_BY_USER_NAME_SQL: &str =
    filtered!("i.user_id = (SELECT u0.id FROM users u0 WHERE u0.name = $1)");

/// [`list_filtered`]'s statement for every user (`$1` is NULL).
const FILTERED_SQL: &str = filtered!("$1::text IS NULL");

/// The position before every key: no name is empty (`api_keys_name_check`),
/// so the tuple comparison is decided by the name alone.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: maps a value, no I/O"
    )
)]
fn first_position() -> (
    &'static str,
    &'static str,
    DateTime<Utc>,
    &'static str,
    &'static str,
) {
    ("", "", DateTime::UNIX_EPOCH, "", "")
}

/// The keys and grants matching `filter`, in [`list`]'s order, with their
/// granted catalogs: the per-action reads of `/me`, `/keys` and
/// `/users/{name}` use it instead of listing every key and filtering in
/// memory (issue #741), and with `filter.page` one keyset page of them, each
/// page a seek of the table's index to the cursor's position, reading forward
/// from there (issue #1081).
///
/// # Arguments
/// * `pool` - the database.
/// * `filter` - what to keep.
///
/// # Returns
/// The records, ordered as [`list`] orders them, revoked ones included; at
/// most the page's `limit` of them after its `after`.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.list_filtered"))]
pub async fn list_filtered(
    pool: &PgPool,
    filter: &KeyFilter<'_>,
) -> Result<Vec<KeyRecord>, OkfError> {
    let (sql, user) = match (filter.user_id, filter.user_name) {
        (Some(id), _) => (FILTERED_BY_USER_ID_SQL, Some(id)),
        (None, Some(name)) => (FILTERED_BY_USER_NAME_SQL, Some(name)),
        (None, None) => (FILTERED_SQL, None),
    };
    // The cursor's time was checked when it was parsed, so it binds.
    let ((name, actor, created_at, id, digest), limit) = match filter.page {
        Some(KeyPage {
            after: Some(KeyCursor(name, actor, micros, id, digest)),
            limit,
        }) => (
            (
                name.as_str(),
                actor.as_str(),
                DateTime::from_timestamp_micros(*micros).unwrap_or(DateTime::UNIX_EPOCH),
                id.as_str(),
                digest.as_str(),
            ),
            Some(limit),
        ),
        other => (first_position(), other.map(|page| page.limit)),
    };
    let rows = sqlx::query_as::<_, KeyRow>(sql)
        .bind(user)
        .bind(filter.kind.map(KeyKind::as_str))
        .bind(filter.reaching)
        .bind(name)
        .bind(actor)
        .bind(created_at)
        .bind(id)
        .bind(digest)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(KeyRecord::try_from).collect()
}

/// A key or grant with the audit id its accesses are recorded with: what
/// the credential cache holds (M18 Decision 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRecord {
    /// The row.
    pub record: KeyRecord,
    /// Its `audit_credentials` id; `None` for a row without one (a key from
    /// before the audit log that the backfill did not see).
    pub audit_credential: Option<i64>,
}

/// [`KeyRow`] with its audit id, as `record_by_hash` and `record_by_id`
/// select it.
#[derive(sqlx::FromRow)]
struct CredentialRow {
    // `flatten`: the key's columns are read into the nested struct.
    #[sqlx(flatten)]
    key: KeyRow,
    audit_credential: Option<i64>,
}

impl TryFrom<CredentialRow> for CredentialRecord {
    type Error = OkfError;

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: maps a value, no I/O"
        )
    )]
    fn try_from(row: CredentialRow) -> Result<Self, OkfError> {
        Ok(Self {
            record: KeyRecord::try_from(row.key)?,
            audit_credential: row.audit_credential,
        })
    }
}

/// The key whose secret hashes to `sha256`, with its audit id, in one
/// query: what the credential cache loads an API key with (M18 Decision 9).
///
/// # Arguments
/// * `pool` - the database.
/// * `sha256` - the presented key's SHA-256 ([`crate::keys::hash`]).
///
/// # Returns
/// Its record, revoked or not, or `None` for no such key. An OAuth grant has
/// no hash, so it is never found here.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.record_by_hash"))]
pub async fn record_by_hash(
    pool: &PgPool,
    sha256: &[u8; 32],
) -> Result<Option<CredentialRecord>, OkfError> {
    let row = sqlx::query_as::<_, CredentialRow>(select_key_records!(
        "(SELECT a.id FROM audit_credentials a WHERE a.credential_id = k.id) \
             AS audit_credential, ",
        "WHERE k.sha256 = $1"
    ))
    // `as_slice`: Postgres's `bytea` binds from a byte slice.
    .bind(sha256.as_slice())
    .fetch_optional(pool)
    .await?;
    row.map(CredentialRecord::try_from).transpose()
}

/// The key or grant with this id, with its audit id, in one query: what the
/// credential cache loads an OAuth grant with (M18 Decision 9).
///
/// # Arguments
/// * `pool` - the database.
/// * `id` - its `api_keys.id`.
///
/// # Returns
/// Its record, revoked or not, or `None` for no such row (an id with a NUL
/// is no such row).
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.record_by_id"))]
pub async fn record_by_id(pool: &PgPool, id: &str) -> Result<Option<CredentialRecord>, OkfError> {
    // Postgres rejects NUL in text, which would be a 500; no id has one, so
    // it takes the path of an unknown id (the routes look keys up by a
    // client-chosen id).
    if id.contains('\0') {
        return Ok(None);
    }
    let row = sqlx::query_as::<_, CredentialRow>(select_key_records!(
        "(SELECT a.id FROM audit_credentials a WHERE a.credential_id = k.id) \
             AS audit_credential, ",
        "WHERE k.id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(CredentialRecord::try_from).transpose()
}

/// Sets the independent maintenance-report capability on an active key.
/// Resolves an exact immutable id before an unambiguous active name; an actor
/// disambiguates a name, not an id. An unchanged value does not reload caches.
///
/// # Errors
/// [`OkfError::Refused`] for a revoked, absent or ambiguous key, or for
/// turning reporting on for an OAuth grant; [`OkfError::LimitExceeded`]
/// (`maintenance_report`) for turning it on for a self-issued key, as at
/// creation; [`OkfError::Database`] for storage failures.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.set_maintenance_report_target"))]
pub async fn set_maintenance_report_target(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    enabled: bool,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    set_maintenance_report_with(
        pool,
        Selector::Resolve { target, actor },
        enabled,
        audit,
        now,
    )
    .await
}

/// As [`set_maintenance_report_target`], but for exactly the key with this immutable id, never a
/// name: the row is locked in the change's own transaction, so a key
/// replaced since the caller looked it up cannot be changed instead. The
/// web API's key routes use this.
///
/// # Errors
/// As [`set_maintenance_report_target`]; [`OkfError::Refused`] if there is no key with this id.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.set_maintenance_report_by_id"))]
pub async fn set_maintenance_report_by_id(
    pool: &PgPool,
    id: &str,
    enabled: bool,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    set_maintenance_report_with(pool, Selector::Exact(id), enabled, audit, now).await
}

/// Maps only the live-name constraint to a user-facing duplicate refusal.
#[tracing::instrument(level = "trace", skip_all)]
fn live_name_or(
    inserted: Result<String, sqlx::Error>,
    name: &str,
    actor: &str,
) -> Result<String, OkfError> {
    match inserted {
        Ok(id) => Ok(id),
        Err(error)
            if is_unique_violation(&error)
                && error
                    .as_database_error()
                    .and_then(|db_error| db_error.constraint())
                    == Some("api_keys_live_name_actor") =>
        {
            Err(OkfError::Refused {
                reason: format!(
                    "an active key named {:?} with actor {:?} already exists",
                    name, actor
                ),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// The body of [`set_maintenance_report_target`] and [`set_maintenance_report_by_id`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.set_maintenance_report_with"))]
async fn set_maintenance_report_with(
    pool: &PgPool,
    selector: Selector<'_>,
    enabled: bool,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| {
        set_maintenance_report_with_once(pool, selector, enabled, audit, now)
    })
    .await
}

/// One attempt of [`set_maintenance_report_with`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.set_maintenance_report_with_once"))]
async fn set_maintenance_report_with_once(
    pool: &PgPool,
    selector: Selector<'_>,
    enabled: bool,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    let id = select(&mut tx, selector).await?;
    audit::lock_credential_people(&mut tx, audit, &id, false, &audit::People::default()).await?;
    if enabled {
        // An OAuth grant and a self-issued key never report (the schema's
        // `api_keys_oauth_caps` and `api_keys_self_issued_caps`): refuse them
        // here, as `create_with_id` does, instead of letting a CHECK fail as
        // a 500. `query_as` with a tuple reads both columns of the one row.
        let caps: Option<(String, bool)> =
            sqlx::query_as("SELECT kind, self_issued FROM api_keys WHERE id = $1")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
        // `if let Some((kind, self_issued)) = ...`: destructure the row, if any.
        if let Some((kind, self_issued)) = caps {
            if kind == KeyKind::OAuth.as_str() {
                return Err(OkfError::Refused {
                    reason: format!(
                        "key {id:?} is an OAuth grant, which cannot submit maintenance reports"
                    ),
                });
            }
            if self_issued {
                return Err(OkfError::LimitExceeded {
                    limit: "maintenance_report",
                    reason: format!(
                        "key {id:?} is self-issued, so it cannot submit maintenance reports"
                    ),
                });
            }
        }
    }
    let updated = sqlx::query(
        "UPDATE api_keys SET maintenance_report = $2 \
         WHERE id = $1 AND revoked_at IS NULL AND maintenance_report IS DISTINCT FROM $2",
    )
    .bind(&id)
    .bind(enabled)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 0 {
        record_change(
            &mut tx,
            &id,
            |_| Action::KeyReportFlagChanged,
            audit,
            serde_json::json!({"from": !enabled, "to": enabled}),
            now,
        )
        .await?;
        invalidate(&mut *tx, &[Invalidation::credential(&id)]).await?;
    } else {
        // `resolve_active` accepts an exact generated id even if revoked.
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM api_keys WHERE id = $1 AND revoked_at IS NULL)",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        if !active {
            return Err(OkfError::Refused {
                reason: format!("key {id:?} is revoked"),
            });
        }
    }
    tx.commit().await?;
    Ok(id)
}

/// Revokes a key: it authenticates nothing from then on (every replica drops
/// it on the change feed's `credential` message, or within `credential_ttl`
/// should the message be lost), and bumps the administrative generation.
///
/// # Arguments
/// * `pool` - the database.
/// * `id` - the key's id.
/// * `now` - the revocation time (server clock).
///
/// # Errors
/// [`OkfError::Refused`] if there is no such key or it is already revoked;
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_target"))]
pub async fn revoke_target(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    revoke_with(pool, Selector::Resolve { target, actor }, audit, now).await
}

/// As [`revoke_target`], but for exactly the key with this immutable id, never a
/// name: the row is locked in the change's own transaction, so a key
/// replaced since the caller looked it up cannot be changed instead. The
/// web API's key routes use this.
///
/// # Errors
/// As [`revoke_target`]; [`OkfError::Refused`] if there is no key with this id.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_by_id"))]
pub async fn revoke_by_id(
    pool: &PgPool,
    id: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    revoke_with(pool, Selector::Exact(id), audit, now).await
}

/// The body of [`revoke_target`] and [`revoke_by_id`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_with"))]
async fn revoke_with(
    pool: &PgPool,
    selector: Selector<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| revoke_with_once(pool, selector, audit, now)).await
}

/// One attempt of [`revoke_with`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_with_once"))]
async fn revoke_with_once(
    pool: &PgPool,
    selector: Selector<'_>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    let id = select(&mut tx, selector).await?;
    audit::lock_credential_people(&mut tx, audit, &id, false, &audit::People::default()).await?;
    let revoked =
        sqlx::query("UPDATE api_keys SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL")
            .bind(&id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    if revoked.rows_affected() == 0 {
        return Err(OkfError::Refused {
            reason: format!("no active key {id:?}"),
        });
    }
    // A grant's revocation also forgets the user's remembered consent for
    // its client (issue #1521), so the client cannot come straight back
    // without the page. (Housekeeping's idle revocation does not: an idle
    // grant says nothing about a consent a newer grant just used.) Nothing
    // for an API key. Before `record_revocation`, which bumps the
    // `server_state` row: consent rows are taken before it everywhere.
    crate::store::oauth::consents::forget_for_grant(
        &mut tx,
        &id,
        crate::store::oauth::consents::Forgotten::GrantRevoked,
        audit,
        now,
    )
    .await?;
    record_revocation(&mut tx, &id, audit, serde_json::json!({}), now).await?;
    tx.commit().await?;
    Ok(id)
}

/// Records a revocation the transaction just made and bumps the
/// administrative generation: what every revocation of a key or grant does
/// after its `UPDATE`, whoever asked for it.
///
/// # Arguments
/// * `conn` - the revocation's transaction, its people already locked.
/// * `id` - the revoked key's or grant's id.
/// * `audit` - who revoked it.
/// * `details` - the entry's details (`{}` for an operator's revocation).
/// * `now` - the revocation time.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.record_revocation"))]
pub(crate) async fn record_revocation(
    conn: &mut PgConnection,
    id: &str,
    audit: &AuditActor,
    details: serde_json::Value,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    // `|target| ...` is a closure (Python's `lambda target: ...`): the
    // action follows the target `record_change` reads once.
    let action = |target: &Target<'_>| {
        if matches!(target, Target::Grant(_)) {
            Action::OauthGrantRevoked
        } else {
            Action::KeyRevoked
        }
    };
    record_change(conn, id, action, audit, details, now).await?;
    invalidate(conn, &[Invalidation::credential(id)]).await?;
    Ok(())
}

/// The audit label of housekeeping's idle-grant revocations: entries show
/// the actor as `system:idle-grant-revocation`.
pub const IDLE_REVOCATION_ACTOR: &str = "idle-grant-revocation";

/// Which `api_keys` rows (aliased `k`) are idle OAuth grants: a live grant
/// (never a key) with no live token (unrevoked and unexpired, `$1` being
/// now) whose last token activity, or its creation when it has no token on
/// record, is before `$2`.
///
/// Every token is issued by an authorization-code exchange or a refresh,
/// and refreshing needs a live refresh token, so a grant this matches can
/// gain no new token: no client can still be using it. A grant made by a
/// consent or a code redemption is matched only once `$2` has passed its
/// creation. An issue already admitted when the pass runs (a refresh that
/// validated its token just before it expired) holds the grant's share
/// lock (`store::oauth::tokens::lock_grant`) until it commits, so the
/// pass's `FOR UPDATE` waits for it and the re-check then sees its new
/// tokens.
///
/// A macro, not a `const`, so `concat!` can splice it into the two queries
/// at compile time: sqlx refuses SQL built with `format!` at run time.
macro_rules! idle_grant {
    () => {
        "k.kind = 'oauth' AND k.revoked_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM oauth_tokens t \
                         WHERE t.grant_id = k.id AND t.revoked_at IS NULL AND t.expires_at > $1) \
         AND COALESCE((SELECT max(t.created_at) FROM oauth_tokens t WHERE t.grant_id = k.id), \
                      k.created_at) < $2"
    };
}

/// A grant [`revoke_idle_grants`] revoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleRevocation {
    /// The grant's id.
    pub id: String,
    /// Its last activity: its newest token's issue time, else its creation.
    pub last_activity: DateTime<Utc>,
}

/// Revokes every OAuth grant that has been idle since before
/// `idle_before` and holds no live token (`idle_grant!`), each the way an
/// operator's `oauth grant revoke` does: one transaction that locks its
/// people and its row, revokes it, records `oauth.grant_revoked` (actor
/// `system:idle-grant-revocation`, details `{"reason": "idle",
/// "last_activity": ...}`) and bumps the administrative generation. Static
/// keys (`kind = 'key'`) are never touched.
///
/// Safe to run on several replicas at once: each grant is re-checked under
/// its row lock, so a grant another pass (or an operator) revoked meanwhile
/// is skipped, and revoked and audited once.
///
/// # Arguments
/// * `pool` - the database.
/// * `idle_before` - the cut-off: `now` minus `oauth.idle_grant_revoke_after`.
/// * `now` - the revocation time (server clock).
///
/// # Returns
/// The grants this call revoked, in id order.
///
/// # Errors
/// [`OkfError::Database`]. A grant whose owner or catalogs changed while it
/// was being locked is skipped for the next pass, not an error.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_idle_grants"))]
pub async fn revoke_idle_grants(
    pool: &PgPool,
    idle_before: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<IdleRevocation>, OkfError> {
    let candidates: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT k.id FROM api_keys k WHERE ",
        idle_grant!(),
        " ORDER BY k.id"
    ))
    .bind(now)
    .bind(idle_before)
    .fetch_all(pool)
    .await?;
    let audit = AuditActor::system(IDLE_REVOCATION_ACTOR);
    let mut revoked = Vec::new();
    for id in candidates {
        match revoke_if_idle(pool, &id, idle_before, &audit, now).await {
            Ok(Some(last_activity)) => revoked.push(IdleRevocation { id, last_activity }),
            // Revoked meanwhile, or no longer idle.
            Ok(None) => {}
            // `lock_credential_people` refuses a grant whose owner or
            // catalogs changed while it locked them; the next pass retries.
            Err(OkfError::Refused { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(revoked)
}

/// One grant of [`revoke_idle_grants`], in its own transaction.
///
/// # Returns
/// The grant's last activity if this revoked it; `None` if it is gone, was
/// revoked meanwhile or is no longer idle (nothing is recorded then).
///
/// # Errors
/// [`OkfError::Refused`] from `lock_credential_people`; [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_if_idle"))]
async fn revoke_if_idle(
    pool: &PgPool,
    id: &str,
    idle_before: DateTime<Utc>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, OkfError> {
    audit::restart_on_owner_move(|| revoke_if_idle_once(pool, id, idle_before, audit, now)).await
}

/// One attempt of [`revoke_if_idle`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke_if_idle_once"))]
async fn revoke_if_idle_once(
    pool: &PgPool,
    id: &str,
    idle_before: DateTime<Utc>,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, OkfError> {
    // Dropping `tx` without `commit` (the early return) rolls it back.
    let mut tx = pool.begin().await?;
    // The same lock order as `revoke_with`: the people, then the row
    // (`FOR UPDATE`), so a second pass waits here for the first to commit.
    audit::lock_credential_people(&mut tx, audit, id, false, &audit::People::default()).await?;
    // Started after the row lock was granted, so it reads the committed
    // state; `idle_grant!` again, so a grant revoked or used meanwhile is
    // left alone.
    let last_activity: Option<DateTime<Utc>> = sqlx::query_scalar(concat!(
        "UPDATE api_keys k SET revoked_at = $1 WHERE k.id = $3 AND ",
        idle_grant!(),
        " RETURNING COALESCE((SELECT max(t.created_at) FROM oauth_tokens t \
                              WHERE t.grant_id = k.id), k.created_at)"
    ))
    .bind(now)
    .bind(idle_before)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(last_activity) = last_activity else {
        return Ok(None);
    };
    record_revocation(
        &mut tx,
        id,
        audit,
        serde_json::json!({
            "reason": "idle",
            "last_activity": crate::clock::format_timestamp(last_activity),
        }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Some(last_activity))
}

/// Revokes a key selected by immutable id or an unambiguous live name.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.revoke"))]
pub async fn revoke(
    pool: &PgPool,
    target: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    revoke_target(pool, target, None, audit, now)
        .await
        .map(|_| ())
}

/// Grants a key a catalog, and bumps the administrative generation. Already
/// granted is a no-op that leaves the generation alone, so a running server
/// does not reload for nothing.
///
/// # Arguments
/// * `pool` - the database.
/// * `id` - the key's id.
/// * `catalog` - the catalog's name.
///
/// # Errors
/// [`OkfError::Refused`] if there is no such key, it is revoked, or it already
/// has every catalog (`--all`); [`OkfError::CatalogNotSelected`] if there is no such
/// catalog; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.grant_target"))]
pub async fn grant_target(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    grant_with(
        pool,
        Selector::Resolve { target, actor },
        catalog,
        audit,
        now,
    )
    .await
}

/// As [`grant_target`], but for exactly the key with this immutable id, never a
/// name: the row is locked in the change's own transaction, so a key
/// replaced since the caller looked it up cannot be changed instead. The
/// web API's key routes use this.
///
/// # Errors
/// As [`grant_target`]; [`OkfError::Refused`] if there is no key with this id.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.grant_by_id"))]
pub async fn grant_by_id(
    pool: &PgPool,
    id: &str,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    grant_with(pool, Selector::Exact(id), catalog, audit, now).await
}

/// The body of [`grant_target`] and [`grant_by_id`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.grant_with"))]
async fn grant_with(
    pool: &PgPool,
    selector: Selector<'_>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| grant_with_once(pool, selector, catalog, audit, now)).await
}

/// One attempt of [`grant_with`]: restarted by
/// [`audit::restart_on_owner_move`] when the catalog changed owner after its
/// people were locked (issue #421).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.grant_with_once"))]
async fn grant_with_once(
    pool: &PgPool,
    selector: Selector<'_>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    // Keep the existing unknown-catalog precedence without taking a row lock.
    catalogs::find(&mut *tx, catalog).await?;
    let id = select(&mut tx, selector).await?;
    audit::lock_credential_people(
        &mut tx,
        audit,
        &id,
        false,
        &audit::People {
            catalogs: &[catalog],
            ..Default::default()
        },
    )
    .await?;
    let catalog = catalogs::find(&mut *tx, catalog).await?;
    require_named_grants(&mut tx, &id).await?;
    let before = grant_edit::current_levels(&mut tx, &id).await?;
    let inserted = sqlx::query(
        "INSERT INTO key_catalogs (key_id, catalog_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(catalog.id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(id);
    }
    let teams = audit::catalog_teams(&mut tx, catalog.id).await?;
    let target = key_target(&mut tx, &id).await?;
    let after = grant_edit::current_levels(&mut tx, &id).await?;
    audit::record(
        &mut tx,
        audit,
        &Entry {
            action: Action::KeyCatalogGranted,
            target,
            person: None,
            teams: &teams,
            details: serde_json::json!({
                "catalog": catalog.name,
                "before": grant_edit::levels_json(&before),
                "after": grant_edit::levels_json(&after),
            }),
        },
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::credential(&id)]).await?;
    tx.commit().await?;
    Ok(id)
}

/// Grants a catalog to a key selected by immutable id or unambiguous name.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.grant"))]
pub async fn grant(
    pool: &PgPool,
    target: &str,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    grant_target(pool, target, None, catalog, audit, now)
        .await
        .map(|_| ())
}

/// Removes a key's grant of a catalog; if it was the key's default catalog,
/// the default is cleared. Bumps the administrative generation; not granted
/// is a no-op that leaves the generation alone.
///
/// # Arguments
/// As [`grant`].
///
/// # Errors
/// As [`grant`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ungrant_target"))]
pub async fn ungrant_target(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    ungrant_with(
        pool,
        Selector::Resolve { target, actor },
        catalog,
        audit,
        now,
    )
    .await
}

/// As [`ungrant_target`], but for exactly the key with this immutable id, never a
/// name: the row is locked in the change's own transaction, so a key
/// replaced since the caller looked it up cannot be changed instead. The
/// web API's key routes use this.
///
/// # Errors
/// As [`ungrant_target`]; [`OkfError::Refused`] if there is no key with this id.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ungrant_by_id"))]
pub async fn ungrant_by_id(
    pool: &PgPool,
    id: &str,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    ungrant_with(pool, Selector::Exact(id), catalog, audit, now).await
}

/// The body of [`ungrant_target`] and [`ungrant_by_id`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ungrant_with"))]
async fn ungrant_with(
    pool: &PgPool,
    selector: Selector<'_>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| ungrant_with_once(pool, selector, catalog, audit, now)).await
}

/// One attempt of [`ungrant_with`]: restarted by
/// [`audit::restart_on_owner_move`] when the catalog changed owner after its
/// people were locked (issue #421).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ungrant_with_once"))]
async fn ungrant_with_once(
    pool: &PgPool,
    selector: Selector<'_>,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    // Keep the existing unknown-catalog precedence without taking a row lock.
    catalogs::find(&mut *tx, catalog).await?;
    let id = select(&mut tx, selector).await?;
    audit::lock_credential_people(
        &mut tx,
        audit,
        &id,
        false,
        &audit::People {
            catalogs: &[catalog],
            ..Default::default()
        },
    )
    .await?;
    let catalog = catalogs::find(&mut *tx, catalog).await?;
    require_named_grants(&mut tx, &id).await?;
    let before = grant_edit::current_levels(&mut tx, &id).await?;
    let deleted = sqlx::query("DELETE FROM key_catalogs WHERE key_id = $1 AND catalog_id = $2")
        .bind(&id)
        .bind(catalog.id)
        .execute(&mut *tx)
        .await?;
    let cleared = sqlx::query(
        "UPDATE api_keys SET default_catalog_id = NULL WHERE id = $1 AND default_catalog_id = $2",
    )
    .bind(&id)
    .bind(catalog.id)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() + cleared.rows_affected() == 0 {
        return Ok(id);
    }
    let teams = audit::catalog_teams(&mut tx, catalog.id).await?;
    let target = key_target(&mut tx, &id).await?;
    let after = grant_edit::current_levels(&mut tx, &id).await?;
    audit::record(
        &mut tx,
        audit,
        &Entry {
            action: Action::KeyCatalogUngranted,
            target,
            person: None,
            teams: &teams,
            details: serde_json::json!({
                "catalog": catalog.name,
                "before": grant_edit::levels_json(&before),
                "after": grant_edit::levels_json(&after),
            }),
        },
        now,
    )
    .await?;
    invalidate(&mut *tx, &[Invalidation::credential(&id)]).await?;
    tx.commit().await?;
    Ok(id)
}

/// Removes a catalog grant from a key selected by id or unambiguous name.
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ungrant"))]
pub async fn ungrant(
    pool: &PgPool,
    target: &str,
    catalog: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    ungrant_target(pool, target, None, catalog, audit, now)
        .await
        .map(|_| ())
}

/// Gives a key or OAuth grant a user, revoked rows included (their history
/// is attributed too), and bumps the administrative generation. Its access
/// is unchanged.
///
/// # Arguments
/// * `pool` - the database.
/// * `id` - exactly the key's or grant's immutable id, never a name.
/// * `user` - the user it belongs to from now on.
///
/// # Returns
/// The key's or grant's name.
///
/// # Errors
/// [`OkfError::UnknownName`] for an unknown user; [`OkfError::NotFound`]
/// (`keys/<id>`) when no row has this id; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.assign_user_by_id"))]
pub async fn assign_user_by_id(
    pool: &PgPool,
    id: &str,
    user: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| assign_user_by_id_once(pool, id, user, audit, now)).await
}

/// One attempt of [`assign_user_by_id`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.assign_user_by_id_once"))]
async fn assign_user_by_id_once(
    pool: &PgPool,
    id: &str,
    user: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    let name = set_user(&mut tx, id, user, audit, now)
        .await?
        .ok_or_else(|| OkfError::NotFound {
            path: format!("keys/{id}"),
        })?;
    tx.commit().await?;
    Ok(name)
}

/// As [`assign_user_by_id`], for an `okf-mcp key assign` target: an exact
/// generated id, else the one active key or grant with that name (and actor,
/// if given). Unlike the other `key` commands, grants are included.
///
/// # Arguments
/// * `pool` - the database.
/// * `target` - the id or name.
/// * `actor` - narrows a name to one actor.
/// * `user` - the user it belongs to from now on.
///
/// # Returns
/// The id it resolved to.
///
/// # Errors
/// [`OkfError::Refused`] for an unknown, revoked (by name) or ambiguous
/// target, or an actor given with an id; [`OkfError::UnknownName`] for an
/// unknown user; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.assign_user_target"))]
pub async fn assign_user_target(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    user: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    audit::restart_on_owner_move(|| assign_user_target_once(pool, target, actor, user, audit, now))
        .await
}

/// One attempt of [`assign_user_target`]: [`audit::restart_on_owner_move`] runs it again
/// when the catalog changed owner after its people were locked (issue #1273).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.assign_user_target_once"))]
async fn assign_user_target_once(
    pool: &PgPool,
    target: &str,
    actor: Option<&str>,
    user: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<String, OkfError> {
    let mut tx = pool.begin().await?;
    let id = select(&mut tx, Selector::ResolveAnyKind { target, actor }).await?;
    // `select` found the row in this transaction, but without a lock it can
    // be gone by the update; that is the same "no such key" answer.
    set_user(&mut tx, &id, user, audit, now)
        .await?
        .ok_or_else(|| OkfError::Refused {
            reason: format!("no key {id:?}"),
        })?;
    tx.commit().await?;
    Ok(id)
}

/// Points the row `id` at `user`, inside the caller's transaction.
///
/// # Returns
/// The row's name, or `None` when there is no row with this id.
///
/// # Errors
/// [`OkfError::UnknownName`] for an unknown user; [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.set_user"))]
async fn set_user(
    conn: &mut PgConnection,
    id: &str,
    user: &str,
    audit: &AuditActor,
    now: DateTime<Utc>,
) -> Result<Option<String>, OkfError> {
    audit::lock_credential_people(
        conn,
        audit,
        id,
        false,
        &audit::People {
            target: Some((user, audit::RowLock::KeyShare)),
            ..Default::default()
        },
    )
    .await?;
    let user_id = users::id_of(conn, user).await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT name, user_id FROM api_keys WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((name, previous)) = row else {
        return Ok(None);
    };
    if previous.as_deref() == Some(&user_id) {
        return Ok(Some(name));
    }
    sqlx::query("UPDATE api_keys SET user_id = $2 WHERE id = $1")
        .bind(id)
        .bind(&user_id)
        .execute(&mut *conn)
        .await?;
    let teams = audit::key_teams(conn, id).await?;
    let target = key_target(conn, id).await?;
    audit::record(
        conn,
        audit,
        &Entry {
            action: Action::KeyUserAssigned,
            target,
            person: Some(&user_id),
            teams: &teams,
            details: serde_json::json!({}),
        },
        now,
    )
    .await?;
    invalidate(conn, &[Invalidation::credential(id)]).await?;
    Ok(Some(name))
}

/// How entries name the `api_keys` row `id`: [`Target::Grant`] for an OAuth
/// grant (kind `oauth`), else [`Target::Key`]. Every key and grant change
/// records through this, so a grant is never logged as a key.
///
/// # Arguments
/// * `conn` - the change's transaction.
/// * `id` - the row's immutable id; the target borrows it (lifetime `'a`).
///
/// # Returns
/// The target.
///
/// # Errors
/// [`OkfError::Database`], including when no row has this id (callers have
/// just locked or changed it).
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.key_target"))]
async fn key_target<'a>(conn: &mut PgConnection, id: &'a str) -> Result<Target<'a>, OkfError> {
    let kind: String = sqlx::query_scalar("SELECT kind FROM api_keys WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(if kind == KeyKind::OAuth.as_str() {
        Target::Grant(id)
    } else {
        Target::Key(id)
    })
}

/// Records a key or grant change with its current grant scope.
///
/// # Arguments
/// * `conn` - the change's transaction.
/// * `id` - the key's or grant's id.
/// * `action` - picks the action from the row's target ([`key_target`]), so
///   a change whose action differs for a grant reads the kind only once.
///   `impl FnOnce(..)` accepts any closure called at most once.
/// * `actor` - who makes the change.
/// * `details` - the entry's details.
/// * `now` - the change time.
///
/// # Errors
/// [`OkfError::Database`] and the errors of [`audit::record`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.record_change"))]
async fn record_change(
    conn: &mut PgConnection,
    id: &str,
    action: impl FnOnce(&Target<'_>) -> Action,
    actor: &AuditActor,
    details: serde_json::Value,
    now: DateTime<Utc>,
) -> Result<(), OkfError> {
    let teams = audit::key_teams(conn, id).await?;
    let target = key_target(conn, id).await?;
    let action = action(&target);
    audit::record(
        conn,
        actor,
        &Entry {
            action,
            target,
            person: None,
            teams: &teams,
            details,
        },
        now,
    )
    .await?;
    Ok(())
}

/// How a key change names its key.
#[derive(Debug, Clone, Copy)]
enum Selector<'a> {
    /// An exact generated id, else an unambiguous active name, of an API key
    /// only (the CLI's rules, [`resolve_active`]).
    Resolve {
        /// The id or name.
        target: &'a str,
        /// Narrows a name to one actor.
        actor: Option<&'a str>,
    },
    /// As `Resolve`, but OAuth grants count too (`key assign`, Decision 4).
    ResolveAnyKind {
        /// The id or name.
        target: &'a str,
        /// Narrows a name to one actor.
        actor: Option<&'a str>,
    },
    /// Exactly this id, whatever its shape, an OAuth grant's included.
    Exact(&'a str),
}

/// The id `selector` names, inside the change's transaction.
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.select"))]
async fn select(conn: &mut PgConnection, selector: Selector<'_>) -> Result<String, OkfError> {
    match selector {
        Selector::Resolve { target, actor } => resolve_active(conn, target, actor, false).await,
        Selector::ResolveAnyKind { target, actor } => {
            resolve_active(conn, target, actor, true).await
        }
        Selector::Exact(id) => {
            // Resolve without a lock: lock_credential_people takes users
            // first, then locks and rechecks this credential.
            let found: Option<String> = sqlx::query_scalar("SELECT id FROM api_keys WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
            found.ok_or_else(|| OkfError::Refused {
                reason: format!("no key {id:?}"),
            })
        }
    }
}

/// The id an `okf-mcp key ...` target names: an exact generated id, else the
/// one active key with that name (and actor, if given). Only API keys
/// (`kind = 'key'`) are considered, by id or by name: an OAuth grant may share
/// a key's name (the live name/actor index covers keys only), and a key
/// command must never act on, or be made ambiguous by, a grant. Grants are
/// revoked by exact id (`okf-mcp oauth grant revoke`, `/api/v1/keys`).
/// `include_grants` lifts that rule for `okf-mcp key assign`, which reaches
/// grants too; a grant sharing a key's name then makes the name ambiguous.
///
/// # Errors
/// [`OkfError::Refused`] for an unknown, revoked or ambiguous target, or an
/// actor given with an id; [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.resolve_active"))]
async fn resolve_active(
    conn: &mut PgConnection,
    target: &str,
    actor: Option<&str>,
    include_grants: bool,
) -> Result<String, OkfError> {
    let exact: Option<(String, String)> =
        sqlx::query_as("SELECT id, name FROM api_keys WHERE id = $1 AND ($2 OR kind = 'key')")
            .bind(target)
            .bind(include_grants)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((id, name)) = exact {
        // Migration 0005 is the boundary: older rows have `id == name`,
        // while every later id is generated by the database and callers can
        // set only `name`. Legacy fixtures intentionally insert `id == name`.
        // Those rows must use active-name resolution so a revoked credential
        // cannot shadow its replacement and multiple actors stay ambiguous.
        if id != name {
            if actor.is_none() {
                return Ok(id);
            }
            return Err(OkfError::Refused {
                reason: format!(
                    "--actor selects a key name and cannot be used with key id {target:?}"
                ),
            });
        }
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM api_keys WHERE revoked_at IS NULL AND name = $1 \
         AND ($3 OR kind = 'key') AND ($2::text IS NULL OR actor = $2) \
         ORDER BY actor, id",
    )
    .bind(target)
    .bind(actor)
    .bind(include_grants)
    .fetch_all(&mut *conn)
    .await?;
    match ids.as_slice() {
        [id] => Ok(id.clone()),
        [] => {
            // Only diagnose revoked names after looking for live replacements.
            let revoked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM api_keys WHERE name = $1 \
                 AND ($3 OR kind = 'key') AND revoked_at IS NOT NULL \
                 AND ($2::text IS NULL OR actor = $2))",
            )
            .bind(target)
            .bind(actor)
            .bind(include_grants)
            .fetch_one(&mut *conn)
            .await?;
            Err(OkfError::Refused {
                reason: match (revoked, actor) {
                    (true, Some(actor)) => {
                        format!("key named {target:?} with actor {actor:?} is revoked")
                    }
                    (true, None) => format!("key {target:?} is revoked"),
                    (false, Some(actor)) => {
                        format!("no active key named {target:?} with actor {actor:?}")
                    }
                    (false, None) => format!("no active key or key id {target:?}"),
                },
            })
        }
        _ => Err(OkfError::Refused {
            reason: format!(
                "key name {target:?} is ambiguous; use its id or pass --actor (matching ids: {})",
                ids.join(", ")
            ),
        }),
    }
}

/// Refuses an unknown key id, a revoked key (as [`revoke`] does: its grants
/// no longer matter), and a key granted every catalog: its grants are not
/// per catalog, so granting or removing one would change nothing it reaches.
#[tracing::instrument(level = "trace", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.require_named_grants"))]
async fn require_named_grants(conn: &mut PgConnection, id: &str) -> Result<(), OkfError> {
    // `Option<(bool, bool)>`: `None` when there is no such row.
    let key: Option<(bool, bool)> =
        sqlx::query_as("SELECT all_catalogs, revoked_at IS NOT NULL FROM api_keys WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    match key {
        Some((false, false)) => Ok(()),
        Some((_, true)) => Err(OkfError::Refused {
            reason: format!("key {id:?} is revoked"),
        }),
        Some((true, false)) => Err(OkfError::Refused {
            reason: format!("key {id:?} is granted every catalog"),
        }),
        None => Err(OkfError::Refused {
            reason: format!("no key {id:?}"),
        }),
    }
}

/// How a credential ended, for [`ended_page`]: each kind is read on its own
/// partial index, `api_keys_revoked` or `api_keys_expires` (accounts
/// migrations 0061 and 0062, issue #1618).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Revoked (`revoked_at` set).
    Revoked,
    /// Past its `expires_at` (self-issued keys and OAuth grants).
    Expired,
}

/// [`ended_page`] for [`Ended::Revoked`]: `$1, $2` the keyset cursor
/// `(revoked_at, id)`, `$3` the server clock, `$4` the page size. The row
/// comparison is an index condition on `api_keys_revoked`, so a page reads
/// only its own rows.
pub(crate) const ENDED_REVOKED_SQL: &str = "SELECT revoked_at, id FROM api_keys \
     WHERE revoked_at IS NOT NULL AND (revoked_at, id) > ($1, $2) AND revoked_at <= $3 \
     ORDER BY revoked_at, id LIMIT $4";

/// [`ended_page`] for [`Ended::Expired`]: `$1, $2` the keyset cursor
/// `(expires_at, id)`, `$3` the server clock (a credential that expires later
/// has not ended), `$4` the page size. Reads `api_keys_expires`.
pub(crate) const ENDED_EXPIRED_SQL: &str = "SELECT expires_at, id FROM api_keys \
     WHERE expires_at IS NOT NULL AND (expires_at, id) > ($1, $2) AND expires_at <= $3 \
     ORDER BY expires_at, id LIMIT $4";

/// One page of the API keys and OAuth grants that ended (`kind`) after the
/// keyset cursor `after`: the coordination prune (issue #1618) deletes their
/// identities on every store, a page at a time.
///
/// The prune starts the cursor at `(now - identity_idle_expiry, "")`. Only
/// credentials that ended within that window matter: a credential cannot call
/// once it has ended, so its identities' `last_seen` is no later than its end,
/// and those that ended earlier have identities the idle step deletes anyway.
/// The window and the partial indexes keep each read bounded although ended
/// credentials are never deleted.
///
/// # Arguments
/// * `executor` - the account database (a pool, or a bounded transaction).
/// * `kind` - revoked or expired.
/// * `after` - the cursor: the end time and id of the last row read.
/// * `now` - the server clock.
/// * `limit` - the page size.
///
/// # Returns
/// `(ended_at, id)` pairs in that order; the last is the next cursor. The
/// caller digests the ids; they are never written to a catalog store.
///
/// # Errors
/// [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all, fields(db.system.name = "postgresql", db.operation.name = "keys.ended_page"))]
pub async fn ended_page<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    kind: Ended,
    after: (DateTime<Utc>, &str),
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<(DateTime<Utc>, String)>, OkfError> {
    let sql = match kind {
        Ended::Revoked => ENDED_REVOKED_SQL,
        Ended::Expired => ENDED_EXPIRED_SQL,
    };
    Ok(sqlx::query_as(sql)
        .bind(after.0)
        .bind(after.1)
        .bind(now)
        .bind(limit)
        .fetch_all(executor)
        .await?)
}

#[cfg(test)]
#[path = "keys/audit_tests.rs"]
mod audit_tests;
#[cfg(test)]
#[path = "keys/ended_tests.rs"]
mod ended_tests;
#[cfg(test)]
#[path = "keys/idle_tests.rs"]
mod idle_tests;
#[cfg(test)]
#[path = "keys/page_tests.rs"]
mod page_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;
    use crate::store::audit::AuditActor;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap()
    }

    /// The JSON spelling (Redis, M16 Task 8) is the stored spelling.
    #[test]
    fn access_json_is_its_stored_spelling() {
        for access in [Access::Read, Access::Write, Access::Admin] {
            let json = serde_json::to_value(access).expect("serializes");

            assert_eq!(json, serde_json::json!(access.as_str()));
            assert_eq!(
                serde_json::from_value::<Access>(json).expect("deserializes"),
                access
            );
        }
    }

    fn new_key<'a>(name: &'a str, grants: Grants<'a>, default: Option<&'a str>) -> NewKey<'a> {
        NewKey {
            name,
            access: Access::Write,
            maintenance_report: false,
            grants,
            default_catalog: default,
            actor: "claude-code/test",
            user: crate::db::TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        }
    }

    #[test]
    fn access_round_trips_its_spelling_and_orders_by_level() {
        let levels = [Access::Read, Access::Write, Access::Admin];

        let parsed: Vec<Option<Access>> = levels
            .iter()
            .map(|level| Access::parse(level.as_str()))
            .collect();

        assert_eq!(parsed, levels.map(Some));
        assert_eq!(Access::parse("root"), None);
        assert!(Access::Read < Access::Write && Access::Write < Access::Admin);
    }

    #[test]
    fn key_kind_round_trips_its_spelling() {
        for kind in [KeyKind::Key, KeyKind::OAuth] {
            assert_eq!(KeyKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(KeyKind::parse("token"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_shows_a_grant_with_its_kind_and_client_and_no_hash() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let names = ["main".to_string()];
        let key = create(
            &db.pool,
            &new_key("laptop", Grants::Catalogs(&names), None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let client = crate::store::oauth::testing::insert_client(
            &db.pool,
            "https://client.example.com/client.json",
            "Example Client",
            now(),
        )
        .await;
        let grant = crate::store::oauth::testing::insert_grant(
            &db.pool,
            &client,
            Access::Read,
            &["main"],
            now(),
        )
        .await;

        let records = list(&db.pool).await.unwrap();

        let key_row = records
            .iter()
            .find(|record| record.name == "laptop" && record.kind == KeyKind::Key)
            .unwrap();
        assert!(crate::keys::matches(
            key_row.sha256.as_deref().unwrap(),
            &key
        ));
        assert_eq!(key_row.client_id, None);
        assert_eq!(key_row.client_name, None);
        let grant_row = records.iter().find(|record| record.id == grant).unwrap();
        assert_eq!(grant_row.kind, KeyKind::OAuth);
        assert_eq!(grant_row.sha256, None);
        assert_eq!(grant_row.client_id.as_deref(), Some(client.as_str()));
        assert_eq!(grant_row.client_name.as_deref(), Some("Example Client"));
        assert_eq!(grant_row.catalogs, ["main"]);
        assert_eq!(grant_row.access, Access::Read);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_stores_only_the_hash_and_the_grants() {
        let db = test_db().await;
        // Read first: the fixture user already bumped the generation.
        let start = catalogs::admin_generation(&db.pool).await.unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "work",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        // "pg" twice: one grant.
        let names = ["work".to_string(), "pg".to_string(), "pg".to_string()];

        let key = create(
            &db.pool,
            &new_key("laptop", Grants::Catalogs(&names), Some("pg")),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let keys = list(&db.pool).await.unwrap();
        assert_eq!(keys.len(), 1);
        let record = &keys[0];
        assert_eq!(record.name, "laptop");
        assert_eq!(record.access, Access::Write);
        assert!(!record.all_catalogs);
        assert_eq!(record.catalogs, ["pg", "work"]);
        assert_eq!(record.default_catalog.as_deref(), Some("pg"));
        assert_eq!(record.actor, "claude-code/test");
        assert!(crate::keys::matches(
            record.sha256.as_deref().expect("a key row has a hash"),
            &key
        ));
        assert_eq!(record.kind, KeyKind::Key);
        assert_eq!(record.created_at, now());
        assert_eq!(record.revoked_at, None);
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            start + 3
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bad_requests_are_refused() {
        let db = test_db().await;
        // Read first: the fixture user already bumped the generation.
        let start = catalogs::admin_generation(&db.pool).await.unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let pg = ["pg".to_string()];
        let missing = ["pg".to_string(), "nope".to_string()];
        create(
            &db.pool,
            &new_key("a", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let unknown = create(
            &db.pool,
            &new_key("b", Grants::Catalogs(&missing), None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;
        let duplicate = create(
            &db.pool,
            &new_key("a", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;
        let bad_id = create(
            &db.pool,
            &new_key("has space", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;
        let no_catalogs = create(
            &db.pool,
            &new_key("d", Grants::Catalogs(&[]), None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;
        let bad_default = create(
            &db.pool,
            &new_key("c", Grants::Catalogs(&pg), Some("work")),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(matches!(
            unknown,
            Err(OkfError::CatalogNotSelected { ref catalog }) if catalog == "nope"
        ));
        assert!(matches!(
            duplicate,
            Err(OkfError::Refused { reason }) if reason.contains("already exists")
        ));
        assert!(matches!(bad_id, Err(OkfError::Refused { .. })));
        assert!(matches!(no_catalogs, Err(OkfError::Refused { .. })));
        assert!(matches!(bad_default, Err(OkfError::Refused { .. })));
        // Only the first key exists, and only its creation bumped the generation.
        assert_eq!(list(&db.pool).await.unwrap().len(), 1);
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            start + 2
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoke_grant_and_ungrant() {
        let db = test_db().await;
        // Read first: the fixture user already bumped the generation.
        let start = catalogs::admin_generation(&db.pool).await.unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "work",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let pg = ["pg".to_string()];
        create(
            &db.pool,
            &new_key("k", Grants::Catalogs(&pg), Some("pg")),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        create(
            &db.pool,
            &new_key("all", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        grant(
            &db.pool,
            "k",
            "work",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        grant(
            &db.pool,
            "k",
            "work",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap(); // already granted: a no-op
        ungrant(
            &db.pool,
            "k",
            "pg",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        ungrant(
            &db.pool,
            "k",
            "pg",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap(); // not granted: a no-op
        revoke(
            &db.pool,
            "k",
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let record = &list(&db.pool).await.unwrap()[1];
        assert_eq!(record.name, "k");
        assert_eq!(record.catalogs, ["work"]);
        // Losing the default catalog's grant clears the default.
        assert_eq!(record.default_catalog, None);
        assert_eq!(record.revoked_at, Some(now()));
        // Two catalogs, two keys, one grant, one ungrant, one revoke: the
        // no-ops bumped nothing.
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            start + 7
        );
        assert!(matches!(
            revoke(
                &db.pool,
                "k",
                &crate::store::audit::AuditActor::cli(),
                now()
            )
            .await,
            Err(OkfError::Refused { .. })
        ));
        assert!(matches!(
            grant(&db.pool, "k", "pg", &crate::store::audit::AuditActor::cli(), chrono::Utc::now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("is revoked")
        ));
        assert!(matches!(
            ungrant(
                &db.pool,
                "k",
                "work",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await,
            Err(OkfError::Refused { .. })
        ));
        assert!(matches!(
            grant(
                &db.pool,
                "nope",
                "pg",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await,
            Err(OkfError::Refused { .. })
        ));
        assert!(matches!(
            grant(
                &db.pool,
                "k",
                "nope",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await,
            Err(OkfError::CatalogNotSelected { .. })
        ));
        assert!(matches!(
            grant(&db.pool, "all", "pg", &crate::store::audit::AuditActor::cli(), chrono::Utc::now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("every catalog")
        ));
        assert!(matches!(
            ungrant(
                &db.pool,
                "all",
                "pg",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await,
            Err(OkfError::Refused { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_catalog_clears_it_as_a_default() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        create(
            &db.pool,
            &new_key("k", Grants::All, Some("pg")),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let unknown_default = create(
            &db.pool,
            &new_key("j", Grants::All, Some("nope")),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        catalogs::delete_settled(
            &db.pool,
            "pg",
            false,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        // A re-created catalog of the same name is not the old default.
        assert_eq!(list(&db.pool).await.unwrap()[0].default_catalog, None);
        assert!(matches!(
            unknown_default,
            Err(OkfError::CatalogNotSelected { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn names_group_actors_and_revoked_pairs_can_be_reissued() {
        let db = test_db().await;
        let work_catalog = catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "work",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let terminal = NewKey {
            name: "claude",
            access: Access::Write,
            maintenance_report: false,
            grants: Grants::All,
            default_catalog: None,
            actor: "claude-code-tui",
            user: crate::db::TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        };
        let web = NewKey {
            actor: "claude-ai-web",
            ..terminal
        };

        let first = create_with_id(
            &db.pool,
            &terminal,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let second = create_with_id(
            &db.pool,
            &web,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let mut tx = crate::stores::CatalogDb::main_of(&db.pool)
            .begin()
            .await
            .unwrap();
        let old_changeset = crate::store::changesets::open(
            &mut tx,
            work_catalog.id,
            &first.id,
            terminal.actor,
            now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        sqlx::query(
            "INSERT INTO catalog.revisions \
             (catalog_id, path, revision, op, content, executable, actor, changeset_id, \
              message, created_at) \
             VALUES ($1, 'owned.md', 1, 'create', $2, false, $3, $4, 'original publish', $5)",
        )
        .bind(work_catalog.id)
        .bind(b"# Owned\n".as_slice())
        .bind(terminal.actor)
        .bind(old_changeset.id)
        .bind(now())
        .execute(&crate::db::store_pool(&db.pool))
        .await
        .unwrap();
        assert_ne!(first.id, "claude");
        assert_ne!(second.id, first.id);
        assert!(matches!(
            create(&db.pool, &terminal, &crate::store::audit::AuditActor::cli(), now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("already exists")
        ));
        assert!(matches!(
            revoke_target(&db.pool, "claude", None, &crate::store::audit::AuditActor::cli(), now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("ambiguous")
        ));
        assert!(matches!(
            grant_target(&db.pool, "claude", None, "work", &crate::store::audit::AuditActor::cli(), chrono::Utc::now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("ambiguous")
        ));
        assert!(matches!(
            ungrant_target(&db.pool, "claude", None, "work", &crate::store::audit::AuditActor::cli(), chrono::Utc::now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("ambiguous")
        ));

        let revoked_id = revoke_target(
            &db.pool,
            "claude",
            Some("claude-code-tui"),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        assert_eq!(revoked_id, first.id);
        let replacement = create_with_id(
            &db.pool,
            &terminal,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        assert_ne!(replacement.id, first.id);
        let historical = crate::store::changesets::list_open(
            &crate::stores::AccountDb::of(&db.pool),
            &crate::stores::CatalogDb::main_of(&db.pool),
            &[work_catalog.id],
            None,
        )
        .await
        .unwrap();
        let historical = historical
            .iter()
            .find(|row| row.changeset.handle == old_changeset.handle)
            .unwrap();
        assert_eq!(
            historical.changeset.key_id.as_deref(),
            Some(first.id.as_str())
        );
        assert_eq!(historical.key_name.as_deref(), Some("claude"));
        assert_eq!(historical.changeset.actor, terminal.actor);
        let revisions = crate::store::history::revisions(
            &crate::stores::CatalogDb::main_of(&db.pool),
            work_catalog.id,
            "owned.md",
            20,
            None,
        )
        .await
        .unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].actor, terminal.actor);
        assert_eq!(revisions[0].message, "original publish");

        let records = list(&db.pool).await.unwrap();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| record.name == "claude"));
        assert_eq!(
            records
                .iter()
                .filter(|record| record.revoked_at.is_none())
                .count(),
            2
        );
        assert!(crate::keys::matches(
            records
                .iter()
                .find(|record| record.id == replacement.id)
                .unwrap()
                .sha256
                .as_deref()
                .expect("a key row has a hash"),
            &replacement.key
        ));
        // What the credential cache loads for each secret: one row by hash.
        let live = |found: Option<CredentialRecord>| {
            found.is_some_and(|found| found.record.revoked_at.is_none())
        };
        let by_hash = async |key: &str| record_by_hash(&db.pool, &crate::keys::hash(key)).await;
        assert!(
            !live(by_hash(&first.key).await.unwrap()),
            "the revoked key is refused"
        );
        assert!(
            live(by_hash(&second.key).await.unwrap()),
            "the other actor still works"
        );
        assert!(
            live(by_hash(&replacement.key).await.unwrap()),
            "the reissued key works"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_credential_is_read_by_hash_or_by_id_with_its_audit_id() {
        let db = test_db().await;
        let created = create_with_id(
            &db.pool,
            &NewKey {
                name: "laptop",
                access: Access::Read,
                maintenance_report: false,
                grants: Grants::All,
                default_catalog: None,
                actor: "laptop",
                user: crate::db::TEST_USER,
                self_issued: false,
                expires_at: None,
                levels: &[],
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let audit_id: Option<i64> =
            sqlx::query_scalar("SELECT id FROM audit_credentials WHERE credential_id = $1")
                .bind(&created.id)
                .fetch_optional(&db.pool)
                .await
                .unwrap();

        let by_hash = record_by_hash(&db.pool, &crate::keys::hash(&created.key))
            .await
            .unwrap()
            .expect("found by its secret's hash");
        let by_id = record_by_id(&db.pool, &created.id)
            .await
            .unwrap()
            .expect("found by id");
        let unknown = record_by_hash(&db.pool, &crate::keys::hash("okf_nope"))
            .await
            .unwrap();
        let listed = list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == created.id)
            .unwrap();

        assert_eq!(by_hash, by_id);
        assert_eq!(by_hash.record, listed, "the same record `list` reads");
        assert!(audit_id.is_some());
        assert_eq!(by_hash.audit_credential, audit_id);
        assert_eq!(unknown, None);
        assert_eq!(record_by_id(&db.pool, "no-such-id").await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_exact_id_wins_over_a_colliding_group_name() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "work",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let work = ["work".to_string()];
        let by_id = create_with_id(
            &db.pool,
            &NewKey {
                name: "first-name",
                access: Access::Write,
                maintenance_report: false,
                grants: Grants::Catalogs(&work),
                default_catalog: None,
                actor: "first",
                user: crate::db::TEST_USER,
                self_issued: false,
                expires_at: None,
                levels: &[],
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let collision = NewKey {
            name: &by_id.id,
            access: Access::Write,
            maintenance_report: false,
            grants: Grants::Catalogs(&work),
            default_catalog: None,
            actor: "second",
            user: crate::db::TEST_USER,
            self_issued: false,
            expires_at: None,
            levels: &[],
        };
        create(
            &db.pool,
            &collision,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        assert!(matches!(
            grant_target(&db.pool, &by_id.id, Some("first"), "work", &crate::store::audit::AuditActor::cli(), chrono::Utc::now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("cannot be used with key id")
        ));

        grant_target(
            &db.pool,
            &by_id.id,
            None,
            "work",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        ungrant_target(
            &db.pool,
            &by_id.id,
            None,
            "work",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let revoked = revoke_target(
            &db.pool,
            &by_id.id,
            None,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        assert_eq!(revoked, by_id.id);
        assert!(list(&db.pool)
            .await
            .unwrap()
            .iter()
            .any(|record| record.name == collision.name && record.revoked_at.is_none()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn by_id_changes_never_reach_a_legacy_keys_replacement() {
        // The web API's interleaving: it reads a legacy key (id == name) and
        // checks its reach, another admin rotates that key, then the change
        // runs with the id it read. The rotation's replacement shares the name
        // and actor, so name resolution would pick it; by id nothing may.
        let db = test_db().await;
        for name in ["work", "extra"] {
            catalogs::create(
                &db.pool,
                &crate::store::catalogs::NewCatalog {
                    name,
                    display_name: &crate::labels::DisplayName::default(),
                    description: "",
                    owner_team: crate::db::TEST_TEAM,
                },
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await
            .unwrap();
        }
        insert_legacy_test_key(&db.pool, "legacy", Access::Write, "terminal", now()).await;
        let snapshot = list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == "legacy")
            .expect("the legacy key");

        revoke_by_id(
            &db.pool,
            &snapshot.id,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let work = ["work".to_string()];
        let replacement = create_with_id(
            &db.pool,
            &NewKey {
                actor: "terminal",
                ..new_key("legacy", Grants::Catalogs(&work), None)
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let refused = |result: Result<String, OkfError>| {
            assert!(
                matches!(result, Err(OkfError::Refused { .. })),
                "{result:?}"
            );
        };
        refused(
            revoke_by_id(
                &db.pool,
                &snapshot.id,
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await,
        );
        refused(
            set_maintenance_report_by_id(
                &db.pool,
                &snapshot.id,
                true,
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await,
        );
        refused(
            grant_by_id(
                &db.pool,
                &snapshot.id,
                "extra",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await,
        );
        refused(
            ungrant_by_id(
                &db.pool,
                &snapshot.id,
                "work",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await,
        );
        refused(
            revoke_by_id(
                &db.pool,
                "no-such-id",
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await,
        );

        let after = list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == replacement.id)
            .expect("the replacement");
        assert_eq!(after.revoked_at, None);
        assert!(!after.maintenance_report);
        assert_eq!(after.catalogs, vec!["work".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_legacy_id_uses_active_name_resolution_after_rotation() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "work",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        insert_legacy_test_key(&db.pool, "legacy", Access::Write, "terminal", now()).await;

        let work = ["work".to_string()];
        let web = create_with_id(
            &db.pool,
            &NewKey {
                name: "legacy",
                access: Access::Write,
                maintenance_report: false,
                grants: Grants::Catalogs(&work),
                default_catalog: None,
                actor: "web",
                user: crate::db::TEST_USER,
                self_issued: false,
                expires_at: None,
                levels: &[],
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        assert!(matches!(
            revoke_target(&db.pool, "legacy", None, &crate::store::audit::AuditActor::cli(), now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("ambiguous")
        ));

        revoke_target(
            &db.pool,
            &web.id,
            None,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        revoke_target(
            &db.pool,
            "legacy",
            Some("terminal"),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        for actor in [None, Some("terminal")] {
            assert!(matches!(
                revoke_target(&db.pool, "legacy", actor, &crate::store::audit::AuditActor::cli(), now()).await,
                Err(OkfError::Refused { reason }) if reason.contains("is revoked")
            ));
        }
        assert!(matches!(
            revoke_target(&db.pool, "legacy", Some("unknown"), &crate::store::audit::AuditActor::cli(), now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("no active key")
        ));
        let replacement = create_with_id(
            &db.pool,
            &NewKey {
                name: "legacy",
                access: Access::Write,
                maintenance_report: false,
                grants: Grants::Catalogs(&work),
                default_catalog: None,
                actor: "terminal",
                user: crate::db::TEST_USER,
                self_issued: false,
                expires_at: None,
                levels: &[],
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        assert_eq!(
            ungrant_target(
                &db.pool,
                "legacy",
                None,
                "work",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await
            .unwrap(),
            replacement.id
        );
        assert_eq!(
            grant_target(
                &db.pool,
                "legacy",
                None,
                "work",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now()
            )
            .await
            .unwrap(),
            replacement.id
        );
        assert_eq!(
            revoke_target(
                &db.pool,
                "legacy",
                None,
                &crate::store::audit::AuditActor::cli(),
                now()
            )
            .await
            .unwrap(),
            replacement.id
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn key_commands_by_name_act_on_the_key_and_never_on_a_grant_of_that_name() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "other",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let client = crate::store::oauth::testing::insert_client(
            &db.pool,
            "https://client.example.com/client.json",
            "Example Client",
            now(),
        )
        .await;
        // `insert_grant` names its grant `laptop`, actor `example-actor`.
        let grant = crate::store::oauth::testing::insert_grant(
            &db.pool,
            &client,
            Access::Read,
            &["main"],
            now(),
        )
        .await;
        let main = ["main".to_string()];
        let same_name = NewKey {
            actor: "example-actor",
            ..new_key("laptop", Grants::Catalogs(&main), None)
        };
        // The live name/actor rule covers keys only: the grant does not collide.
        let key = create_with_id(
            &db.pool,
            &same_name,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap()
        .id;
        let row = |id: String| {
            let pool = db.pool.clone();
            async move {
                list(&pool)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|record| record.id == id)
                    .expect("the row exists")
            }
        };

        // Each by-name command finds exactly one candidate (not "ambiguous").
        let reporting = set_maintenance_report_target(
            &db.pool,
            "laptop",
            None,
            true,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let granted = grant_target(
            &db.pool,
            "laptop",
            Some("example-actor"),
            "other",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let ungranted = ungrant_target(
            &db.pool,
            "laptop",
            None,
            "main",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let revoked = revoke_target(
            &db.pool,
            "laptop",
            None,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert_eq!(reporting.unwrap(), key);
        assert_eq!(granted.unwrap(), key);
        assert_eq!(ungranted.unwrap(), key);
        assert_eq!(revoked.unwrap(), key);
        let key_row = row(key.clone()).await;
        assert!(key_row.maintenance_report && key_row.revoked_at.is_some());
        assert_eq!(key_row.catalogs, ["other"]);
        let grant_row = row(grant.clone()).await;
        assert_eq!(grant_row.kind, KeyKind::OAuth);
        assert!(!grant_row.maintenance_report);
        assert_eq!(grant_row.catalogs, ["main"]);
        assert_eq!(grant_row.revoked_at, None, "the grant is untouched");
        // With the key revoked, the name reports the key, not the live grant.
        assert!(matches!(
            revoke_target(&db.pool, "laptop", None, &crate::store::audit::AuditActor::cli(), now()).await,
            Err(OkfError::Refused { reason }) if reason.contains("is revoked")
        ));
        // A grant's id is no key id to `okf-mcp key ...`.
        for result in [
            revoke_target(
                &db.pool,
                &grant,
                None,
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await,
            grant_target(
                &db.pool,
                &grant,
                None,
                "other",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await,
            set_maintenance_report_target(
                &db.pool,
                &grant,
                None,
                false,
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await,
        ] {
            assert!(
                matches!(&result, Err(OkfError::Refused { reason }) if reason.contains("no active key")),
                "{result:?}"
            );
        }
        assert_eq!(row(grant).await.revoked_at, None);
    }

    /// The stored record for `id`.
    async fn record(pool: &PgPool, id: &str) -> KeyRecord {
        list(pool)
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == id)
            .expect("the row exists")
    }

    /// Creates user `alice` (with her personal team).
    async fn alice(pool: &PgPool) {
        let new = users::NewUser {
            name: "alice",
            display_name: &crate::labels::DisplayName::default(),
        };
        users::create(pool, &new, &AuditActor::cli(), now())
            .await
            .unwrap();
    }

    /// Opens a transaction that deletes `alice` (her personal team first)
    /// and holds its commit, as a concurrent `users::delete` would.
    async fn deleting_alice(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "DELETE FROM teams WHERE personal_of = (SELECT id FROM users WHERE name = 'alice')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("DELETE FROM users WHERE name = 'alice'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_belongs_to_its_user() {
        let db = test_db().await;
        let created = create_with_id(
            &db.pool,
            &new_key("k", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let found = record(&db.pool, &created.id).await;

        assert_eq!(found.user.as_deref(), Some(crate::db::TEST_USER));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_for_an_unknown_user_is_unknown_name() {
        let db = test_db().await;
        let new = NewKey {
            user: "nobody",
            ..new_key("k", Grants::All, None)
        };
        let generation = catalogs::admin_generation(&db.pool).await.unwrap();

        let made = create_with_id(
            &db.pool,
            &new,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(
            matches!(&made, Err(OkfError::UnknownName { noun: "user", name }) if name == "nobody"),
            "{made:?}"
        );
        assert!(list(&db.pool).await.unwrap().is_empty());
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            generation
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assigning_a_legacy_key_sets_its_user_and_bumps_the_generation() {
        let db = test_db().await;
        insert_legacy_test_key(&db.pool, "legacy", Access::Read, "legacy", now()).await;
        assert_eq!(record(&db.pool, "legacy").await.user, None);
        let before = catalogs::admin_generation(&db.pool).await.unwrap();

        let name = assign_user_by_id(
            &db.pool,
            "legacy",
            crate::db::TEST_USER,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        assert_eq!(name, "legacy");
        let found = record(&db.pool, "legacy").await;
        assert_eq!(found.user.as_deref(), Some(crate::db::TEST_USER));
        assert!(catalogs::admin_generation(&db.pool).await.unwrap() > before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assigning_reassigns_a_revoked_key_and_refuses_unknown_names() {
        // Arrange: a revoked key belonging to the fixture user, and alice.
        let db = test_db().await;
        alice(&db.pool).await;
        let created = create_with_id(
            &db.pool,
            &new_key("k", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        revoke_by_id(
            &db.pool,
            &created.id,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let moved = assign_user_by_id(
            &db.pool,
            &created.id,
            "alice",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let unknown_user = assign_user_by_id(
            &db.pool,
            &created.id,
            "nobody",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let unknown_key = assign_user_by_id(
            &db.pool,
            "no-such-id",
            "alice",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;

        assert_eq!(moved.unwrap(), "k", "revoked rows are attributed too");
        assert!(
            matches!(
                &unknown_user,
                Err(OkfError::UnknownName { noun: "user", .. })
            ),
            "{unknown_user:?}"
        );
        assert!(
            matches!(&unknown_key, Err(OkfError::NotFound { path }) if path == "keys/no-such-id"),
            "{unknown_key:?}"
        );
        assert_eq!(
            record(&db.pool, &created.id).await.user.as_deref(),
            Some("alice")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn assign_by_name_reaches_grants_and_a_shared_name_is_ambiguous() {
        // Arrange: a grant named `laptop`, then a key of the same name.
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let client = crate::store::oauth::testing::insert_client(
            &db.pool,
            "https://client.example.com/client.json",
            "Example Client",
            now(),
        )
        .await;
        let grant = crate::store::oauth::testing::insert_grant(
            &db.pool,
            &client,
            Access::Read,
            &["main"],
            now(),
        )
        .await;

        let by_name = assign_user_target(
            &db.pool,
            "laptop",
            None,
            crate::db::TEST_USER,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        assert_eq!(by_name.unwrap(), grant);
        assert_eq!(
            record(&db.pool, &grant).await.user.as_deref(),
            Some(crate::db::TEST_USER)
        );
        let key = create_with_id(
            &db.pool,
            &new_key("laptop", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap()
        .id;
        let ambiguous = assign_user_target(
            &db.pool,
            "laptop",
            None,
            crate::db::TEST_USER,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let by_actor = assign_user_target(
            &db.pool,
            "laptop",
            Some("claude-code/test"),
            crate::db::TEST_USER,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;

        assert!(
            matches!(&ambiguous, Err(OkfError::Refused { reason }) if reason.contains("ambiguous")),
            "{ambiguous:?}"
        );
        assert_eq!(by_actor.unwrap(), key);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_that_waited_on_a_user_delete_is_unknown_name() {
        // Arrange: a transaction deletes alice and holds its commit while the
        // create runs.
        let db = test_db().await;
        alice(&db.pool).await;
        let deleting = deleting_alice(&db.pool).await;
        // `tokio::spawn` runs the create concurrently, like a thread; its
        // `FOR KEY SHARE` read of the user waits on the delete's row lock.
        let pool = db.pool.clone();
        let creating = tokio::spawn(async move {
            let new = NewKey {
                user: "alice",
                ..new_key("k", Grants::All, None)
            };
            create_with_id(&pool, &new, &crate::store::audit::AuditActor::cli(), now()).await
        });
        crate::store::catalogs::tests::until_a_lock_is_awaited(&db.pool).await;

        deleting.commit().await.unwrap();
        let outcome = creating.await.unwrap();

        // Not a foreign-key violation (a 500): the user is simply unknown.
        assert!(
            matches!(&outcome, Err(OkfError::UnknownName { noun: "user", .. })),
            "{outcome:?}"
        );
        assert!(list(&db.pool).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_assign_that_waited_on_a_user_delete_is_unknown_name() {
        let db = test_db().await;
        alice(&db.pool).await;
        insert_legacy_test_key(&db.pool, "legacy", Access::Read, "legacy", now()).await;
        let deleting = deleting_alice(&db.pool).await;
        let pool = db.pool.clone();
        let assigning = tokio::spawn(async move {
            assign_user_by_id(
                &pool,
                "legacy",
                "alice",
                &crate::store::audit::AuditActor::cli(),
                chrono::Utc::now(),
            )
            .await
        });
        crate::store::catalogs::tests::until_a_lock_is_awaited(&db.pool).await;

        deleting.commit().await.unwrap();
        let outcome = assigning.await.unwrap();

        assert!(
            matches!(&outcome, Err(OkfError::UnknownName { noun: "user", .. })),
            "{outcome:?}"
        );
        assert_eq!(record(&db.pool, "legacy").await.user, None);
    }

    /// The `key_catalogs.access` of each of key `id`'s grants, by catalog name.
    async fn stored_levels(pool: &PgPool, id: &str) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT c.name, g.access FROM key_catalogs g JOIN catalogs c ON c.id = g.catalog_id \
             WHERE g.key_id = $1 ORDER BY c.name",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_has_a_level_per_catalog_and_a_new_grant_takes_the_keys_own() {
        let db = test_db().await;
        for name in ["pg", "work", "docs"] {
            catalogs::create(
                &db.pool,
                &crate::store::catalogs::NewCatalog {
                    name,
                    display_name: &crate::labels::DisplayName::default(),
                    description: "",
                    owner_team: crate::db::TEST_TEAM,
                },
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await
            .unwrap();
        }
        let names = ["pg".to_string(), "work".to_string()];
        let read_work = [CatalogGrant {
            catalog: "work".to_string(),
            access: Some(Access::Read),
        }];
        let new = NewKey {
            levels: &read_work,
            ..new_key("mixed", Grants::Catalogs(&names), None)
        };

        let created = create_with_id(
            &db.pool,
            &new,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        grant_by_id(
            &db.pool,
            &created.id,
            "docs",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        assert_eq!(
            stored_levels(&db.pool, &created.id).await,
            [
                ("docs".to_string(), None),
                ("pg".to_string(), None),
                ("work".to_string(), Some("read".to_string())),
            ]
        );
        let listed = record(&db.pool, &created.id).await;
        assert_eq!(listed.catalogs, ["docs", "pg", "work"]);
        assert_eq!(
            listed.catalog_access,
            BTreeMap::from([
                ("docs".to_string(), Access::Write),
                ("pg".to_string(), Access::Write),
                ("work".to_string(), Access::Read),
            ])
        );
        assert!(!listed.self_issued);
        assert_eq!(listed.expires_at, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn levels_are_refused_outside_the_grants_above_the_key_or_on_an_admin_key() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let names = ["pg".to_string()];
        let level = |catalog: &str, access: Access| CatalogGrant {
            catalog: catalog.to_string(),
            access: Some(access),
        };
        let outside = [level("work", Access::Read)];
        let above = [level("pg", Access::Write)];
        let admin_level = [level("pg", Access::Admin)];
        let read_pg = [level("pg", Access::Read)];
        let cases = [
            NewKey {
                levels: &outside,
                ..new_key("outside", Grants::Catalogs(&names), None)
            },
            NewKey {
                access: Access::Read,
                levels: &above,
                ..new_key("above", Grants::Catalogs(&names), None)
            },
            NewKey {
                access: Access::Admin,
                levels: &admin_level,
                ..new_key("admin", Grants::Catalogs(&names), None)
            },
            NewKey {
                access: Access::Admin,
                levels: &read_pg,
                ..new_key("lowered-admin", Grants::Catalogs(&names), None)
            },
            NewKey {
                levels: &read_pg,
                ..new_key("everything", Grants::All, None)
            },
        ];

        for new in cases {
            let refused = create_with_id(
                &db.pool,
                &new,
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await;
            assert!(
                matches!(refused, Err(OkfError::Refused { .. })),
                "{}: {refused:?}",
                new.name
            );
        }
        assert!(
            list(&db.pool).await.unwrap().is_empty(),
            "nothing was stored"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_self_issued_key_names_its_catalogs_and_is_never_admin_or_a_reporter() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "pg",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let names = ["pg".to_string()];
        let mine = NewKey {
            self_issued: true,
            expires_at: Some(now() + chrono::TimeDelta::days(30)),
            ..new_key("mine", Grants::Catalogs(&names), None)
        };
        let refusals = [
            (
                "all_catalogs",
                NewKey {
                    grants: Grants::All,
                    name: "all",
                    ..mine
                },
            ),
            (
                "access",
                NewKey {
                    access: Access::Admin,
                    name: "admin",
                    ..mine
                },
            ),
            (
                "maintenance_report",
                NewKey {
                    maintenance_report: true,
                    name: "reporter",
                    ..mine
                },
            ),
        ];

        for (limit, new) in refusals {
            let refused = create_with_id(
                &db.pool,
                &new,
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await;
            // `&refused`: match by reference, so `refused` is still there to print.
            assert!(
                matches!(&refused, Err(OkfError::LimitExceeded { limit: named, .. }) if *named == limit),
                "{limit}: {refused:?}"
            );
        }
        let created = create_with_id(
            &db.pool,
            &mine,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let listed = record(&db.pool, &created.id).await;
        let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
            .bind(crate::db::TEST_USER)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(listed.self_issued);
        assert_eq!(listed.user_id.as_deref(), Some(user_id.as_str()));
        assert_eq!(listed.expires_at, Some(now() + chrono::TimeDelta::days(30)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_expiry_that_has_passed_is_refused() {
        let db = test_db().await;
        let new = NewKey {
            expires_at: Some(now()),
            ..new_key("late", Grants::All, None)
        };

        let refused = create_with_id(
            &db.pool,
            &new,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(
            matches!(refused, Err(OkfError::Refused { .. })),
            "{refused:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_self_issued_key_stays_within_its_rules_after_creation() {
        let db = test_db().await;
        for name in ["pg", "work"] {
            catalogs::create(
                &db.pool,
                &crate::store::catalogs::NewCatalog {
                    name,
                    display_name: &crate::labels::DisplayName::default(),
                    description: "",
                    owner_team: crate::db::TEST_TEAM,
                },
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await
            .unwrap();
        }
        let names = ["pg".to_string()];
        let mine = NewKey {
            self_issued: true,
            ..new_key("mine", Grants::Catalogs(&names), None)
        };
        let created = create_with_id(
            &db.pool,
            &mine,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let generation = catalogs::admin_generation(&db.pool).await.unwrap();

        // Reporting is refused by id (the web API) and by name (the CLI) as
        // the rule it breaks, never as the schema's CHECK failing.
        let by_id = set_maintenance_report_by_id(
            &db.pool,
            &created.id,
            true,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let by_name = set_maintenance_report_target(
            &db.pool,
            "mine",
            None,
            true,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        // Turning it off is allowed (and a no-op).
        let off = set_maintenance_report_by_id(
            &db.pool,
            &created.id,
            false,
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        // Granting and removing a catalog keep it within the rules: a new
        // grant takes the key's own level (write, never admin).
        let granted = grant_by_id(
            &db.pool,
            &created.id,
            "work",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;
        let ungranted = ungrant_by_id(
            &db.pool,
            &created.id,
            "pg",
            &crate::store::audit::AuditActor::cli(),
            chrono::Utc::now(),
        )
        .await;

        for refused in [&by_id, &by_name] {
            assert!(
                matches!(
                    refused,
                    Err(OkfError::LimitExceeded {
                        limit: "maintenance_report",
                        ..
                    })
                ),
                "{refused:?}"
            );
        }
        assert_eq!(off.unwrap(), created.id);
        assert_eq!(granted.unwrap(), created.id);
        assert_eq!(ungranted.unwrap(), created.id);
        let listed = record(&db.pool, &created.id).await;
        assert!(listed.self_issued);
        assert!(!listed.maintenance_report, "the flag stays off");
        assert!(!listed.all_catalogs);
        assert_eq!(
            listed.catalog_access,
            BTreeMap::from([("work".to_string(), Access::Write)])
        );
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            generation + 2,
            "only the grant and the ungrant changed anything"
        );
    }

    /// A self-issued key for `TEST_USER` on `catalogs`, at `levels`.
    fn self_issued<'a>(
        name: &'a str,
        catalogs: &'a [String],
        levels: &'a [CatalogGrant],
        expires_at: Option<DateTime<Utc>>,
    ) -> NewKey<'a> {
        NewKey {
            self_issued: true,
            expires_at,
            levels,
            ..new_key(name, Grants::Catalogs(catalogs), None)
        }
    }

    /// Creates catalog `main` and returns its name and a read level on it.
    async fn main_read(pool: &PgPool) -> ([String; 1], [CatalogGrant; 1]) {
        catalogs::create(
            pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("catalog");
        (
            ["main".to_string()],
            [CatalogGrant {
                catalog: "main".to_string(),
                access: Some(Access::Read),
            }],
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_self_issued_key_past_the_live_limit_is_refused() {
        let db = test_db().await;
        let (names, levels) = main_read(&db.pool).await;

        let first = create_self_issued(
            &db.pool,
            &self_issued("a", &names, &levels, None),
            1,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;
        let second = create_self_issued(
            &db.pool,
            &self_issued("b", &names, &levels, None),
            1,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(first.is_ok(), "{first:?}");
        assert!(
            matches!(
                second,
                Err(OkfError::LimitExceeded {
                    limit: "max_keys_per_user",
                    ..
                })
            ),
            "{second:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_self_issued_refuses_a_key_not_marked_self_issued() {
        let db = test_db().await;
        let (names, _) = main_read(&db.pool).await;

        let unmarked = create_self_issued(
            &db.pool,
            &new_key("plain", Grants::Catalogs(&names), None),
            5,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(
            matches!(unmarked, Err(OkfError::Refused { .. })),
            "{unmarked:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoked_expired_and_admin_issued_keys_do_not_count_toward_the_limit() {
        let db = test_db().await;
        let (names, levels) = main_read(&db.pool).await;
        let revoked = create_self_issued(
            &db.pool,
            &self_issued("gone", &names, &levels, None),
            1,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("first key");
        revoke_by_id(
            &db.pool,
            &revoked.id,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("revoke");
        let in_an_hour = Some(now() + chrono::TimeDelta::hours(1));
        let expired = create_self_issued(
            &db.pool,
            &self_issued("old", &names, &levels, in_an_hour),
            1,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("second key");
        // Expire it after the fact, as time passing would.
        sqlx::query("UPDATE api_keys SET expires_at = $2 WHERE id = $1")
            .bind(&expired.id)
            .bind(now() - chrono::TimeDelta::hours(1))
            .execute(&db.pool)
            .await
            .expect("expire");
        create_with_id(
            &db.pool,
            &new_key("admin-made", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("an admin-issued key");

        let made = create_self_issued(
            &db.pool,
            &self_issued("new", &names, &levels, None),
            1,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await;

        assert!(made.is_ok(), "{made:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_creates_at_the_limit_never_pass_it() {
        let db = test_db().await;
        main_read(&db.pool).await;

        // `tokio::spawn` runs each create on its own task (like a thread on
        // this multi-threaded runtime), so they really race for the row lock.
        let tasks: Vec<_> = (0..8)
            .map(|index| {
                let pool = db.pool.clone();
                tokio::spawn(async move {
                    let name = format!("k{index}");
                    let names = ["main".to_string()];
                    let levels = [CatalogGrant {
                        catalog: "main".to_string(),
                        access: Some(Access::Read),
                    }];
                    create_self_issued(
                        &pool,
                        &self_issued(&name, &names, &levels, None),
                        2,
                        &crate::store::audit::AuditActor::cli(),
                        now(),
                    )
                    .await
                })
            })
            .collect();
        let mut made = 0;
        let mut refused = 0;
        for task in tasks {
            match task.await.expect("the task ran") {
                Ok(_) => made += 1,
                Err(OkfError::LimitExceeded {
                    limit: "max_keys_per_user",
                    ..
                }) => refused += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }

        assert_eq!((made, refused), (2, 6));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_waiting_on_the_user_row_counts_the_key_made_meanwhile() {
        let db = test_db().await;
        let (names, levels) = main_read(&db.pool).await;
        // Hold the user row as another create would, between its lock and
        // its commit.
        let mut holding = db.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM users WHERE name = $1 FOR UPDATE")
            .bind(crate::db::TEST_USER)
            .execute(&mut *holding)
            .await
            .unwrap();
        let pool = db.pool.clone();
        let waiting = tokio::spawn(async move {
            let names = ["main".to_string()];
            let levels = [CatalogGrant {
                catalog: "main".to_string(),
                access: Some(Access::Read),
            }];
            create_self_issued(
                &pool,
                &self_issued("late", &names, &levels, None),
                1,
                &crate::store::audit::AuditActor::cli(),
                now(),
            )
            .await
        });
        catalogs::tests::until_a_lock_is_awaited(&db.pool).await;

        insert_key(
            &mut holding,
            &self_issued("early", &names, &levels, None),
            now(),
        )
        .await
        .expect("the first key");
        holding.commit().await.unwrap();
        let outcome = waiting.await.unwrap();

        assert!(
            matches!(
                outcome,
                Err(OkfError::LimitExceeded {
                    limit: "max_keys_per_user",
                    ..
                })
            ),
            "{outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_keeps_the_id_and_refuses_a_taken_name() {
        let db = test_db().await;
        let first = create_with_id(
            &db.pool,
            &new_key("first", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("first");
        create_with_id(
            &db.pool,
            &new_key("second", Grants::All, None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("second");
        let before = catalogs::admin_generation(&db.pool)
            .await
            .expect("generation");

        rename_by_id(&db.pool, &first.id, "laptop")
            .await
            .expect("rename");
        let taken = rename_by_id(&db.pool, &first.id, "second").await;
        let invalid = rename_by_id(&db.pool, &first.id, "no spaces").await;
        revoke_by_id(
            &db.pool,
            &first.id,
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .expect("revoke");
        let revoked = rename_by_id(&db.pool, &first.id, "again").await;

        let record = list(&db.pool)
            .await
            .expect("list")
            .into_iter()
            .find(|record| record.id == first.id)
            .expect("the key");
        assert_eq!(record.name, "laptop");
        assert!(matches!(taken, Err(OkfError::Refused { .. })), "{taken:?}");
        assert!(
            matches!(invalid, Err(OkfError::Refused { .. })),
            "{invalid:?}"
        );
        assert!(
            matches!(revoked, Err(OkfError::Refused { .. })),
            "{revoked:?}"
        );
        // The name is not part of the cached principal, so nothing reloads.
        assert_eq!(
            catalogs::admin_generation(&db.pool)
                .await
                .expect("generation"),
            before + 1,
            "only the revoke bumped"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_provisioner_creation_is_audited_or_rolled_back() {
        let db = test_db().await;
        let new = NewProvisioner {
            name: "signup",
            actor: "signup",
            user: crate::db::TEST_USER,
        };
        let before = catalogs::admin_generation(&db.pool).await.unwrap();
        crate::http::api::testing::fail_on(&db.pool, "BEFORE INSERT ON audit_entries FOR EACH ROW")
            .await;
        assert!(
            create_provisioner(&db.pool, &new, &AuditActor::cli(), now())
                .await
                .is_err()
        );
        assert!(list(&db.pool).await.unwrap().is_empty());
        assert_eq!(catalogs::admin_generation(&db.pool).await.unwrap(), before);
        crate::http::api::testing::allow(&db.pool, "audit_entries").await;
        let created = create_provisioner(&db.pool, &new, &AuditActor::cli(), now())
            .await
            .unwrap();
        let entries = crate::store::audit::testing::entries(&db.pool, "key.created").await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target.as_deref(), Some(created.id.as_str()));
        assert_eq!(entries[0].details, serde_json::json!({"provisioner": true}));
        assert!(entries[0].teams.is_empty());
        assert_eq!(
            catalogs::admin_generation(&db.pool).await.unwrap(),
            before + 1
        );
        assert!(matches!(
            create_provisioner(&db.pool, &new, &AuditActor::cli(), now()).await,
            Err(OkfError::Refused { .. })
        ));
        for bad in [
            NewProvisioner {
                name: "bad name",
                ..new
            },
            NewProvisioner {
                user: "unknown",
                ..new
            },
        ] {
            assert!(
                create_provisioner(&db.pool, &bad, &AuditActor::cli(), now())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_provisioner_key_has_no_grants_and_the_schema_keeps_it_so() {
        let db = test_db().await;
        crate::store::catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();

        let created = create_provisioner(
            &db.pool,
            &NewProvisioner {
                name: "signup",
                actor: "signup",
                user: crate::db::TEST_USER,
            },
            &AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let grant = sqlx::query(
            "INSERT INTO key_catalogs (key_id, catalog_id) SELECT $1, id FROM catalogs WHERE name = 'main'",
        )
        .bind(&created.id)
        .execute(&db.pool)
        .await;
        let flip = sqlx::query("UPDATE api_keys SET provisioner = false WHERE id = $1")
            .bind(&created.id)
            .execute(&db.pool)
            .await;
        let record = list(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == created.id)
            .unwrap();

        assert!(record.provisioner);
        assert!(record.catalogs.is_empty() && !record.all_catalogs);
        assert!(grant.is_err(), "the trigger refuses a grant");
        assert!(flip.is_err(), "the flag is fixed at creation");
        for change in [
            "access = 'admin'",
            "all_catalogs = true",
            "self_issued = true",
            "maintenance_report = true",
            "user_id = NULL",
            "kind = 'oauth'",
            "default_catalog_id = (SELECT id FROM catalogs WHERE name = 'main')",
        ] {
            let result = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE api_keys SET {change} WHERE id = $1"
            )))
            .bind(&created.id)
            .execute(&db.pool)
            .await;
            assert!(result.is_err(), "invalid provisioner shape: {change}");
        }
        let principal = crate::auth::Principal::from(record);
        assert!(principal.provisioner && !principal.reaches("main"));
    }

    /// Issue #642: a stored access or kind that is not a known spelling is a
    /// database error from the key readers, not a panic.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_corrupt_access_or_kind_is_a_database_error() {
        let db = test_db().await;
        let id = "corrupt-key";
        insert_legacy_test_key(&db.pool, id, Access::Write, "actor", now()).await;
        crate::store::drop_check_constraints(&db.pool, "api_keys").await;

        // Each round corrupts one column, reads, then puts the column right.
        for (column, bad, good, set) in [
            (
                "access",
                "bogus-access",
                "write",
                "UPDATE api_keys SET access = $1 WHERE id = $2",
            ),
            (
                "kind",
                "bogus-kind",
                "key",
                "UPDATE api_keys SET kind = $1 WHERE id = $2",
            ),
        ] {
            sqlx::query(set)
                .bind(bad)
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();

            let listed = list(&db.pool).await;
            let by_id = record_by_id(&db.pool, id).await;

            let name = format!("api_keys.{column}");
            crate::store::assert_decode_error(listed, &name, bad);
            crate::store::assert_decode_error(by_id, &name, bad);
            sqlx::query(set)
                .bind(good)
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();
        }
    }
    /// Issue #642, review of PR #939: the per-catalog level is its own decode
    /// path (`key_catalogs.access`, read through the aggregated pairs).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_corrupt_catalog_grant_level_is_a_database_error() {
        let db = test_db().await;
        catalogs::create(
            &db.pool,
            &crate::store::catalogs::NewCatalog {
                name: "main",
                display_name: &crate::labels::DisplayName::default(),
                description: "",
                owner_team: crate::db::TEST_TEAM,
            },
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        let names = ["main".to_string()];
        let created = create_with_id(
            &db.pool,
            &new_key("laptop", Grants::Catalogs(&names), None),
            &crate::store::audit::AuditActor::cli(),
            now(),
        )
        .await
        .unwrap();
        crate::store::drop_check_constraints(&db.pool, "key_catalogs").await;
        sqlx::query("UPDATE key_catalogs SET access = 'bogus-level' WHERE key_id = $1")
            .bind(&created.id)
            .execute(&db.pool)
            .await
            .unwrap();

        let listed = list(&db.pool).await;
        let by_id = record_by_id(&db.pool, &created.id).await;

        crate::store::assert_decode_error(listed, "key_catalogs.access", "bogus-level");
        crate::store::assert_decode_error(by_id, "key_catalogs.access", "bogus-level");
    }
}
