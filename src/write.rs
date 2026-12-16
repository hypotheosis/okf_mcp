//! The write path (design "Data flow", Write): the one function every write
//! tool calls.
//!
//! [`apply`] resolves the changeset handle the call names (its catalog and
//! owner, `write` access; M8 Decisions 1 and 5), and in one transaction:
//! - takes the catalog row (`FOR KEY SHARE`, plan Decision 3);
//! - locks the changeset's row and refuses it if it closed meanwhile;
//! - runs the edit on a copy of the changeset's overlay, on a blocking
//!   thread, and checks the write rules on every path it touched;
//! - stores each touched path as a changeset entry.
//!
//! Then it commits and drops the cached overlay, so the next read through
//! the changeset sees the edit. A refused edit stores nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::Serialize;

use crate::attachments::manifest::AttachmentPath;
use crate::error::{ConflictFile, OkfError};
use crate::mcp::blocking;
use crate::mcp::context::{Pinned, ToolContext};
use crate::okf::ops::replay::ReplayOp;
use crate::okf::ops::{AttachmentAuthority, OpContext, OpOutcome};
use crate::okf::paths::{files_directory, in_files_tree};
use crate::okf::rules;
use crate::okf::workspace::{MemWorkspace, StoredFile, Workspace};
use crate::overlay::Overlay;
use crate::store::audit::{self, Action, CatalogEntry};
use crate::store::changesets::{self, ChangesetState, EntryRow};
use crate::store::history;
use crate::store::keys::Access;
use crate::stores::StoreTx;

/// What a write did: the write tools' result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct WriteReport {
    /// The catalog written to.
    pub catalog: String,
    /// The changeset holding the edit: the handle the call passed.
    pub changeset: String,
    /// The `/`-prefixed paths that now have an entry in the changeset (written,
    /// or a deletion), in the op's order. A touched path that left nothing to
    /// store (gone, and never published) is not listed.
    pub touched: Vec<String>,
    /// A one-line summary of the write, e.g. `infra/x.md: generated { by: a, at: ... }`.
    pub message: String,
    /// Notes on the write (a non-kebab-case name, a folder index created).
    pub notes: Vec<String>,
}

/// An audit entry an edit records in its own transaction (a revert).
#[derive(Debug, Clone, PartialEq)]
pub struct OpAudit {
    /// The action.
    pub action: Action,
    /// Its details; [`apply_audited`] adds the changeset handle as
    /// `changeset`. A map, not any JSON value, so an entry's details are
    /// always an object.
    pub details: serde_json::Map<String, serde_json::Value>,
}

/// Work a write does on its store transaction before its op is computed:
/// ingest's `finalize` (plan Task 8) runs here, under its digest locks.
///
/// It runs after the catalog row (`FOR KEY SHARE`, [`changesets::lock_catalog`])
/// and the changeset's row ([`changesets::lock`]) are held, and before the op
/// is computed or any entry is upserted, which is plan decision P6's lock
/// order: digest locks before entry-row locks. Its value is handed to the op
/// builder ([`Staged::op`]). An error rolls the whole write back.
// Reading this for a Python mind: a `Box<dyn FnOnce(..)>` is a callable you
// can store and call once; `for<'c>` says it accepts a borrow of any lifetime
// and the future it returns lives no longer than that borrow (`BoxFuture<'c, _>`
// is a heap-allocated `async` block).
pub type StoreHook<T> =
    Box<dyn for<'c> FnOnce(&'c mut StoreTx) -> BoxFuture<'c, Result<T, OkfError>> + Send>;

/// The op [`apply`] takes as a generic `F`, boxed so a builder can return it.
/// A `Box<dyn ..>` is `'static` unless it says otherwise.
pub type OpFn =
    Box<dyn FnOnce(&MemWorkspace, &OpContext<'_>) -> Result<OpOutcome, OkfError> + Send>;

/// What to stage: an optional hook, and a builder that turns the hook's value
/// (`None` when there is no hook) into the op, so values decided under the
/// hook's locks reach the content written (a manifest's incarnation).
// The fields are public: a plain record the callers build.
pub struct Staged<T> {
    /// Runs on the write's store transaction before the op is computed.
    pub hook: Option<StoreHook<T>>,
    /// Builds the op from the hook's value.
    pub op: Box<dyn FnOnce(Option<T>) -> OpFn + Send>,
}

/// Resolves a caller's path against the changeset's overlaid files, boxed
/// so each write tool can bring its own resolution rule (an error is the
/// op's to report).
pub type PathResolver = Box<dyn FnOnce(&MemWorkspace) -> Result<String, OkfError> + Send>;

/// The caller's expected revision of a path, as [`apply_staged_expecting`]
/// takes it.
// A plain record the write tools build.
pub struct Expectation {
    /// Resolves the caller's path against the changeset's overlaid files
    /// (an error is the op's to report).
    pub path: PathResolver,
    /// The revision the caller read.
    pub seen: i32,
}

/// [`apply`] with an optional [`Expectation`] checked before `op` runs.
///
/// # Arguments
/// * `ctx`, `changeset`, `by`, `op` - as [`apply`].
/// * `expect` - the caller's expected revision; `None` checks nothing.
///
/// # Returns
/// As [`apply`].
///
/// # Errors
/// As [`apply_staged_expecting`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn apply_expecting<F>(
    ctx: &ToolContext,
    changeset: &str,
    expect: Option<Expectation>,
    op: F,
) -> Result<WriteReport, OkfError>
where
    F: FnOnce(&MemWorkspace, &OpContext<'_>) -> Result<OpOutcome, OkfError> + Send + 'static,
{
    let staged = Staged::<()> {
        hook: None,
        op: Box::new(move |_| Box::new(op) as OpFn),
    };
    apply_staged_expecting(ctx, changeset, None, None, staged, expect).await
}

/// Checks expected revisions against each path's latest revision: the live
/// one from the snapshot the bases come from, else (no live document) the
/// newest revision stored, a `delete` included, read in this transaction so
/// a re-create that committed is seen (issue #1127). A path the changeset
/// already has an entry for must also match that entry's base, which is
/// never moved (issue #1677), unless the op `rebased` it (`revert`). Before
/// anything is stored, so a stale one writes nothing.
///
/// # Arguments
/// * `tx` - the write's transaction.
/// * `catalog_id` - the catalog.
/// * `overlay` - the changeset's overlay.
/// * `existing` - the changeset's entries by path.
/// * `rebased` - the paths whose entry restarts on the published revision.
/// * `expected` - per path, the revision the caller says it saw.
///
/// # Errors
/// [`OkfError::Conflict`] naming every stale path; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn check_expected(
    tx: &mut StoreTx,
    catalog_id: i64,
    overlay: &Overlay,
    existing: &HashMap<String, EntryRow>,
    rebased: &BTreeSet<String>,
    expected: &BTreeMap<String, i32>,
) -> Result<(), OkfError> {
    let mut stale: Vec<ConflictFile> = Vec::new();
    for (path, seen) in expected {
        let latest = match overlay.base().revision(path) {
            Some(live) => Some(live),
            None => history::latest_revision(&mut *tx, catalog_id, path).await?,
        };
        let entry_differs = !rebased.contains(path)
            && existing
                .get(path)
                .is_some_and(|entry| entry.base_revision != Some(*seen));
        if latest != Some(*seen) || entry_differs {
            stale.push(ConflictFile {
                path: format!("/{path}"),
                base_revision: Some(*seen),
                current_revision: latest,
            });
        }
    }
    if stale.is_empty() {
        Ok(())
    } else {
        Err(OkfError::Conflict { files: stale })
    }
}

/// One path the edit touched: its normalized name and what it holds now
/// (`None`: the edit removed it).
#[derive(Debug)]
struct Touched {
    path: String,
    file: Option<StoredFile>,
}

/// Applies an edit to the changeset a handle names, in that changeset's
/// catalog.
///
/// Writes to one changeset run one at a time: each holds the changeset's
/// row lock ([`changesets::lock`]) from before it reads the overlay until it
/// commits, so the overlay it edits holds every earlier write. The overlay's
/// cached `version` is never used as a concurrency token. In this process
/// they queue first on [`crate::app::App::write_queue`], so a queued writer
/// holds no pooled connection.
///
/// # Arguments
/// * `ctx` - the call's context: key and catalogs.
/// * `changeset` - the call's `changeset` argument: the handle
///   `open_changeset` returned.
/// * `by` - the call's `by` argument; else the key's actor.
/// * `op` - the edit. It gets a copy of the overlay workspace (published
///   files plus this changeset's entries) and an [`OpContext`] with the
///   server clock's `now` and `by`, and returns what it touched. A touched
///   path that is not a file afterwards is stored as a deletion if it is
///   published (or was when the changeset first edited it); otherwise the
///   changeset keeps no entry for it.
///
/// # Returns
/// The changeset, the touched paths and the op's message and notes.
///
/// # Errors
/// - as [`ToolContext::changeset`]: [`OkfError::UnknownChangeset`],
///   [`OkfError::Forbidden`] below `write`, [`OkfError::Refused`] for a
///   changeset already published or discarded;
/// - [`OkfError::Refused`] (`CATALOG_GONE`) if the catalog was deleted while
///   this write waited;
/// - [`OkfError::Refused`] if the changeset was published or discarded
///   (by `publish`, `discard` or the prune) while this write waited for its
///   row lock;
/// - [`OkfError::Busy`] for a deadlock or serialization failure;
/// - an overlay that no longer applies ([`OkfError::InvalidPath`], naming the
///   changeset and how to recover);
/// - the op's own error;
/// - [`OkfError::InvalidPath`] for a touched path outside the catalog or in
///   machinery;
/// - [`OkfError::SecretDetected`] or [`OkfError::FrontmatterParse`] from the
///   content rules;
/// - [`OkfError::Database`].
// `F: FnOnce(...) + Send + 'static`: the edit is a closure called once, that
// may move to another thread (`Send`) and owns everything it uses
// (`'static`), because it runs on a blocking thread that may outlive this
// call's borrows. `&OpContext<'_>` lets it borrow `by` only during the call.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn apply<F>(
    ctx: &ToolContext,
    changeset: &str,
    by: Option<&str>,
    op: F,
) -> Result<WriteReport, OkfError>
where
    F: FnOnce(&MemWorkspace, &OpContext<'_>) -> Result<OpOutcome, OkfError> + Send + 'static,
{
    apply_audited(ctx, changeset, by, None, op).await
}

/// [`apply`], recording `audit` (if any) in the edit's transaction before
/// it commits, against the changeset's catalog and as the call's
/// [`ToolContext::audit_actor`]: the edit and its entry commit together or
/// not at all.
///
/// # Arguments
/// * `ctx`, `changeset`, `by`, `op` - as [`apply`].
/// * `audit` - the entry to record; `None` records nothing.
///
/// # Returns
/// As [`apply`].
///
/// # Errors
/// As [`apply`]; [`OkfError::Database`] from the entry.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn apply_audited<F>(
    ctx: &ToolContext,
    changeset: &str,
    by: Option<&str>,
    audit: Option<OpAudit>,
    op: F,
) -> Result<WriteReport, OkfError>
where
    F: FnOnce(&MemWorkspace, &OpContext<'_>) -> Result<OpOutcome, OkfError> + Send + 'static,
{
    // `Staged::<()>`: no hook, so the builder gets `None` and ignores it.
    let staged = Staged::<()> {
        hook: None,
        op: Box::new(move |_| Box::new(op) as OpFn),
    };
    apply_staged(ctx, changeset, by, audit, staged).await
}

/// [`apply_audited`] with a [`Staged`] op: an optional [`StoreHook`] that runs
/// on the write's transaction, under the catalog and changeset locks and
/// before the op is computed, and an op builder that receives the hook's
/// value.
///
/// # Arguments
/// * `ctx`, `changeset`, `by`, `audit` - as [`apply_audited`].
/// * `staged` - the hook and the op builder.
///
/// # Returns
/// As [`apply`].
///
/// # Errors
/// As [`apply_audited`]; the hook's own error, which rolls the write back; and
/// [`OkfError::InvalidPath`] for a touched path the attachment rules refuse
/// ([`AttachmentAuthority`]) in a ready catalog.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn apply_staged<T>(
    ctx: &ToolContext,
    changeset: &str,
    by: Option<&str>,
    audit: Option<OpAudit>,
    staged: Staged<T>,
) -> Result<WriteReport, OkfError>
where
    T: Send + 'static,
{
    apply_staged_expecting(ctx, changeset, by, audit, staged, None).await
}

/// [`apply_staged`] with the caller's `expected_revision` (issue #1677),
/// checked before the op runs, so a stale caller gets the `Conflict`
/// whatever the op would have said about the text it no longer matches.
///
/// # Arguments
/// * `ctx`, `changeset`, `by`, `audit`, `staged` - as [`apply_staged`].
/// * `expect` - the path and revision the caller read; `None` checks nothing.
///
/// # Returns
/// As [`apply`].
///
/// # Errors
/// As [`apply_staged`]; [`OkfError::Conflict`] when `expect`'s revision is
/// not the path's published one or the base of the changeset's own entry
/// for it (nothing is stored). A path `expect` cannot resolve is left to
/// the op, which refuses it with its own error.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn apply_staged_expecting<T>(
    ctx: &ToolContext,
    changeset: &str,
    by: Option<&str>,
    audit: Option<OpAudit>,
    staged: Staged<T>,
    expect: Option<Expectation>,
) -> Result<WriteReport, OkfError>
where
    T: Send + 'static,
{
    // Destructuring: the struct's two fields become two variables.
    let Pinned { state, row } = ctx.changeset(changeset, Access::Write).await?;
    let app = ctx.app();
    let now = app.clock().now();
    // Owned, so the blocking closure can take it.
    let by = by.unwrap_or(&ctx.principal().actor).to_string();

    // Writers of one changeset take turns here first, holding no pooled
    // connection while they wait; only the one whose turn it is takes a
    // connection and then the row lock (which still orders writers in other
    // processes, and publish and discard). `_queued` is held until return.
    let _queued = app.write_queue().lock(row.key()).await;
    // A snapshot behind the database (this replica was not told of a publish
    // elsewhere) would give the entry an older base revision than the text
    // it edits, and publish would replay or conflict for nothing (issue
    // #672). One generation read, and a rebuild only if it moved. Before the
    // transaction: a rebuild waits for the rebuild lock and a connection, and
    // nothing here holds a pooled connection yet (issue #671).
    let before = state.current().generation();
    let db = app.store_db(state.store()).await?;
    state.refresh(&db, app.rebuild_locks()).await?;
    app.catalog_cache().refreshed_if_moved(&state, before).await;
    // Dropping `tx` without `commit()` (any `?` below) rolls everything back:
    // a refused edit leaves no entry behind.
    //
    // An audited edit records its entry in the store transaction, from ids
    // resolved here: an account transaction wraps the store's (the store
    // commits first).
    let mut account_tx = match audit {
        Some(_) => Some(app.accounts().begin().await?),
        None => None,
    };
    let mut resolved = None;
    if let Some(account_tx) = account_tx.as_mut() {
        // The entry's users before the changeset, as publish (issue #418).
        crate::store::publish::lock_people(account_tx, &ctx.audit_actor(), state.name()).await?;
        // Still before the store connection: the entry's account ids.
        resolved = Some(audit::resolve_actor(account_tx, &ctx.audit_actor(), state.id()).await?);
    }
    // Acquisition order (plan Task 11, issue #970): the account transaction
    // and every account row lock (`lock_people`) come BEFORE the store
    // connection. A change that held the store's connection while it waited
    // for a user row would block a user deletion (which holds those rows and
    // then needs a store connection) in a cycle PostgreSQL cannot see,
    // because one edge is a pool wait.
    let mut tx = db.begin().await?;
    // The readiness is read from the row just locked `FOR KEY SHARE`, never
    // from the snapshot's cached value (plan decision P9): the transition to
    // ready takes `FOR UPDATE`, so it either committed before this lock was
    // granted (read here) or waits until this write commits.
    let attachments_ready = changesets::lock_catalog_ready(&mut tx, state.id()).await?;
    // The row was read unlocked; `lock` reads it again once the lock is
    // granted, so a publish, discard or prune that held it is seen here.
    let changeset_row = match changesets::lock(&mut tx, row.id).await? {
        // Gone: its catalog was deleted (the cascade). `lock_catalog`
        // normally refuses first, so this is only a backstop.
        None => {
            return Err(OkfError::Refused {
                reason: changesets::CATALOG_GONE.to_string(),
            })
        }
        Some(locked) if locked.state != ChangesetState::Open => {
            return Err(OkfError::Refused {
                reason: format!(
                    "changeset {changeset} was published or discarded while this write \
                     waited; open a new one with open_changeset"
                ),
            })
        }
        Some(locked) => locked,
    };
    // The hook (plan decision P6): after the catalog and changeset locks,
    // before the op is computed and before any entry row is upserted.
    let hooked = match staged.hook {
        Some(hook) => Some(hook(&mut tx).await?),
        None => None,
    };
    let op = (staged.op)(hooked);
    // Read under the row lock, in this transaction (`&mut tx` reborrows
    // it): no other write can change the entries meanwhile, so the overlay
    // holds every committed entry, and no second connection is needed.
    let overlay = app
        .overlays()
        .get_in(&mut tx, &state, &changeset_row)
        .await?;
    let mut existing: HashMap<String, EntryRow> = changesets::entries(&mut tx, changeset_row.id)
        .await?
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();

    // The caller's expected revision, before the op: a stale caller gets the
    // Conflict, not whatever error the op finds in text that has moved on.
    if let Some(Expectation { path, seen }) = expect {
        // An unresolvable path is the op's to refuse.
        if let Ok(path) = path(overlay.workspace()) {
            let wanted = BTreeMap::from([(path, seen)]);
            check_expected(
                &mut tx,
                state.id(),
                &overlay,
                &existing,
                &BTreeSet::new(),
                &wanted,
            )
            .await?;
        }
    }

    // `Arc::clone` gives the blocking thread its own handle on the overlay.
    let work = Arc::clone(&overlay);
    let (outcome, files) = blocking(move || run(&work, &by, now, attachments_ready, op)).await?;
    // `revert` may restore an attachment path only from the history, which
    // the blocking step cannot read.
    if attachments_ready && outcome.attachment_authority == AttachmentAuthority::HistoryRevert {
        check_history_revert(&mut tx, state.id(), &files).await?;
    }

    // `revert`'s expected revisions, checked against the snapshot the bases
    // below come from (issues #795, #1127).
    check_expected(
        &mut tx,
        state.id(),
        &overlay,
        &existing,
        &outcome.rebased,
        &outcome.expected,
    )
    .await?;

    // Only the paths that end up with an entry (written or a deletion).
    let mut paths = Vec::with_capacity(files.len());
    for Touched { path, file } in files {
        // `remove` takes the entry out of the map (no copy).
        let previous = existing.remove(&path);
        // The revision in the in-memory snapshot this write's overlay is
        // built on, refreshed at the start of this call. A snapshot is only
        // ever swapped in from committed state, so it never runs ahead of the
        // database: a publish that commits after it was taken leaves this
        // base behind the published revision, and publish reports a Conflict.
        // (The row lock orders writers of this changeset; it does not hold
        // off other changesets' publishes.)
        let published = overlay.base().revision(&path);
        let replay = outcome.replay.get(&path);
        // A rebased path (a revert) starts again on `published`: its earlier
        // entry no longer decides the base or the replay (issue #788).
        let kept = previous
            .as_ref()
            .filter(|_| !outcome.rebased.contains(&path));
        match new_entry(kept, published, replay, path, file) {
            Ok(entry) => {
                changesets::upsert_entry(&mut tx, changeset_row.id, &entry, now).await?;
                // A manifest the attachment tools (or a revert of one) wrote
                // is told apart from legacy content by this flag, not by time (a deletion
                // has no content to forge, so it stays unflagged)
                // (plan decision P9).
                if attachments_ready
                    && outcome.attachment_authority != AttachmentAuthority::None
                    && entry.content.is_some()
                    && AttachmentPath::parse(&entry.path).is_some()
                {
                    changesets::mark_manifest_entry(&mut tx, changeset_row.id, &entry.path).await?;
                }
                paths.push(format!("/{}", entry.path));
            }
            // Nothing published and nothing left: drop the changeset's own
            // entry for it (a file it created, then removed, or one deleted
            // since that a revert sent back to absent), if any.
            Err(path) if previous.is_some() => {
                let paths = [path];
                changesets::remove_entries(&mut tx, changeset_row.id, Some(&paths), now).await?;
            }
            Err(_) => {}
        }
    }
    // `if let Some(..)`: only an audited edit records an entry.
    if let (
        Some(OpAudit {
            action,
            mut details,
        }),
        Some(resolved),
    ) = (audit, resolved.as_ref())
    {
        details.insert(
            "changeset".to_string(),
            changeset_row.handle.as_str().into(),
        );
        let entry = CatalogEntry {
            action,
            catalog_id: state.id(),
            catalog: state.name(),
            details: serde_json::Value::Object(details),
        };
        audit::record_catalog(&mut tx, resolved, &entry, now).await?;
    }
    tx.commit().await?;
    if let Some(account_tx) = account_tx {
        account_tx.commit().await?;
    }
    // The version moved, so the cached overlay is stale; dropping it now
    // also frees its memory before the next read rebuilds it.
    app.overlays().forget(changeset_row.key()).await;
    Ok(WriteReport {
        catalog: state.name().to_string(),
        changeset: changeset_row.handle,
        touched: paths,
        message: outcome.message,
        notes: outcome.notes,
    })
}

/// The entry to store for one touched path.
///
/// A path that is gone after the edit, was not published when the
/// changeset first edited it, and is not published now has nothing for
/// publish to delete: no entry is stored for it. A deletion entry always
/// names something published (at its base revision or since), so publish
/// either deletes it or reports a conflict.
///
/// # Arguments
/// * `previous` - the path's entry before this edit, if any; `None` too for
///   a path the edit rebased ([`OpOutcome::rebased`]), which starts again
///   on `published`.
/// * `published` - the path's published revision now, if any.
/// * `new_ops` - this edit's replay operations for the path, if any.
/// * `path` - the normalized path.
/// * `file` - what the path holds now; `None` is a deletion.
///
/// # Returns
/// The entry: the first edit's base revision (else the published one), the
/// merged replay, and the content.
///
/// # Errors
/// `Err(path)`, handing the path back, when there is nothing to store.
// `Result<EntryRow, String>` here is "store this, or nothing for this path";
// it is not an error the caller reports.
#[tracing::instrument(level = "trace", skip_all)]
fn new_entry(
    previous: Option<&EntryRow>,
    published: Option<i32>,
    new_ops: Option<&Vec<ReplayOp>>,
    path: String,
    file: Option<StoredFile>,
) -> Result<EntryRow, String> {
    // The first edit's base stays: publish compares it with the document's
    // revision then, whatever later edits saw.
    let base_revision = match previous {
        Some(entry) => entry.base_revision,
        None => published,
    };
    if file.is_none() && base_revision.is_none() && published.is_none() {
        return Err(path);
    }
    let replay = merged_replay(previous, new_ops);
    // `is_some_and` reads the `Option` without unwrapping it; the content
    // then moves out of `file` (no copy).
    let executable = file.as_ref().is_some_and(|file| file.executable);
    Ok(EntryRow {
        path,
        base_revision,
        content: file.map(|file| file.content),
        executable,
        replay,
    })
}

/// Runs the edit on a copy of the overlay and checks the rules on every
/// path it touched (on a blocking thread: the secret scan is CPU work).
///
/// # Arguments
/// * `overlay` - the changeset's overlay, under its row lock.
/// * `by` - the actor for the op's `by:` fields.
/// * `now` - the server clock's time.
/// * `attachments_ready` - the catalog's readiness for attachments, read under
///   the catalog's lock (plan decision P9).
/// * `op` - the edit.
///
/// # Returns
/// The op's outcome and each touched path's normalized name and file.
///
/// # Errors
/// The overlay's copy failing (it does not, once built); the op's error; a
/// rule's error for the first refused path; for a ready catalog,
/// [`check_attachment_paths`]'s refusals.
#[tracing::instrument(level = "trace", skip_all)]
fn run(
    overlay: &Overlay,
    by: &str,
    now: DateTime<Utc>,
    attachments_ready: bool,
    op: OpFn,
) -> Result<(OpOutcome, Vec<Touched>), OkfError> {
    // A copy (Task 7's `with_changes` with no changes): the cached overlay
    // is shared with readers and never changes. The copy carries the
    // readiness the ops read through `Workspace::attachments_ready`.
    let workspace = overlay
        .workspace()
        .with_changes(std::iter::empty())?
        .with_attachments_ready(attachments_ready);
    let outcome = op(&workspace, &OpContext { now, by })?;
    // `collect` into `Result<Vec<_>, _>` stops at the first refusal.
    let files = outcome
        .touched
        .iter()
        .map(|path| touched_file(&workspace, path))
        .collect::<Result<Vec<_>, _>>()?;
    if attachments_ready {
        check_attachment_paths(&workspace, outcome.attachment_authority, &files)?;
    }
    Ok((outcome, files))
}

/// The attachment rules of a ready catalog (plan decision P3), on the
/// post-op workspace:
/// - a touched path in a `.files` tree needs the op's authority: an ordinary
///   op ([`AttachmentAuthority::None`]) is refused, naming the attachment
///   tools;
/// - a path the attachment tools or `revert` leave present must be a valid
///   direct child of a `.files` folder (a nested path can never be written);
/// - every attachment path left present has its owning concept in the
///   workspace, and no concept is removed while its `.files` folder still
///   holds files. Attachment paths the op removed are exempt, so
///   `delete_concept` and the old paths of `move_concept` pass.
///
/// A `HistoryRevert` op's content is checked against the history in
/// [`check_history_revert`], which needs the database.
///
/// # Arguments
/// * `workspace` - the scratch copy after the op.
/// * `authority` - what the op may do to attachment paths.
/// * `files` - the touched paths and what they hold now.
///
/// # Errors
/// [`OkfError::InvalidPath`] naming the first refused path.
#[tracing::instrument(level = "trace", skip_all)]
fn check_attachment_paths(
    workspace: &MemWorkspace,
    authority: AttachmentAuthority,
    files: &[Touched],
) -> Result<(), OkfError> {
    for Touched { path, file } in files {
        let invalid = |reason: String| OkfError::InvalidPath {
            path: path.clone(),
            reason,
        };
        if in_files_tree(path) {
            if authority == AttachmentAuthority::None {
                return Err(invalid(
                    "is in a .files folder, which holds a concept's attachments; only the \
                     attachment tools write there, so no other tool can"
                        .to_string(),
                ));
            }
            if file.is_none() {
                continue;
            }
            let Some(attachment) = AttachmentPath::parse(path) else {
                return Err(invalid(
                    "is not an attachment path: attachments sit directly in <concept>.files/"
                        .to_string(),
                ));
            };
            if !workspace.is_file(attachment.concept()) {
                return Err(invalid(format!(
                    "has no owning concept: /{} does not exist",
                    attachment.concept()
                )));
            }
        } else if file.is_none()
            && path.ends_with(".md")
            && workspace.has_files_under(&files_directory(path))
        {
            return Err(invalid(format!(
                "still has attachments in {}/: delete or move them with the concept \
                 (delete_concept and move_concept carry them)",
                files_directory(path)
            )));
        }
    }
    Ok(())
}

/// Under [`AttachmentAuthority::HistoryRevert`]: every touched attachment path
/// that ends up present must hold, byte for byte, the content of a stored
/// revision of the same path that the attachment tools wrote (its
/// `attachment_manifest` flag, plan decision P9); a deletion needs nothing.
/// This is what keeps `revert` from forging a manifest, and from turning a
/// legacy `.files` revision into one.
///
/// # Arguments
/// * `tx` - the write's store transaction.
/// * `catalog_id` - the catalog.
/// * `files` - the touched paths and what they hold now.
///
/// # Errors
/// [`OkfError::InvalidPath`] naming the first path no such revision matches;
/// [`OkfError::Database`].
#[tracing::instrument(level = "trace", skip_all)]
async fn check_history_revert(
    tx: &mut StoreTx,
    catalog_id: i64,
    files: &[Touched],
) -> Result<(), OkfError> {
    for Touched { path, file } in files {
        let Some(file) = file.as_ref().filter(|_| in_files_tree(path)) else {
            continue;
        };
        if !history::has_manifest_revision(&mut *tx, catalog_id, path, &file.content).await? {
            return Err(OkfError::InvalidPath {
                path: path.clone(),
                reason: "no revision of this path written by the attachment tools holds this \
                         content (a revision from before the catalog was ready for attachments \
                         does not count)"
                    .to_string(),
            });
        }
    }
    Ok(())
}

/// Checks one touched path: inside the catalog and not machinery, and, if
/// it still exists, its content passes the secret scan and (for markdown)
/// its frontmatter parses.
///
/// # Arguments
/// * `workspace` - the edited copy.
/// * `path` - a path the op reported as touched.
///
/// # Returns
/// The normalized path and its file (`None`: no longer a file).
///
/// # Errors
/// [`OkfError::InvalidPath`], [`OkfError::SecretDetected`],
/// [`OkfError::FrontmatterParse`]; [`OkfError::Refused`] for content that is
/// not UTF-8 (no op writes any).
#[tracing::instrument(level = "trace", skip_all)]
fn touched_file(workspace: &MemWorkspace, path: &str) -> Result<Touched, OkfError> {
    let path = rules::check_path(path)?;
    let file = workspace.stored(&path);
    if let Some(stored) = &file {
        let text = std::str::from_utf8(&stored.content).map_err(|_| OkfError::Refused {
            reason: format!("{path}: the write tools only write UTF-8 text"),
        })?;
        rules::check_content(&path, text)?;
    }
    Ok(Touched { path, file })
}

/// The `replay` an entry stores after one more edit (plan Interfaces, Task 8).
///
/// While every edit to an entry came from bookkeeping, its replay is their
/// operations in order, so publish can redo them on newer text. One free
/// edit (no operations for this path) clears it for good: publish then
/// treats the entry like any other edit.
///
/// # Arguments
/// * `previous` - the path's entry before this edit, if any.
/// * `new_ops` - this edit's operations for the path, if it was bookkeeping.
///
/// # Returns
/// The JSON array to store, or `None` (a free edit).
#[tracing::instrument(level = "trace", skip_all)]
fn merged_replay(
    previous: Option<&EntryRow>,
    new_ops: Option<&Vec<ReplayOp>>,
) -> Option<serde_json::Value> {
    // `?` on an `Option` returns `None` early, like `if x is None: return None`.
    let new_ops = new_ops?;
    let mut ops = match previous {
        None => Vec::with_capacity(new_ops.len()),
        // Stored by this function, so always an array; anything else (a
        // hand edit) is treated as a free edit, which is the safe side.
        Some(entry) => match &entry.replay {
            Some(serde_json::Value::Array(stored)) => {
                let mut ops = Vec::with_capacity(stored.len() + new_ops.len());
                ops.extend(stored.iter().cloned());
                ops
            }
            Some(_) | None => return None,
        },
    };
    ops.extend(new_ops.iter().map(|op| {
        serde_json::to_value(op)
            .expect("a ReplayOp (strings, a bool and a string map) always serializes")
    }));
    Some(serde_json::Value::Array(ops))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mcp::testing::{
        app_with, changeset_row, context, files, open, pending_entry, principal, principal_as,
        store_key, writer, PendingEdit, TestApp,
    };
    use crate::okf::workspace::Workspace;
    use crate::store::catalogs::tests::{until_a_lock_is_awaited, AWAITED_LOCKS};
    use crate::store::import::{import, ImportOptions, ImportScope};
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    const NOTE: &str = "---\ntype: Note\ntitle: A\ndescription: A note.\n---\n# A\n";

    async fn pg() -> TestApp {
        app_with(
            &[("pg", &[("a.md", NOTE), ("AGENTS.md", "# Agents\n")])],
            Config::default(),
        )
        .await
    }

    /// An outcome that touched `paths` and recorded no replay.
    fn touched(paths: &[&str]) -> OpOutcome {
        OpOutcome {
            touched: paths.iter().map(|path| path.to_string()).collect(),
            replay: BTreeMap::new(),
            message: "test".to_string(),
            notes: Vec::new(),
            rebased: BTreeSet::new(),
            expected: BTreeMap::new(),
            attachment_authority: AttachmentAuthority::None,
        }
    }

    /// Writes `text` to `path` in the changeset `handle` names, as an op would.
    async fn write(
        ctx: &ToolContext,
        handle: &str,
        path: &'static str,
        text: String,
    ) -> Result<WriteReport, OkfError> {
        // `move` hands `text` to the closure, which `apply` runs on another thread.
        apply(ctx, handle, None, move |ws, _| {
            ws.write_atomic(path, &text)?;
            Ok(touched(&[path]))
        })
        .await
    }

    /// The entries of the changeset `handle` names.
    async fn entries(test: &TestApp, handle: &str) -> Vec<EntryRow> {
        let row = changeset_row(test, handle).await;
        changesets::entries(test.app.main_db().await.executor(), row.id)
            .await
            .unwrap()
    }

    /// A `SELECT count(*)` query's answer (sqlx 0.9 takes only literal SQL).
    async fn count(test: &TestApp, sql: &'static str) -> i64 {
        let pool = if sql.contains(" catalog.") {
            crate::db::store_pool(test.app.accounts().executor())
        } else {
            test.app.accounts().executor().clone()
        };
        sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_stores_an_entry_in_the_named_changeset() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;

        let report = write(&ctx, &handle, "a.md", format!("{NOTE}More.\n"))
            .await
            .unwrap();

        assert_eq!(
            (report.catalog.as_str(), report.changeset.as_str()),
            ("pg", handle.as_str())
        );
        assert_eq!(report.touched, ["/a.md"]);
        let row = changeset_row(&test, &handle).await;
        assert_eq!(row.state, ChangesetState::Open);
        assert_eq!(
            (row.key_id.as_deref(), row.actor.as_str()),
            (Some("writer-a"), "writer-a")
        );
        let stored = entries(&test, &handle).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].path, "a.md");
        assert_eq!(stored[0].base_revision, Some(1));
        assert_eq!(
            stored[0].content.as_deref(),
            Some(format!("{NOTE}More.\n").as_bytes())
        );
        assert_eq!(stored[0].replay, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_lands_in_the_named_changeset_only() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let first = open(&ctx).await;
        let second = open(&ctx).await;

        write(&ctx, &first, "a.md", format!("{NOTE}First.\n"))
            .await
            .unwrap();
        write(&ctx, &second, "b.md", "# B\n".to_string())
            .await
            .unwrap();

        let paths = |entries: Vec<EntryRow>| -> Vec<String> {
            entries.into_iter().map(|entry| entry.path).collect()
        };
        assert_eq!(paths(entries(&test, &first).await), ["a.md"]);
        assert_eq!(paths(entries(&test, &second).await), ["b.md"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_to_a_closed_changeset_is_refused() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        let row = changeset_row(&test, &handle).await;
        let mut tx = test.app.main_db().await.begin().await.unwrap();
        changesets::set_state(&mut tx, row.id, ChangesetState::Discarded, Utc::now())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let refused = write(&ctx, &handle, "a.md", "x".to_string())
            .await
            .unwrap_err();

        assert_eq!(refused.kind(), "Refused");
        let message = refused.to_string();
        assert!(
            message.contains(&handle) && message.contains("discarded"),
            "{message}"
        );
        assert_eq!(
            count(&test, "SELECT count(*) FROM catalog.changeset_entries").await,
            0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_key_cannot_write_to_a_handle() {
        let test = pg().await;
        let owner = writer(&test, "writer-a", "pg").await;
        let other = writer(&test, "writer-b", "pg").await;
        let reader = context(&test, principal(&[], Some("pg")), None);
        let handle = open(&owner).await;

        let by_other = write(&other, &handle, "a.md", "x".to_string())
            .await
            .unwrap_err();
        // A `read` key owns no changeset, so a handle is unknown to it too.
        let by_reader = write(&reader, &handle, "a.md", "x".to_string())
            .await
            .unwrap_err();

        assert_eq!(by_other.kind(), "UnknownChangeset");
        assert_eq!(by_reader.kind(), "UnknownChangeset");
        assert_eq!(
            count(&test, "SELECT count(*) FROM catalog.changeset_entries").await,
            0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn writers_queued_on_one_changeset_hold_no_connection() {
        // Arrange: something else holds the changeset's row, so its writers
        // must wait.
        let test = pg().await;
        store_key(&test, "writer-a").await;
        let connection = || {
            context(
                &test,
                principal_as("writer-a", Access::Write, &[], Some("pg")),
                None,
            )
        };
        let handle = open(&connection()).await;
        let row = changeset_row(&test, &handle).await;
        let mut holder = test.app.main_db().await.begin().await.unwrap();
        changesets::lock(&mut holder, row.id).await.unwrap();

        // Act: three writers on that changeset at once.
        let writers: Vec<_> = ["a.md", "b.md", "c.md"]
            .into_iter()
            .map(|path| {
                let (ctx, handle) = (connection(), handle.clone());
                tokio::spawn(async move { write(&ctx, &handle, path, "# X\n".to_string()).await })
            })
            .collect();
        until_a_lock_is_awaited(test.app.accounts().executor()).await;
        // Time for the other two to reach the database, if they were going to.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let blocked = count(&test, AWAITED_LOCKS).await;
        holder.rollback().await.unwrap();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }

        // Assert: one writer waited on the row (holding a connection); the
        // other two waited in the queue, without one. All three landed.
        assert_eq!(blocked, 1);
        assert_eq!(entries(&test, &handle).await.len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waiting_on_a_changeset_that_closes_is_refused() {
        let test = pg().await;
        store_key(&test, "writer-a").await;
        let connection = || {
            context(
                &test,
                principal_as("writer-a", Access::Write, &[], Some("pg")),
                None,
            )
        };
        let handle = open(&connection()).await;
        let row = changeset_row(&test, &handle).await;
        // Stands in for a prune or a discard holding the changeset's row.
        let mut holder = test.app.main_db().await.begin().await.unwrap();
        changesets::lock(&mut holder, row.id).await.unwrap();
        let (ctx, waiting_on) = (connection(), handle.clone());
        // `tokio::spawn` runs the write concurrently, like a thread; it
        // resolves the handle (unlocked, still open) and then blocks in
        // `changesets::lock` on the row `holder` has.
        let writing = tokio::spawn(async move {
            write(&ctx, &waiting_on, "a.md", format!("{NOTE}Late.\n")).await
        });
        until_a_lock_is_awaited(test.app.accounts().executor()).await;

        changesets::set_state(&mut holder, row.id, ChangesetState::Discarded, Utc::now())
            .await
            .unwrap();
        holder.commit().await.unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(30), writing)
            .await
            .expect("the write finishes once the row is free")
            .unwrap()
            .unwrap_err();

        assert_eq!(refused.kind(), "Refused");
        let message = refused.to_string();
        assert!(
            message.contains(&format!(
                "changeset {handle} was published or discarded while this write waited"
            )),
            "{message}"
        );
        assert!(entries(&test, &handle).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_write_keeps_the_first_base_revision() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        write(&ctx, &handle, "a.md", format!("{NOTE}One.\n"))
            .await
            .unwrap();
        // Someone publishes a.md meanwhile (an import stands in for it), and
        // the server notices.
        let options = ImportOptions {
            replace: true,
            scope: ImportScope::Everything,
            expect_generation: None,
            expect_catalog_id: None,
            actor: "t",
            audit: &crate::store::audit::AuditActor::cli(),
            now: Utc::now(),
        };
        let republished = files(&[("a.md", "# Changed\n"), ("AGENTS.md", "# Agents\n")]);
        import(&test.app.main_db().await, "pg", republished, &options)
            .await
            .unwrap();
        let state = test.app.catalog("pg").await.unwrap().unwrap();
        state
            .refresh(&test.app.main_db().await, test.app.rebuild_locks())
            .await
            .unwrap();
        assert_eq!(state.current().revision("a.md"), Some(2));

        write(&ctx, &handle, "a.md", format!("{NOTE}Two.\n"))
            .await
            .unwrap();

        let stored = entries(&test, &handle).await;
        // Still the revision the first edit was made on: publish must see
        // that the published document moved on since.
        assert_eq!(stored[0].base_revision, Some(1));
        assert_eq!(
            stored[0].content.as_deref(),
            Some(format!("{NOTE}Two.\n").as_bytes())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn machinery_and_secrets_are_refused_and_nothing_is_stored() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        // Built at run time, so no source file holds a secret-shaped string.
        let secret = format!("{NOTE}password = {}\n", "Ab1".repeat(4));

        let machinery = write(&ctx, &handle, "AGENTS.md", "# Mine now\n".to_string())
            .await
            .unwrap_err();
        let leaked = write(&ctx, &handle, "a.md", secret).await.unwrap_err();

        assert_eq!(machinery.kind(), "InvalidPath");
        assert!(
            matches!(
                leaked,
                OkfError::SecretDetected { ref path, line: 7, ref rule, .. }
                    if path == "a.md" && rule == "secret:assignment"
            ),
            "{leaked:?}"
        );
        assert_eq!(
            count(&test, "SELECT count(*) FROM catalog.changeset_entries").await,
            0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn by_defaults_to_the_keys_actor_and_now_comes_from_the_clock() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        // A plain function (no captures), so it is `'static` as `apply` needs.
        fn record(ws: &MemWorkspace, op_ctx: &OpContext<'_>) -> Result<OpOutcome, OkfError> {
            ws.write_atomic("a.md", &format!("{} {}", op_ctx.by, op_ctx.now.timestamp()))?;
            Ok(touched(&["a.md"]))
        }

        let before = Utc::now().timestamp();
        apply(&ctx, &handle, None, record).await.unwrap();
        let content = entries(&test, &handle).await[0].content.clone().unwrap();
        let text = String::from_utf8(content).unwrap();
        apply(&ctx, &handle, Some("human:pgrace"), record)
            .await
            .unwrap();
        let overridden = entries(&test, &handle).await[0].content.clone().unwrap();

        let (by, at) = text.split_once(' ').unwrap();
        assert_eq!(by, "writer-a");
        assert!(at.parse::<i64>().unwrap() >= before);
        assert!(overridden.starts_with(b"human:pgrace "));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_overlay_shows_the_edit_only_through_its_handle() {
        let test = pg().await;
        let author = writer(&test, "writer-a", "pg").await;
        let handle = open(&author).await;
        let other_handle = open(&author).await;
        let state = test.app.catalog("pg").await.unwrap().unwrap();
        let pinned = author.changeset(&handle, Access::Read).await.unwrap();
        let other = author.changeset(&other_handle, Access::Read).await.unwrap();
        // The view before the write, to show the write invalidates the cache.
        author.view(&state, Some(&pinned)).await.unwrap();

        write(&author, &handle, "a.md", format!("{NOTE}Pending.\n"))
            .await
            .unwrap();

        let text =
            |view: crate::overlay::View| view.snapshot().get("a.md").unwrap().text().to_string();
        // Pinned again, as the next read call would: the row's version moved.
        let pinned = author.changeset(&handle, Access::Read).await.unwrap();
        assert_eq!(
            text(author.view(&state, Some(&pinned)).await.unwrap()),
            format!("{NOTE}Pending.\n")
        );
        assert_eq!(text(author.view(&state, None).await.unwrap()), NOTE);
        assert_eq!(text(author.view(&state, Some(&other)).await.unwrap()), NOTE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_gone_path_is_a_deletion_only_if_something_is_published() {
        let test = pg().await;
        let ctx = writer(&test, "writer-a", "pg").await;
        let handle = open(&ctx).await;
        // Deletion entries as a removing op leaves them (Task 11's `revert`
        // removes files with `MemWorkspace::remove`, not added yet): one for
        // the published a.md, one for new.md, which was never published.
        for path in ["a.md", "new.md"] {
            let edit = PendingEdit {
                path,
                text: None,
                at: Utc::now(),
            };
            pending_entry(&test, &handle, &edit).await;
        }

        // Every path is gone in the overlay; gone.md never had an entry.
        let report = apply(&ctx, &handle, None, |_, _| {
            Ok(touched(&["a.md", "new.md", "gone.md"]))
        })
        .await
        .unwrap();

        // Only the path with an entry is reported.
        assert_eq!(report.touched, ["/a.md"]);
        let stored = entries(&test, &handle).await;
        // Only a.md, published, is left to delete; the others are dropped.
        let paths: Vec<&str> = stored.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(paths, ["a.md"]);
        assert_eq!(stored[0].content, None);
    }

    #[test]
    fn a_gone_published_path_keeps_its_first_base_revision() {
        let earlier = EntryRow {
            path: "a.md".to_string(),
            base_revision: Some(1),
            content: Some(b"edited".to_vec()),
            executable: false,
            replay: None,
        };

        let fresh = new_entry(None, Some(2), None, "a.md".to_string(), None).unwrap();
        let after_edit = new_entry(Some(&earlier), None, None, "a.md".to_string(), None).unwrap();
        let nothing = new_entry(None, None, None, "x.md".to_string(), None);

        assert_eq!((fresh.base_revision, fresh.content), (Some(2), None));
        // Unpublished since, but the base names what publish must check.
        assert_eq!(
            (after_edit.base_revision, after_edit.content),
            (Some(1), None)
        );
        assert_eq!(nothing, Err("x.md".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_writes_to_one_changeset_lose_no_edit() {
        let test = pg().await;
        store_key(&test, "writer-a").await;
        let connection = || {
            context(
                &test,
                principal_as("writer-a", Access::Write, &[], Some("pg")),
                None,
            )
        };
        let handle = open(&connection()).await;
        let lines: Vec<String> = (0..6).map(|n| format!("Line {n}.\n")).collect();

        // Each task appends its own line to whatever a.md holds when its op
        // runs. Without the changeset's row lock (`changesets::lock` holds it
        // and re-reads the row) two of them would read the same text, and
        // the later upsert would drop the earlier line.
        let tasks: Vec<_> = lines
            .iter()
            .cloned()
            .map(|line| {
                // Each task its own context (`ToolContext` is not `Clone`)
                // and its own copy of the handle; `move` hands both over.
                let (ctx, handle) = (connection(), handle.clone());
                tokio::spawn(async move {
                    apply(&ctx, &handle, None, move |ws, _| {
                        let text = ws.read_to_string("a.md")?;
                        ws.write_atomic("a.md", &format!("{text}{line}"))?;
                        Ok(touched(&["a.md"]))
                    })
                    .await
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap().unwrap().changeset, handle);
        }

        let content = entries(&test, &handle).await[0].content.clone().unwrap();
        let text = String::from_utf8(content).unwrap();
        for line in &lines {
            assert!(text.contains(line.as_str()), "{line:?} lost: {text}");
        }
    }

    #[test]
    fn replay_operations_accumulate_until_a_free_edit() {
        let log = |bullet: &str| ReplayOp::Log {
            date: "2026-11-03".to_string(),
            bullet: bullet.to_string(),
        };
        let entry = |replay: Option<serde_json::Value>| EntryRow {
            path: "log.md".to_string(),
            base_revision: Some(1),
            content: Some(Vec::new()),
            executable: false,
            replay,
        };
        let first = vec![log("* one")];
        let second = vec![log("* two")];

        let new = merged_replay(None, Some(&first));
        let appended = merged_replay(Some(&entry(new.clone())), Some(&second));
        let freed = merged_replay(Some(&entry(appended.clone())), None);
        let stays_free = merged_replay(Some(&entry(None)), Some(&second));
        let free_from_the_start = merged_replay(None, None);

        assert_eq!(
            new,
            Some(serde_json::json!([{"op": "log", "date": "2026-11-03", "bullet": "* one"}]))
        );
        assert_eq!(
            appended,
            Some(serde_json::json!([
                {"op": "log", "date": "2026-11-03", "bullet": "* one"},
                {"op": "log", "date": "2026-11-03", "bullet": "* two"}
            ]))
        );
        assert_eq!(freed, None);
        assert_eq!(stays_free, None);
        assert_eq!(free_from_the_start, None);
    }
}
